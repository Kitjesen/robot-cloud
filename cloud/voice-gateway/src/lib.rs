pub mod auth;
pub mod chat;
pub mod config;
pub mod failover;
pub mod metering;
pub mod model_router;
pub mod remote_config;
mod routes_admin;
pub mod telemetry;
pub mod ws_relay;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::auth::{AudioStreamLimiter, AuthStore};
use crate::config::VoiceGatewayConfig;
use crate::failover::CircuitBreakerRegistry;
use crate::metering::MeteringStore;
use crate::model_router::ModelRouter;
use crate::remote_config::RemoteConfigStore;

#[derive(Default)]
pub struct GatewayMetrics {
    pub chat_requests: AtomicU64,
    pub chat_failovers: AtomicU64,
    pub asr_sessions: AtomicU64,
    pub tts_sessions: AtomicU64,
    pub realtime_sessions: AtomicU64,
    pub config_polls: AtomicU64,
    pub blackbox_events: AtomicU64,
    pub auth_rejected: AtomicU64,
    pub rate_limited: AtomicU64,
    pub budget_blocked: AtomicU64,
    pub upstream_errors: AtomicU64,
}

pub struct AppState {
    pub config: VoiceGatewayConfig,
    pub auth: AuthStore,
    pub streams: AudioStreamLimiter,
    pub circuits: CircuitBreakerRegistry,
    pub metering: MeteringStore,
    pub remote_config: RemoteConfigStore,
    pub model_router: Arc<ModelRouter>,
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
            config.token_signing_secret.clone(),
            config.token_signing_keys.clone(),
            config.default_rpm,
        );
        let streams = AudioStreamLimiter::new(
            config.max_asr_per_device,
            config.max_tts_per_device,
            config.max_realtime_per_device,
            config.max_total_audio_streams,
        );
        let circuits = CircuitBreakerRegistry::new(config.cb_failure_threshold, config.cb_cooldown);
        let metering = MeteringStore::new(
            config.state_dir.clone(),
            config.default_daily_tokens,
            config.default_daily_audio_sec,
        );
        let remote_config =
            RemoteConfigStore::new(config.remote_config_path.clone(), config.state_dir.clone());
        let model_router = ModelRouter::new(config.routes_path.clone(), config.state_dir.clone())?;

        Ok(Arc::new(Self {
            config,
            auth,
            streams,
            circuits,
            metering,
            remote_config,
            model_router,
            http_client,
            metrics: Arc::new(GatewayMetrics::default()),
            started_at: Instant::now(),
        }))
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let routes = get(routes_admin::get_routes).put(routes_admin::put_routes);
    let rollback = post(routes_admin::rollback_routes);
    Router::new()
        .route("/voice/admin/v1/routes", routes.clone())
        .route("/admin/v1/routes", routes)
        .route("/voice/admin/v1/routes/rollback", rollback.clone())
        .route("/admin/v1/routes/rollback", rollback)
        .route("/healthz", get(healthz))
        .route("/voice/healthz", get(healthz))
        .route("/metrics", get(metrics_json))
        .route("/metrics/prom", get(metrics_prometheus))
        .route(
            "/voice/v1/config",
            get(remote_config::handle_get_remote_config),
        )
        .route("/v1/config", get(remote_config::handle_get_remote_config))
        .route(
            "/voice/admin/v1/config",
            get(remote_config::handle_admin_get_config).put(remote_config::handle_admin_put_config),
        )
        .route(
            "/admin/v1/config",
            get(remote_config::handle_admin_get_config).put(remote_config::handle_admin_put_config),
        )
        .route(
            "/voice/admin/v1/config/rollback",
            post(remote_config::handle_admin_rollback_config),
        )
        .route(
            "/admin/v1/config/rollback",
            post(remote_config::handle_admin_rollback_config),
        )
        .route(
            "/voice/admin/v1/devices/{device_id}/tenant",
            axum::routing::put(remote_config::handle_admin_put_device_tenant),
        )
        .route(
            "/admin/v1/devices/{device_id}/tenant",
            axum::routing::put(remote_config::handle_admin_put_device_tenant),
        )
        .route(
            "/voice/v1/telemetry/event",
            post(telemetry::handle_telemetry_event),
        )
        .route(
            "/v1/telemetry/event",
            post(telemetry::handle_telemetry_event),
        )
        .route(
            "/voice/v1/chat/completions",
            post(chat::handle_chat_completions),
        )
        .route("/v1/chat/completions", post(chat::handle_chat_completions))
        .route("/voice/v1/asr", get(ws_relay::handle_asr_ws))
        .route("/v1/asr", get(ws_relay::handle_asr_ws))
        .route("/voice/v1/tts", get(ws_relay::handle_tts_ws))
        .route("/v1/tts", get(ws_relay::handle_tts_ws))
        .route("/voice/v1/realtime", get(ws_relay::handle_realtime_ws))
        .route("/v1/realtime", get(ws_relay::handle_realtime_ws))
        .with_state(state)
}

async fn healthz(State(state): State<Arc<AppState>>) -> Json<Value> {
    let chat_configured = if state.config.routes_path.is_some() {
        state.model_router.active().is_some_and(|policy| {
            policy
                .routes
                .values()
                .flat_map(|r| &r.chain)
                .any(|d| policy.providers[&d.provider].api_key().is_some())
        })
    } else {
        state.config.chat_upstream_configured()
    };
    let (active_total, active_asr, active_tts, active_rt) = state.streams.active_counts();
    Json(json!({
        "ok": true,
        "service": "doso-voice-gateway",
        "version": "v2",
        "uptime_sec": state.started_at.elapsed().as_secs(),
        "upstreams": {
            "chat": chat_configured,
            "asr": state.config.asr_upstream_configured(),
            "tts": state.config.tts_upstream_configured(),
            "realtime": state.config.realtime_upstream_configured(),
        },
        "auth": {
            "device_registry": state.config.device_registry_path.is_some(),
            "signed_tokens": state.auth.signing_key_count() > 0,
            "active_signing_keys": state.auth.signing_key_count(),
            "shared_token": state.config.shared_token.is_some(),
            "admin_api": state.config.admin_token.is_some(),
        },
        "circuits": state.circuits.snapshot_json(),
        "active_streams": {
            "total": active_total,
            "asr": active_asr,
            "tts": active_tts,
            "realtime": active_rt,
            "max_total": state.config.max_total_audio_streams,
        }
    }))
}

async fn metrics_json(State(state): State<Arc<AppState>>) -> Json<Value> {
    let (active_total, active_asr, active_tts, active_rt) = state.streams.active_counts();
    Json(json!({
        "uptime_sec": state.started_at.elapsed().as_secs(),
        "chat_requests": state.metrics.chat_requests.load(Ordering::Relaxed),
        "chat_failovers": state.metrics.chat_failovers.load(Ordering::Relaxed),
        "asr_sessions": state.metrics.asr_sessions.load(Ordering::Relaxed),
        "tts_sessions": state.metrics.tts_sessions.load(Ordering::Relaxed),
        "realtime_sessions": state.metrics.realtime_sessions.load(Ordering::Relaxed),
        "config_polls": state.metrics.config_polls.load(Ordering::Relaxed),
        "blackbox_events": state.metrics.blackbox_events.load(Ordering::Relaxed),
        "auth_rejected": state.metrics.auth_rejected.load(Ordering::Relaxed),
        "rate_limited": state.metrics.rate_limited.load(Ordering::Relaxed),
        "budget_blocked": state.metrics.budget_blocked.load(Ordering::Relaxed),
        "upstream_errors": state.metrics.upstream_errors.load(Ordering::Relaxed),
        "circuits": state.circuits.snapshot_json(),
        "active_streams": {
            "total": active_total,
            "asr": active_asr,
            "tts": active_tts,
            "realtime": active_rt,
        },
        "daily_usage": state.metering.summary_json(),
    }))
}

async fn metrics_prometheus(State(state): State<Arc<AppState>>) -> Response {
    let (active_total, active_asr, active_tts, active_rt) = state.streams.active_counts();
    let (
        tokens_today,
        cached_tokens_today,
        audio_sec_today,
        bytes_in_today,
        bytes_out_today,
        ttft_avg,
        ttft_p95,
    ) = state.metering.totals_for_prom();
    let body = format!(
        concat!(
            "# TYPE doso_voice_uptime_seconds gauge\n",
            "doso_voice_uptime_seconds {}\n",
            "# TYPE doso_voice_chat_requests_total counter\n",
            "doso_voice_chat_requests_total {}\n",
            "# TYPE doso_voice_chat_failovers_total counter\n",
            "doso_voice_chat_failovers_total {}\n",
            "# TYPE doso_voice_ws_sessions_total counter\n",
            "doso_voice_ws_sessions_total{{channel=\"asr\"}} {}\n",
            "doso_voice_ws_sessions_total{{channel=\"tts\"}} {}\n",
            "doso_voice_ws_sessions_total{{channel=\"realtime\"}} {}\n",
            "# TYPE doso_voice_rejected_total counter\n",
            "doso_voice_rejected_total{{reason=\"auth\"}} {}\n",
            "doso_voice_rejected_total{{reason=\"rate_limit\"}} {}\n",
            "doso_voice_rejected_total{{reason=\"budget\"}} {}\n",
            "# TYPE doso_voice_upstream_errors_total counter\n",
            "doso_voice_upstream_errors_total {}\n",
            "# TYPE doso_voice_active_audio_streams gauge\n",
            "doso_voice_active_audio_streams{{channel=\"all\"}} {}\n",
            "doso_voice_active_audio_streams{{channel=\"asr\"}} {}\n",
            "doso_voice_active_audio_streams{{channel=\"tts\"}} {}\n",
            "doso_voice_active_audio_streams{{channel=\"realtime\"}} {}\n",
            "# TYPE doso_voice_daily_tokens_total gauge\n",
            "doso_voice_daily_tokens_total {}\n",
            "# TYPE doso_voice_daily_cached_tokens_total gauge\n",
            "doso_voice_daily_cached_tokens_total {}\n",
            "# TYPE doso_voice_daily_audio_seconds_total gauge\n",
            "doso_voice_daily_audio_seconds_total {}\n",
            "# TYPE doso_voice_daily_bytes_total gauge\n",
            "doso_voice_daily_bytes_total{{direction=\"in\"}} {}\n",
            "doso_voice_daily_bytes_total{{direction=\"out\"}} {}\n",
            "# TYPE doso_voice_chat_ttft_ms gauge\n",
            "doso_voice_chat_ttft_ms{{stat=\"avg\"}} {}\n",
            "doso_voice_chat_ttft_ms{{stat=\"p95\"}} {}\n",
            "# TYPE doso_voice_config_polls_total counter\n",
            "doso_voice_config_polls_total {}\n",
            "# TYPE doso_voice_blackbox_events_total counter\n",
            "doso_voice_blackbox_events_total {}\n"
        ),
        state.started_at.elapsed().as_secs(),
        state.metrics.chat_requests.load(Ordering::Relaxed),
        state.metrics.chat_failovers.load(Ordering::Relaxed),
        state.metrics.asr_sessions.load(Ordering::Relaxed),
        state.metrics.tts_sessions.load(Ordering::Relaxed),
        state.metrics.realtime_sessions.load(Ordering::Relaxed),
        state.metrics.auth_rejected.load(Ordering::Relaxed),
        state.metrics.rate_limited.load(Ordering::Relaxed),
        state.metrics.budget_blocked.load(Ordering::Relaxed),
        state.metrics.upstream_errors.load(Ordering::Relaxed),
        active_total,
        active_asr,
        active_tts,
        active_rt,
        tokens_today,
        cached_tokens_today,
        audio_sec_today,
        bytes_in_today,
        bytes_out_today,
        ttft_avg,
        ttft_p95,
        state.metrics.config_polls.load(Ordering::Relaxed),
        state.metrics.blackbox_events.load(Ordering::Relaxed),
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}
