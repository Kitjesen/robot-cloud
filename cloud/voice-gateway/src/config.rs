use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub const DEFAULT_BIND: &str = "127.0.0.1:8150";
pub const DEFAULT_DASHSCOPE_URL: &str =
    "https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions";
pub const DEFAULT_MOONSHOT_URL: &str = "https://api.moonshot.cn/v1/chat/completions";
pub const DEFAULT_VOLC_ASR_WS_URL: &str =
    "wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async";
pub const DEFAULT_VOLC_ASR_RESOURCE_ID: &str = "volc.seedasr.sauc.duration";
pub const DEFAULT_HUOSHAN_WS_URL: &str = "wss://openspeech.bytedance.com/api/v3/tts/bidirection";
pub const DEFAULT_HUOSHAN_RESOURCE_ID: &str = "volc.service_type.10029";

#[derive(Debug, Clone)]
pub struct VoiceGatewayConfig {
    pub bind: String,
    pub device_registry_path: Option<PathBuf>,
    pub shared_token: Option<String>,
    pub dashscope_url: String,
    pub dashscope_api_key: Option<String>,
    pub moonshot_url: String,
    pub moonshot_api_key: Option<String>,
    pub volc_asr_ws_url: String,
    pub volc_asr_api_key: Option<String>,
    pub volc_asr_app_id: Option<String>,
    pub volc_asr_access_token: Option<String>,
    pub volc_asr_resource_id: String,
    pub huoshan_ws_url: String,
    pub huoshan_app_id: Option<String>,
    pub huoshan_access_token: Option<String>,
    pub huoshan_resource_id: String,
    pub chat_timeout: Duration,
    pub ws_idle_timeout: Duration,
    pub max_body_bytes: usize,
    pub default_rpm: u32,
    pub max_asr_per_device: usize,
    pub max_tts_per_device: usize,
    pub max_total_audio_streams: usize,
}

impl VoiceGatewayConfig {
    pub fn from_env() -> Result<Self> {
        let bind = env_opt("DOSO_VOICE_GATEWAY_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let device_registry_path = env_opt("DOSO_VOICE_DEVICE_REGISTRY").map(PathBuf::from);
        let shared_token = env_opt("DOSO_VOICE_SHARED_TOKEN");
        if device_registry_path.is_none() && shared_token.is_none() {
            bail!(
                "configure at least one of DOSO_VOICE_DEVICE_REGISTRY or DOSO_VOICE_SHARED_TOKEN"
            );
        }

        let huoshan_app_id = env_opt("HUOSHAN_APP_ID").or_else(|| env_opt("HUOSHAN_APPID"));
        let huoshan_access_token = env_opt("HUOSHAN_ACCESS_TOKEN");

        let volc_asr_app_id = env_opt("VOLC_ASR_APP_ID").or_else(|| huoshan_app_id.clone());
        let volc_asr_access_token =
            env_opt("VOLC_ASR_ACCESS_TOKEN").or_else(|| huoshan_access_token.clone());

        Ok(Self {
            bind,
            device_registry_path,
            shared_token,
            dashscope_url: env_opt("DASHSCOPE_BASE_URL")
                .unwrap_or_else(|| DEFAULT_DASHSCOPE_URL.to_string()),
            dashscope_api_key: env_opt("DASHSCOPE_API_KEY"),
            moonshot_url: env_opt("MOONSHOT_BASE_URL")
                .unwrap_or_else(|| DEFAULT_MOONSHOT_URL.to_string()),
            moonshot_api_key: env_opt("MOONSHOT_API_KEY"),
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
            chat_timeout: Duration::from_secs(env_u64("DOSO_VOICE_CHAT_TIMEOUT_SEC", 90)?),
            ws_idle_timeout: Duration::from_secs(env_u64("DOSO_VOICE_WS_IDLE_TIMEOUT_SEC", 90)?),
            max_body_bytes: env_usize("DOSO_VOICE_MAX_BODY_BYTES", 6 * 1024 * 1024)?,
            default_rpm: env_u32("DOSO_VOICE_DEFAULT_RPM", 60)?,
            max_asr_per_device: env_usize("DOSO_VOICE_MAX_ASR_PER_DEVICE", 2)?,
            max_tts_per_device: env_usize("DOSO_VOICE_MAX_TTS_PER_DEVICE", 2)?,
            max_total_audio_streams: env_usize("DOSO_VOICE_MAX_TOTAL_AUDIO_STREAMS", 16)?,
        })
    }

    pub fn chat_upstream_configured(&self) -> bool {
        self.dashscope_api_key.is_some() || self.moonshot_api_key.is_some()
    }

    pub fn asr_upstream_configured(&self) -> bool {
        self.volc_asr_api_key.is_some()
            || (self.volc_asr_app_id.is_some() && self.volc_asr_access_token.is_some())
    }

    pub fn tts_upstream_configured(&self) -> bool {
        self.huoshan_app_id.is_some() && self.huoshan_access_token.is_some()
    }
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
