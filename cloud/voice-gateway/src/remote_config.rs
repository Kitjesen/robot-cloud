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
        let mut merged_hotwords = file.global.extra_hotwords.clone();
        let mut merged_prompt = file.global.system_prompt_patch.clone();
        let mut merged_corrections = file.global.asr_corrections.clone();
        let mut merged_flags = file.global.feature_flags.clone();
        let mut merged_rate = file.global.speech_rate;
        let mut version = file
            .global
            .version
            .clone()
            .or_else(|| file.version.clone())
            .unwrap_or_else(|| "default".to_string());

        if let Some(dev) = file.devices.get(device_id) {
            for hw in &dev.extra_hotwords {
                if !merged_hotwords.iter().any(|existing| existing == hw) {
                    merged_hotwords.push(hw.clone());
                }
            }
            if let Some(patch) = &dev.system_prompt_patch {
                merged_prompt = Some(patch.clone());
            }
            for (k, v) in &dev.asr_corrections {
                merged_corrections.insert(k.clone(), v.clone());
            }
            for (k, v) in &dev.feature_flags {
                merged_flags.insert(k.clone(), *v);
            }
            if let Some(r) = dev.speech_rate {
                merged_rate = Some(r);
            }
            if let Some(v) = &dev.version {
                version = v.clone();
            }
        }

        let payload = json!({
            "ok": true,
            "device_id": device_id,
            "version": version,
            "extra_hotwords": merged_hotwords,
            "system_prompt_patch": merged_prompt.unwrap_or_default(),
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
