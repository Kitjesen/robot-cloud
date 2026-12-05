use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Channel;
use crate::chat::{auth_error_response, json_error};

pub const MAX_REMOTE_CONFIG_BYTES: usize = 256 * 1024;
pub const MAX_ADMIN_SMALL_BODY_BYTES: usize = 16 * 1024;
pub const MAX_CONFIG_HISTORY_SNAPSHOTS: usize = 20;
const HISTORY_SUBDIR: &str = "remote-config-history";
const DISK_STAT_TTL: Duration = Duration::from_secs(1);
const MAX_RESOLVED_CACHE_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FleetConfigPatch {
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub prompt_charter: Option<String>,
    #[serde(default)]
    pub knowledge_pack: Option<Value>,
    #[serde(default)]
    pub rag_abstention_min_score: Option<f64>,
    #[serde(default)]
    pub extra_hotwords: Vec<String>,
    #[serde(default)]
    pub system_prompt_patch: Option<String>,
    #[serde(default)]
    pub asr_corrections: HashMap<String, String>,
    #[serde(default)]
    pub feature_flags: HashMap<String, bool>,
    #[serde(default)]
    pub speech_rate: Option<i32>,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteConfigFile {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub global: FleetConfigPatch,
    #[serde(default)]
    pub tenants: BTreeMap<String, FleetConfigPatch>,
    #[serde(default)]
    pub devices: BTreeMap<String, FleetConfigPatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictFleetConfigPatch {
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    prompt_charter: Option<String>,
    #[serde(default)]
    knowledge_pack: Option<Value>,
    #[serde(default)]
    rag_abstention_min_score: Option<f64>,
    #[serde(default)]
    extra_hotwords: Vec<String>,
    #[serde(default)]
    system_prompt_patch: Option<String>,
    #[serde(default)]
    asr_corrections: HashMap<String, String>,
    #[serde(default)]
    feature_flags: HashMap<String, bool>,
    #[serde(default)]
    speech_rate: Option<i32>,
    #[serde(default)]
    version: Option<String>,
}

impl From<StrictFleetConfigPatch> for FleetConfigPatch {
    fn from(s: StrictFleetConfigPatch) -> Self {
        Self {
            tenant_id: s.tenant_id,
            prompt_charter: s.prompt_charter,
            knowledge_pack: s.knowledge_pack,
            rag_abstention_min_score: s.rag_abstention_min_score,
            extra_hotwords: s.extra_hotwords,
            system_prompt_patch: s.system_prompt_patch,
            asr_corrections: s.asr_corrections,
            feature_flags: s.feature_flags,
            speech_rate: s.speech_rate,
            version: s.version,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictRemoteConfigFile {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    global: StrictFleetConfigPatch,
    #[serde(default)]
    tenants: BTreeMap<String, StrictFleetConfigPatch>,
    #[serde(default)]
    devices: BTreeMap<String, StrictFleetConfigPatch>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RollbackRequest {
    #[serde(default)]
    snapshot: Option<String>,
}

#[derive(Default)]
struct CachedRemoteConfig {
    modified: Option<SystemTime>,
    len: Option<u64>,
    last_stat_at: Option<Instant>,
    loaded: bool,
    file: RemoteConfigFile,
    resolved: HashMap<String, (Bytes, String)>,
}

#[derive(Debug)]
pub enum AdminConfigError {
    Unconfigured,
    RoutesUnconfigured,
    BadRequest(&'static str, String),
    NotFound(&'static str, String),
    Internal(String),
}

impl AdminConfigError {
    pub(crate) fn into_response(self) -> Response {
        match self {
            Self::RoutesUnconfigured => json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "routes_unconfigured",
                "DOSO_VOICE_ROUTES_FILE is not configured on this gateway",
            ),
            Self::Unconfigured => json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "remote_config_unconfigured",
                "DOSO_VOICE_REMOTE_CONFIG is not configured on this gateway",
            ),
            Self::BadRequest(code, msg) => json_error(StatusCode::BAD_REQUEST, code, msg),
            Self::NotFound(code, msg) => json_error(StatusCode::NOT_FOUND, code, msg),
            Self::Internal(msg) => {
                json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", msg)
            }
        }
    }
}

pub struct RemoteConfigStore {
    path: Option<PathBuf>,
    history_dir: Option<PathBuf>,
    cache: RwLock<CachedRemoteConfig>,
    write_lock: Mutex<()>,
    snapshot_seq: AtomicU64,
}

impl RemoteConfigStore {
    pub fn new(path: Option<PathBuf>, state_dir: Option<PathBuf>) -> Self {
        let history_dir = state_dir.map(|d| d.join(HISTORY_SUBDIR)).or_else(|| {
            path.as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.join(HISTORY_SUBDIR))
        });
        Self {
            path,
            history_dir,
            cache: RwLock::new(CachedRemoteConfig::default()),
            write_lock: Mutex::new(()),
            snapshot_seq: AtomicU64::new(0),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.path.is_some()
    }

    /// Hot-path config resolver returning pre-serialized JSON `Bytes` (O(1) refcount clone) + ETag.
    pub fn resolve_for_device_bytes(&self, device_id: &str) -> (Bytes, String) {
        // Fast path: read-lock hit without filesystem stat when within DISK_STAT_TTL.
        {
            let cache = self.cache.read().expect("remote config rwlock poisoned");
            let fresh = self.path.is_none()
                || (cache.loaded
                    && cache
                        .last_stat_at
                        .is_some_and(|ts| ts.elapsed() < DISK_STAT_TTL));
            if fresh && let Some((body, etag)) = cache.resolved.get(device_id) {
                return (body.clone(), etag.clone());
            }
        }

        // Slow path: refresh from disk if needed, then compute & cache once per device_id.
        let mut cache = self.cache.write().expect("remote config rwlock poisoned");
        self.refresh_cache_locked(&mut cache);
        if let Some((body, etag)) = cache.resolved.get(device_id) {
            return (body.clone(), etag.clone());
        }
        let (_val, body, etag) = resolve_for_device_encoded(&cache.file, device_id);
        if cache.resolved.len() >= MAX_RESOLVED_CACHE_ENTRIES {
            cache.resolved.clear();
        }
        cache
            .resolved
            .insert(device_id.to_string(), (body.clone(), etag.clone()));
        (body, etag)
    }

    pub fn resolve_for_device(&self, device_id: &str) -> (Value, String) {
        let file = self.load_snapshot();
        resolve_for_device_from_file(&file, device_id)
    }

    pub fn current_and_snapshots(
        &self,
    ) -> Result<(RemoteConfigFile, Vec<String>), AdminConfigError> {
        if self.path.is_none() {
            return Err(AdminConfigError::Unconfigured);
        }
        let file = self.load_snapshot();
        let snapshots = self.list_snapshots()?;
        Ok((file, snapshots))
    }

    pub fn replace_config(
        &self,
        new_file: RemoteConfigFile,
    ) -> Result<(Option<String>, RemoteConfigFile, Vec<String>), AdminConfigError> {
        let path = self.path.as_ref().ok_or(AdminConfigError::Unconfigured)?;
        let _write_guard = self
            .write_lock
            .lock()
            .expect("remote config write mutex poisoned");

        let backup_snapshot = self.snapshot_existing_file(path)?;
        self.write_and_refresh_cache(path, &new_file)?;
        let snapshots = self.list_snapshots()?;
        Ok((backup_snapshot, new_file, snapshots))
    }

    pub fn set_device_tenant(
        &self,
        device_id: &str,
        tenant_id: Option<String>,
    ) -> Result<(Option<String>, Value, String), AdminConfigError> {
        let path = self.path.as_ref().ok_or(AdminConfigError::Unconfigured)?;
        let _write_guard = self
            .write_lock
            .lock()
            .expect("remote config write mutex poisoned");

        let mut current = self.read_disk_or_default(path)?;
        let backup_snapshot = self.snapshot_existing_file(path)?;

        let entry = current.devices.entry(device_id.to_string()).or_default();
        entry.tenant_id = tenant_id;

        self.write_and_refresh_cache(path, &current)?;
        let (resolved, etag) = resolve_for_device_from_file(&current, device_id);
        Ok((backup_snapshot, resolved, etag))
    }

    pub fn rollback_config(
        &self,
        requested_snapshot: Option<&str>,
    ) -> Result<(String, RemoteConfigFile, Vec<String>), AdminConfigError> {
        let path = self.path.as_ref().ok_or(AdminConfigError::Unconfigured)?;
        let history_dir = self
            .history_dir
            .as_ref()
            .ok_or(AdminConfigError::Unconfigured)?;
        let _write_guard = self
            .write_lock
            .lock()
            .expect("remote config write mutex poisoned");

        let snapshots = self.list_snapshots()?;
        let target_name = match requested_snapshot {
            Some(raw) => {
                let clean = raw.trim();
                if !is_safe_snapshot_name(clean) {
                    return Err(AdminConfigError::BadRequest(
                        "invalid_snapshot_name",
                        "snapshot filename contains invalid characters".to_string(),
                    ));
                }
                if !snapshots.iter().any(|s| s == clean) {
                    return Err(AdminConfigError::NotFound(
                        "snapshot_not_found",
                        format!("snapshot '{clean}' does not exist"),
                    ));
                }
                clean.to_string()
            }
            None => snapshots.first().cloned().ok_or_else(|| {
                AdminConfigError::NotFound(
                    "snapshot_not_found",
                    "no remote-config backup snapshots available".to_string(),
                )
            })?,
        };

        let snapshot_path = history_dir.join(&target_name);
        let raw = std::fs::read(&snapshot_path).map_err(|e| {
            AdminConfigError::Internal(format!("failed to read snapshot '{target_name}': {e}"))
        })?;
        let restored: RemoteConfigFile = serde_json::from_slice(&raw).map_err(|e| {
            AdminConfigError::Internal(format!("failed to parse snapshot '{target_name}': {e}"))
        })?;

        self.write_and_refresh_cache(path, &restored)?;
        Ok((target_name, restored, snapshots))
    }

    fn list_snapshots(&self) -> Result<Vec<String>, AdminConfigError> {
        let Some(history_dir) = &self.history_dir else {
            return Ok(Vec::new());
        };
        snapshot_names(history_dir)
    }

    fn snapshot_existing_file(&self, path: &Path) -> Result<Option<String>, AdminConfigError> {
        if !path.is_file() {
            return Ok(None);
        }
        let Some(history_dir) = &self.history_dir else {
            return Ok(None);
        };
        let prev_bytes = std::fs::read(path).map_err(|e| {
            AdminConfigError::Internal(format!("failed to read existing remote config: {e}"))
        })?;
        let prev_ver = serde_json::from_slice::<RemoteConfigFile>(&prev_bytes)
            .ok()
            .and_then(|cfg| cfg.global.version.or(cfg.version))
            .map(|v| sanitize_version_for_filename(&v))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "none".to_string());

        std::fs::create_dir_all(history_dir).map_err(|e| {
            AdminConfigError::Internal(format!("failed to create config history dir: {e}"))
        })?;

        let now = Utc::now();
        let ts = now.format("%Y%m%dT%H%M%S%6fZ");
        let seq = self.snapshot_seq.fetch_add(1, Ordering::Relaxed);
        let mut filename = format!("{ts}-{prev_ver}.json");
        let mut target = history_dir.join(&filename);
        if target.exists() {
            filename = format!("{ts}-{seq:04}-{prev_ver}.json");
            target = history_dir.join(&filename);
        }

        atomic_write_bytes(&target, &prev_bytes)?;
        prune_history_dir(history_dir, MAX_CONFIG_HISTORY_SNAPSHOTS)?;
        Ok(Some(filename))
    }

    fn read_disk_or_default(&self, path: &Path) -> Result<RemoteConfigFile, AdminConfigError> {
        if !path.is_file() {
            return Ok(RemoteConfigFile::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| {
            AdminConfigError::Internal(format!("failed to read remote config file: {e}"))
        })?;
        serde_json::from_str::<RemoteConfigFile>(&raw).map_err(|e| {
            AdminConfigError::Internal(format!("existing remote config JSON is invalid: {e}"))
        })
    }

    fn write_and_refresh_cache(
        &self,
        path: &Path,
        file: &RemoteConfigFile,
    ) -> Result<(), AdminConfigError> {
        let serialized = serde_json::to_vec_pretty(file).map_err(|e| {
            AdminConfigError::Internal(format!("failed to serialize remote config: {e}"))
        })?;
        atomic_write_bytes(path, &serialized)?;
        let meta = std::fs::metadata(path).ok();
        let meta_mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let meta_len = meta.as_ref().map(|m| m.len());
        let mut cache = self.cache.write().expect("remote config rwlock poisoned");
        cache.modified = meta_mtime;
        cache.len = meta_len;
        cache.last_stat_at = Some(Instant::now());
        cache.loaded = true;
        cache.file = file.clone();
        cache.resolved.clear();
        Ok(())
    }

    fn refresh_cache_locked(&self, cache: &mut CachedRemoteConfig) {
        let Some(path) = &self.path else {
            cache.loaded = true;
            return;
        };
        if cache.loaded
            && cache
                .last_stat_at
                .is_some_and(|ts| ts.elapsed() < DISK_STAT_TTL)
        {
            return;
        }
        let meta = std::fs::metadata(path).ok();
        let meta_mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let meta_len = meta.as_ref().map(|m| m.len());
        cache.last_stat_at = Some(Instant::now());
        if cache.loaded
            && cache.modified.is_some()
            && cache.modified == meta_mtime
            && cache.len == meta_len
        {
            return;
        }
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(parsed) = serde_json::from_str::<RemoteConfigFile>(&raw)
        {
            cache.modified = meta_mtime;
            cache.len = meta_len;
            cache.file = parsed;
            cache.resolved.clear();
        }
        cache.loaded = true;
    }

    fn load_snapshot(&self) -> RemoteConfigFile {
        if self.path.is_none() {
            return RemoteConfigFile::default();
        }
        {
            let cache = self.cache.read().expect("remote config rwlock poisoned");
            if cache.loaded
                && cache
                    .last_stat_at
                    .is_some_and(|ts| ts.elapsed() < DISK_STAT_TTL)
            {
                return cache.file.clone();
            }
        }
        let mut cache = self.cache.write().expect("remote config rwlock poisoned");
        self.refresh_cache_locked(&mut cache);
        cache.file.clone()
    }
}

fn resolve_for_device_from_file(file: &RemoteConfigFile, device_id: &str) -> (Value, String) {
    let (payload, _bytes, etag) = resolve_for_device_encoded(file, device_id);
    (payload, etag)
}

fn resolve_for_device_encoded(file: &RemoteConfigFile, device_id: &str) -> (Value, Bytes, String) {
    let dev_opt = file.devices.get(device_id);
    let tenant_id = dev_opt
        .and_then(|d| d.tenant_id.as_deref())
        .or(file.global.tenant_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tenant_opt = tenant_id.as_deref().and_then(|tid| file.tenants.get(tid));

    let mut merged_hotwords = file.global.extra_hotwords.clone();
    let mut merged_prompt = file.global.system_prompt_patch.clone();
    let mut merged_charter = file.global.prompt_charter.clone();
    let mut merged_knowledge_pack = file.global.knowledge_pack.clone();
    let mut merged_abstention = file.global.rag_abstention_min_score;
    let mut merged_corrections = file.global.asr_corrections.clone();
    let mut merged_flags = file.global.feature_flags.clone();
    let mut merged_rate = file.global.speech_rate;
    let mut version = file
        .global
        .version
        .clone()
        .or_else(|| file.version.clone())
        .unwrap_or_else(|| "default".to_string());

    let apply_layer = |layer: &FleetConfigPatch,
                       hotwords: &mut Vec<String>,
                       prompt: &mut Option<String>,
                       charter: &mut Option<String>,
                       kp: &mut Option<Value>,
                       abstention: &mut Option<f64>,
                       corrections: &mut HashMap<String, String>,
                       flags: &mut HashMap<String, bool>,
                       rate: &mut Option<i32>,
                       ver: &mut String| {
        for hw in &layer.extra_hotwords {
            if !hotwords.iter().any(|existing| existing == hw) {
                hotwords.push(hw.clone());
            }
        }
        if let Some(patch) = &layer.system_prompt_patch {
            *prompt = Some(patch.clone());
        }
        if let Some(ch) = &layer.prompt_charter {
            *charter = Some(ch.clone());
        }
        if let Some(pack) = &layer.knowledge_pack {
            *kp = Some(pack.clone());
        }
        if let Some(score) = layer.rag_abstention_min_score {
            *abstention = Some(score);
        }
        for (k, v) in &layer.asr_corrections {
            corrections.insert(k.clone(), v.clone());
        }
        for (k, v) in &layer.feature_flags {
            flags.insert(k.clone(), *v);
        }
        if let Some(r) = layer.speech_rate {
            *rate = Some(r);
        }
        if let Some(v) = &layer.version {
            *ver = v.clone();
        }
    };

    if let Some(tenant) = tenant_opt {
        apply_layer(
            tenant,
            &mut merged_hotwords,
            &mut merged_prompt,
            &mut merged_charter,
            &mut merged_knowledge_pack,
            &mut merged_abstention,
            &mut merged_corrections,
            &mut merged_flags,
            &mut merged_rate,
            &mut version,
        );
    }
    if let Some(dev) = dev_opt {
        apply_layer(
            dev,
            &mut merged_hotwords,
            &mut merged_prompt,
            &mut merged_charter,
            &mut merged_knowledge_pack,
            &mut merged_abstention,
            &mut merged_corrections,
            &mut merged_flags,
            &mut merged_rate,
            &mut version,
        );
    }

    let payload = json!({
        "ok": true,
        "device_id": device_id,
        "tenant_id": tenant_id.unwrap_or_default(),
        "version": version,
        "extra_hotwords": merged_hotwords,
        "prompt_charter": merged_charter.unwrap_or_default(),
        "system_prompt_patch": merged_prompt.unwrap_or_default(),
        "knowledge_pack": merged_knowledge_pack.unwrap_or(Value::Null),
        "rag_abstention_min_score": merged_abstention,
        "asr_corrections": merged_corrections,
        "feature_flags": merged_flags,
        "speech_rate": merged_rate,
    });

    let canonical = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut hasher = Sha256::new();
    hasher.update(&canonical);
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    let etag = format!("\"{hex}\"");
    (payload, Bytes::from(canonical), etag)
}

pub(crate) fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), AdminConfigError> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            AdminConfigError::Internal(format!("failed to create parent directory: {e}"))
        })?;
    }
    let filename = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("remote-config.json");
    let tmp_path = target.with_file_name(format!(".{filename}.tmp.{}", Uuid::new_v4()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AdminConfigError::Internal(format!(
            "failed to write temporary config file: {e}"
        )));
    }
    if let Err(e) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AdminConfigError::Internal(format!(
            "failed to atomically replace config file: {e}"
        )));
    }
    Ok(())
}

pub(crate) fn snapshot_names(history_dir: &Path) -> Result<Vec<String>, AdminConfigError> {
    let io_error = |e| AdminConfigError::Internal(format!("failed to read config history: {e}"));
    let entries = match std::fs::read_dir(history_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        if entry.file_type().map_err(io_error)?.is_file()
            && let Some(name) = entry.file_name().to_str()
            && is_safe_snapshot_name(name)
        {
            names.push(name.to_string());
        }
    }
    names.sort_unstable_by(|a, b| b.cmp(a));
    Ok(names)
}

pub(crate) fn prune_history_dir(history_dir: &Path, keep: usize) -> Result<(), AdminConfigError> {
    for name in snapshot_names(history_dir)?.into_iter().skip(keep) {
        std::fs::remove_file(history_dir.join(name)).map_err(|e| {
            AdminConfigError::Internal(format!("failed to prune config history: {e}"))
        })?;
    }
    Ok(())
}

fn sanitize_version_for_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out.trim_matches('.').to_string()
}

pub(crate) fn is_safe_snapshot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && name.ends_with(".json")
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn validate_strict_remote_config(bytes: &[u8]) -> Result<RemoteConfigFile, AdminConfigError> {
    let parsed: StrictRemoteConfigFile = serde_json::from_slice(bytes).map_err(|e| {
        AdminConfigError::BadRequest("invalid_config", format!("invalid remote-config JSON: {e}"))
    })?;
    for key in parsed.tenants.keys() {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
            return Err(AdminConfigError::BadRequest(
                "invalid_config",
                "tenant key must be a non-empty string without control characters".to_string(),
            ));
        }
    }
    for key in parsed.devices.keys() {
        if !is_valid_device_id(key) {
            return Err(AdminConfigError::BadRequest(
                "invalid_config",
                format!("invalid device key '{key}'"),
            ));
        }
    }
    let check_patch = |patch: &StrictFleetConfigPatch| -> Result<(), AdminConfigError> {
        if let Some(score) = patch.rag_abstention_min_score
            && !score.is_finite()
        {
            return Err(AdminConfigError::BadRequest(
                "invalid_config",
                "rag_abstention_min_score must be finite".to_string(),
            ));
        }
        Ok(())
    };
    check_patch(&parsed.global)?;
    for p in parsed.tenants.values() {
        check_patch(p)?;
    }
    for p in parsed.devices.values() {
        check_patch(p)?;
    }
    Ok(RemoteConfigFile {
        version: parsed.version,
        global: parsed.global.into(),
        tenants: parsed
            .tenants
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect(),
        devices: parsed
            .devices
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect(),
    })
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let clean = token.trim();
    if clean.is_empty() { None } else { Some(clean) }
}

fn ct_eq_secret(provided: &str, expected: &str) -> bool {
    let h_provided = Sha256::digest(provided.as_bytes());
    let h_expected = Sha256::digest(expected.as_bytes());
    bool::from(h_provided.as_slice().ct_eq(h_expected.as_slice()))
        && provided.len() == expected.len()
}

pub(crate) fn verify_admin_auth(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    let Some(expected) = state
        .config
        .admin_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Some(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "admin_api_disabled",
            "voice gateway admin API is disabled (DOSO_VOICE_ADMIN_TOKEN unset)",
        ));
    };
    let Some(provided) = extract_bearer_token(headers) else {
        state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
        return Some(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing Bearer admin token",
        ));
    };
    if !ct_eq_secret(provided, expected) {
        state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
        return Some(json_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid admin token",
        ));
    }
    None
}

pub(crate) fn admin_json_ok(payload: Value) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(payload),
    )
        .into_response()
}

pub async fn handle_get_remote_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let device = match state.auth.authenticate(&headers, Channel::Chat) {
        Ok(d) => d,
        Err(err) => {
            state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
            return auth_error_response(err);
        }
    };

    state.metrics.config_polls.fetch_add(1, Ordering::Relaxed);
    let (body, etag) = state
        .remote_config
        .resolve_for_device_bytes(&device.device_id);

    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        && inm == etag
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn handle_admin_get_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = verify_admin_auth(&state, &headers) {
        return resp;
    }
    match state.remote_config.current_and_snapshots() {
        Ok((config, snapshots)) => admin_json_ok(json!({
            "ok": true,
            "config": config,
            "snapshots": snapshots,
        })),
        Err(err) => err.into_response(),
    }
}

pub async fn handle_admin_put_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(resp) = verify_admin_auth(&state, &headers) {
        return resp;
    }
    if !state.remote_config.is_configured() {
        return AdminConfigError::Unconfigured.into_response();
    }
    let bytes = match axum::body::to_bytes(body, MAX_REMOTE_CONFIG_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                format!("remote config payload exceeds {MAX_REMOTE_CONFIG_BYTES} bytes"),
            );
        }
    };
    let parsed = match validate_strict_remote_config(&bytes) {
        Ok(cfg) => cfg,
        Err(err) => return err.into_response(),
    };
    match state.remote_config.replace_config(parsed) {
        Ok((backup_snapshot, config, snapshots)) => {
            let version = config
                .global
                .version
                .clone()
                .or_else(|| config.version.clone())
                .unwrap_or_default();
            admin_json_ok(json!({
                "ok": true,
                "version": version,
                "backup_snapshot": backup_snapshot,
                "config": config,
                "snapshots": snapshots,
            }))
        }
        Err(err) => err.into_response(),
    }
}

pub async fn handle_admin_rollback_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(resp) = verify_admin_auth(&state, &headers) {
        return resp;
    }
    if !state.remote_config.is_configured() {
        return AdminConfigError::Unconfigured.into_response();
    }
    let snapshot = match rollback_snapshot(body).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    match state.remote_config.rollback_config(snapshot.as_deref()) {
        Ok((restored_snapshot, config, snapshots)) => {
            let version = config
                .global
                .version
                .clone()
                .or_else(|| config.version.clone())
                .unwrap_or_default();
            admin_json_ok(json!({
                "ok": true,
                "restored_snapshot": restored_snapshot,
                "version": version,
                "config": config,
                "snapshots": snapshots,
            }))
        }
        Err(err) => err.into_response(),
    }
}

pub(crate) async fn rollback_snapshot(body: Body) -> Result<Option<String>, Response> {
    let bytes = match axum::body::to_bytes(body, MAX_ADMIN_SMALL_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "rollback request body too large",
            ));
        }
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice::<RollbackRequest>(&bytes)
        .map(|req| req.snapshot)
        .map_err(|e| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid rollback request JSON: {e}"),
            )
        })
}

pub async fn handle_admin_put_device_tenant(
    State(state): State<Arc<AppState>>,
    AxumPath(device_id): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(resp) = verify_admin_auth(&state, &headers) {
        return resp;
    }
    if !state.remote_config.is_configured() {
        return AdminConfigError::Unconfigured.into_response();
    }
    let clean_device_id = device_id.trim();
    if !is_valid_device_id(clean_device_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_device_id",
            "device_id contains invalid characters",
        );
    }
    let bytes = match axum::body::to_bytes(body, MAX_ADMIN_SMALL_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "tenant update request body too large",
            );
        }
    };
    let val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                format!("invalid JSON body: {e}"),
            );
        }
    };
    let Some(obj) = val.as_object() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must be a JSON object with tenant_id",
        );
    };
    if obj.len() != 1 || !obj.contains_key("tenant_id") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request body must contain only 'tenant_id'",
        );
    }
    let tenant_opt = match &obj["tenant_id"] {
        Value::Null => None,
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_tenant_id",
                    "tenant_id must be <= 128 chars without control characters",
                );
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "tenant_id must be a string or null",
            );
        }
    };

    match state
        .remote_config
        .set_device_tenant(clean_device_id, tenant_opt.clone())
    {
        Ok((backup_snapshot, resolved, etag)) => admin_json_ok(json!({
            "ok": true,
            "device_id": clean_device_id,
            "tenant_id": tenant_opt.unwrap_or_default(),
            "etag": etag,
            "backup_snapshot": backup_snapshot,
            "resolved": resolved,
        })),
        Err(err) => err.into_response(),
    }
}
