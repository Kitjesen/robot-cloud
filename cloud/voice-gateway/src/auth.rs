use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use subtle::ConstantTimeEq;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    Chat,
    Asr,
    Tts,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DevicePolicy {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub token: String,
    #[serde(default)]
    pub rpm_limit: Option<u32>,
    #[serde(default = "default_true")]
    pub allow_chat: bool,
    #[serde(default = "default_true")]
    pub allow_asr: bool,
    #[serde(default = "default_true")]
    pub allow_tts: bool,
}

fn default_true() -> bool {
    true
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
    default_rpm: u32,
    cache: Mutex<CachedRegistry>,
    rpm_windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl AuthStore {
    pub fn new(
        registry_path: Option<PathBuf>,
        shared_token: Option<String>,
        default_rpm: u32,
    ) -> Self {
        Self {
            registry_path,
            shared_token,
            default_rpm,
            cache: Mutex::new(CachedRegistry {
                modified: None,
                devices: HashMap::new(),
            }),
            rpm_windows: Mutex::new(HashMap::new()),
        }
    }

    pub fn authenticate(
        &self,
        headers: &HeaderMap,
        channel: Channel,
    ) -> Result<AuthenticatedDevice, AuthError> {
        let token = extract_bearer_token(headers)
            .ok_or_else(|| AuthError::unauthorized("missing Bearer authorization token"))?;
        let device_id = headers
            .get("x-device-id")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("unnamed-device")
            .to_string();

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
                };
                if !allowed {
                    return Err(AuthError::forbidden("channel not permitted for device"));
                }
                return Ok(AuthenticatedDevice {
                    device_id,
                    rpm_limit: policy.rpm_limit.unwrap_or(self.default_rpm),
                });
            }
            // If registry exists and device is not listed, reject unless explicit shared token matches.
            if let Some(shared) = &self.shared_token
                && ct_eq(token.as_bytes(), shared.as_bytes())
            {
                return Ok(AuthenticatedDevice {
                    device_id,
                    rpm_limit: self.default_rpm,
                });
            }
            return Err(AuthError::unauthorized("unknown device or invalid token"));
        }

        if let Some(shared) = &self.shared_token
            && ct_eq(token.as_bytes(), shared.as_bytes())
        {
            return Ok(AuthenticatedDevice {
                device_id,
                rpm_limit: self.default_rpm,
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
        max_total_audio: usize,
    ) -> Self {
        Self {
            max_asr_per_device,
            max_tts_per_device,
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

    pub fn active_counts(&self) -> (usize, usize, usize) {
        let guard = self.inner.lock().expect("stream tracker mutex poisoned");
        let mut asr = 0usize;
        let mut tts = 0usize;
        for ((_, ch), &cnt) in &guard.per_device {
            match ch {
                Channel::Asr => asr += cnt,
                Channel::Tts => tts += cnt,
                Channel::Chat => {}
            }
        }
        (guard.total_audio, asr, tts)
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
