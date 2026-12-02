use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::Channel;
use crate::chat::{auth_error_response, json_error};

const MAX_TELEMETRY_BYTES: usize = 16 * 1024;

pub async fn handle_telemetry_event(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let device = match state.auth.authenticate(&headers, Channel::Chat) {
        Ok(d) => d,
        Err(err) => {
            state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
            return auth_error_response(err);
        }
    };

    if body.len() > MAX_TELEMETRY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "telemetry_too_large",
            "blackbox event payload exceeds 16 KiB limit",
        );
    }

    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "telemetry payload must be a JSON object",
            );
        }
    };

    let trigger = payload
        .get("trigger")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unspecified")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(48)
        .collect::<String>();

    let turn_id = headers
        .get("x-turn-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();

    state
        .metrics
        .blackbox_events
        .fetch_add(1, Ordering::Relaxed);

    if let Some(dir) = &state.config.state_dir {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join("blackbox-events.jsonl");
        let record = json!({
            "ts": Utc::now().to_rfc3339(),
            "device_id": device.device_id,
            "turn_id": turn_id,
            "trigger": trigger,
            "event": payload,
        });
        if let Ok(line) = serde_json::to_string(&record)
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "device_id": device.device_id,
            "turn_id": turn_id,
            "trigger": trigger,
        })),
    )
        .into_response()
}
