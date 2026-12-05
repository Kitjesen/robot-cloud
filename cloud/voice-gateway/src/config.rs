use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const DEFAULT_BIND: &str = "127.0.0.1:8150";
pub const DEFAULT_DASHSCOPE_URL: &str =
    "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions";
pub const DEFAULT_DASHSCOPE_FALLBACK_MODEL: &str = "qwen-flash";
pub const DEFAULT_MOONSHOT_URL: &str = "https://api.moonshot.cn/v1/chat/completions";
pub const DEFAULT_DEEPSEEK_URL: &str = "https://api.deepseek.com/v1/chat/completions";
pub const DEFAULT_VOLC_ASR_WS_URL: &str =
    "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async";
pub const DEFAULT_VOLC_ASR_RESOURCE_ID: &str = "volc.seedasr.sauc.duration";
pub const DEFAULT_HUOSHAN_WS_URL: &str = "wss://openspeech.bytedance.com/api/v3/tts/bidirection";
pub const DEFAULT_HUOSHAN_RESOURCE_ID: &str = "volc.service_type.10029";
pub const DEFAULT_REALTIME_WS_URL: &str = "wss://dashscope.aliyuncs.com/api-ws/v1/realtime";
pub const DEFAULT_REALTIME_MODEL: &str = "qwen3-omni-flash-realtime";

#[derive(Debug, Clone)]
pub struct VoiceGatewayConfig {
    pub bind: String,
    pub device_registry_path: Option<PathBuf>,
    pub shared_token: Option<String>,
    pub token_signing_secret: Option<String>,
    pub token_signing_keys: HashMap<String, String>,
    pub admin_token: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub remote_config_path: Option<PathBuf>,
    pub routes_path: Option<PathBuf>,
    pub dashscope_url: String,
    pub dashscope_api_key: Option<String>,
    pub dashscope_fallback_model: Option<String>,
    pub moonshot_url: String,
    pub moonshot_api_key: Option<String>,
    pub deepseek_url: String,
    pub deepseek_api_key: Option<String>,
    pub fallback_chat_url: Option<String>,
    pub fallback_chat_api_key: Option<String>,
    pub fallback_chat_model: Option<String>,
    pub model_routes: HashMap<String, String>,
    pub volc_asr_ws_url: String,
    pub volc_asr_api_key: Option<String>,
    pub volc_asr_app_id: Option<String>,
    pub volc_asr_access_token: Option<String>,
    pub volc_asr_resource_id: String,
    pub huoshan_ws_url: String,
    pub huoshan_app_id: Option<String>,
    pub huoshan_access_token: Option<String>,
    pub huoshan_resource_id: String,
    pub realtime_ws_url: String,
    pub realtime_default_model: String,
    pub realtime_api_key: Option<String>,
    pub chat_timeout: Duration,
    pub ws_idle_timeout: Duration,
    pub max_body_bytes: usize,
    pub default_rpm: u32,
    pub default_daily_tokens: u64,
    pub default_daily_audio_sec: u64,
    pub max_asr_per_device: usize,
    pub max_tts_per_device: usize,
    pub max_realtime_per_device: usize,
    pub max_total_audio_streams: usize,
    pub cb_failure_threshold: u32,
    pub cb_cooldown: Duration,
}

impl VoiceGatewayConfig {
    pub fn from_env() -> Result<Self> {
        let bind = env_opt("DOSO_VOICE_GATEWAY_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let device_registry_path = env_opt("DOSO_VOICE_DEVICE_REGISTRY").map(PathBuf::from);
        let shared_token = env_opt("DOSO_VOICE_SHARED_TOKEN");
        let token_signing_secret = env_opt("DOSO_VOICE_TOKEN_SIGNING_SECRET");
        let mut token_signing_keys =
            parse_signing_keys(env_opt("DOSO_VOICE_TOKEN_SIGNING_KEYS").as_deref());
        if let Some(secret) = &token_signing_secret {
            token_signing_keys
                .entry("default".to_string())
                .or_insert_with(|| secret.clone());
        }
        if device_registry_path.is_none() && shared_token.is_none() && token_signing_keys.is_empty()
        {
            bail!(
                "configure at least one of DOSO_VOICE_DEVICE_REGISTRY, DOSO_VOICE_TOKEN_SIGNING_SECRET, DOSO_VOICE_TOKEN_SIGNING_KEYS, or DOSO_VOICE_SHARED_TOKEN"
            );
        }

        let dashscope_api_key = env_opt("DASHSCOPE_API_KEY");
        let huoshan_app_id = env_opt("HUOSHAN_APP_ID").or_else(|| env_opt("HUOSHAN_APPID"));
        let huoshan_access_token = env_opt("HUOSHAN_ACCESS_TOKEN");

        let volc_asr_app_id = env_opt("VOLC_ASR_APP_ID").or_else(|| huoshan_app_id.clone());
        let volc_asr_access_token =
            env_opt("VOLC_ASR_ACCESS_TOKEN").or_else(|| huoshan_access_token.clone());
        let realtime_api_key =
            env_opt("DOSO_VOICE_REALTIME_API_KEY").or_else(|| dashscope_api_key.clone());

        let routes_path = env_opt("DOSO_VOICE_ROUTES_FILE").map(PathBuf::from);
        let model_routes = match env_opt("DOSO_VOICE_MODEL_ROUTES") {
            Some(raw) => serde_json::from_str::<HashMap<String, String>>(&raw)
                .context("DOSO_VOICE_MODEL_ROUTES must be a JSON object mapping alias -> model")?,
            None => HashMap::new(),
        };

        Ok(Self {
            bind,
            device_registry_path,
            shared_token,
            token_signing_secret,
            token_signing_keys,
            admin_token: env_opt("DOSO_VOICE_ADMIN_TOKEN"),
            state_dir: env_opt("DOSO_VOICE_STATE_DIR").map(PathBuf::from),
            remote_config_path: env_opt("DOSO_VOICE_REMOTE_CONFIG").map(PathBuf::from),
            routes_path,
            dashscope_url: env_opt("DASHSCOPE_BASE_URL")
                .unwrap_or_else(|| DEFAULT_DASHSCOPE_URL.to_string()),
            dashscope_api_key,
            dashscope_fallback_model: Some(
                env_opt("DOSO_VOICE_DASHSCOPE_FALLBACK_MODEL")
                    .unwrap_or_else(|| DEFAULT_DASHSCOPE_FALLBACK_MODEL.to_string()),
            )
            .filter(|v| !v.eq_ignore_ascii_case("none") && !v.is_empty()),
            moonshot_url: env_opt("MOONSHOT_BASE_URL")
                .unwrap_or_else(|| DEFAULT_MOONSHOT_URL.to_string()),
            moonshot_api_key: env_opt("MOONSHOT_API_KEY"),
            deepseek_url: env_opt("DEEPSEEK_BASE_URL")
                .unwrap_or_else(|| DEFAULT_DEEPSEEK_URL.to_string()),
            deepseek_api_key: env_opt("DEEPSEEK_API_KEY"),
            fallback_chat_url: env_opt("DOSO_VOICE_FALLBACK_CHAT_URL"),
            fallback_chat_api_key: env_opt("DOSO_VOICE_FALLBACK_API_KEY"),
            fallback_chat_model: env_opt("DOSO_VOICE_FALLBACK_MODEL"),
            model_routes,
            volc_asr_ws_url: env_opt("VOLC_ASR_WS_URL")
                .unwrap_or_else(|| DEFAULT_VOLC_ASR_WS_URL.to_string()),
            volc_asr_api_key: env_opt("VOLC_ASR_API_KEY"),
            volc_asr_app_id,
            volc_asr_access_token,
            volc_asr_resource_id: env_opt("VOLC_ASR_RESOURCE_ID")
                .unwrap_or_else(|| DEFAULT_VOLC_ASR_RESOURCE_ID.to_string()),
            huoshan_ws_url: env_opt("HUOSHAN_WS_URL")
                .unwrap_or_else(|| DEFAULT_HUOSHAN_WS_URL.to_string()),
            huoshan_app_id,
            huoshan_access_token,
            huoshan_resource_id: env_opt("HUOSHAN_RESOURCE_ID")
                .unwrap_or_else(|| DEFAULT_HUOSHAN_RESOURCE_ID.to_string()),
            realtime_ws_url: env_opt("DOSO_VOICE_REALTIME_WS_URL")
                .unwrap_or_else(|| DEFAULT_REALTIME_WS_URL.to_string()),
            realtime_default_model: env_opt("DOSO_VOICE_REALTIME_MODEL")
                .unwrap_or_else(|| DEFAULT_REALTIME_MODEL.to_string()),
            realtime_api_key,
            chat_timeout: Duration::from_secs(env_u64("DOSO_VOICE_CHAT_TIMEOUT_SEC", 90)?),
            ws_idle_timeout: Duration::from_secs(env_u64("DOSO_VOICE_WS_IDLE_TIMEOUT_SEC", 90)?),
            max_body_bytes: env_usize("DOSO_VOICE_MAX_BODY_BYTES", 6 * 1024 * 1024)?,
            default_rpm: env_u32("DOSO_VOICE_DEFAULT_RPM", 60)?,
            default_daily_tokens: env_u64("DOSO_VOICE_DAILY_TOKEN_LIMIT", 500_000)?,
            default_daily_audio_sec: env_u64("DOSO_VOICE_DAILY_AUDIO_SEC_LIMIT", 14_400)?,
            max_asr_per_device: env_usize("DOSO_VOICE_MAX_ASR_PER_DEVICE", 2)?,
            max_tts_per_device: env_usize("DOSO_VOICE_MAX_TTS_PER_DEVICE", 2)?,
            max_realtime_per_device: env_usize("DOSO_VOICE_MAX_REALTIME_PER_DEVICE", 1)?,
            max_total_audio_streams: env_usize("DOSO_VOICE_MAX_TOTAL_AUDIO_STREAMS", 16)?,
            cb_failure_threshold: env_u32("DOSO_VOICE_CB_THRESHOLD", 3)?,
            cb_cooldown: Duration::from_secs(env_u64("DOSO_VOICE_CB_COOLDOWN_SEC", 30)?),
        })
    }

    pub fn chat_upstream_configured(&self) -> bool {
        self.dashscope_api_key.is_some()
            || self.moonshot_api_key.is_some()
            || self.deepseek_api_key.is_some()
            || (self.fallback_chat_url.is_some() && self.fallback_chat_api_key.is_some())
    }

    pub fn asr_upstream_configured(&self) -> bool {
        self.volc_asr_api_key.is_some()
            || (self.volc_asr_app_id.is_some() && self.volc_asr_access_token.is_some())
    }

    pub fn tts_upstream_configured(&self) -> bool {
        self.huoshan_app_id.is_some() && self.huoshan_access_token.is_some()
    }

    pub fn realtime_upstream_configured(&self) -> bool {
        self.realtime_api_key.is_some()
    }

    pub fn resolve_model_route(&self, purpose: &str, requested_model: &str) -> String {
        let purpose_key = format!("purpose:{}", purpose.trim().to_ascii_lowercase());
        if let Some(mapped) = self.model_routes.get(&purpose_key)
            && !mapped.trim().is_empty()
        {
            return mapped.trim().to_string();
        }
        if let Some(mapped) = self.model_routes.get(requested_model.trim())
            && !mapped.trim().is_empty()
        {
            return mapped.trim().to_string();
        }
        requested_model.trim().to_string()
    }
}

fn parse_signing_keys(raw: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(s) = raw else {
        return out;
    };
    for pair in s.split(',') {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((kid, secret)) = trimmed.split_once('=') {
            let k = kid.trim();
            let v = secret.trim();
            if !k.is_empty() && !v.is_empty() {
                out.insert(k.to_string(), v.to_string());
            }
        }
    }
    out
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_u64(key: &str, default: u64) -> Result<u64> {
    match env_opt(key) {
        Some(raw) => raw
            .parse::<u64>()
            .with_context(|| format!("invalid integer for {key}")),
        None => Ok(default),
    }
}

fn env_u32(key: &str, default: u32) -> Result<u32> {
    match env_opt(key) {
        Some(raw) => raw
            .parse::<u32>()
            .with_context(|| format!("invalid integer for {key}")),
        None => Ok(default),
    }
}

fn env_usize(key: &str, default: usize) -> Result<usize> {
    match env_opt(key) {
        Some(raw) => raw
            .parse::<usize>()
            .with_context(|| format!("invalid integer for {key}")),
        None => Ok(default),
    }
}
