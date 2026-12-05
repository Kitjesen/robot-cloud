use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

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

use crate::config::VoiceGatewayConfig;
use crate::model_router::{Deployment, ModelAlias, RoutePolicy};

struct ChatCandidate {
    deployment: Deployment,
    upstream_label: Option<&'static str>,
    url: String,
    api_key: String,
    headers: BTreeMap<String, String>,
    is_failover: bool,
}

impl ChatCandidate {
    fn upstream(&self) -> &str {
        self.upstream_label.unwrap_or(&self.deployment.provider)
    }
}

struct ChatRoute {
    purpose: String,
    timeout: Duration,
    retry_on: Option<Vec<u16>>,
    candidates: Vec<ChatCandidate>,
}

impl ChatRoute {
    fn retries(&self, status: StatusCode) -> bool {
        match &self.retry_on {
            Some(statuses) => statuses.contains(&status.as_u16()),
            None => status.is_server_error() || matches!(status.as_u16(), 403 | 404 | 408 | 429),
        }
    }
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
        .filter(|v| !v.is_empty());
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

    let plan = if state.config.routes_path.is_some() {
        state.model_router.active().and_then(|policy| {
            configured_route(
                &policy,
                purpose,
                &requested_model,
                state.config.chat_timeout,
            )
        })
    } else {
        let purpose = purpose.unwrap_or("chat");
        let model = state.config.resolve_model_route(purpose, &requested_model);
        Some(ChatRoute {
            purpose: purpose.to_owned(),
            timeout: state.config.chat_timeout,
            retry_on: None,
            candidates: legacy_candidates(&state.config, &model),
        })
    };
    let Some(plan) = plan.filter(|plan| !plan.candidates.is_empty()) else {
        state
            .metrics
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream_unconfigured",
            "no configured LLM deployment is available for this purpose",
        );
    };
    let purpose = &plan.purpose;

    state.metrics.chat_requests.fetch_add(1, Ordering::Relaxed);

    let accept_val = if stream_requested {
        "text/event-stream"
    } else {
        "application/json"
    };

    let mut ordered: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| {
            let key = format!(
                "{}:{}",
                candidate.deployment.provider, candidate.deployment.model
            );
            (candidate, key)
        })
        .collect();
    let declarative = plan.retry_on.is_some();
    // Legacy mode has always probed an upstream when the entire chain is open.
    if declarative || ordered.iter().any(|(_, key)| !state.circuits.is_open(key)) {
        ordered.retain(|(_, key)| !state.circuits.is_open(key));
    }
    if ordered.is_empty() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "circuit_open",
            "all routed LLM deployments are in cooldown",
        );
    }

    let mut last_error_resp: Option<Response> = None;

    for (attempt_idx, (cand, key)) in ordered.iter().enumerate() {
        let failover_used = cand.is_failover || attempt_idx > 0;
        let send_body = match serialize_for_candidate(&parsed, &cand.deployment.model) {
            Ok(b) => b,
            Err(_) => body.clone(),
        };

        let mut request = state.http_client.post(&cand.url).timeout(plan.timeout);
        for (name, value) in &cand.headers {
            request = request.header(name, value);
        }
        let upstream_resp = match request
            .header(header::AUTHORIZATION, format!("Bearer {}", cand.api_key))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, accept_val)
            .body(send_body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                state.circuits.record_failure(key);
                eprintln!(
                    "voice-gateway chat upstream error deployment={key} device={} purpose={purpose}: {}",
                    device.device_id,
                    err.without_url()
                );
                last_error_resp = Some(json_error(
                    StatusCode::BAD_GATEWAY,
                    "upstream_unreachable",
                    "failed to reach upstream LLM service",
                ));
                continue;
            }
        };

        let status = upstream_resp.status();
        let retry = plan.retries(status);
        let failure = if declarative {
            retry
        } else {
            status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
        };
        if failure {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            state.circuits.record_failure(key);
        }
        if retry && attempt_idx + 1 < ordered.len() {
            if !failure {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
            }
            continue;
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
            .header("x-doso-upstream", cand.upstream());
        if !turn_id.is_empty()
            && let Ok(val) = HeaderValue::from_str(&turn_id)
        {
            builder = builder.header("x-turn-id", val);
        }
        if status.is_success() {
            for (name, value) in [
                ("x-doso-provider", cand.deployment.provider.as_str()),
                ("x-doso-model", cand.deployment.model.as_str()),
                ("x-doso-route-purpose", purpose.as_str()),
            ] {
                if let Ok(value) = HeaderValue::from_str(value) {
                    builder = builder.header(name, value);
                }
            }
        }
        if declarative || !failover_used {
            builder = builder.header(
                "x-doso-failover",
                if failover_used { "true" } else { "false" },
            );
        } else {
            builder = builder.header("x-doso-failover", "1");
        }

        let record_success = || {
            if status.is_success() {
                state.circuits.record_success(key);
                if failover_used {
                    state.metrics.chat_failovers.fetch_add(1, Ordering::Relaxed);
                }
            }
        };

        if !stream_requested {
            let resp_bytes = match upstream_resp.bytes().await {
                Ok(bytes) => bytes,
                Err(_) => {
                    if !failure {
                        state
                            .metrics
                            .upstream_errors
                            .fetch_add(1, Ordering::Relaxed);
                        state.circuits.record_failure(key);
                    }
                    last_error_resp = Some(json_error(
                        StatusCode::BAD_GATEWAY,
                        "upstream_unreachable",
                        "failed to read upstream LLM response",
                    ));
                    continue;
                }
            };
            record_success();
            let (pt, cached_t, ct, tt) = extract_usage_from_json(&resp_bytes);
            let duration_ms = started.elapsed().as_millis() as u64;
            state.metering.record_chat(
                &device.device_id,
                &turn_id,
                purpose,
                cand.upstream(),
                &cand.deployment.model,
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

        record_success();
        // Zero-buffering SSE pass-through with background usage & TTFT tap.
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let state_bg = Arc::clone(&state);
        let device_id = device.device_id.clone();
        let turn_id_bg = turn_id.clone();
        let purpose_bg = purpose.clone();
        let upstream_name = cand.upstream().to_owned();
        let model_bg = cand.deployment.model.clone();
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
                &upstream_name,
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

fn configured_route(
    policy: &RoutePolicy,
    purpose: Option<&str>,
    model: &str,
    default_timeout: Duration,
) -> Option<ChatRoute> {
    let route = policy
        .routes
        .get_key_value(purpose.unwrap_or("chat"))
        .or_else(|| policy.routes.get_key_value("default"));
    let mut plan = ChatRoute {
        purpose: route
            .map_or(purpose.unwrap_or("chat"), |(name, _)| name.as_str())
            .to_owned(),
        timeout: route
            .and_then(|(_, route)| route.timeout_ms)
            .map(Duration::from_millis)
            .unwrap_or(default_timeout),
        retry_on: Some(
            route.map_or_else(crate::model_router::default_retry_statuses, |(_, route)| {
                route.retry_on_statuses.clone()
            }),
        ),
        candidates: Vec::new(),
    };
    let mut add = |deployment: &Deployment, is_failover: bool| {
        let provider = &policy.providers[&deployment.provider];
        if let Some(key) = provider.api_key() {
            plan.candidates.push(ChatCandidate {
                deployment: deployment.clone(),
                upstream_label: None,
                url: provider.base_url.clone(),
                api_key: key,
                headers: provider.default_headers.clone(),
                is_failover,
            });
        }
    };
    if purpose.is_none()
        && let Some(alias) = policy.model_aliases.get(model)
    {
        match alias {
            ModelAlias::Deployment(d) => add(d, false),
            ModelAlias::Model(model) => {
                // Prefer a same-name deployment in this route before searching other routes.
                let matching = route
                    .into_iter()
                    .flat_map(|(_, r)| &r.chain)
                    .chain(policy.routes.values().flat_map(|r| &r.chain))
                    .find(|d| &d.model == model);
                if let Some(deployment) = matching {
                    add(deployment, false);
                } else {
                    let first = route?.1.chain.first()?;
                    add(
                        &Deployment {
                            provider: first.provider.clone(),
                            model: model.clone(),
                        },
                        false,
                    );
                }
            }
        }
    } else {
        for (index, deployment) in route?.1.chain.iter().enumerate() {
            add(deployment, index != 0);
        }
    }
    Some(plan)
}

fn legacy_candidates(config: &VoiceGatewayConfig, model: &str) -> Vec<ChatCandidate> {
    let mut out = Vec::new();
    let mut add = |provider: &str,
                   label: Option<&'static str>,
                   url: &str,
                   key: Option<&String>,
                   model: &str,
                   fallback: bool| {
        if let Some(key) = key {
            out.push(ChatCandidate {
                deployment: Deployment {
                    provider: provider.to_owned(),
                    model: model.to_owned(),
                },
                upstream_label: label,
                url: url.to_owned(),
                api_key: key.clone(),
                headers: BTreeMap::new(),
                is_failover: fallback || !out.is_empty(),
            });
        }
    };
    let lower = model.to_ascii_lowercase();
    let moonshot = lower.contains("kimi") || lower.contains("moonshot");
    let deepseek = lower.contains("deepseek");
    let dashscope_fallback = config.dashscope_fallback_model.as_deref();
    if deepseek {
        add(
            "deepseek",
            None,
            &config.deepseek_url,
            config.deepseek_api_key.as_ref(),
            model,
            false,
        );
    }
    if moonshot {
        add(
            "moonshot",
            None,
            &config.moonshot_url,
            config.moonshot_api_key.as_ref(),
            model,
            false,
        );
    }
    if moonshot || deepseek {
        add(
            "dashscope",
            None,
            &config.dashscope_url,
            config.dashscope_api_key.as_ref(),
            dashscope_fallback.unwrap_or("qwen-flash"),
            true,
        );
    } else {
        add(
            "dashscope",
            None,
            &config.dashscope_url,
            config.dashscope_api_key.as_ref(),
            model,
            false,
        );
        if let Some(fallback) = dashscope_fallback.filter(|f| !f.eq_ignore_ascii_case(model)) {
            add(
                "dashscope",
                Some("dashscope-fallback"),
                &config.dashscope_url,
                config.dashscope_api_key.as_ref(),
                fallback,
                true,
            );
        }
    }
    if !moonshot {
        add(
            "moonshot",
            None,
            &config.moonshot_url,
            config.moonshot_api_key.as_ref(),
            config
                .fallback_chat_model
                .as_deref()
                .unwrap_or("kimi-k3.1-pro-highspeed"),
            false,
        );
    }
    if let Some(url) = &config.fallback_chat_url {
        add(
            "custom-fallback",
            None,
            url,
            config.fallback_chat_api_key.as_ref(),
            config.fallback_chat_model.as_deref().unwrap_or(model),
            false,
        );
    }
    if !deepseek {
        add(
            "deepseek",
            None,
            &config.deepseek_url,
            config.deepseek_api_key.as_ref(),
            "deepseek-flash",
            false,
        );
    }
    out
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
