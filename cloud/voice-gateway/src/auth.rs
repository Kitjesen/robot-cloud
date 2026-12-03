use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const SIGNED_TOKEN_PREFIX: &str = "doso1.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    Chat,
    Asr,
    Tts,
    Realtime,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Chat => "chat",
            Channel::Asr => "asr",
            Channel::Tts => "tts",
            Channel::Realtime => "realtime",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DevicePolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub token: String,
    #[serde(default)]
    pub rpm_limit: Option<u32>,
    #[serde(default)]
    pub daily_token_limit: Option<u64>,
    #[serde(default)]
    pub daily_audio_sec_limit: Option<u64>,
    #[serde(default = "default_true")]
    pub allow_chat: bool,
    #[serde(default = "default_true")]
    pub allow_asr: bool,
    #[serde(default = "default_true")]
    pub allow_tts: bool,
    #[serde(default = "default_true")]
    pub allow_realtime: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedTokenClaims {
    pub did: String,
    pub exp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kid: Option<String>,
    #[serde(default)]
    pub rpm: Option<u32>,
    #[serde(default)]
    pub daily_token_limit: Option<u64>,
    #[serde(default)]
    pub daily_audio_sec_limit: Option<u64>,
    #[serde(default = "default_true")]
    pub allow_chat: bool,
    #[serde(default = "default_true")]
    pub allow_asr: bool,
    #[serde(default = "default_true")]
    pub allow_tts: bool,
    #[serde(default = "default_true")]
    pub allow_realtime: bool,
}

fn default_true() -> bool {
    true
}

pub fn mint_signed_token(secret: &str, claims: &SignedTokenClaims) -> String {
    let payload_json = serde_json::to_vec(claims).expect("SignedTokenClaims is serializable");
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(payload_b64.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{SIGNED_TOKEN_PREFIX}{payload_b64}.{sig_b64}")
}

pub fn verify_signed_token(secret: &str, token: &str) -> Result<SignedTokenClaims, AuthError> {
    let mut keys = HashMap::new();
    keys.insert("default".to_string(), secret.to_string());
    verify_signed_token_with_keys(&keys, token)
}

pub fn verify_signed_token_with_keys(
    keys: &HashMap<String, String>,
    token: &str,
) -> Result<SignedTokenClaims, AuthError> {
    if keys.is_empty() {
        return Err(AuthError::unauthorized(
            "signed tokens are not enabled on gateway",
        ));
    }
    let rest = token
        .strip_prefix(SIGNED_TOKEN_PREFIX)
        .ok_or_else(|| AuthError::unauthorized("invalid signed token format"))?;
    let (payload_b64, sig_b64) = rest
        .split_once('.')
        .ok_or_else(|| AuthError::unauthorized("malformed signed token"))?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| AuthError::unauthorized("invalid token signature encoding"))?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| AuthError::unauthorized("invalid token payload encoding"))?;
    let claims: SignedTokenClaims = serde_json::from_slice(&payload_bytes)
        .map_err(|_| AuthError::unauthorized("invalid token payload JSON"))?;

    // Dual-key smooth rotation: check explicit `kid` first when present; otherwise verify across active keys.
    let sig_ok = if let Some(kid) = claims
        .kid
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        keys.get(kid)
            .map(|secret| verify_hmac(secret, payload_b64, &sig_bytes))
            .unwrap_or(false)
    } else {
        keys.values()
            .any(|secret| verify_hmac(secret, payload_b64, &sig_bytes))
    };
    if !sig_ok {
        return Err(AuthError::unauthorized("invalid token signature"));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if claims.exp <= now {
        return Err(AuthError::unauthorized("device session token expired"));
    }
    if claims.did.trim().is_empty() {
        return Err(AuthError::unauthorized("token missing device id"));
    }
    Ok(claims)
}

fn verify_hmac(secret: &str, payload_b64: &str, sig_bytes: &[u8]) -> bool {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(payload_b64.as_bytes());
    let expected = mac.finalize().into_bytes();
    ct_eq(sig_bytes, &expected)
}

#[derive(Debug, Clone, Deserialize)]
struct DeviceRegistryFile {
    #[serde(default)]
    devices: HashMap<String, DevicePolicy>,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedDevice {
    pub device_id: String,
    pub rpm_limit: u32,
    pub daily_token_limit: Option<u64>,
    pub daily_audio_sec_limit: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct AuthError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl AuthError {
    fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: msg.into(),
        }
    }

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
            message: msg.into(),
        }
    }

    fn too_many_requests(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "rate_limited",
            message: msg.into(),
        }
    }
}

struct CachedRegistry {
    modified: Option<SystemTime>,
    devices: HashMap<String, DevicePolicy>,
}

pub struct AuthStore {
    registry_path: Option<PathBuf>,
    shared_token: Option<String>,
    signing_keys: HashMap<String, String>,
    default_rpm: u32,
    cache: Mutex<CachedRegistry>,
    rpm_windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl AuthStore {
    pub fn new(
        registry_path: Option<PathBuf>,
        shared_token: Option<String>,
        signing_secret: Option<String>,
        signing_keys: HashMap<String, String>,
        default_rpm: u32,
    ) -> Self {
        let mut merged_keys = signing_keys;
        if let Some(secret) = signing_secret {
            merged_keys.entry("default".to_string()).or_insert(secret);
        }
        Self {
            registry_path,
            shared_token,
            signing_keys: merged_keys,
            default_rpm,
            cache: Mutex::new(CachedRegistry {
                modified: None,
                devices: HashMap::new(),
            }),
            rpm_windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn signing_key_count(&self) -> usize {
        self.signing_keys.len()
    }

    pub fn authenticate(
        &self,
        headers: &HeaderMap,
        channel: Channel,
    ) -> Result<AuthenticatedDevice, AuthError> {
        let token = extract_bearer_token(headers)
            .ok_or_else(|| AuthError::unauthorized("missing Bearer authorization token"))?;
        let header_device_id = headers
            .get("x-device-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty());

        // 1. Short-lived HMAC-SHA256 signed device token (`doso1.<payload>.<sig>`)
        if token.starts_with(SIGNED_TOKEN_PREFIX) {
            let claims = verify_signed_token_with_keys(&self.signing_keys, token)?;
            if let Some(hdr_did) = header_device_id
                && hdr_did != claims.did
            {
                return Err(AuthError::forbidden("X-Device-Id does not match token"));
            }
            // Kill-switch: if device registry lists this device as disabled, reject immediately.
            if self.registry_path.is_some()
                && let Ok(devices) = self.load_registry_snapshot()
                && let Some(policy) = devices.get(&claims.did)
                && !policy.enabled
            {
                return Err(AuthError::forbidden("device revoked in registry"));
            }
            let allowed = match channel {
                Channel::Chat => claims.allow_chat,
                Channel::Asr => claims.allow_asr,
                Channel::Tts => claims.allow_tts,
                Channel::Realtime => claims.allow_realtime,
            };
            if !allowed {
                return Err(AuthError::forbidden(
                    "channel not permitted by session token",
                ));
            }
            return Ok(AuthenticatedDevice {
                device_id: claims.did,
                rpm_limit: claims.rpm.unwrap_or(self.default_rpm),
                daily_token_limit: claims.daily_token_limit,
                daily_audio_sec_limit: claims.daily_audio_sec_limit,
            });
        }

        let device_id = header_device_id.unwrap_or("unnamed-device").to_string();

        // 2. Per-robot static token registry (`devices.json`, hot-reloaded)
        if self.registry_path.is_some() {
            let devices = self.load_registry_snapshot()?;
            if let Some(policy) = devices.get(&device_id) {
                if !ct_eq(token.as_bytes(), policy.token.trim().as_bytes()) {
                    return Err(AuthError::unauthorized("invalid device token"));
                }
                if !policy.enabled {
                    return Err(AuthError::forbidden("device disabled"));
                }
                let allowed = match channel {
                    Channel::Chat => policy.allow_chat,
                    Channel::Asr => policy.allow_asr,
                    Channel::Tts => policy.allow_tts,
                    Channel::Realtime => policy.allow_realtime,
                };
                if !allowed {
                    return Err(AuthError::forbidden("channel not permitted for device"));
                }
                return Ok(AuthenticatedDevice {
                    device_id,
                    rpm_limit: policy.rpm_limit.unwrap_or(self.default_rpm),
                    daily_token_limit: policy.daily_token_limit,
                    daily_audio_sec_limit: policy.daily_audio_sec_limit,
                });
            }
            if let Some(shared) = &self.shared_token
                && ct_eq(token.as_bytes(), shared.as_bytes())
            {
                return Ok(AuthenticatedDevice {
                    device_id,
                    rpm_limit: self.default_rpm,
                    daily_token_limit: None,
                    daily_audio_sec_limit: None,
                });
            }
            return Err(AuthError::unauthorized("unknown device or invalid token"));
        }

        // 3. Staging shared token fallback
        if let Some(shared) = &self.shared_token
            && ct_eq(token.as_bytes(), shared.as_bytes())
        {
            return Ok(AuthenticatedDevice {
                device_id,
                rpm_limit: self.default_rpm,
                daily_token_limit: None,
                daily_audio_sec_limit: None,
            });
        }

        Err(AuthError::unauthorized("invalid device token"))
    }

    pub fn check_chat_rpm(&self, device: &AuthenticatedDevice) -> Result<(), AuthError> {
        if device.rpm_limit == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let cutoff = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        let mut guard = self.rpm_windows.lock().expect("rpm mutex poisoned");
        let queue = guard.entry(device.device_id.clone()).or_default();
        while let Some(&front) = queue.front() {
            if front < cutoff {
                queue.pop_front();
            } else {
                break;
            }
        }
        if queue.len() >= device.rpm_limit as usize {
            return Err(AuthError::too_many_requests(format!(
                "chat rate limit exceeded ({} req/min)",
                device.rpm_limit
            )));
        }
        queue.push_back(now);
        Ok(())
    }

    fn load_registry_snapshot(&self) -> Result<HashMap<String, DevicePolicy>, AuthError> {
        let Some(path) = &self.registry_path else {
            return Ok(HashMap::new());
        };
        let meta_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let mut cache = self.cache.lock().expect("registry cache mutex poisoned");
        if cache.modified.is_some() && cache.modified == meta_mtime {
            return Ok(cache.devices.clone());
        }
        let raw = std::fs::read_to_string(path).map_err(|_| AuthError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "registry_unavailable",
            message: "device registry could not be read".to_string(),
        })?;
        let parsed: DeviceRegistryFile = serde_json::from_str(&raw).map_err(|_| AuthError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "registry_invalid",
            message: "device registry JSON is invalid".to_string(),
        })?;
        cache.modified = meta_mtime;
        cache.devices = parsed.devices;
        Ok(cache.devices.clone())
    }
}

#[derive(Default)]
struct StreamTrackerInner {
    total_audio: usize,
    per_device: HashMap<(String, Channel), usize>,
}

pub struct AudioStreamLimiter {
    max_asr_per_device: usize,
    max_tts_per_device: usize,
    max_realtime_per_device: usize,
    max_total_audio: usize,
    inner: Arc<Mutex<StreamTrackerInner>>,
}

pub struct AudioStreamPermit {
    device_id: String,
    channel: Channel,
    inner: Arc<Mutex<StreamTrackerInner>>,
}

impl Drop for AudioStreamPermit {
    fn drop(&mut self) {
        let mut guard = self.inner.lock().expect("stream tracker mutex poisoned");
        guard.total_audio = guard.total_audio.saturating_sub(1);
        let key = (self.device_id.clone(), self.channel);
        if let Some(count) = guard.per_device.get_mut(&key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                guard.per_device.remove(&key);
            }
        }
    }
}

impl AudioStreamLimiter {
    pub fn new(
        max_asr_per_device: usize,
        max_tts_per_device: usize,
        max_realtime_per_device: usize,
        max_total_audio: usize,
    ) -> Self {
        Self {
            max_asr_per_device,
            max_tts_per_device,
            max_realtime_per_device,
            max_total_audio,
            inner: Arc::new(Mutex::new(StreamTrackerInner::default())),
        }
    }

    pub fn try_acquire(
        &self,
        device_id: &str,
        channel: Channel,
    ) -> Result<AudioStreamPermit, AuthError> {
        let mut guard = self.inner.lock().expect("stream tracker mutex poisoned");
        if self.max_total_audio > 0 && guard.total_audio >= self.max_total_audio {
            return Err(AuthError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "gateway_audio_busy",
                message: "voice gateway audio stream capacity reached".to_string(),
            });
        }
        let per_limit = match channel {
            Channel::Asr => self.max_asr_per_device,
            Channel::Tts => self.max_tts_per_device,
            Channel::Realtime => self.max_realtime_per_device,
            Channel::Chat => 0,
        };
        let key = (device_id.to_string(), channel);
        let cur = guard.per_device.get(&key).copied().unwrap_or(0);
        if per_limit > 0 && cur >= per_limit {
            return Err(AuthError::too_many_requests(
                "concurrent audio stream limit reached for device",
            ));
        }
        guard.total_audio += 1;
        guard.per_device.insert(key, cur + 1);
        Ok(AudioStreamPermit {
            device_id: device_id.to_string(),
            channel,
            inner: Arc::clone(&self.inner),
        })
    }

    pub fn active_counts(&self) -> (usize, usize, usize, usize) {
        let guard = self.inner.lock().expect("stream tracker mutex poisoned");
        let mut asr = 0usize;
        let mut tts = 0usize;
        let mut realtime = 0usize;
        for ((_, ch), &cnt) in &guard.per_device {
            match ch {
                Channel::Asr => asr += cnt,
                Channel::Tts => tts += cnt,
                Channel::Realtime => realtime += cnt,
                Channel::Chat => {}
            }
        }
        (guard.total_audio, asr, tts, realtime)
    }
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get("authorization")?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let clean = token.trim();
    if clean.is_empty() { None } else { Some(clean) }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}
