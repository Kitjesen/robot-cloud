use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::auth::Channel;
use crate::chat::auth_error_response;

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

#[derive(Debug, Clone, Default, Deserialize)]
struct RemoteConfigFile {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    global: FleetConfigPatch,
    #[serde(default)]
    tenants: HashMap<String, FleetConfigPatch>,
    #[serde(default)]
    devices: HashMap<String, FleetConfigPatch>,
}

#[derive(Default)]
struct CachedRemoteConfig {
    modified: Option<SystemTime>,
    file: RemoteConfigFile,
}

pub struct RemoteConfigStore {
    path: Option<PathBuf>,
    cache: Mutex<CachedRemoteConfig>,
}

impl RemoteConfigStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            cache: Mutex::new(CachedRemoteConfig::default()),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.path.is_some()
    }

    pub fn resolve_for_device(&self, device_id: &str) -> (Value, String) {
        let file = self.load_snapshot();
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

        let canonical = serde_json::to_vec(&payload).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&canonical);
        let digest = hasher.finalize();
        let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
        let etag = format!("\"{hex}\"");
        (payload, etag)
    }

    fn load_snapshot(&self) -> RemoteConfigFile {
        let Some(path) = &self.path else {
            return RemoteConfigFile::default();
        };
        let meta_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let mut cache = self.cache.lock().expect("remote config mutex poisoned");
        if cache.modified.is_some() && cache.modified == meta_mtime {
            return cache.file.clone();
        }
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(parsed) = serde_json::from_str::<RemoteConfigFile>(&raw)
        {
            cache.modified = meta_mtime;
            cache.file = parsed;
        }
        cache.file.clone()
    }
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
    let (payload, etag) = state.remote_config.resolve_for_device(&device.device_id);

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
            .body(axum::body::Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
    }

    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
