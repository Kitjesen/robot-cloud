pub mod auth;
pub mod chat;
pub mod config;
pub mod ws_relay;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::auth::{AudioStreamLimiter, AuthStore};
use crate::config::VoiceGatewayConfig;

#[derive(Default)]
pub struct GatewayMetrics {
    pub chat_requests: AtomicU64,
    pub asr_sessions: AtomicU64,
    pub tts_sessions: AtomicU64,
    pub auth_rejected: AtomicU64,
    pub rate_limited: AtomicU64,
    pub upstream_errors: AtomicU64,
}

pub struct AppState {
    pub config: VoiceGatewayConfig,
    pub auth: AuthStore,
    pub streams: AudioStreamLimiter,
    pub http_client: reqwest::Client,
    pub metrics: Arc<GatewayMetrics>,
    pub started_at: Instant,
}

impl AppState {
    pub fn new(config: VoiceGatewayConfig) -> anyhow::Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http_client = reqwest::Client::builder()
            .pool_max_idle_per_host(16)
            .tcp_nodelay(true)
            .build()?;

        let auth = AuthStore::new(
            config.device_registry_path.clone(),
            config.shared_token.clone(),
            config.default_rpm,
        );
        let streams = AudioStreamLimiter::new(
            config.max_asr_per_device,
            config.max_tts_per_device,
            config.max_total_audio_streams,
        );

        Ok(Arc::new(Self {
            config,
            auth,
            streams,
            http_client,
            metrics: Arc::new(GatewayMetrics::default()),
            started_at: Instant::now(),
        }))
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/voice/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/voice/v1/chat/completions", post(chat::handle_chat_completions))
        .route("/v1/chat/completions", post(chat::handle_chat_completions))
        .route("/voice/v1/asr", get(ws_relay::handle_asr_ws))
        .route("/v1/asr", get(ws_relay::handle_asr_ws))
        .route("/voice/v1/tts", get(ws_relay::handle_tts_ws))
        .route("/v1/tts", get(ws_relay::handle_tts_ws))
        .with_state(state)
}

async fn healthz(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (active_total, active_asr, active_tts) = state.streams.active_counts();
    Json(json!({
        "ok": true,
        "service": "doso-voice-gateway",
        "uptime_sec": state.started_at.elapsed().as_secs(),
        "upstreams": {
            "chat": state.config.chat_upstream_configured(),
            "asr": state.config.asr_upstream_configured(),
            "tts": state.config.tts_upstream_configured(),
        },
        "active_streams": {
            "total": active_total,
            "asr": active_asr,
            "tts": active_tts,
            "max_total": state.config.max_total_audio_streams,
        }
    }))
}

async fn metrics(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (active_total, active_asr, active_tts) = state.streams.active_counts();
    Json(json!({
        "uptime_sec": state.started_at.elapsed().as_secs(),
        "chat_requests": state.metrics.chat_requests.load(Ordering::Relaxed),
        "asr_sessions": state.metrics.asr_sessions.load(Ordering::Relaxed),
        "tts_sessions": state.metrics.tts_sessions.load(Ordering::Relaxed),
        "auth_rejected": state.metrics.auth_rejected.load(Ordering::Relaxed),
        "rate_limited": state.metrics.rate_limited.load(Ordering::Relaxed),
        "upstream_errors": state.metrics.upstream_errors.load(Ordering::Relaxed),
        "active_streams": {
            "total": active_total,
            "asr": active_asr,
            "tts": active_tts,
        }
    }))
}
