use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::TryStreamExt;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::{AuthError, Channel};

pub async fn handle_chat_completions(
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

    if let Err(err) = state.auth.check_chat_rpm(&device) {
        state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        return auth_error_response(err);
    }

    if body.len() > state.config.max_body_bytes {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request body exceeds gateway limit",
        );
    }

    let parsed: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be a JSON object",
            );
        }
    };

    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let stream_requested = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let purpose = headers
        .get("x-voice-purpose")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("chat");

    let (upstream_url, upstream_key) = match select_chat_upstream(&state, model) {
        Some(pair) => pair,
        None => {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "upstream_unconfigured",
                "chat upstream API key is not configured on gateway",
            );
        }
    };

    state.metrics.chat_requests.fetch_add(1, Ordering::Relaxed);

    let accept_val = if stream_requested {
        "text/event-stream"
    } else {
        "application/json"
    };

    let upstream_resp = match state
        .http_client
        .post(upstream_url)
        .timeout(state.config.chat_timeout)
        .header(header::AUTHORIZATION, format!("Bearer {upstream_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, accept_val)
        .body(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            eprintln!(
                "voice-gateway chat upstream error device={} purpose={} model={}: {err}",
                device.device_id, purpose, model
            );
            return json_error(
                StatusCode::BAD_GATEWAY,
                "upstream_unreachable",
                "failed to reach upstream LLM service",
            );
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    if status.is_server_error() {
        state
            .metrics
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
    }

    let content_type = upstream_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| {
            HeaderValue::from_static(if stream_requested {
                "text/event-stream; charset=utf-8"
            } else {
                "application/json"
            })
        });

    let byte_stream = upstream_resp
        .bytes_stream()
        .map_err(std::io::Error::other);

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header("x-doso-gateway", "voice-v1");

    if stream_requested {
        builder = builder
            .header(header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no");
    }

    builder
        .body(Body::from_stream(byte_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn select_chat_upstream<'a>(state: &'a AppState, model: &str) -> Option<(&'a str, &'a str)> {
    let lower = model.to_ascii_lowercase();
    let wants_moonshot = lower.contains("kimi") || lower.contains("moonshot");
    if wants_moonshot
        && let Some(key) = state.config.moonshot_api_key.as_deref()
    {
        return Some((state.config.moonshot_url.as_str(), key));
    }
    if let Some(key) = state.config.dashscope_api_key.as_deref() {
        return Some((state.config.dashscope_url.as_str(), key));
    }
    if let Some(key) = state.config.moonshot_api_key.as_deref() {
        return Some((state.config.moonshot_url.as_str(), key));
    }
    None
}

pub fn auth_error_response(err: AuthError) -> Response {
    json_error(err.status, err.code, err.message)
}

pub fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
            }
        })),
    )
        .into_response()
}
