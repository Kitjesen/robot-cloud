use crate::{
    ArtifactType, CloudPollConfig, ComponentHttpHealthCheck, HardwareProbeConfig,
    HardwareStatusCache, HotspotPasswordRequest, HotspotSsidRequest, HotspotStatusResponse,
    JobOrigin, JobPhase, LiveSafetySummary, ManifestEnvelope, NmcliRunner, SystemHealthCheck,
    SystemNmcliRunner, Updater, WifiConnectRequest, WifiForgetRequest, WifiStatusResponse, cloud,
    hotspot, summarize_live_safety, wifi,
};
use axum::{
    Json, Router,
    body::{Body, HttpBody},
    extract::{DefaultBodyLimit, Extension, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    sync::{Mutex, watch},
};

const MAX_JSON_BODY_BYTES: usize = 256 * 1024;
/// Hard ceiling on streamed local artifact uploads (512 MiB) to prevent LAN disk-fill DoS.
const MAX_UPLOAD_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_SAFE_WINDOW_POLL_MS: u64 = 2_000;
const SAFE_WINDOW_MAX_WAIT_SECS: u64 = 600;
const WIFI_STATE_CACHE_TTL: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct CachedWifiSnapshot {
    fetched_at: Instant,
    plan: wifi::InterfacePlan,
    wifi_status: Option<WifiStatusResponse>,
    hotspot_status: Option<HotspotStatusResponse>,
}

fn invalidate_wifi_cache(cache: &std::sync::Mutex<Option<CachedWifiSnapshot>>) {
    if let Ok(mut guard) = cache.lock() {
        *guard = None;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ServerOptions {
    /// When enabled, unauthenticated LAN callers (e.g. DOSO mobile app over robot hotspot/LAN)
    /// are permitted to query read-only status and push Ed25519-signed `stable` non-admin
    /// firmware packages directly via streaming upload. Admin-only endpoints (`download`,
    /// `rollback`, `health`) and non-stable/hardware manifests remain gated by Bearer token.
    pub lan_signed_only: bool,
    /// Poll interval while automatically retrying a `WaitingSafeWindow` job after offline install.
    pub safe_window_poll_interval: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            lan_signed_only: false,
            safe_window_poll_interval: Duration::from_millis(DEFAULT_SAFE_WINDOW_POLL_MS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallerRole {
    Admin,
    LanSigned,
}

#[derive(Clone)]
struct ApiState {
    updater: Arc<Mutex<Updater>>,
    upload_lock: Arc<Mutex<()>>,
    wifi_lock: Arc<Mutex<()>>,
    wifi_plan_lock: Arc<Mutex<()>>,
    wifi_cache: Arc<std::sync::Mutex<Option<CachedWifiSnapshot>>>,
    wifi_runner: Arc<dyn NmcliRunner>,
    hotspot_identity_path: Option<PathBuf>,
    hotspot_reload_delay: Duration,
    safe_waiter_job: Arc<Mutex<Option<String>>>,
    hardware_cache: Arc<HardwareStatusCache>,
    token: Option<String>,
    lan_signed_only: bool,
    safe_window_poll_interval: Duration,
    health: Option<Arc<SystemHealthCheck>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StartRequest {
    manifest: ManifestEnvelope,
    idempotency_key: String,
}

#[derive(Debug, Default, Deserialize)]
struct InstallQuery {
    #[serde(default)]
    auto_verify: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
    profile: crate::DeviceProfile,
    board_profile: crate::BoardProfile,
    system_slot: crate::SystemSlotStatus,
    job: Option<crate::Job>,
    lan_direct_ota: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    safety: Option<LiveSafetySummary>,
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        error_response(self.status, self.message)
    }
}

pub async fn serve(
    updater: Updater,
    bind: SocketAddr,
    token: Option<String>,
    health: Option<SystemHealthCheck>,
) -> anyhow::Result<()> {
    serve_with_options(updater, bind, token, health, None, ServerOptions::default()).await
}

pub async fn serve_with_cloud(
    updater: Updater,
    bind: SocketAddr,
    token: Option<String>,
    health: Option<SystemHealthCheck>,
    cloud_config: Option<CloudPollConfig>,
) -> anyhow::Result<()> {
    serve_with_options(
        updater,
        bind,
        token,
        health,
        cloud_config,
        ServerOptions::default(),
    )
    .await
}

pub async fn serve_with_options(
    updater: Updater,
    bind: SocketAddr,
    token: Option<String>,
    health: Option<SystemHealthCheck>,
    cloud_config: Option<CloudPollConfig>,
    options: ServerOptions,
) -> anyhow::Result<()> {
    if !bind.ip().is_loopback() && token.is_none() && !options.lan_signed_only {
        anyhow::bail!("ota_token_required_for_non_loopback_bind");
    }
    // Bind HTTP listener before startup self-upgrade reconciliation so port conflicts fail fast.
    let listener = TcpListener::bind(bind).await?;
    let mut updater = updater;
    let health = health.map(Arc::new);
    if updater.health_checker().is_none()
        && let Some(ref h) = health
    {
        updater.set_health_check(Some(h.clone()));
    }
    let updater = Arc::new(Mutex::new(updater));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let bg_handle = if let Some(cfg) = cloud_config {
        let u = updater.clone();
        let h = health.clone();
        Some(tokio::spawn(async move {
            cloud::run_cloud_loop(u, h, cfg, shutdown_rx).await;
        }))
    } else {
        // Still recover any persisted interrupted local OTA job on startup.
        if let Err(error) =
            cloud::recover_on_startup(&updater, health.clone(), None, Duration::from_millis(500))
                .await
        {
            eprintln!("ota_startup_recovery_error: {error}");
        }
        None
    };

    let router = build_router_with_options(updater, token, health, options);
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    let _ = shutdown_tx.send(true);
    if let Some(handle) = bg_handle {
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }
    result?;
    Ok(())
}

pub fn build_router(
    updater: Arc<Mutex<Updater>>,
    token: Option<String>,
    health: Option<Arc<SystemHealthCheck>>,
) -> Router {
    build_router_with_options(updater, token, health, ServerOptions::default())
}

pub fn build_router_with_options(
    updater: Arc<Mutex<Updater>>,
    token: Option<String>,
    health: Option<Arc<SystemHealthCheck>>,
    options: ServerOptions,
) -> Router {
    build_router_with_wifi_runner(updater, token, health, options, Arc::new(SystemNmcliRunner))
}

fn build_router_with_wifi_runner(
    updater: Arc<Mutex<Updater>>,
    token: Option<String>,
    health: Option<Arc<SystemHealthCheck>>,
    options: ServerOptions,
    wifi_runner: Arc<dyn NmcliRunner>,
) -> Router {
    build_router_with_wifi_and_hotspot(
        updater,
        token,
        health,
        options,
        wifi_runner,
        None,
        Duration::from_millis(hotspot::DEFAULT_HOTSPOT_RELOAD_DELAY_MS),
    )
}

fn build_router_with_wifi_and_hotspot(
    updater: Arc<Mutex<Updater>>,
    token: Option<String>,
    health: Option<Arc<SystemHealthCheck>>,
    options: ServerOptions,
    wifi_runner: Arc<dyn NmcliRunner>,
    hotspot_identity_path: Option<PathBuf>,
    hotspot_reload_delay: Duration,
) -> Router {
    let state = ApiState {
        updater,
        upload_lock: Arc::new(Mutex::new(())),
        wifi_lock: Arc::new(Mutex::new(())),
        wifi_plan_lock: Arc::new(Mutex::new(())),
        wifi_cache: Arc::new(std::sync::Mutex::new(None)),
        wifi_runner,
        hotspot_identity_path,
        hotspot_reload_delay,
        safe_waiter_job: Arc::new(Mutex::new(None)),
        hardware_cache: Arc::new(HardwareStatusCache::new(HardwareProbeConfig::default())),
        token,
        lan_signed_only: options.lan_signed_only,
        safe_window_poll_interval: if options.safe_window_poll_interval.is_zero() {
            Duration::from_millis(DEFAULT_SAFE_WINDOW_POLL_MS)
        } else {
            options.safe_window_poll_interval
        },
        health,
    };
    let json_routes = Router::new()
        .route("/health", get(process_health))
        .route("/v1/ota/status", get(status))
        .route("/v1/hardware/status", get(hardware_status))
        .route("/v1/wifi/status", get(wifi_status))
        .route("/v1/wifi/scan", get(wifi_scan))
        .route("/v1/wifi/connect", post(wifi_connect))
        .route("/v1/wifi/forget", post(wifi_forget))
        .route("/v1/hotspot/status", get(hotspot_status))
        .route("/v1/hotspot/ssid", post(hotspot_ssid))
        .route("/v1/hotspot/password", post(hotspot_password))
        .route("/v1/ota/jobs", post(start))
        .route("/v1/ota/jobs/{job_id}/download", post(download))
        .route("/v1/ota/jobs/{job_id}/install", post(install))
        .route("/v1/ota/jobs/{job_id}/health", post(check_health))
        .route("/v1/ota/jobs/{job_id}/rollback", post(rollback))
        .route("/v1/ota/jobs/{job_id}/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(MAX_JSON_BODY_BYTES));

    // Streaming artifact upload routes bypass the 256 KiB JSON cap and enforce exact
    // manifest-verified `expected_size` + `MAX_UPLOAD_ARTIFACT_BYTES` streaming bounds.
    let upload_routes = Router::new()
        .route("/v1/ota/jobs/{job_id}/upload", put(upload_single))
        .route(
            "/v1/ota/jobs/{job_id}/upload/{component}",
            put(upload_component),
        )
        .layer(DefaultBodyLimit::disable());

    if state.lan_signed_only && tokio::runtime::Handle::try_current().is_ok() {
        rearm_safe_window_waiter_if_needed(state.clone());
    }

    Router::new()
        .merge(json_routes)
        .merge(upload_routes)
        // Enforce auth before JSON/Path extractors so unauthenticated callers never leak schema 415/422 errors.
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

fn rearm_safe_window_waiter_if_needed(state: ApiState) {
    tokio::spawn(async move {
        let waiting_lan_job_id = {
            let updater = state.updater.lock().await;
            updater.job().ok().flatten().and_then(|j| {
                (j.origin == JobOrigin::Lan && j.phase == JobPhase::WaitingSafeWindow)
                    .then_some(j.job_id)
            })
        };
        if let Some(job_id) = waiting_lan_job_id {
            spawn_safe_window_waiter(state, job_id);
        }
    });
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}

async fn require_auth(State(state): State<ApiState>, mut request: Request, next: Next) -> Response {
    match authorize(request.headers(), &state) {
        Ok(role) => {
            request.extensions_mut().insert(role);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn process_health(State(state): State<ApiState>) -> Response {
    let agent_version = state
        .updater
        .try_lock()
        .ok()
        .map(|u| u.effective_agent_version())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    let mut body = json!({
        "service": "doso-ota",
        "agentVersion": agent_version,
        "ready": true,
        "lanDirectOta": state.lan_signed_only
    });
    if let Some(sha) = cloud::agent_git_sha()
        && let Some(obj) = body.as_object_mut()
    {
        obj.insert("agentGitSha".into(), json!(sha));
    }
    (StatusCode::OK, Json(body)).into_response()
}

async fn status(State(state): State<ApiState>) -> Response {
    let (profile, board_profile, system_slot, job_res, checker, min_vbus_v) = {
        let updater = state.updater.lock().await;
        (
            updater.profile(),
            updater.board_profile().clone(),
            updater.system_slot_status(),
            updater.job(),
            updater.safety_checker(),
            updater.config().min_vbus_v,
        )
    };
    let job = match job_res {
        Ok(job) => job,
        Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let safety_query = match checker {
        Some(c) => Some(
            tokio::task::spawn_blocking(move || c.query_safety())
                .await
                .map_err(|e| anyhow::anyhow!("safety_check_join: {e}"))
                .and_then(|r| r),
        ),
        None => None,
    };
    let safety = summarize_live_safety(safety_query, &profile, min_vbus_v);
    (
        StatusCode::OK,
        Json(StatusResponse {
            profile,
            board_profile,
            system_slot,
            job,
            lan_direct_ota: state.lan_signed_only,
            safety: Some(safety),
        }),
    )
        .into_response()
}

async fn hardware_status(State(state): State<ApiState>) -> Response {
    let report = state.hardware_cache.get_or_refresh().await;
    (StatusCode::OK, Json(report)).into_response()
}

async fn get_or_refresh_interface_plan(state: &ApiState) -> Result<wifi::InterfacePlan, String> {
    if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
    {
        return Ok(snap.plan.clone());
    }
    let _plan_guard = state.wifi_plan_lock.lock().await;
    if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
    {
        return Ok(snap.plan.clone());
    }
    let runner = state.wifi_runner.clone();
    let plan = tokio::task::spawn_blocking(move || wifi::detect_interface_plan(runner.as_ref()))
        .await
        .map_err(|e| format!("wifi_plan_join_error: {e}"))?;
    if let Ok(mut guard) = state.wifi_cache.lock() {
        *guard = Some(CachedWifiSnapshot {
            fetched_at: Instant::now(),
            plan: plan.clone(),
            wifi_status: None,
            hotspot_status: None,
        });
    }
    Ok(plan)
}

async fn wifi_status(State(state): State<ApiState>) -> Response {
    if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
        && let Some(ref report) = snap.wifi_status
    {
        return (StatusCode::OK, Json(report.clone())).into_response();
    }
    let _plan_guard = state.wifi_plan_lock.lock().await;
    let cached_plan = if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
    {
        if let Some(ref report) = snap.wifi_status {
            return (StatusCode::OK, Json(report.clone())).into_response();
        }
        Some((
            snap.fetched_at,
            snap.plan.clone(),
            snap.hotspot_status.clone(),
        ))
    } else {
        None
    };

    let runner = state.wifi_runner.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let (fetched_at, plan, hotspot_status) = match cached_plan {
            Some((ts, plan, hs)) => (ts, plan, hs),
            None => (
                Instant::now(),
                wifi::detect_interface_plan(runner.as_ref()),
                None,
            ),
        };
        let report = wifi::build_status_from_plan(runner.as_ref(), &plan);
        (fetched_at, plan, report, hotspot_status)
    })
    .await;

    match outcome {
        Ok((fetched_at, plan, report, hotspot_status)) => {
            if let Ok(mut guard) = state.wifi_cache.lock() {
                *guard = Some(CachedWifiSnapshot {
                    fetched_at,
                    plan,
                    wifi_status: Some(report.clone()),
                    hotspot_status,
                });
            }
            (StatusCode::OK, Json(report)).into_response()
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("wifi_status_join_error: {error}"),
        ),
    }
}

async fn wifi_scan(State(state): State<ApiState>) -> Response {
    let _guard = state.wifi_lock.lock().await;
    let plan = match get_or_refresh_interface_plan(&state).await {
        Ok(plan) => plan,
        Err(msg) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, msg),
    };
    let runner = state.wifi_runner.clone();
    match tokio::task::spawn_blocking(move || {
        wifi::scan_wifi_networks_with_plan(runner.as_ref(), &plan)
    })
    .await
    {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("wifi_scan_join_error: {error}"),
        ),
    }
}

async fn wifi_connect(
    State(state): State<ApiState>,
    Json(request): Json<WifiConnectRequest>,
) -> Response {
    let Ok(_guard) = state.wifi_lock.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "wifi_operation_in_progress",
                "errorCode": "wifi_operation_in_progress",
                "message": "正在配置网络"
            })),
        )
            .into_response();
    };
    invalidate_wifi_cache(&state.wifi_cache);
    let runner = state.wifi_runner.clone();
    let res =
        tokio::task::spawn_blocking(move || wifi::connect_wifi(runner.as_ref(), &request)).await;
    invalidate_wifi_cache(&state.wifi_cache);
    match res {
        Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(Err((code, msg))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": code,
                "errorCode": code,
                "message": msg
            })),
        )
            .into_response(),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("wifi_connect_join_error: {error}"),
        ),
    }
}

async fn wifi_forget(
    State(state): State<ApiState>,
    Json(request): Json<WifiForgetRequest>,
) -> Response {
    let Ok(_guard) = state.wifi_lock.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "wifi_operation_in_progress",
                "errorCode": "wifi_operation_in_progress",
                "message": "正在配置网络"
            })),
        )
            .into_response();
    };
    invalidate_wifi_cache(&state.wifi_cache);
    let runner = state.wifi_runner.clone();
    let res =
        tokio::task::spawn_blocking(move || wifi::forget_wifi(runner.as_ref(), &request)).await;
    invalidate_wifi_cache(&state.wifi_cache);
    match res {
        Ok(Ok(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(Err((code, msg))) => {
            let status = if code == "cannot_forget_hotspot" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (
                status,
                Json(json!({
                    "ok": false,
                    "error": code,
                    "errorCode": code,
                    "message": msg
                })),
            )
                .into_response()
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("wifi_forget_join_error: {error}"),
        ),
    }
}

async fn hotspot_status(State(state): State<ApiState>) -> Response {
    if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
        && let Some(ref report) = snap.hotspot_status
    {
        return (StatusCode::OK, Json(report.clone())).into_response();
    }
    let _plan_guard = state.wifi_plan_lock.lock().await;
    let cached_plan = if let Ok(guard) = state.wifi_cache.lock()
        && let Some(ref snap) = *guard
        && snap.fetched_at.elapsed() < WIFI_STATE_CACHE_TTL
    {
        if let Some(ref report) = snap.hotspot_status {
            return (StatusCode::OK, Json(report.clone())).into_response();
        }
        Some((snap.fetched_at, snap.plan.clone(), snap.wifi_status.clone()))
    } else {
        None
    };

    let runner = state.wifi_runner.clone();
    let identity_path = state
        .hotspot_identity_path
        .clone()
        .unwrap_or_else(hotspot::default_identity_path);
    let outcome = tokio::task::spawn_blocking(move || {
        let (fetched_at, plan, wifi_status) = match cached_plan {
            Some((ts, plan, ws)) => (ts, plan, ws),
            None => (
                Instant::now(),
                wifi::detect_interface_plan(runner.as_ref()),
                None,
            ),
        };
        let report =
            hotspot::build_hotspot_status_from_plan(runner.as_ref(), &plan, &identity_path);
        (fetched_at, plan, wifi_status, report)
    })
    .await;

    match outcome {
        Ok((fetched_at, plan, wifi_status, report)) => {
            if let Ok(mut guard) = state.wifi_cache.lock() {
                *guard = Some(CachedWifiSnapshot {
                    fetched_at,
                    plan,
                    wifi_status,
                    hotspot_status: Some(report.clone()),
                });
            }
            (StatusCode::OK, Json(report)).into_response()
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("hotspot_status_join_error: {error}"),
        ),
    }
}

async fn hotspot_ssid(
    State(state): State<ApiState>,
    Json(request): Json<HotspotSsidRequest>,
) -> Response {
    let Ok(_guard) = state.wifi_lock.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "wifi_operation_in_progress",
                "errorCode": "wifi_operation_in_progress",
                "message": "正在配置网络"
            })),
        )
            .into_response();
    };
    invalidate_wifi_cache(&state.wifi_cache);
    let runner = state.wifi_runner.clone();
    let identity_path = state
        .hotspot_identity_path
        .clone()
        .unwrap_or_else(hotspot::default_identity_path);
    let avahi_path = hotspot::default_avahi_service_path();
    let reload_delay = state.hotspot_reload_delay;
    let reload_delay_ms = reload_delay.as_millis().min(u64::MAX as u128) as u64;

    let res = tokio::task::spawn_blocking(move || {
        hotspot::update_hotspot_ssid_with_paths(
            runner.as_ref(),
            &request,
            &identity_path,
            &avahi_path,
            reload_delay_ms,
        )
    })
    .await;
    invalidate_wifi_cache(&state.wifi_cache);

    match res {
        Ok(Ok(outcome)) => {
            if let Some(conn_name) = outcome.reload_connection {
                let bg_runner = state.wifi_runner.clone();
                let bg_lock = state.wifi_lock.clone();
                let bg_cache = state.wifi_cache.clone();
                tokio::spawn(async move {
                    if !reload_delay.is_zero() {
                        tokio::time::sleep(reload_delay).await;
                    }
                    let _reload_guard = bg_lock.lock().await;
                    invalidate_wifi_cache(&bg_cache);
                    let _ = tokio::task::spawn_blocking(move || {
                        hotspot::reload_hotspot_connection(bg_runner.as_ref(), &conn_name)
                    })
                    .await;
                    invalidate_wifi_cache(&bg_cache);
                });
            }
            (StatusCode::OK, Json(outcome.response)).into_response()
        }
        Ok(Err((code, msg))) => {
            let status = if code == "hotspot_ssid_conflicts_wifi" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            (
                status,
                Json(json!({
                    "ok": false,
                    "error": code,
                    "errorCode": code,
                    "message": msg
                })),
            )
                .into_response()
        }
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("hotspot_ssid_join_error: {error}"),
        ),
    }
}

async fn hotspot_password(
    State(state): State<ApiState>,
    Json(request): Json<HotspotPasswordRequest>,
) -> Response {
    let Ok(_guard) = state.wifi_lock.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "error": "wifi_operation_in_progress",
                "errorCode": "wifi_operation_in_progress",
                "message": "正在配置网络"
            })),
        )
            .into_response();
    };
    invalidate_wifi_cache(&state.wifi_cache);
    let runner = state.wifi_runner.clone();
    let identity_path = state
        .hotspot_identity_path
        .clone()
        .unwrap_or_else(hotspot::default_identity_path);
    let reload_delay = state.hotspot_reload_delay;
    let reload_delay_ms = reload_delay.as_millis().min(u64::MAX as u128) as u64;

    let res = tokio::task::spawn_blocking(move || {
        hotspot::update_hotspot_password_with_identity(
            runner.as_ref(),
            &request,
            &identity_path,
            reload_delay_ms,
        )
    })
    .await;
    invalidate_wifi_cache(&state.wifi_cache);

    match res {
        Ok(Ok(outcome)) => {
            if let Some(conn_name) = outcome.reload_connection {
                let bg_runner = state.wifi_runner.clone();
                let bg_lock = state.wifi_lock.clone();
                let bg_cache = state.wifi_cache.clone();
                tokio::spawn(async move {
                    if !reload_delay.is_zero() {
                        tokio::time::sleep(reload_delay).await;
                    }
                    let _reload_guard = bg_lock.lock().await;
                    invalidate_wifi_cache(&bg_cache);
                    let _ = tokio::task::spawn_blocking(move || {
                        hotspot::reload_hotspot_connection(bg_runner.as_ref(), &conn_name)
                    })
                    .await;
                    invalidate_wifi_cache(&bg_cache);
                });
            }
            (StatusCode::OK, Json(outcome.response)).into_response()
        }
        Ok(Err((code, msg))) => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": code,
                "errorCode": code,
                "message": msg
            })),
        )
            .into_response(),
        Err(error) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("hotspot_password_join_error: {error}"),
        ),
    }
}

async fn start(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Json(request): Json<StartRequest>,
) -> Response {
    let updater = state.updater.lock().await;
    let res = match role {
        CallerRole::Admin => updater.schedule(&request.manifest, &request.idempotency_key),
        CallerRole::LanSigned => {
            updater.schedule_lan_signed(&request.manifest, &request.idempotency_key)
        }
    };
    match res {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(error) => {
            let msg = format!("{error:#}");
            let status = if msg.contains("ota_lan_manifest_not_allowed") {
                StatusCode::FORBIDDEN
            } else if msg.contains("manifest_signature") || msg.contains("decode ota manifest") {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::CONFLICT
            };
            error_response(status, msg)
        }
    }
}

async fn upload_single(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_upload(state, role, job_id, None, headers, body).await
}

async fn upload_component(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path((job_id, component)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle_upload(state, role, job_id, Some(component), headers, body).await
}

async fn handle_upload(
    state: ApiState,
    role: CallerRole,
    job_id: String,
    component: Option<String>,
    headers: HeaderMap,
    mut body: Body,
) -> Response {
    let Ok(_upload_guard) = state.upload_lock.try_lock() else {
        return error_response(StatusCode::CONFLICT, "ota_upload_in_progress".into());
    };

    let target = {
        let updater = state.updater.lock().await;
        if let Err(error) = verify_job_access(&updater, &job_id, role) {
            return error.into_response();
        }
        match updater.prepare_local_upload(&job_id, component.as_deref()) {
            Ok(target) => target,
            Err(error) => {
                let msg = format!("{error:#}");
                let status = if msg.contains("not_found") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::CONFLICT
                };
                return error_response(status, msg);
            }
        }
    };

    if target.expected_size == 0 || target.expected_size > MAX_UPLOAD_ARTIFACT_BYTES {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "ota_upload_size_limit_exceeded".into(),
        );
    }

    if let Some(content_length) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        && content_length > target.expected_size
    {
        return error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "ota_upload_exceeds_manifest_size".into(),
        );
    }

    let mut file = match tokio::fs::File::create(&target.part_path).await {
        Ok(file) => file,
        Err(error) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("ota_upload_create_failed: {error}"),
            );
        }
    };

    let mut hasher = Sha256::new();
    let mut received: u64 = 0;

    loop {
        let next_frame =
            std::future::poll_fn(|cx| HttpBody::poll_frame(Pin::new(&mut body), cx)).await;
        match next_frame {
            None => break,
            Some(Err(error)) => {
                drop(file);
                let _ = tokio::fs::remove_file(&target.part_path).await;
                return error_response(
                    StatusCode::BAD_REQUEST,
                    format!("ota_upload_stream_error: {error}"),
                );
            }
            Some(Ok(frame)) => {
                let Ok(chunk) = frame.into_data() else {
                    continue;
                };
                if chunk.is_empty() {
                    continue;
                }
                received = received.saturating_add(chunk.len() as u64);
                if received > target.expected_size || received > MAX_UPLOAD_ARTIFACT_BYTES {
                    drop(file);
                    let _ = tokio::fs::remove_file(&target.part_path).await;
                    return error_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "ota_upload_exceeds_manifest_size".into(),
                    );
                }
                hasher.update(&chunk);
                if let Err(error) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&target.part_path).await;
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("ota_upload_write_failed: {error}"),
                    );
                }
            }
        }
    }

    if let Err(error) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&target.part_path).await;
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("ota_upload_flush_failed: {error}"),
        );
    }
    if let Err(error) = file.sync_all().await {
        drop(file);
        let _ = tokio::fs::remove_file(&target.part_path).await;
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("ota_upload_sync_failed: {error}"),
        );
    }
    drop(file);

    let computed_sha256 = format!("{:x}", hasher.finalize());
    let updater = state.updater.lock().await;
    match updater.commit_local_upload(
        &job_id,
        component.as_deref(),
        &target.part_path,
        received,
        &computed_sha256,
    ) {
        Ok(job) => (StatusCode::OK, Json(job)).into_response(),
        Err(error) => {
            let _ = std::fs::remove_file(&target.part_path);
            error_response(StatusCode::UNPROCESSABLE_ENTITY, format!("{error:#}"))
        }
    }
}

async fn download(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
) -> Response {
    if role != CallerRole::Admin {
        return error_response(StatusCode::FORBIDDEN, "ota_admin_required".into());
    }
    let updater = state.updater.lock().await;
    if let Err(error) = verify_job(&updater, &job_id) {
        return error.into_response();
    }
    match updater.download().await {
        Ok(job) => (StatusCode::OK, Json(job)).into_response(),
        Err(error) => error_response(StatusCode::UNPROCESSABLE_ENTITY, format!("{error:#}")),
    }
}

async fn install(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
    Query(query): Query<InstallQuery>,
) -> Response {
    let auto_verify = query.auto_verify.unwrap_or(role == CallerRole::LanSigned);
    let outcome = {
        let updater = state.updater.lock().await;
        let job = match verify_job_access(&updater, &job_id, role) {
            Ok(job) => job,
            Err(error) => return error.into_response(),
        };
        // Idempotent retry when the background safe-window watcher has already advanced the job.
        if matches!(
            job.phase,
            JobPhase::Installing | JobPhase::Rebooting | JobPhase::HealthChecking
        ) {
            return (StatusCode::ACCEPTED, Json(job)).into_response();
        }
        match job.manifest.artifact_type {
            ArtifactType::PolicyPackage => updater.install_policy().await,
            ArtifactType::ReleaseBundle => {
                updater
                    .install_bundle(state.health.clone(), Duration::from_millis(500))
                    .await
            }
            _ => updater.install_async().await,
        }
    };
    match outcome {
        Ok(job) => {
            if auto_verify && job.phase == JobPhase::Rebooting {
                spawn_post_install_health_verifier(
                    state.updater.clone(),
                    state.health.clone(),
                    job.clone(),
                );
            } else if auto_verify && job.phase == JobPhase::WaitingSafeWindow {
                spawn_safe_window_waiter(state.clone(), job.job_id.clone());
            }
            (StatusCode::ACCEPTED, Json(job)).into_response()
        }
        Err(error) => error_response(StatusCode::UNPROCESSABLE_ENTITY, format!("{error:#}")),
    }
}

fn spawn_safe_window_waiter(state: ApiState, job_id: String) {
    tokio::spawn(async move {
        {
            let mut active = state.safe_waiter_job.lock().await;
            if active.as_deref() == Some(job_id.as_str()) {
                return;
            }
            *active = Some(job_id.clone());
        }
        let deadline = Instant::now() + Duration::from_secs(SAFE_WINDOW_MAX_WAIT_SECS);
        let poll_interval = state.safe_window_poll_interval;
        loop {
            tokio::time::sleep(poll_interval).await;
            if Instant::now() >= deadline {
                break;
            }
            let wait_snapshot = {
                let updater = state.updater.lock().await;
                let current = updater.job().ok().flatten();
                let profile = updater.profile();
                match current {
                    Some(j) if j.job_id == job_id && j.phase == JobPhase::WaitingSafeWindow => {
                        Some((
                            j.manifest.artifact_type,
                            j.manifest.minimum_battery_percent,
                            updater.safety_checker(),
                            updater.config().min_vbus_v,
                            profile.battery_percent,
                            profile.task_running,
                        ))
                    }
                    _ => None,
                }
            };
            let Some((
                artifact_type,
                min_battery,
                checker,
                min_vbus_v,
                profile_battery,
                task_running,
            )) = wait_snapshot
            else {
                break;
            };
            if task_running {
                continue;
            }
            if let Some(c) = checker {
                let is_safe_ready = tokio::task::spawn_blocking(move || c.query_safety())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .is_some_and(|st| {
                        crate::store::evaluate_safety_status(
                            &st,
                            profile_battery,
                            min_battery,
                            min_vbus_v,
                        ) == crate::SafetyDecision::Safe
                    });
                if !is_safe_ready {
                    continue;
                }
            } else if profile_battery < min_battery {
                continue;
            }
            let outcome = {
                let updater = state.updater.lock().await;
                let still_same =
                    updater.job().ok().flatten().is_some_and(|j| {
                        j.job_id == job_id && j.phase == JobPhase::WaitingSafeWindow
                    });
                if !still_same {
                    break;
                }
                match artifact_type {
                    ArtifactType::PolicyPackage => updater.install_policy().await,
                    ArtifactType::ReleaseBundle => {
                        updater
                            .install_bundle(state.health.clone(), Duration::from_millis(500))
                            .await
                    }
                    _ => updater.install_async().await,
                }
            };
            match outcome {
                Ok(job) if job.phase == JobPhase::WaitingSafeWindow => continue,
                Ok(job) if job.phase == JobPhase::Rebooting => {
                    spawn_post_install_health_verifier(
                        state.updater.clone(),
                        state.health.clone(),
                        job,
                    );
                    break;
                }
                Ok(_) | Err(_) => break,
            }
        }
        let mut active = state.safe_waiter_job.lock().await;
        if active.as_deref() == Some(job_id.as_str()) {
            *active = None;
        }
    });
}

fn spawn_post_install_health_verifier(
    updater: Arc<Mutex<Updater>>,
    brainstem_health: Option<Arc<SystemHealthCheck>>,
    job: crate::Job,
) {
    let is_non_brainstem_component = job.manifest.artifact_type == ArtifactType::ComponentRelease
        && job.manifest.component.as_deref() != Some("brainstem");
    if !is_non_brainstem_component && brainstem_health.is_none() {
        return;
    }
    tokio::spawn(async move {
        let timeout_ms = job.manifest.rollback_policy.health_timeout_ms;
        let poll_interval = Duration::from_millis(200);
        if is_non_brainstem_component {
            let comp = job.manifest.component.as_deref().unwrap_or("");
            if let Some(ref url) = job.manifest.health_url {
                let comp_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    comp,
                    Some(&job.manifest.version),
                ));
                let rollback_ver = (job.last_known_good_version != "0.0.0")
                    .then_some(job.last_known_good_version.as_str());
                let rollback_checker = Arc::new(ComponentHttpHealthCheck::for_component(
                    url.clone(),
                    comp,
                    rollback_ver,
                ));
                let _ = crate::cloud::run_unlocked_health_and_rollback(
                    &updater,
                    comp_checker,
                    Some(rollback_checker),
                    None,
                    &job.job_id,
                    timeout_ms,
                    poll_interval,
                )
                .await;
            } else {
                let guard = updater.lock().await;
                let _ = guard.complete_component_without_health_url(&job.job_id);
            }
        } else if let Some(checker) = brainstem_health {
            let _ = crate::cloud::run_unlocked_health_and_rollback(
                &updater,
                checker,
                None,
                None,
                &job.job_id,
                timeout_ms,
                poll_interval,
            )
            .await;
        }
    });
}

async fn check_health(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
) -> Response {
    if role != CallerRole::Admin {
        return error_response(StatusCode::FORBIDDEN, "ota_admin_required".into());
    }
    let Some(checker) = state.health else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "health_check_not_configured".into(),
        );
    };
    let updater = state.updater.lock().await;
    if let Err(error) = verify_job(&updater, &job_id) {
        return error.into_response();
    }
    match updater.check_health(checker.as_ref()) {
        Ok(job) => (StatusCode::OK, Json(job)).into_response(),
        Err(error) => error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
    }
}

async fn rollback(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
) -> Response {
    if role != CallerRole::Admin {
        return error_response(StatusCode::FORBIDDEN, "ota_admin_required".into());
    }
    let Some(checker) = state.health else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "health_check_not_configured".into(),
        );
    };
    let updater = state.updater.lock().await;
    if let Err(error) = verify_job(&updater, &job_id) {
        return error.into_response();
    }
    match updater.rollback(checker.as_ref()) {
        Ok(job) => (StatusCode::OK, Json(job)).into_response(),
        Err(error) => error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
    }
}

async fn cancel(
    State(state): State<ApiState>,
    Extension(role): Extension<CallerRole>,
    Path(job_id): Path<String>,
) -> Response {
    let updater = state.updater.lock().await;
    if let Err(error) = verify_job_access(&updater, &job_id, role) {
        return error.into_response();
    }
    match updater.cancel() {
        Ok(job) => (StatusCode::OK, Json(job)).into_response(),
        Err(error) => error_response(StatusCode::CONFLICT, error.to_string()),
    }
}

fn verify_job_access(
    updater: &Updater,
    expected: &str,
    role: CallerRole,
) -> Result<crate::Job, ApiError> {
    match updater.job() {
        Ok(Some(job)) if job.job_id == expected => {
            if role == CallerRole::LanSigned && job.origin != crate::JobOrigin::Lan {
                return Err(ApiError {
                    status: StatusCode::FORBIDDEN,
                    message: "ota_lan_job_origin_forbidden".into(),
                });
            }
            Ok(job)
        }
        Ok(Some(_)) => Err(ApiError {
            status: StatusCode::NOT_FOUND,
            message: "ota_job_id_mismatch".into(),
        }),
        Ok(None) => Err(ApiError {
            status: StatusCode::NOT_FOUND,
            message: "ota_job_missing".into(),
        }),
        Err(error) => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }),
    }
}

fn verify_job(updater: &Updater, expected: &str) -> Result<(), ApiError> {
    verify_job_access(updater, expected, CallerRole::Admin).map(|_| ())
}

fn eq_bytes_ct(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn authorize(headers: &HeaderMap, state: &ApiState) -> Result<CallerRole, ApiError> {
    if let Some(expected) = &state.token {
        let expected_header = format!("Bearer {expected}");
        let actual = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        if actual.is_some_and(|val| eq_bytes_ct(val.as_bytes(), expected_header.as_bytes())) {
            return Ok(CallerRole::Admin);
        }
        if state.lan_signed_only {
            return Ok(CallerRole::LanSigned);
        }
        return Err(ApiError {
            status: StatusCode::UNAUTHORIZED,
            message: "ota_authorization_required".into(),
        });
    }
    if state.lan_signed_only {
        Ok(CallerRole::LanSigned)
    } else {
        Ok(CallerRole::Admin)
    }
}

fn error_response(status: StatusCode, message: String) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DEFAULT_KEEP_HISTORY, DEFAULT_MIN_VBUS_V, DEFAULT_OTA_UNIT, Manifest, RollbackPolicy,
        ServiceRestarter, UpdaterConfig,
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey, pkcs8::EncodePublicKey};
    use std::{
        collections::BTreeMap,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct NoopRestarter;
    impl ServiceRestarter for NoopRestarter {
        fn restart(&self, _unit: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    fn sign_manifest(manifest: &Manifest, key: &SigningKey) -> ManifestEnvelope {
        let payload = serde_json::to_vec(manifest).unwrap();
        ManifestEnvelope {
            payload: URL_SAFE_NO_PAD.encode(&payload),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).to_bytes()),
        }
    }

    fn make_test_updater(dir: &std::path::Path, key: &SigningKey) -> Arc<Mutex<Updater>> {
        let key_path = dir.join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let cfg = UpdaterConfig {
            root: dir.join("state"),
            device_id: "d-auth".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.3".into(),
            current_version: "0.0.3".into(),
            battery_percent: 100,
            online: true,
            task_running: false,
            boot_id_path: dir.join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(dir.join("components")),
            keep_history: DEFAULT_KEEP_HISTORY,
            require_can_read_only: false,
            min_vbus_v: DEFAULT_MIN_VBUS_V,
            ota_unit: DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        Arc::new(Mutex::new(
            Updater::with_restarter(cfg, Arc::new(NoopRestarter)).unwrap(),
        ))
    }

    fn make_manifest(
        channel: &str,
        artifact_type: ArtifactType,
        component: Option<&str>,
        version: &str,
        sequence: u64,
        bytes: &[u8],
    ) -> Manifest {
        let now = test_now_ms();
        Manifest {
            manifest_version: 1,
            release_id: format!("rel-{channel}-{version}-{sequence}"),
            channel: channel.into(),
            sequence,
            version: version.into(),
            issued_at_ms: now - 5_000,
            expires_at_ms: now + 3_600_000,
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            minimum_bootloader_version: "1.0.0".into(),
            minimum_brainstem_version: "0.0.1".into(),
            minimum_battery_percent: 20,
            min_app_version: None,
            artifact_url:
                "https://api.dosorobotics.com/ota/v1/public/firmware/download?release_id=test"
                    .into(),
            artifact_size_bytes: bytes.len() as u64,
            artifact_sha256: Manifest::artifact_hash(bytes),
            key_id: "prod-1".into(),
            rollback_policy: RollbackPolicy {
                mode: "automatic".into(),
                health_timeout_ms: 5_000,
            },
            artifact_type,
            policy_slot: None,
            shadow_frames: None,
            activate: None,
            component: component.map(str::to_string),
            systemd_unit: None,
            health_url: None,
            requires: BTreeMap::new(),
            bundle_items: Vec::new(),
            delta: None,
        }
    }

    #[tokio::test]
    async fn auth_middleware_rejects_unauthenticated_post_before_json_or_media_extractors() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[55; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let app = build_router(updater, Some("ota-secret-tok".into()), None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        // Empty JSON `{}` without Bearer must return 401 (not 422 missing field)!
        let r_json = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r_json.status(), StatusCode::UNAUTHORIZED);

        // Missing Content-Type without Bearer must return 401 (not 415 Unsupported Media Type)!
        let r_raw = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .body("not-json")
            .send()
            .await
            .unwrap();
        assert_eq!(r_raw.status(), StatusCode::UNAUTHORIZED);

        // Authorized GET /v1/ota/status succeeds with 200.
        let r_ok = client
            .get(format!("http://{addr}/v1/ota/status"))
            .bearer_auth("ota-secret-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::OK);

        srv.abort();
    }

    #[tokio::test]
    async fn lan_signed_only_blocks_forged_qa_admin_hardware_ssrf_and_tampered_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[77; 32]);
        let attacker_key = SigningKey::from_bytes(&[99; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let app = build_router_with_options(
            updater,
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let payload_bytes = b"valid-stable-payload";

        // 1. Unauthenticated GET /v1/ota/status succeeds and advertises lanDirectOta=true.
        let status_resp = client
            .get(format!("http://{addr}/v1/ota/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(status_resp.status(), StatusCode::OK);
        let status_json: serde_json::Value = status_resp.json().await.unwrap();
        assert_eq!(status_json["lanDirectOta"], true);

        // 2. Forged signature (signed with attacker key) is rejected with 422.
        let forged_manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            10,
            payload_bytes,
        );
        let r_forged = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&forged_manifest, &attacker_key),
                "idempotencyKey": "k-forged"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_forged.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 3. Non-stable (`qa`) manifest signed by valid key is rejected with 403 on LAN.
        let qa_manifest = make_manifest(
            "qa",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            10,
            payload_bytes,
        );
        let r_qa = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&qa_manifest, &key),
                "idempotencyKey": "k-qa"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_qa.status(), StatusCode::FORBIDDEN);

        // 4. Admin-only hardware firmware (`fw-esp32`, `fw-bms`, `ota`) rejected with 403 on LAN.
        for comp in ["fw-esp32", "fw-bms", "ota"] {
            let hw_manifest = make_manifest(
                "stable",
                ArtifactType::ComponentRelease,
                Some(comp),
                "1.0.0",
                11,
                payload_bytes,
            );
            let r_hw = client
                .post(format!("http://{addr}/v1/ota/jobs"))
                .json(&json!({
                    "manifest": sign_manifest(&hw_manifest, &key),
                    "idempotencyKey": format!("k-{comp}")
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(r_hw.status(), StatusCode::FORBIDDEN, "component={comp}");
        }

        // 5. Valid signed `stable` release is accepted without Bearer token.
        let stable_manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            12,
            payload_bytes,
        );
        let r_ok = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&stable_manifest, &key),
                "idempotencyKey": "k-stable-1"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), StatusCode::ACCEPTED);
        let job_json: serde_json::Value = r_ok.json().await.unwrap();
        let job_id = job_json["jobId"].as_str().unwrap().to_string();

        // 6. SSRF defense: unauthenticated LAN caller CANNOT call /download or /rollback or /health.
        for admin_path in ["download", "rollback", "health"] {
            let r = client
                .post(format!("http://{addr}/v1/ota/jobs/{job_id}/{admin_path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "path={admin_path}");
        }

        // 7. Oversized upload is rejected with 413 Payload Too Large and cleans up `.part`.
        let r_big = client
            .put(format!("http://{addr}/v1/ota/jobs/{job_id}/upload"))
            .body(vec![b'X'; payload_bytes.len() + 10])
            .send()
            .await
            .unwrap();
        assert_eq!(r_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            !dir.path()
                .join("state/staging")
                .join(format!("{job_id}.upload.part"))
                .exists()
        );

        // 8. Tampered upload (same length, wrong SHA-256) is rejected with 422 and cleans up `.part`.
        let r_tampered = client
            .put(format!("http://{addr}/v1/ota/jobs/{job_id}/upload"))
            .body(b"TAMPERED-bad-payload".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r_tampered.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            !dir.path()
                .join("state/staging")
                .join(format!("{job_id}.upload.part"))
                .exists()
        );

        // 9. Exact matching payload upload succeeds and transitions job to `verifying`.
        let r_upload = client
            .put(format!("http://{addr}/v1/ota/jobs/{job_id}/upload"))
            .body(payload_bytes.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r_upload.status(), StatusCode::OK);
        let uploaded_job: serde_json::Value = r_upload.json().await.unwrap();
        assert_eq!(uploaded_job["phase"], "verifying");
        assert_eq!(uploaded_job["downloadedBytes"], payload_bytes.len() as u64);

        // 10. Verified staged artifact exists on disk with exact bytes.
        let staged = dir
            .path()
            .join("state/staging")
            .join(format!("{job_id}.artifact"));
        assert_eq!(std::fs::read(staged).unwrap(), payload_bytes);

        srv.abort();
    }

    #[tokio::test]
    async fn status_reports_live_safety_and_waiting_safe_window_auto_resumes_offline() {
        use crate::{SafetyPreCheck, SafetyStatus};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct FlipSafety(Arc<AtomicBool>);
        impl SafetyPreCheck for FlipSafety {
            fn query_safety(&self) -> anyhow::Result<SafetyStatus> {
                let motors_on = self.0.load(Ordering::SeqCst);
                Ok(SafetyStatus {
                    motor_output_enabled: motors_on,
                    cms_state: Some(if motors_on { "standing" } else { "grounded" }.into()),
                    vbus_min_v: Some(52.4),
                    battery_percent: Some(86),
                    low_voltage_lockout: None,
                    battery_alert: None,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[88; 32]);
        let motors_on = Arc::new(AtomicBool::new(true));
        let updater = make_test_updater(dir.path(), &key);
        updater
            .lock()
            .await
            .set_safety_check(Some(Arc::new(FlipSafety(motors_on.clone()))));

        let app = build_router_with_options(
            updater,
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                safe_window_poll_interval: Duration::from_millis(40),
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Live /v1/ota/status reports safety.ready=false while motors enabled.
        let s1: serde_json::Value = client
            .get(format!("http://{addr}/v1/ota/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(s1["safety"]["ready"], false);
        assert_eq!(s1["safety"]["reason"], "motor_output_enabled");
        assert_eq!(s1["safety"]["cmsState"], "standing");

        // 2. Schedule + upload a valid component tar.gz (non-brainstem, no restart needed) or brainstem.
        // Build a valid minimal brainstem tar.gz so install_async extracts and transitions to Rebooting.
        let src_dir = dir.path().join("pkg-src");
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        let bin_bytes = b"#!/bin/sh\necho ok\n";
        std::fs::write(src_dir.join("bin/doso-brainstem"), bin_bytes).unwrap();
        let sha_bin = Manifest::artifact_hash(bin_bytes);
        std::fs::write(
            src_dir.join("SHA256SUMS"),
            format!("{sha_bin}  bin/doso-brainstem\n"),
        )
        .unwrap();
        let tar_path = dir.path().join("brainstem-0.0.4.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&src_dir)
            .args(["bin/doso-brainstem", "SHA256SUMS"])
            .status()
            .unwrap();
        assert!(status.success());
        let tar_bytes = std::fs::read(&tar_path).unwrap();

        let manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            20,
            &tar_bytes,
        );
        let job: serde_json::Value = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&manifest, &key),
                "idempotencyKey": "k-safe-window"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let job_id = job["jobId"].as_str().unwrap();

        let up = client
            .put(format!("http://{addr}/v1/ota/jobs/{job_id}/upload"))
            .body(tar_bytes)
            .send()
            .await
            .unwrap();
        assert_eq!(up.status(), StatusCode::OK);

        // 3. Calling /install while motors are ON parks cleanly in `waiting_safe_window`.
        let inst: serde_json::Value = client
            .post(format!("http://{addr}/v1/ota/jobs/{job_id}/install"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inst["phase"], "waiting_safe_window");

        // 4. Flip motors OFF + grounded -> background safe-window watcher automatically resumes install!
        motors_on.store(false, Ordering::SeqCst);
        let mut advanced = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let st: serde_json::Value = client
                .get(format!("http://{addr}/v1/ota/status"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(st["safety"]["ready"], true);
            if st["job"]["phase"] == "rebooting" {
                advanced = true;
                break;
            }
        }
        assert!(
            advanced,
            "waiting_safe_window job should auto-resume once robot is grounded and motors disabled"
        );

        srv.abort();
    }

    #[tokio::test]
    async fn lan_signed_cannot_cancel_upload_or_install_cloud_job_but_admin_can() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[91; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let payload_bytes = b"cloud-job-payload";
        let manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            30,
            payload_bytes,
        );
        // Schedule a Cloud-origin job directly (as cloud polling does).
        let cloud_job = updater
            .lock()
            .await
            .schedule_with_id_and_origin(
                &sign_manifest(&manifest, &key),
                "k-cloud-iso",
                Some("job-cloud-iso".into()),
                crate::JobOrigin::Cloud,
            )
            .unwrap();
        assert_eq!(cloud_job.origin, crate::JobOrigin::Cloud);

        let app = build_router_with_options(
            updater.clone(),
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // Unauthenticated LanSigned caller gets 403 Forbidden on /upload, /install, and /cancel for Cloud jobs!
        let r_up = client
            .put(format!("http://{addr}/v1/ota/jobs/job-cloud-iso/upload"))
            .body(payload_bytes.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r_up.status(), StatusCode::FORBIDDEN);

        let r_inst = client
            .post(format!("http://{addr}/v1/ota/jobs/job-cloud-iso/install"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_inst.status(), StatusCode::FORBIDDEN);

        let r_cancel = client
            .post(format!("http://{addr}/v1/ota/jobs/job-cloud-iso/cancel"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_cancel.status(), StatusCode::FORBIDDEN);

        // Cloud job must still be intact in Scheduled phase.
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Scheduled
        );

        // Admin (Bearer token) CAN cancel the Cloud job.
        let r_admin_cancel = client
            .post(format!("http://{addr}/v1/ota/jobs/job-cloud-iso/cancel"))
            .bearer_auth("admin-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(r_admin_cancel.status(), StatusCode::OK);
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Cancelled
        );

        // Now schedule a LAN-origin job via LanSigned caller -> tagged origin="lan", LanSigned CAN cancel it!
        let lan_manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.5",
            31,
            payload_bytes,
        );
        let r_lan_start = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&lan_manifest, &key),
                "idempotencyKey": "k-lan-iso"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan_start.status(), StatusCode::ACCEPTED);
        let lan_job: serde_json::Value = r_lan_start.json().await.unwrap();
        assert_eq!(lan_job["origin"], "lan");
        let lan_job_id = lan_job["jobId"].as_str().unwrap();

        let r_lan_cancel = client
            .post(format!("http://{addr}/v1/ota/jobs/{lan_job_id}/cancel"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan_cancel.status(), StatusCode::OK);
        assert_eq!(
            updater.lock().await.job().unwrap().unwrap().phase,
            JobPhase::Cancelled
        );

        srv.abort();
    }

    #[tokio::test]
    async fn waiting_safe_window_rearms_after_daemon_restart_and_gates_vbus_idempotently() {
        use crate::{SafetyPreCheck, SafetyStatus};
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        struct DynamicSafety {
            motors_on: Arc<AtomicBool>,
            vbus_dv: Arc<AtomicU32>, // decivolts, e.g. 400 = 40.0V, 515 = 51.5V
        }
        impl SafetyPreCheck for DynamicSafety {
            fn query_safety(&self) -> anyhow::Result<SafetyStatus> {
                let motors_on = self.motors_on.load(Ordering::SeqCst);
                let vbus = self.vbus_dv.load(Ordering::SeqCst) as f32 / 10.0;
                Ok(SafetyStatus {
                    motor_output_enabled: motors_on,
                    cms_state: Some(if motors_on { "standing" } else { "grounded" }.into()),
                    vbus_min_v: Some(vbus),
                    battery_percent: Some(80),
                    low_voltage_lockout: None,
                    battery_alert: None,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[95; 32]);
        let motors_on = Arc::new(AtomicBool::new(false));
        let vbus_dv = Arc::new(AtomicU32::new(400)); // 40.0V < 44.0V default min_vbus_v

        let src_dir = dir.path().join("pkg-src-rearm");
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        let bin_bytes = b"#!/bin/sh\necho rearm-ok\n";
        std::fs::write(src_dir.join("bin/doso-brainstem"), bin_bytes).unwrap();
        let sha_bin = Manifest::artifact_hash(bin_bytes);
        std::fs::write(
            src_dir.join("SHA256SUMS"),
            format!("{sha_bin}  bin/doso-brainstem\n"),
        )
        .unwrap();
        let tar_path = dir.path().join("brainstem-0.0.5.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&src_dir)
            .args(["bin/doso-brainstem", "SHA256SUMS"])
            .status()
            .unwrap();
        assert!(status.success());
        let tar_bytes = std::fs::read(&tar_path).unwrap();

        let manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.5",
            25,
            &tar_bytes,
        );

        // Simulate initial daemon parking a LAN job in WaitingSafeWindow due to low voltage,
        // then exiting (dropping its background waiter).
        let job_id = {
            let updater1 = make_test_updater(dir.path(), &key);
            updater1
                .lock()
                .await
                .set_safety_check(Some(Arc::new(DynamicSafety {
                    motors_on: motors_on.clone(),
                    vbus_dv: vbus_dv.clone(),
                })));
            let guard = updater1.lock().await;
            let scheduled = guard
                .schedule_lan_signed(&sign_manifest(&manifest, &key), "k-rearm")
                .unwrap();
            let target = guard.prepare_local_upload(&scheduled.job_id, None).unwrap();
            std::fs::write(&target.part_path, &tar_bytes).unwrap();
            guard
                .commit_local_upload(
                    &scheduled.job_id,
                    None,
                    &target.part_path,
                    tar_bytes.len() as u64,
                    &Manifest::artifact_hash(&tar_bytes),
                )
                .unwrap();
            let parked = guard.install_async().await.unwrap();
            assert_eq!(parked.phase, JobPhase::WaitingSafeWindow);
            let seq_after_park = parked.progress_sequence;
            // Re-evaluating with the same unsafe reason must NOT churn progress_sequence.
            let parked_again = guard.install_async().await.unwrap();
            assert_eq!(parked_again.progress_sequence, seq_after_park);
            scheduled.job_id
        };

        // Restart daemon with a fresh Updater + Router (no manual POST /install called!).
        let updater2 = make_test_updater(dir.path(), &key);
        updater2
            .lock()
            .await
            .set_safety_check(Some(Arc::new(DynamicSafety {
                motors_on: motors_on.clone(),
                vbus_dv: vbus_dv.clone(),
            })));
        let app = build_router_with_options(
            updater2.clone(),
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                safe_window_poll_interval: Duration::from_millis(30),
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // While vbus is still 40.0V, waiter must keep job parked without bumping progressSequence.
        let seq_before = updater2
            .lock()
            .await
            .job()
            .unwrap()
            .unwrap()
            .progress_sequence;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let still_parked = updater2.lock().await.job().unwrap().unwrap();
        assert_eq!(still_parked.phase, JobPhase::WaitingSafeWindow);
        assert_eq!(still_parked.progress_sequence, seq_before);

        // Raise vbus to 51.5V -> re-armed waiter automatically resumes without any /install call!
        vbus_dv.store(515, Ordering::SeqCst);
        let mut resumed = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let st: serde_json::Value = client
                .get(format!("http://{addr}/v1/ota/status"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if st["job"]["phase"] == "rebooting" {
                resumed = true;
                break;
            }
        }
        assert!(
            resumed,
            "persisted WaitingSafeWindow LAN job must auto-resume after daemon restart once vbus recovers"
        );

        // Calling POST /install after watcher already transitioned to rebooting is race-free (202)!
        let r_race = client
            .post(format!("http://{addr}/v1/ota/jobs/{job_id}/install"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_race.status(), StatusCode::ACCEPTED);
        let race_body: serde_json::Value = r_race.json().await.unwrap();
        assert_eq!(race_body["phase"], "rebooting");

        srv.abort();
    }

    #[tokio::test]
    async fn hardware_status_route_respects_lan_signed_and_token_auth() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[97; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1) lan_signed_only=true: read-only LAN clients can fetch /v1/hardware/status without Bearer token.
        let app_lan = build_router_with_options(
            updater.clone(),
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
        );
        let listener_lan = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_lan = listener_lan.local_addr().unwrap();
        let srv_lan = tokio::spawn(async move {
            let _ = axum::serve(listener_lan, app_lan).await;
        });

        let r_lan = client
            .get(format!("http://{addr_lan}/v1/hardware/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan.status(), StatusCode::OK);
        assert_eq!(
            r_lan
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let body: serde_json::Value = r_lan.json().await.unwrap();
        assert!(body["observedAtMs"].as_u64().is_some());
        assert!(body["motors"].is_object());
        assert!(body["voice"].is_object());
        assert!(body["camera"].is_object());
        assert!(body["lidar"].is_object());
        assert!(body["imu"].is_object());
        srv_lan.abort();

        // 2) lan_signed_only=false with token: unauthenticated request gets 401; Bearer token gets 200.
        let app_tok = build_router_with_options(
            updater,
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: false,
                ..ServerOptions::default()
            },
        );
        let listener_tok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_tok = listener_tok.local_addr().unwrap();
        let srv_tok = tokio::spawn(async move {
            let _ = axum::serve(listener_tok, app_tok).await;
        });

        let r_unauth = client
            .get(format!("http://{addr_tok}/v1/hardware/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);

        let r_auth = client
            .get(format!("http://{addr_tok}/v1/hardware/status"))
            .bearer_auth("admin-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(r_auth.status(), StatusCode::OK);
        srv_tok.abort();
    }

    struct StaticDualNicNmcli;

    impl NmcliRunner for StaticDualNicNmcli {
        fn run(&self, args: &[&str]) -> std::io::Result<crate::CmdOutput> {
            let ok = |stdout: &str| {
                Ok(crate::CmdOutput {
                    success: true,
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                })
            };
            if args.starts_with(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"]) {
                return ok("wlan0:wifi:connected:Office-5G\nwlan1:wifi:connected:DOSO-Hotspot\n");
            }
            if args.starts_with(&["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"]) {
                return ok("Office-5G:802-11-wireless:wlan0\nDOSO-Hotspot:802-11-wireless:wlan1\n");
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "Office-5G",
            ]) {
                return ok("Office-5G\ninfrastructure\nauto\n\n");
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                return ok("DOSO-Dog3\nap\nshared\n192.168.50.1/24\n");
            }
            if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan0"]) {
                return ok("192.168.66.13/24\n");
            }
            if args.contains(&"wifi") && args.contains(&"list") {
                return ok("*:Office-5G:86:WPA2:5180 MHz\n :Guest-2G:54:WPA2:2412 MHz\n");
            }
            if args.contains(&"connect") || args.contains(&"rescan") {
                return ok("Device 'wlan0' successfully activated.\n");
            }
            ok("")
        }
    }

    #[tokio::test]
    async fn wifi_routes_respect_lan_and_token_auth_and_protect_hotspot() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[98; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let app_lan = build_router_with_wifi_runner(
            updater.clone(),
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
            Arc::new(StaticDualNicNmcli),
        );
        let listener_lan = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_lan = listener_lan.local_addr().unwrap();
        let srv_lan = tokio::spawn(async move {
            let _ = axum::serve(listener_lan, app_lan).await;
        });

        let st: serde_json::Value = client
            .get(format!("http://{addr_lan}/v1/wifi/status"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["mode"], "dual");
        assert_eq!(st["hotspotInterface"], "wlan1");
        assert_eq!(st["clientInterface"], "wlan0");
        assert_eq!(st["ssid"], "Office-5G");

        let scan: serde_json::Value = client
            .get(format!("http://{addr_lan}/v1/wifi/scan"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(scan["mode"], "dual");
        assert_eq!(scan["networks"].as_array().unwrap().len(), 2);

        let conn_res = client
            .post(format!("http://{addr_lan}/v1/wifi/connect"))
            .json(&json!({ "ssid": "Guest-2G", "password": "secret-pass" }))
            .send()
            .await
            .unwrap();
        assert_eq!(conn_res.status(), StatusCode::OK);
        let conn_body: serde_json::Value = conn_res.json().await.unwrap();
        assert_eq!(conn_body["ok"], true);

        // Attempting to forget the robot's own hotspot must be forbidden (403).
        let forget_hs = client
            .post(format!("http://{addr_lan}/v1/wifi/forget"))
            .json(&json!({ "ssid": "DOSO-Dog3" }))
            .send()
            .await
            .unwrap();
        assert_eq!(forget_hs.status(), StatusCode::FORBIDDEN);
        srv_lan.abort();

        // When lan_signed_only=false with token set, unauthenticated Wi-Fi calls get 401.
        let app_tok = build_router_with_wifi_runner(
            updater,
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: false,
                ..ServerOptions::default()
            },
            Arc::new(StaticDualNicNmcli),
        );
        let listener_tok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_tok = listener_tok.local_addr().unwrap();
        let srv_tok = tokio::spawn(async move {
            let _ = axum::serve(listener_tok, app_tok).await;
        });
        let r_unauth = client
            .get(format!("http://{addr_tok}/v1/wifi/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);
        srv_tok.abort();
    }

    #[tokio::test]
    async fn lan_auto_verify_transitions_to_health_checking_and_auto_rolls_back_on_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingRestarter(Arc<AtomicUsize>);
        impl crate::ServiceRestarter for CountingRestarter {
            fn restart(&self, _unit: &str) -> anyhow::Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[97; 32]);
        let restarts = Arc::new(AtomicUsize::new(0));
        let restarts_srv = restarts.clone();

        // Mock brainstem :5054/health:
        // - restart 0 (pre-upgrade): healthy v0.0.3 grounded
        // - restart 1 (bad v0.0.4): HTTP 503 unhealthy -> forces rollback!
        // - restart 2 (rolled back v0.0.3): healthy v0.0.3 grounded -> completes RolledBack!
        let health_app = Router::new().route(
            "/health",
            get(move || {
                let n = restarts_srv.load(Ordering::SeqCst);
                async move {
                    if n == 1 {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({
                                "ok": false,
                                "brainstem_ready": false,
                                "motor_output_enabled": false,
                                "cms_state": "grounded"
                            })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "ok": true,
                                "boot_id": format!("boot-{n}"),
                                "version": "0.0.3",
                                "release_id": "rel-0.0.3",
                                "brainstem_ready": true,
                                "strategy_ready": true,
                                "can_read_only": false,
                                "motor_output_enabled": false,
                                "cms_state": "grounded",
                                "vbus_min_v": 48.2,
                                "battery_percent": 90
                            })),
                        )
                    }
                }
            }),
        );
        let h_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let h_addr = h_listener.local_addr().unwrap();
        let h_srv = tokio::spawn(async move {
            let _ = axum::serve(h_listener, health_app).await;
        });

        let key_path = dir.path().join("pub.pem");
        std::fs::write(
            &key_path,
            key.verifying_key()
                .to_public_key_pem(Default::default())
                .unwrap(),
        )
        .unwrap();
        let components_root = dir.path().join("components");
        let v3_dir = components_root.join("brainstem/releases/0.0.3");
        std::fs::create_dir_all(v3_dir.join("bin")).unwrap();
        std::fs::write(v3_dir.join("bin/doso-brainstem"), b"#!/bin/sh\necho v3\n").unwrap();
        let current_link = components_root.join("brainstem/current");
        let lkg_link = components_root.join("brainstem/last-known-good");
        crate::atomic_swap_link(&current_link, &v3_dir).unwrap();
        crate::atomic_swap_link(&lkg_link, &v3_dir).unwrap();

        let cfg = crate::UpdaterConfig {
            root: dir.path().join("state"),
            device_id: "dev-lan-rb".into(),
            model: "THUNDER 01".into(),
            hardware_revision: "rdk-s100p".into(),
            bootloader_version: "1.0.0".into(),
            brainstem_version: "0.0.3".into(),
            current_version: "0.0.3".into(),
            battery_percent: 90,
            online: true,
            task_running: false,
            boot_id_path: dir.path().join("boot_id"),
            verify_key_path: key_path,
            brainstem_unit: "doso-brainstem.service".into(),
            staging_dir: None,
            releases_dir: None,
            current_link: None,
            last_good_link: None,
            components_root: Some(components_root),
            keep_history: 3,
            require_can_read_only: false,
            min_vbus_v: crate::DEFAULT_MIN_VBUS_V,
            ota_unit: crate::DEFAULT_OTA_UNIT.into(),
            policy_admin_url: None,
            policy_admin_token: None,
            allow_insecure_http_loopback: true,
        };
        let health_checker = SystemHealthCheck::simple_http(format!("http://{h_addr}/health"));
        let updater = Updater::with_restarter(cfg, Arc::new(CountingRestarter(restarts.clone())))
            .unwrap()
            .with_safety_check(Arc::new(health_checker.clone()))
            .with_health_check(Arc::new(health_checker.clone()));
        let updater = Arc::new(Mutex::new(updater));

        let app = build_router_with_options(
            updater.clone(),
            Some("admin-tok".into()),
            Some(Arc::new(health_checker)),
            ServerOptions {
                lan_signed_only: true,
                safe_window_poll_interval: Duration::from_millis(20),
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Build valid minimal brainstem v0.0.4 tar.gz.
        let src_dir = dir.path().join("src-v4");
        std::fs::create_dir_all(src_dir.join("bin")).unwrap();
        let bin_bytes = b"#!/bin/sh\necho bad-v4\n";
        std::fs::write(src_dir.join("bin/doso-brainstem"), bin_bytes).unwrap();
        let tar_path = dir.path().join("brainstem-0.0.4.tar.gz");
        assert!(
            std::process::Command::new("tar")
                .args(["-czf"])
                .arg(&tar_path)
                .args(["-C"])
                .arg(&src_dir)
                .arg("bin/doso-brainstem")
                .status()
                .unwrap()
                .success()
        );
        let tar_bytes = std::fs::read(&tar_path).unwrap();

        let mut manifest = make_manifest(
            "stable",
            ArtifactType::BrainstemRelease,
            None,
            "0.0.4",
            40,
            &tar_bytes,
        );
        manifest.rollback_policy.health_timeout_ms = 350;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let job: serde_json::Value = client
            .post(format!("http://{addr}/v1/ota/jobs"))
            .json(&json!({
                "manifest": sign_manifest(&manifest, &key),
                "idempotencyKey": "k-lan-rb"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let job_id = job["jobId"].as_str().unwrap();

        assert_eq!(
            client
                .put(format!("http://{addr}/v1/ota/jobs/{job_id}/upload"))
                .body(tar_bytes)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let inst: serde_json::Value = client
            .post(format!("http://{addr}/v1/ota/jobs/{job_id}/install"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inst["phase"], "rebooting");

        let mut saw_health_checking = false;
        let mut rolled_back = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let st: serde_json::Value = client
                .get(format!("http://{addr}/v1/ota/status"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let phase = st["job"]["phase"].as_str().unwrap_or("");
            if phase == "health_checking" {
                saw_health_checking = true;
            }
            if phase == "rolled_back" {
                rolled_back = true;
                break;
            }
        }
        assert!(
            rolled_back,
            "LAN auto-verify must automatically roll back on post-upgrade health failure"
        );
        assert!(
            saw_health_checking || restarts.load(Ordering::SeqCst) >= 2,
            "must transition through health_checking and perform rollback restart"
        );
        assert_eq!(crate::read_link_target(&current_link).unwrap(), v3_dir);
        assert_eq!(restarts.load(Ordering::SeqCst), 2);

        srv.abort();
        h_srv.abort();
    }

    #[tokio::test]
    async fn status_endpoint_and_inspect_expose_board_profile_and_system_slot() {
        let dir = tempfile::tempdir().unwrap();
        let key = SigningKey::from_bytes(&[88; 32]);
        let updater = make_test_updater(dir.path(), &key);
        {
            let mut guard = updater.lock().await;
            let mut rk = crate::BoardProfile::rk3588();
            rk.system_slot_backend = crate::SystemSlotBackendKind::Rauc;
            rk.compatible_hardware_revisions = vec![
                "rk3588".into(),
                "rk3588-evt".into(),
                "arm64-universal".into(),
            ];
            guard.set_board_profile(rk);
            let inspect = serde_json::to_value(guard.inspect_output()).unwrap();
            assert_eq!(inspect["deviceId"], "d-auth");
            assert_eq!(inspect["boardProfile"]["boardId"], "rk3588");
            assert_eq!(inspect["boardProfile"]["systemSlotBackend"], "rauc");
            assert_eq!(inspect["systemSlot"]["backend"], "rauc");
            assert_eq!(inspect["systemSlot"]["osAbSupported"], true);
        }

        let app = build_router(updater, Some("tok".into()), None);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let st: serde_json::Value = client
            .get(format!("http://{addr}/v1/ota/status"))
            .bearer_auth("tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st["boardProfile"]["boardId"], "rk3588");
        assert_eq!(st["boardProfile"]["soc"], "RK3588");
        assert_eq!(st["boardProfile"]["systemSlotBackend"], "rauc");
        assert_eq!(st["systemSlot"]["backend"], "rauc");
        assert_eq!(st["systemSlot"]["osAbSupported"], true);
        srv.abort();
    }

    struct TrackingHotspotNmcli {
        ssid: std::sync::Mutex<String>,
        psk: std::sync::Mutex<String>,
        reloaded: std::sync::atomic::AtomicUsize,
    }

    impl TrackingHotspotNmcli {
        fn new(initial_psk: &str) -> Self {
            Self {
                ssid: std::sync::Mutex::new("DOSO-K8M4X9".to_string()),
                psk: std::sync::Mutex::new(initial_psk.to_string()),
                reloaded: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl NmcliRunner for TrackingHotspotNmcli {
        fn run(&self, args: &[&str]) -> std::io::Result<crate::CmdOutput> {
            let ok = |stdout: &str| {
                Ok(crate::CmdOutput {
                    success: true,
                    stdout: stdout.to_string(),
                    stderr: String::new(),
                })
            };
            if args.starts_with(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"]) {
                return ok("wlan0:wifi:connected:Office-5G\nwlan1:wifi:connected:DOSO-Hotspot\n");
            }
            if args.starts_with(&["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"]) {
                return ok("Office-5G:802-11-wireless:wlan0\nDOSO-Hotspot:802-11-wireless:wlan1\n");
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "Office-5G",
            ]) {
                return ok("Office-5G\ninfrastructure\nauto\n\n");
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                let ssid = self.ssid.lock().unwrap().clone();
                return ok(&format!("{ssid}\nap\nshared\n192.168.50.1/24\n"));
            }
            if args.starts_with(&[
                "-g",
                "802-11-wireless.band,802-11-wireless.channel,802-11-wireless-security.key-mgmt,ipv4.addresses",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                return ok("a\n149\nwpa-psk\n192.168.50.1/24\n");
            }
            if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan1"]) {
                return ok("192.168.50.1/24\n");
            }
            if args.starts_with(&[
                "-s",
                "-g",
                "802-11-wireless-security.psk",
                "con",
                "show",
                "id",
                "DOSO-Hotspot",
            ]) {
                let psk = self.psk.lock().unwrap().clone();
                return ok(&format!("{psk}\n"));
            }
            if args.starts_with(&["con", "modify", "id", "DOSO-Hotspot"]) {
                if let Some(pos) = args
                    .iter()
                    .position(|a| *a == "802-11-wireless-security.psk")
                    && let Some(val) = args.get(pos + 1)
                {
                    *self.psk.lock().unwrap() = (*val).to_string();
                }
                if let Some(pos) = args.iter().position(|a| *a == "802-11-wireless.ssid")
                    && let Some(val) = args.get(pos + 1)
                {
                    *self.ssid.lock().unwrap() = (*val).to_string();
                }
                return ok("");
            }
            if args.starts_with(&["con", "up", "id", "DOSO-Hotspot"]) {
                self.reloaded
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return ok("Connection successfully activated\n");
            }
            ok("")
        }
    }

    #[tokio::test]
    async fn hotspot_routes_support_status_password_update_deferred_reload_and_auth() {
        let dir = tempfile::tempdir().unwrap();
        let identity_file = dir.path().join("hotspot-identity.env");
        let key = SigningKey::from_bytes(&[99; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let runner = Arc::new(TrackingHotspotNmcli::new(hotspot::DEFAULT_HOTSPOT_PASSWORD));

        let app_lan = build_router_with_wifi_and_hotspot(
            updater.clone(),
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
            runner.clone(),
            Some(identity_file.clone()),
            Duration::from_millis(25),
        );
        let listener_lan = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_lan = listener_lan.local_addr().unwrap();
        let srv_lan = tokio::spawn(async move {
            let _ = axum::serve(listener_lan, app_lan).await;
        });

        let st_resp = client
            .get(format!("http://{addr_lan}/v1/hotspot/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(st_resp.status(), StatusCode::OK);
        let st_text = st_resp.text().await.unwrap();
        assert!(!st_text.contains(hotspot::DEFAULT_HOTSPOT_PASSWORD));
        let st: serde_json::Value = serde_json::from_str(&st_text).unwrap();
        assert_eq!(st["available"], true);
        assert_eq!(st["active"], true);
        assert_eq!(st["ssid"], "DOSO-K8M4X9");
        assert_eq!(st["band"], "5G");
        assert_eq!(st["channel"], 149);
        assert_eq!(st["usingDefaultPassword"], true);

        // Short password rejected with 400.
        let bad_resp = client
            .post(format!("http://{addr_lan}/v1/hotspot/password"))
            .json(&json!({ "password": "short" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
        let bad_body: serde_json::Value = bad_resp.json().await.unwrap();
        assert_eq!(bad_body["errorCode"], "invalid_hotspot_password");

        // Valid password returns 200 immediately and triggers deferred reload shortly after.
        let upd_resp = client
            .post(format!("http://{addr_lan}/v1/hotspot/password"))
            .json(&json!({ "password": "MyNewDogPass26" }))
            .send()
            .await
            .unwrap();
        assert_eq!(upd_resp.status(), StatusCode::OK);
        let upd_body: serde_json::Value = upd_resp.json().await.unwrap();
        assert_eq!(upd_body["ok"], true);
        assert_eq!(upd_body["usingDefaultPassword"], false);
        assert_eq!(upd_body["identityPersisted"], true);
        assert_eq!(upd_body["reloadScheduled"], true);
        assert_eq!(upd_body["reloadDelayMs"], 25);

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(runner.reloaded.load(std::sync::atomic::Ordering::SeqCst), 1);
        let env_saved = std::fs::read_to_string(&identity_file).unwrap();
        assert!(env_saved.contains("DOSO_HOTSPOT_PSK=MyNewDogPass26\n"));

        // Reset back to default password.
        let reset_resp = client
            .post(format!("http://{addr_lan}/v1/hotspot/password"))
            .json(&json!({ "resetToDefault": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(reset_resp.status(), StatusCode::OK);
        let reset_body: serde_json::Value = reset_resp.json().await.unwrap();
        assert_eq!(reset_body["usingDefaultPassword"], true);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(runner.reloaded.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Invalid hotspot SSID rejected with 400.
        let bad_ssid = client
            .post(format!("http://{addr_lan}/v1/hotspot/ssid"))
            .json(&json!({ "ssid": "dosorobotics" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_ssid.status(), StatusCode::BAD_REQUEST);
        let bad_ssid_body: serde_json::Value = bad_ssid.json().await.unwrap();
        assert_eq!(bad_ssid_body["errorCode"], "invalid_hotspot_ssid");

        // Valid hotspot SSID rename updates identity env and schedules deferred AP reload.
        let rename_resp = client
            .post(format!("http://{addr_lan}/v1/hotspot/ssid"))
            .json(&json!({ "ssid": "doso-Field01" }))
            .send()
            .await
            .unwrap();
        assert_eq!(rename_resp.status(), StatusCode::OK);
        let rename_body: serde_json::Value = rename_resp.json().await.unwrap();
        assert_eq!(rename_body["ok"], true);
        assert_eq!(rename_body["ssid"], "DOSO-Field01");
        assert_eq!(rename_body["previousSsid"], "DOSO-K8M4X9");
        assert_eq!(rename_body["reloadScheduled"], true);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(runner.reloaded.load(std::sync::atomic::Ordering::SeqCst), 3);
        let env_after_rename = std::fs::read_to_string(&identity_file).unwrap();
        assert!(env_after_rename.contains("DOSO_HOTSPOT_SSID=DOSO-Field01\n"));
        srv_lan.abort();

        // Auth enforcement when lan_signed_only=false.
        let app_tok = build_router_with_wifi_and_hotspot(
            updater,
            Some("admin-tok".into()),
            None,
            ServerOptions {
                lan_signed_only: false,
                ..ServerOptions::default()
            },
            runner,
            Some(identity_file),
            Duration::from_millis(25),
        );
        let listener_tok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_tok = listener_tok.local_addr().unwrap();
        let srv_tok = tokio::spawn(async move {
            let _ = axum::serve(listener_tok, app_tok).await;
        });
        let r_unauth = client
            .get(format!("http://{addr_tok}/v1/hotspot/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), StatusCode::UNAUTHORIZED);
        let r_post_unauth = client
            .post(format!("http://{addr_tok}/v1/hotspot/password"))
            .json(&json!({ "password": "MyNewDogPass26" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_post_unauth.status(), StatusCode::UNAUTHORIZED);
        let r_ssid_unauth = client
            .post(format!("http://{addr_tok}/v1/hotspot/ssid"))
            .json(&json!({ "ssid": "DOSO-Field01" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ssid_unauth.status(), StatusCode::UNAUTHORIZED);
        srv_tok.abort();
    }

    #[tokio::test]
    async fn wifi_cache_and_keyfile_fast_path_coalesce_and_accelerate_status_queries() {
        let dir = tempfile::tempdir().unwrap();
        let identity_file = dir.path().join("hotspot-identity.env");
        let nm_dir = dir.path().join("system-connections");
        std::fs::create_dir_all(&nm_dir).unwrap();
        std::fs::write(
            nm_dir.join("DOSO-Hotspot.nmconnection"),
            "[connection]\nid=DOSO-Hotspot\ntype=wifi\n\n[wifi]\nmode=ap\nssid=DOSO-K8M4X9\nband=a\nchannel=149\n\n[wifi-security]\nkey-mgmt=wpa-psk\npsk=dosorobotics\n\n[ipv4]\nmethod=shared\naddress1=192.168.50.1/24\n",
        )
        .unwrap();
        for i in 0..9 {
            std::fs::write(
                nm_dir.join(format!("Lab-{i}.nmconnection")),
                format!(
                    "[connection]\nid=Lab-{i}\ntype=wifi\n\n[wifi]\nmode=infrastructure\nssid=Lab-{i}\n\n[ipv4]\nmethod=auto\n"
                ),
            )
            .unwrap();
        }

        // Baseline: simulated 10-profile nmcli-only cold path (15ms per fork, matching RDK S100P nmcli latency).
        struct SlowNmcliOnly {
            fork_delay: Duration,
            forks: std::sync::atomic::AtomicUsize,
        }
        impl NmcliRunner for SlowNmcliOnly {
            fn run(&self, args: &[&str]) -> std::io::Result<crate::CmdOutput> {
                self.forks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(self.fork_delay);
                let ok = |stdout: &str| {
                    Ok(crate::CmdOutput {
                        success: true,
                        stdout: stdout.to_string(),
                        stderr: String::new(),
                    })
                };
                if args.starts_with(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"])
                {
                    return ok("wlan0:wifi:connected:Lab-0\nwlan1:wifi:connected:DOSO-Hotspot\n");
                }
                if args.starts_with(&["-t", "-f", "NAME,TYPE,DEVICE", "con", "show"]) {
                    let mut rows = String::from("DOSO-Hotspot:802-11-wireless:wlan1\n");
                    for i in 0..9 {
                        rows.push_str(&format!("Lab-{i}:802-11-wireless:wlan0\n"));
                    }
                    return ok(&rows);
                }
                if args.contains(
                    &"802-11-wireless.ssid,802-11-wireless.mode,ipv4.method,ipv4.addresses",
                ) {
                    if args.last() == Some(&"DOSO-Hotspot") {
                        return ok("DOSO-K8M4X9\nap\nshared\n192.168.50.1/24\n");
                    }
                    return ok("Lab-0\ninfrastructure\nauto\n\n");
                }
                if args.contains(&"802-11-wireless.band,802-11-wireless.channel,802-11-wireless-security.key-mgmt,ipv4.addresses") {
                    return ok("a\n149\nwpa-psk\n192.168.50.1/24\n");
                }
                if args.starts_with(&["-s", "-g", "802-11-wireless-security.psk"]) {
                    return ok("dosorobotics\n");
                }
                if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan0"]) {
                    return ok("192.168.66.13/24\n");
                }
                if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan1"]) {
                    return ok("192.168.50.1/24\n");
                }
                if args.contains(&"wifi") && args.contains(&"list") {
                    return ok("*:Lab-0:84:WPA2\n");
                }
                ok("")
            }
        }

        // Optimized: same 15ms nmcli fork cost + keyfile fast-path + server WifiStateCache.
        struct FastKeyfileNmcli {
            dir: PathBuf,
            fork_delay: Duration,
            forks: std::sync::atomic::AtomicUsize,
        }
        impl NmcliRunner for FastKeyfileNmcli {
            fn run(&self, args: &[&str]) -> std::io::Result<crate::CmdOutput> {
                self.forks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(self.fork_delay);
                let ok = |stdout: &str| {
                    Ok(crate::CmdOutput {
                        success: true,
                        stdout: stdout.to_string(),
                        stderr: String::new(),
                    })
                };
                if args.starts_with(&["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "dev", "status"])
                {
                    return ok("wlan0:wifi:connected:Lab-0\nwlan1:wifi:connected:DOSO-Hotspot\n");
                }
                if args.starts_with(&["-g", "IP4.ADDRESS", "dev", "show", "wlan0"]) {
                    return ok("192.168.66.13/24\n");
                }
                if args.contains(&"wifi") && args.contains(&"list") {
                    return ok("*:Lab-0:84:WPA2\n");
                }
                panic!("unexpected nmcli fork on keyfile+cache path: {args:?}");
            }
            fn nm_connections_dir(&self) -> Option<&std::path::Path> {
                Some(&self.dir)
            }
        }

        let key = SigningKey::from_bytes(&[101; 32]);
        let updater = make_test_updater(dir.path(), &key);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let slow_runner = Arc::new(SlowNmcliOnly {
            fork_delay: Duration::from_millis(12),
            forks: std::sync::atomic::AtomicUsize::new(0),
        });
        let slow_t0 = Instant::now();
        let _ = wifi::get_wifi_status(slow_runner.as_ref());
        let _ = hotspot::get_hotspot_status_with_identity(slow_runner.as_ref(), &identity_file);
        let slow_elapsed = slow_t0.elapsed();
        let slow_forks = slow_runner.forks.load(std::sync::atomic::Ordering::SeqCst);

        let fast_runner = Arc::new(FastKeyfileNmcli {
            dir: nm_dir,
            fork_delay: Duration::from_millis(12),
            forks: std::sync::atomic::AtomicUsize::new(0),
        });
        let app = build_router_with_wifi_and_hotspot(
            updater,
            None,
            None,
            ServerOptions {
                lan_signed_only: true,
                ..ServerOptions::default()
            },
            fast_runner.clone(),
            Some(identity_file),
            Duration::from_millis(25),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Concurrent initial Promise.all(/v1/wifi/status, /v1/hotspot/status) coalesces onto 1 plan!
        let (r_w, r_h) = tokio::join!(
            client.get(format!("http://{addr}/v1/wifi/status")).send(),
            client
                .get(format!("http://{addr}/v1/hotspot/status"))
                .send(),
        );
        let rw0 = r_w.unwrap();
        assert_eq!(rw0.status(), StatusCode::OK);
        let _ = rw0.bytes().await.unwrap();
        let rh0 = r_h.unwrap();
        assert_eq!(rh0.status(), StatusCode::OK);
        let hs_json: serde_json::Value = rh0.json().await.unwrap();
        assert_eq!(hs_json["ssid"], "DOSO-K8M4X9");
        assert_eq!(hs_json["band"], "5G");
        assert_eq!(hs_json["channel"], 149);
        assert_eq!(hs_json["usingDefaultPassword"], true);
        let fast_cold_forks = fast_runner.forks.load(std::sync::atomic::Ordering::SeqCst);
        // Only dev status + wlan0 ip + wlan0 signal = 3 forks across BOTH endpoints (vs 30+ legacy forks).
        assert_eq!(fast_cold_forks, 3);

        // Prime both keep-alive HTTP connections cleanly, then measure warm cached pair latency.
        for _ in 0..2 {
            let (rw, rh) = tokio::join!(
                client.get(format!("http://{addr}/v1/wifi/status")).send(),
                client
                    .get(format!("http://{addr}/v1/hotspot/status"))
                    .send(),
            );
            let _ = rw.unwrap().bytes().await.unwrap();
            let _ = rh.unwrap().bytes().await.unwrap();
        }
        let warm_t0 = Instant::now();
        for _ in 0..10 {
            let (rw, rh) = tokio::join!(
                client.get(format!("http://{addr}/v1/wifi/status")).send(),
                client
                    .get(format!("http://{addr}/v1/hotspot/status"))
                    .send(),
            );
            let rw = rw.unwrap();
            let rh = rh.unwrap();
            assert_eq!(rw.status(), StatusCode::OK);
            assert_eq!(rh.status(), StatusCode::OK);
            let _ = rw.bytes().await.unwrap();
            let _ = rh.bytes().await.unwrap();
        }
        let warm_per_pair = warm_t0.elapsed() / 10;
        assert_eq!(
            fast_runner.forks.load(std::sync::atomic::Ordering::SeqCst),
            3
        );

        let speedup = slow_elapsed.as_secs_f64() / warm_per_pair.as_secs_f64().max(1e-9);
        println!(
            "[ota-bench] legacy_uncached={:?} ({} forks) warm_cached_pair={:?} (0 forks) speedup={:.1}x",
            slow_elapsed, slow_forks, warm_per_pair, speedup
        );
        let min_speedup = if cfg!(debug_assertions) { 50.0 } else { 100.0 };
        assert!(
            speedup >= min_speedup,
            "expected >={min_speedup}x speedup on cached pair, got {speedup:.1}x"
        );
        srv.abort();
    }
}
