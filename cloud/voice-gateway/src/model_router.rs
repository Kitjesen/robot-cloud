use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use axum::http::{HeaderName, HeaderValue};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::remote_config::{
    AdminConfigError, atomic_write_bytes, is_safe_snapshot_name, prune_history_dir, snapshot_names,
};

pub const MAX_ROUTES_BYTES: usize = 256 * 1024;
const DISK_STAT_TTL: Duration = Duration::from_secs(1);
const MAX_ROUTE_HISTORY: usize = 20;

// Serde's collection deserializer normally keeps the last value of a duplicate
// key. Reject duplicates before the original bytes can be written to disk.
fn unique_map<'de, D, V>(deserializer: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct Visitor<V>(std::marker::PhantomData<V>);
    impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<V> {
        type Value = BTreeMap<String, V>;
        fn expecting(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
            fmt.write_str("an object with distinct keys")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if entries.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate routing policy key"));
                }
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Visitor(std::marker::PhantomData))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutePolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(deserialize_with = "unique_map")]
    pub providers: BTreeMap<String, Provider>,
    #[serde(deserialize_with = "unique_map")]
    pub routes: BTreeMap<String, Route>,
    #[serde(
        default,
        deserialize_with = "unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub model_aliases: BTreeMap<String, ModelAlias>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub base_url: String,
    pub api_key_env: String,
    #[serde(
        default,
        deserialize_with = "unique_map",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub default_headers: BTreeMap<String, String>,
}

impl Provider {
    pub fn api_key(&self) -> Option<String> {
        std::env::var(&self.api_key_env)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default = "default_retry_statuses")]
    pub retry_on_statuses: Vec<u16>,
    pub chain: Vec<Deployment>,
}

pub(crate) fn default_retry_statuses() -> Vec<u16> {
    vec![403, 404, 408, 429, 500, 502, 503, 504]
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelAlias {
    Deployment(Deployment),
    Model(String),
}

fn invalid(msg: impl Into<String>) -> AdminConfigError {
    AdminConfigError::BadRequest("invalid_routes", msg.into())
}

fn valid_label(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && name.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn credential_field(name: &str) -> bool {
    let lower = name.to_ascii_lowercase().replace('_', "-");
    lower.contains("authorization")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || matches!(
            lower.as_str(),
            "cookie" | "set-cookie" | "key" | "signature"
        )
}

impl RoutePolicy {
    fn parse(raw: &[u8]) -> Result<Self, AdminConfigError> {
        if raw.len() > MAX_ROUTES_BYTES {
            return Err(invalid("routing policy exceeds 256 KiB"));
        }
        let policy: Self = serde_json::from_slice(raw)
            .map_err(|err| invalid(format!("invalid routing policy JSON: {err}")))?;
        for (name, provider) in &policy.providers {
            if !valid_label(name) || name.contains(':') {
                return Err(invalid("invalid provider name"));
            }
            let url =
                url::Url::parse(&provider.base_url).map_err(|_| invalid("invalid base_url"))?;
            if !matches!(url.scheme(), "https" | "http")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || url.query_pairs().any(|(name, _)| credential_field(&name))
            {
                return Err(invalid(
                    "base_url must be an HTTP(S) URL without credentials or fragment",
                ));
            }
            let env = &provider.api_key_env;
            if env.is_empty()
                || env.starts_with(|c: char| c.is_ascii_digit())
                || !env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(invalid("api_key_env must be an environment variable name"));
            }
            for (key, value) in &provider.default_headers {
                let name = HeaderName::try_from(key.as_str())
                    .map_err(|_| invalid("invalid default header name"))?;
                if credential_field(name.as_str())
                    || matches!(
                        name.as_str(),
                        "host"
                            | "content-length"
                            | "transfer-encoding"
                            | "connection"
                            | "upgrade"
                            | "trailer"
                    )
                    || HeaderValue::try_from(value).is_err()
                {
                    return Err(invalid(
                        "invalid, credential or transport header in default_headers",
                    ));
                }
            }
        }
        let check_deployment = |d: &Deployment| {
            if policy.providers.contains_key(&d.provider) && valid_label(&d.model) {
                Ok(())
            } else {
                Err(invalid(
                    "deployment requires a defined provider and a non-empty model",
                ))
            }
        };
        for (name, route) in &policy.routes {
            if !valid_label(name) || route.chain.is_empty() {
                return Err(invalid("route requires a name and a non-empty chain"));
            }
            if route
                .timeout_ms
                .is_some_and(|v| !(1..=600_000).contains(&v))
            {
                return Err(invalid("timeout_ms must be between 1 and 600000"));
            }
            if route
                .retry_on_statuses
                .iter()
                .any(|s| !(400..=599).contains(s))
            {
                return Err(invalid(
                    "retry_on_statuses must contain HTTP error statuses",
                ));
            }
            for d in &route.chain {
                check_deployment(d)?;
            }
        }
        for (alias, target) in &policy.model_aliases {
            if !valid_label(alias) {
                return Err(invalid("empty or invalid model alias"));
            }
            match target {
                ModelAlias::Deployment(d) => check_deployment(d)?,
                ModelAlias::Model(model) if !valid_label(model) => {
                    return Err(invalid("invalid alias model"));
                }
                ModelAlias::Model(_) => {}
            }
        }
        Ok(policy)
    }

    pub fn provider_availability(&self) -> BTreeMap<String, bool> {
        self.providers
            .iter()
            .map(|(name, p)| (name.clone(), p.api_key().is_some()))
            .collect()
    }

    pub fn deployment_keys(&self) -> impl Iterator<Item = String> + '_ {
        self.routes
            .values()
            .flat_map(|r| &r.chain)
            .chain(self.model_aliases.values().filter_map(|a| match a {
                ModelAlias::Deployment(d) => Some(d),
                ModelAlias::Model(_) => None,
            }))
            .map(|d| format!("{}:{}", d.provider, d.model))
    }
}

// Serializes file operations and the corresponding cache publication. Chat only
// clones the current policy Arc and never waits on this mutex or touches disk.
struct RoutesFile {
    path: PathBuf,
    history: PathBuf,
    revision: Mutex<Option<(SystemTime, u64)>>,
}

pub struct ModelRouter {
    file: Option<RoutesFile>,
    policy: RwLock<Option<Arc<RoutePolicy>>>,
}

impl ModelRouter {
    pub fn new(path: Option<PathBuf>, state_dir: Option<PathBuf>) -> io::Result<Arc<Self>> {
        let file = path.map(|path| {
            let history = state_dir
                .unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")).into())
                .join("model-routes-history");
            RoutesFile {
                path,
                history,
                revision: Mutex::new(None),
            }
        });
        let router = Arc::new(Self {
            file,
            policy: RwLock::new(None),
        });
        if router.file.is_some() {
            router.refresh();
            let weak = Arc::downgrade(&router);
            std::thread::Builder::new()
                .name("model-routes".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(DISK_STAT_TTL);
                        let Some(router) = weak.upgrade() else { break };
                        router.refresh();
                    }
                })?;
        }
        Ok(router)
    }

    pub fn active(&self) -> Option<Arc<RoutePolicy>> {
        self.policy.read().expect("routing policy poisoned").clone()
    }

    fn refresh(&self) {
        let Some(file) = &self.file else { return };
        let mut revision = file.revision.lock().expect("routing file poisoned");
        let stamp = match fs::metadata(&file.path) {
            Ok(m) => m.modified().ok().map(|mtime| (mtime, m.len())),
            Err(_) => {
                *revision = None;
                return;
            }
        };
        if stamp.is_some() && *revision == stamp {
            return;
        }
        *revision = stamp;
        match read_policy(&file.path) {
            Ok((_, policy)) => {
                *self.policy.write().expect("routing policy poisoned") = Some(Arc::new(policy))
            }
            Err(_) => eprintln!(
                "voice-gateway: could not load model routing policy; keeping last valid policy"
            ),
        }
    }

    pub fn current_and_snapshots(
        &self,
    ) -> Result<(Option<Arc<RoutePolicy>>, Vec<String>), AdminConfigError> {
        let file = self
            .file
            .as_ref()
            .ok_or(AdminConfigError::RoutesUnconfigured)?;
        let _guard = file.revision.lock().expect("routing file poisoned");
        Ok((self.active(), snapshot_names(&file.history)?))
    }

    pub fn replace(&self, raw: &[u8]) -> Result<Option<String>, AdminConfigError> {
        let file = self
            .file
            .as_ref()
            .ok_or(AdminConfigError::RoutesUnconfigured)?;
        let policy = RoutePolicy::parse(raw)?;
        let mut revision = file.revision.lock().expect("routing file poisoned");
        let previous = match File::open(&file.path) {
            Ok(previous) => match parse_file(previous) {
                Ok((raw, _)) => Some(raw),
                // External edits may be malformed or contain credentials. Snapshot only the
                // last policy that passed validation so admin PUT can repair the file.
                Err(AdminConfigError::BadRequest(..)) => self
                    .active()
                    .map(|p| serde_json::to_vec(&*p))
                    .transpose()
                    .map_err(|e| AdminConfigError::Internal(e.to_string()))?,
                Err(e) => return Err(e),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(file_error(e)),
        };
        let backup = if let Some(bytes) = previous {
            let timestamp = Utc::now().format("%Y%m%dT%H%M%S%9fZ").to_string();
            let mut seq = 0;
            let name = loop {
                let name = format!("{timestamp}-{seq:04}.json");
                if !file.history.join(&name).try_exists().map_err(file_error)? {
                    break name;
                }
                seq += 1;
            };
            atomic_write_bytes(&file.history.join(&name), &bytes)?;
            prune_history_dir(&file.history, MAX_ROUTE_HISTORY)?;
            Some(name)
        } else {
            None
        };
        self.publish(&file.path, raw, policy)?;
        *revision = None;
        Ok(backup)
    }

    pub fn rollback(&self, requested: Option<&str>) -> Result<String, AdminConfigError> {
        let file = self
            .file
            .as_ref()
            .ok_or(AdminConfigError::RoutesUnconfigured)?;
        let mut revision = file.revision.lock().expect("routing file poisoned");
        let snapshots = snapshot_names(&file.history)?;
        let name = match requested {
            Some(name) if !is_safe_snapshot_name(name) => {
                return Err(AdminConfigError::BadRequest(
                    "invalid_snapshot_name",
                    "invalid snapshot filename".into(),
                ));
            }
            Some(name) => snapshots.iter().find(|n| n.as_str() == name),
            None => snapshots.first(),
        }
        .ok_or_else(|| {
            AdminConfigError::NotFound("snapshot_not_found", "snapshot not found".into())
        })?;
        let (raw, policy) = read_policy(&file.history.join(name))?;
        self.publish(&file.path, &raw, policy)?;
        *revision = None;
        Ok(name.clone())
    }

    fn publish(
        &self,
        path: &Path,
        raw: &[u8],
        policy: RoutePolicy,
    ) -> Result<(), AdminConfigError> {
        atomic_write_bytes(path, raw)?;
        *self.policy.write().expect("routing policy poisoned") = Some(Arc::new(policy));
        Ok(())
    }
}

fn file_error(e: io::Error) -> AdminConfigError {
    AdminConfigError::Internal(format!("model routing file I/O failed: {e}"))
}

fn parse_file(file: File) -> Result<(Vec<u8>, RoutePolicy), AdminConfigError> {
    let mut raw = Vec::new();
    file.take(MAX_ROUTES_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(file_error)?;
    let policy = RoutePolicy::parse(&raw)?;
    Ok((raw, policy))
}

fn read_policy(path: &Path) -> Result<(Vec<u8>, RoutePolicy), AdminConfigError> {
    parse_file(File::open(path).map_err(file_error)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::time::Instant;

    fn policy(version: &str) -> Value {
        json!({
            "version": version,
            "providers": {"p": {"base_url":"https://llm.example/v1/chat/completions","api_key_env":"TEST_LLM_KEY"}},
            "routes": {"chat":{"chain":[{"provider":"p","model":"fast"}]}},
            "model_aliases": {"typed":{"provider":"p","model":"fast"}, "short":"fast"}
        })
    }

    #[test]
    fn strict_policy_rejects_invalid_nested_fields_and_deployments() {
        let valid = policy("v1");
        for path in [
            "",
            "/providers/p",
            "/routes/chat",
            "/routes/chat/chain/0",
            "/model_aliases/typed",
        ] {
            let mut bad = valid.clone();
            bad.pointer_mut(path).unwrap()["unknown"] = json!(true);
            assert!(
                RoutePolicy::parse(&serde_json::to_vec(&bad).unwrap()).is_err(),
                "{path}"
            );
        }
        for (section, field, value) in [
            ("/routes/chat", "chain", json!([])),
            ("/routes/chat/chain/0", "provider", json!("missing")),
            ("/routes/chat/chain/0", "model", json!(" ")),
            ("/model_aliases/typed", "provider", json!("missing")),
            ("/providers/p", "base_url", json!("ftp://service.example")),
            (
                "/providers/p",
                "base_url",
                json!("https://user:password@service.example"),
            ),
            (
                "/providers/p",
                "default_headers",
                json!({"Authorization":"Bearer sample"}),
            ),
            ("/providers/p", "api_key_env", json!("not a variable")),
            ("/routes/chat", "timeout_ms", json!(0)),
            ("/routes/chat", "timeout_ms", json!(1.25)),
            ("/routes/chat", "timeout_ms", json!(u64::MAX)),
            ("/routes/chat", "retry_on_statuses", json!([999])),
        ] {
            let mut bad = valid.clone();
            bad.pointer_mut(section).unwrap()[field] = value;
            assert!(
                RoutePolicy::parse(&serde_json::to_vec(&bad).unwrap()).is_err(),
                "{section}/{field}"
            );
        }
        let duplicate = br#"{
            "providers":{
                "p":{"base_url":"https://p.test","api_key_env":"TEST","default_headers":{"Authorization":"Bearer sample"}},
                "p":{"base_url":"https://p.test","api_key_env":"TEST"}
            },
            "routes":{}
        }"#;
        assert!(RoutePolicy::parse(duplicate).is_err());
        let mut bytes = serde_json::to_vec(&valid).unwrap();
        bytes.resize(MAX_ROUTES_BYTES, b' ');
        let parsed = RoutePolicy::parse(&bytes).unwrap();
        assert_eq!(
            parsed.routes["chat"].retry_on_statuses,
            [403, 404, 408, 429, 500, 502, 503, 504]
        );
        bytes.push(b' ');
        assert!(RoutePolicy::parse(&bytes).is_err());
    }

    #[test]
    fn history_keeps_twenty_snapshots_and_restores_named_or_latest() {
        let dir =
            std::env::temp_dir().join(format!("model-routes-history-{}", uuid::Uuid::new_v4()));
        let path = dir.join("routes.json");
        let store = ModelRouter::new(Some(path.clone()), Some(dir.clone())).unwrap();
        let mut named = None;
        for version in 0..=22 {
            let raw = serde_json::to_vec(&policy(&version.to_string())).unwrap();
            let backup = store.replace(&raw).unwrap();
            if version == 0 {
                assert!(backup.is_none());
            }
            if version == 5 {
                named = backup;
            }
        }
        let (_, snapshots) = store.current_and_snapshots().unwrap();
        assert_eq!(snapshots.len(), 20);
        assert!(matches!(
            store.rollback(Some("../routes.json")),
            Err(AdminConfigError::BadRequest(..))
        ));
        assert!(matches!(
            store.rollback(Some("missing.json")),
            Err(AdminConfigError::NotFound(..))
        ));
        assert_eq!(store.rollback(named.as_deref()).unwrap(), named.unwrap());
        assert_eq!(store.active().unwrap().version.as_deref(), Some("4"));
        assert_eq!(store.rollback(None).unwrap(), snapshots[0]);
        assert_eq!(store.active().unwrap().version.as_deref(), Some("21"));
        let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, policy("21"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn external_reload_keeps_last_valid_policy() {
        let dir =
            std::env::temp_dir().join(format!("model-routes-reload-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("routes.json");
        fs::write(&path, serde_json::to_vec(&policy("original")).unwrap()).unwrap();
        let store = ModelRouter::new(Some(path.clone()), Some(dir.clone())).unwrap();
        assert_eq!(store.active().unwrap().version.as_deref(), Some("original"));

        fs::write(&path, b"{").unwrap();
        store.refresh();
        assert_eq!(store.active().unwrap().version.as_deref(), Some("original"));
        fs::write(
            &path,
            serde_json::to_vec(&policy("edited externally")).unwrap(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while store.active().unwrap().version.as_deref() != Some("edited externally") {
            assert!(
                Instant::now() < deadline,
                "background policy reload timed out"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(store.current_and_snapshots().unwrap().1.is_empty());
        fs::write(&path, b"invalid external content").unwrap();
        let repair = serde_json::to_vec(&policy("fixed via admin")).unwrap();
        let backup = store.replace(&repair).unwrap().unwrap();
        assert_eq!(
            store.active().unwrap().version.as_deref(),
            Some("fixed via admin")
        );
        let saved: Value = serde_json::from_slice(
            &fs::read(dir.join("model-routes-history").join(backup)).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["version"], "edited externally");

        fs::remove_dir_all(dir).unwrap();
    }
}
