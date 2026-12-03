use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::AppState;
use crate::auth::{AuthError, Channel};

#[derive(Debug, Clone)]
struct ChatCandidate {
    name: &'static str,
    url: String,
    api_key: String,
    model: String,
    is_failover: bool,
}

pub async fn handle_chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let bytes_in = body.len() as u64;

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

    if let Err(err) = state.metering.check_budget(&device, Channel::Chat) {
        state.metrics.budget_blocked.fetch_add(1, Ordering::Relaxed);
        return auth_error_response(err);
    }

    if body.len() > state.config.max_body_bytes {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request body exceeds gateway limit",
        );
    }

    let mut parsed: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be a JSON object",
            );
        }
    };

    let purpose = headers
        .get("x-voice-purpose")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("chat")
        .to_string();
    let turn_id = headers
        .get("x-turn-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("")
        .chars()
        .take(64)
        .collect::<String>();

    let requested_model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let resolved_model = state.config.resolve_model_route(&purpose, &requested_model);
    let stream_requested = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Ask OpenAI-compatible streaming upstreams to include usage in the tail SSE chunk
    // unless caller explicitly provided `stream_options`.
    if stream_requested
        && let Some(obj) = parsed.as_object_mut()
        && !obj.contains_key("stream_options")
    {
        obj.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
    }

    let candidates = build_candidates(&state, &resolved_model);
    if candidates.is_empty() {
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

    state.metrics.chat_requests.fetch_add(1, Ordering::Relaxed);

    let accept_val = if stream_requested {
        "text/event-stream"
    } else {
        "application/json"
    };

    // Prefer closed-circuit candidates first; if all are open, still probe primary so recovery works.
    let mut ordered: Vec<&ChatCandidate> = candidates
        .iter()
        .filter(|c| !state.circuits.is_open(c.name))
        .collect();
    if ordered.is_empty() {
        ordered.extend(candidates.iter());
    }

    let mut last_error_resp: Option<Response> = None;

    for (attempt_idx, cand) in ordered.iter().enumerate() {
        let failover_used = cand.is_failover || attempt_idx > 0;
        let send_body = match serialize_for_candidate(&parsed, &cand.model) {
            Ok(b) => b,
            Err(_) => body.clone(),
        };

        let upstream_resp = match state
            .http_client
            .post(&cand.url)
            .timeout(state.config.chat_timeout)
            .header(header::AUTHORIZATION, format!("Bearer {}", cand.api_key))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, accept_val)
            .body(send_body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                state.circuits.record_failure(cand.name);
                eprintln!(
                    "voice-gateway chat upstream error upstream={} device={} purpose={} model={}: {err}",
                    cand.name, device.device_id, purpose, cand.model
                );
                last_error_resp = Some(json_error(
                    StatusCode::BAD_GATEWAY,
                    "upstream_unreachable",
                    "failed to reach upstream LLM service",
                ));
                continue;
            }
        };

        let status = StatusCode::from_u16(upstream_resp.status().as_u16())
            .unwrap_or(StatusCode::BAD_GATEWAY);
        let has_more = attempt_idx + 1 < ordered.len();

        // Failover on 5xx, 429, or primary model-unavailable (403/404) when a backup candidate exists.
        if should_failover(status, has_more) {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
                state.circuits.record_failure(cand.name);
            }
            eprintln!(
                "voice-gateway failover triggered upstream={} status={} device={} model={}",
                cand.name,
                status.as_u16(),
                device.device_id,
                cand.model
            );
            let err_bytes = upstream_resp.bytes().await.unwrap_or_default();
            last_error_resp = Some(
                Response::builder()
                    .status(status)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(err_bytes))
                    .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response()),
            );
            continue;
        }

        if status.is_success() {
            state.circuits.record_success(cand.name);
            if failover_used {
                state
                    .metrics
                    .chat_failovers
                    .fetch_add(1, Ordering::Relaxed);
            }
        } else if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            state.circuits.record_failure(cand.name);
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

        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .header("x-doso-gateway", "voice-v2")
            .header("x-doso-upstream", cand.name);
        if !turn_id.is_empty()
            && let Ok(val) = HeaderValue::from_str(&turn_id)
        {
            builder = builder.header("x-turn-id", val);
        }
        if failover_used {
            builder = builder.header("x-doso-failover", "1");
        }

        if !stream_requested {
            let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
            let (pt, cached_t, ct, tt) = extract_usage_from_json(&resp_bytes);
            let duration_ms = started.elapsed().as_millis() as u64;
            state.metering.record_chat(
                &device.device_id,
                &turn_id,
                &purpose,
                cand.name,
                &cand.model,
                status.as_u16(),
                Some(duration_ms),
                duration_ms,
                pt,
                cached_t,
                ct,
                tt,
                bytes_in,
                resp_bytes.len() as u64,
                failover_used,
            );
            return builder
                .body(Body::from(resp_bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }

        // Zero-buffering SSE pass-through with background usage & TTFT tap.
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let state_bg = Arc::clone(&state);
        let device_id = device.device_id.clone();
        let turn_id_bg = turn_id.clone();
        let purpose_bg = purpose.clone();
        let upstream_name = cand.name;
        let model_bg = cand.model.clone();
        let status_u16 = status.as_u16();

        tokio::spawn(async move {
            let mut stream = upstream_resp.bytes_stream();
            let mut ttft_ms: Option<u64> = None;
            let mut bytes_out = 0u64;
            let mut line_buf = String::new();
            let mut prompt_tokens = 0u64;
            let mut cached_tokens = 0u64;
            let mut completion_tokens = 0u64;
            let mut total_tokens = 0u64;

            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => {
                        if !chunk.is_empty() && ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        bytes_out = bytes_out.saturating_add(chunk.len() as u64);
                        scan_sse_usage(
                            &chunk,
                            &mut line_buf,
                            &mut prompt_tokens,
                            &mut cached_tokens,
                            &mut completion_tokens,
                            &mut total_tokens,
                        );
                        if tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(std::io::Error::other(err))).await;
                        break;
                    }
                }
            }

            let duration_ms = started.elapsed().as_millis() as u64;
            state_bg.metering.record_chat(
                &device_id,
                &turn_id_bg,
                &purpose_bg,
                upstream_name,
                &model_bg,
                status_u16,
                ttft_ms,
                duration_ms,
                prompt_tokens,
                cached_tokens,
                completion_tokens,
                total_tokens,
                bytes_in,
                bytes_out,
                failover_used,
            );
        });

        let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });

        return builder
            .header(header::CACHE_CONTROL, "no-cache")
            .header("x-accel-buffering", "no")
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    last_error_resp.unwrap_or_else(|| {
        json_error(
            StatusCode::BAD_GATEWAY,
            "all_upstreams_failed",
            "all configured LLM upstreams failed",
        )
    })
}

fn build_candidates(state: &AppState, model: &str) -> Vec<ChatCandidate> {
    let mut out = Vec::new();
    let lower = model.to_ascii_lowercase();
    let wants_moonshot = lower.contains("kimi") || lower.contains("moonshot");

    if wants_moonshot {
        if let Some(key) = &state.config.moonshot_api_key {
            out.push(ChatCandidate {
                name: "moonshot",
                url: state.config.moonshot_url.clone(),
                api_key: key.clone(),
                model: model.to_string(),
                is_failover: false,
            });
        }
        if let Some(key) = &state.config.dashscope_api_key {
            let fb_model = state
                .config
                .dashscope_fallback_model
                .clone()
                .unwrap_or_else(|| "qwen-flash".to_string());
            out.push(ChatCandidate {
                name: "dashscope",
                url: state.config.dashscope_url.clone(),
                api_key: key.clone(),
                model: fb_model,
                is_failover: true,
            });
        }
    } else {
        if let Some(key) = &state.config.dashscope_api_key {
            out.push(ChatCandidate {
                name: "dashscope",
                url: state.config.dashscope_url.clone(),
                api_key: key.clone(),
                model: model.to_string(),
                is_failover: false,
            });
            if let Some(fb_model) = &state.config.dashscope_fallback_model
                && !fb_model.eq_ignore_ascii_case(model)
            {
                out.push(ChatCandidate {
                    name: "dashscope-fallback",
                    url: state.config.dashscope_url.clone(),
                    api_key: key.clone(),
                    model: fb_model.clone(),
                    is_failover: true,
                });
            }
        }
        if let Some(key) = &state.config.moonshot_api_key {
            out.push(ChatCandidate {
                name: "moonshot",
                url: state.config.moonshot_url.clone(),
                api_key: key.clone(),
                model: state
                    .config
                    .fallback_chat_model
                    .clone()
                    .unwrap_or_else(|| "moonshot-v1-8k".to_string()),
                is_failover: !out.is_empty(),
            });
        }
    }

    if let (Some(url), Some(key)) = (
        &state.config.fallback_chat_url,
        &state.config.fallback_chat_api_key,
    ) {
        out.push(ChatCandidate {
            name: "custom-fallback",
            url: url.clone(),
            api_key: key.clone(),
            model: state
                .config
                .fallback_chat_model
                .clone()
                .unwrap_or_else(|| model.to_string()),
            is_failover: !out.is_empty(),
        });
    }

    out
}

fn should_failover(status: StatusCode, has_more: bool) -> bool {
    if !has_more {
        return false;
    }
    status.is_server_error()
        || status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::NOT_FOUND
        || status == StatusCode::FORBIDDEN
}

fn serialize_for_candidate(base: &Value, model: &str) -> Result<Bytes, serde_json::Error> {
    let mut cloned = base.clone();
    if !model.is_empty()
        && let Some(obj) = cloned.as_object_mut()
    {
        obj.insert("model".to_string(), Value::String(model.to_string()));
    }
    serde_json::to_vec(&cloned).map(Bytes::from)
}

fn extract_usage_from_json(raw: &[u8]) -> (u64, u64, u64, u64) {
    let Ok(val) = serde_json::from_slice::<Value>(raw) else {
        return (0, 0, 0, 0);
    };
    extract_usage_from_value(&val)
}

fn extract_usage_from_value(val: &Value) -> (u64, u64, u64, u64) {
    let Some(usage) = val.get("usage").and_then(Value::as_object) else {
        return (0, 0, 0, 0);
    };
    let pt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_t = usage
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let ct = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tt = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| pt.saturating_add(ct));
    (pt, cached_t, ct, tt)
}

fn scan_sse_usage(
    chunk: &[u8],
    line_buf: &mut String,
    prompt_tokens: &mut u64,
    cached_tokens: &mut u64,
    completion_tokens: &mut u64,
    total_tokens: &mut u64,
) {
    let text = String::from_utf8_lossy(chunk);
    line_buf.push_str(&text);
    while let Some(pos) = line_buf.find('\n') {
        let line = line_buf[..pos].trim().to_string();
        line_buf.drain(..=pos);
        if let Some(payload) = line.strip_prefix("data:") {
            let trimmed = payload.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" || !trimmed.contains("usage") {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                let (pt, cached_t, ct, tt) = extract_usage_from_value(&val);
                if tt > 0 || pt > 0 || ct > 0 {
                    *prompt_tokens = pt;
                    *cached_tokens = cached_t;
                    *completion_tokens = ct;
                    *total_tokens = tt;
                }
            }
        }
    }
    if line_buf.len() > 65_536 {
        line_buf.clear();
    }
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
