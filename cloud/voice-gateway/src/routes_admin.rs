use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{Value, json};

use crate::AppState;
use crate::chat::json_error;
use crate::model_router::MAX_ROUTES_BYTES;
use crate::remote_config::{AdminConfigError, admin_json_ok, rollback_snapshot, verify_admin_auth};

fn check_access(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    verify_admin_auth(state, headers).or_else(|| {
        state
            .config
            .routes_path
            .is_none()
            .then(|| AdminConfigError::RoutesUnconfigured.into_response())
    })
}

// Snapshot reads, fsync and rename may block. Keep them off the async request workers.
async fn run_admin(
    action: impl FnOnce() -> Result<Value, AdminConfigError> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(action).await {
        Ok(Ok(payload)) => admin_json_ok(payload),
        Ok(Err(err)) => err.into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "routing policy task failed",
        ),
    }
}

pub(super) async fn get_routes(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(response) = check_access(&state, &headers) {
        return response;
    }
    run_admin(move || {
        let (policy, snapshots) = state.model_router.current_and_snapshots()?;
        let providers = policy
            .as_ref()
            .map(|p| p.provider_availability())
            .unwrap_or_default();
        let deployments = policy.iter().flat_map(|p| p.deployment_keys());
        Ok(json!({
            "ok": true,
            "policy": policy.as_deref(),
            "snapshots": snapshots,
            "providers": providers,
            "circuits": state.circuits.snapshot_for(deployments),
        }))
    })
    .await
}

pub(super) async fn put_routes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(response) = check_access(&state, &headers) {
        return response;
    }
    let Ok(bytes) = to_bytes(body, MAX_ROUTES_BYTES).await else {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "routing policy exceeds 256 KiB",
        );
    };
    run_admin(move || {
        let backup = state.model_router.replace(&bytes)?;
        Ok(json!({"ok": true, "backup_snapshot": backup}))
    })
    .await
}

pub(super) async fn rollback_routes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(response) = check_access(&state, &headers) {
        return response;
    }
    let snapshot = match rollback_snapshot(body).await {
        Ok(snapshot) => snapshot,
        Err(response) => return response,
    };
    run_admin(move || {
        let restored = state.model_router.rollback(snapshot.as_deref())?;
        Ok(json!({"ok": true, "restored_snapshot": restored}))
    })
    .await
}
