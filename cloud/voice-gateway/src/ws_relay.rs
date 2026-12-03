use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade,
};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use tokio::time::{Duration, timeout};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderName;
use tokio_tungstenite::tungstenite::http::HeaderValue as TungHeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as TungCloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use url::Url;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AudioStreamPermit, Channel};
use crate::chat::{auth_error_response, json_error};

pub async fn handle_asr_ws(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    handle_audio_ws(state, headers, HashMap::new(), ws, Channel::Asr).await
}

pub async fn handle_tts_ws(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    handle_audio_ws(state, headers, HashMap::new(), ws, Channel::Tts).await
}

pub async fn handle_realtime_ws(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    handle_audio_ws(state, headers, query, ws, Channel::Realtime).await
}

async fn handle_audio_ws(
    state: Arc<AppState>,
    headers: HeaderMap,
    query: HashMap<String, String>,
    ws: WebSocketUpgrade,
    channel: Channel,
) -> Response {
    let device = match state.auth.authenticate(&headers, channel) {
        Ok(d) => d,
        Err(err) => {
            state.metrics.auth_rejected.fetch_add(1, Ordering::Relaxed);
            return auth_error_response(err);
        }
    };

    if let Err(err) = state.metering.check_budget(&device, channel) {
        state.metrics.budget_blocked.fetch_add(1, Ordering::Relaxed);
        return auth_error_response(err);
    }

    let (upstream_req, upstream_label, model_label) =
        match build_upstream_ws_request(&state, &headers, &query, channel) {
            Ok(tuple) => tuple,
            Err(resp) => {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                return *resp;
            }
        };

    let permit = match state.streams.try_acquire(&device.device_id, channel) {
        Ok(p) => p,
        Err(err) => {
            state.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return auth_error_response(err);
        }
    };

    match channel {
        Channel::Asr => {
            state.metrics.asr_sessions.fetch_add(1, Ordering::Relaxed);
        }
        Channel::Tts => {
            state.metrics.tts_sessions.fetch_add(1, Ordering::Relaxed);
        }
        Channel::Realtime => {
            state
                .metrics
                .realtime_sessions
                .fetch_add(1, Ordering::Relaxed);
        }
        Channel::Chat => {}
    }

    let idle_timeout = state.config.ws_idle_timeout;
    let state_bg = Arc::clone(&state);
    let device_id = device.device_id;
    let turn_id = headers
        .get("x-turn-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .chars()
        .take(64)
        .collect::<String>();

    ws.on_upgrade(move |client_ws| async move {
        let _permit = permit;
        let started = Instant::now();
        match relay_websocket(client_ws, upstream_req, idle_timeout).await {
            Ok((bytes_in, bytes_out)) => {
                state_bg.metering.record_audio_session(
                    &device_id,
                    &turn_id,
                    channel,
                    upstream_label,
                    &model_label,
                    started.elapsed().as_millis() as u64,
                    bytes_in,
                    bytes_out,
                    101,
                );
            }
            Err((err, bytes_in, bytes_out)) => {
                state_bg
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                state_bg.metering.record_audio_session(
                    &device_id,
                    &turn_id,
                    channel,
                    upstream_label,
                    &model_label,
                    started.elapsed().as_millis() as u64,
                    bytes_in,
                    bytes_out,
                    502,
                );
                eprintln!(
                    "voice-gateway ws relay error channel={channel:?} device={device_id} turn_id={turn_id}: {err}"
                );
            }
        }
    })
}

fn build_upstream_ws_request(
    state: &AppState,
    client_headers: &HeaderMap,
    query: &HashMap<String, String>,
    channel: Channel,
) -> Result<
    (
        tokio_tungstenite::tungstenite::http::Request<()>,
        &'static str,
        String,
    ),
    Box<Response>,
> {
    match channel {
        Channel::Asr => {
            let mut req = state
                .config
                .volc_asr_ws_url
                .as_str()
                .into_client_request()
                .map_err(|_| {
                    Box::new(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_upstream_url",
                        "configured ASR websocket URL is invalid",
                    ))
                })?;
            let req_headers = req.headers_mut();
            if let Some(api_key) = state.config.volc_asr_api_key.as_deref() {
                insert_header(req_headers, "x-api-key", api_key)?;
            } else if let (Some(app_id), Some(access_token)) = (
                state.config.volc_asr_app_id.as_deref(),
                state.config.volc_asr_access_token.as_deref(),
            ) {
                insert_header(req_headers, "x-api-app-key", app_id)?;
                insert_header(req_headers, "x-api-access-key", access_token)?;
            } else {
                return Err(Box::new(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream_unconfigured",
                    "ASR upstream credentials are not configured on gateway",
                )));
            }
            let res_id = header_or_default(
                client_headers,
                "x-api-resource-id",
                &state.config.volc_asr_resource_id,
            );
            let req_id = header_or_uuid(client_headers, "x-api-request-id");
            let conn_id = header_or_uuid(client_headers, "x-api-connect-id");
            let seq = header_or_default(client_headers, "x-api-sequence", "-1");
            insert_header(req_headers, "x-api-resource-id", &res_id)?;
            insert_header(req_headers, "x-api-request-id", &req_id)?;
            insert_header(req_headers, "x-api-connect-id", &conn_id)?;
            insert_header(req_headers, "x-api-sequence", &seq)?;
            Ok((req, "volc-asr", res_id))
        }
        Channel::Tts => {
            let mut req = state
                .config
                .huoshan_ws_url
                .as_str()
                .into_client_request()
                .map_err(|_| {
                    Box::new(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_upstream_url",
                        "configured TTS websocket URL is invalid",
                    ))
                })?;
            let req_headers = req.headers_mut();
            let (Some(app_id), Some(access_token)) = (
                state.config.huoshan_app_id.as_deref(),
                state.config.huoshan_access_token.as_deref(),
            ) else {
                return Err(Box::new(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream_unconfigured",
                    "TTS upstream credentials are not configured on gateway",
                )));
            };
            let res_id = header_or_default(
                client_headers,
                "x-api-resource-id",
                &state.config.huoshan_resource_id,
            );
            let conn_id = header_or_uuid(client_headers, "x-api-connect-id");
            insert_header(req_headers, "x-api-app-key", app_id)?;
            insert_header(req_headers, "x-api-access-key", access_token)?;
            insert_header(req_headers, "x-api-resource-id", &res_id)?;
            insert_header(req_headers, "x-api-connect-id", &conn_id)?;
            Ok((req, "huoshan-tts", res_id))
        }
        Channel::Realtime => {
            let Some(api_key) = state.config.realtime_api_key.as_deref() else {
                return Err(Box::new(json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream_unconfigured",
                    "Realtime S2S upstream API key is not configured on gateway",
                )));
            };
            let requested_model = query
                .get("model")
                .map(|m| sanitize_model_name(m))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| state.config.realtime_default_model.clone());
            let resolved_model = state
                .config
                .resolve_model_route("realtime", &requested_model);

            let mut parsed = Url::parse(&state.config.realtime_ws_url).map_err(|_| {
                Box::new(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid_upstream_url",
                    "configured realtime websocket URL is invalid",
                ))
            })?;
            let has_model_param = parsed.query_pairs().any(|(k, _)| k == "model");
            if !has_model_param && !resolved_model.is_empty() {
                parsed
                    .query_pairs_mut()
                    .append_pair("model", &resolved_model);
            }

            let mut req = parsed.as_str().into_client_request().map_err(|_| {
                Box::new(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "invalid_upstream_url",
                    "failed to build realtime upstream request",
                ))
            })?;
            let auth_val = format!("Bearer {api_key}");
            insert_header(req.headers_mut(), "authorization", &auth_val)?;
            Ok((req, "dashscope-realtime", resolved_model))
        }
        Channel::Chat => Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_channel",
            "chat does not use websocket relay",
        ))),
    }
}

async fn relay_websocket(
    mut client_ws: WebSocket,
    upstream_req: tokio_tungstenite::tungstenite::http::Request<()>,
    idle_timeout: Duration,
) -> Result<(u64, u64), (String, u64, u64)> {
    let connect_res = timeout(Duration::from_secs(15), connect_async(upstream_req))
        .await
        .map_err(|_| ("upstream websocket connect timed out".to_string(), 0, 0))?;
    let (upstream_ws, _) = match connect_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = client_ws
                .send(AxumMessage::Close(Some(AxumCloseFrame {
                    code: 1011,
                    reason: "upstream_connect_failed".into(),
                })))
                .await;
            return Err((format!("upstream connect failed: {err}"), 0, 0));
        }
    };

    let (mut client_tx, mut client_rx) = client_ws.split();
    let (mut up_tx, mut up_rx) = upstream_ws.split();
    let mut bytes_in = 0u64;
    let mut bytes_out = 0u64;

    loop {
        let step = timeout(idle_timeout, async {
            tokio::select! {
                c_msg = client_rx.next() => RelayEvent::FromClient(c_msg),
                u_msg = up_rx.next() => RelayEvent::FromUpstream(u_msg),
            }
        })
        .await;

        let event = match step {
            Ok(ev) => ev,
            Err(_) => {
                let _ = client_tx
                    .send(AxumMessage::Close(Some(AxumCloseFrame {
                        code: 1000,
                        reason: "idle_timeout".into(),
                    })))
                    .await;
                let _ = up_tx.send(TungMessage::Close(None)).await;
                return Ok((bytes_in, bytes_out));
            }
        };

        match event {
            RelayEvent::FromClient(Some(Ok(msg))) => match msg {
                AxumMessage::Binary(data) => {
                    bytes_in = bytes_in.saturating_add(data.len() as u64);
                    if up_tx.send(TungMessage::Binary(data)).await.is_err() {
                        break;
                    }
                }
                AxumMessage::Text(text) => {
                    bytes_in = bytes_in.saturating_add(text.len() as u64);
                    if up_tx
                        .send(TungMessage::Text(text.as_str().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                AxumMessage::Ping(data) => {
                    if up_tx.send(TungMessage::Ping(data)).await.is_err() {
                        break;
                    }
                }
                AxumMessage::Pong(data) => {
                    if up_tx.send(TungMessage::Pong(data)).await.is_err() {
                        break;
                    }
                }
                AxumMessage::Close(frame) => {
                    let close = frame.map(|f| TungCloseFrame {
                        code: CloseCode::from(f.code),
                        reason: f.reason.as_str().into(),
                    });
                    let _ = up_tx.send(TungMessage::Close(close)).await;
                    break;
                }
            },
            RelayEvent::FromClient(Some(Err(_))) | RelayEvent::FromClient(None) => {
                let _ = up_tx.send(TungMessage::Close(None)).await;
                break;
            }
            RelayEvent::FromUpstream(Some(Ok(msg))) => match msg {
                TungMessage::Binary(data) => {
                    bytes_out = bytes_out.saturating_add(data.len() as u64);
                    if client_tx.send(AxumMessage::Binary(data)).await.is_err() {
                        break;
                    }
                }
                TungMessage::Text(text) => {
                    bytes_out = bytes_out.saturating_add(text.len() as u64);
                    if client_tx
                        .send(AxumMessage::Text(text.as_str().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                TungMessage::Ping(data) => {
                    if client_tx.send(AxumMessage::Ping(data)).await.is_err() {
                        break;
                    }
                }
                TungMessage::Pong(data) => {
                    if client_tx.send(AxumMessage::Pong(data)).await.is_err() {
                        break;
                    }
                }
                TungMessage::Close(frame) => {
                    let close = frame.map(|f| AxumCloseFrame {
                        code: u16::from(f.code),
                        reason: f.reason.as_str().into(),
                    });
                    let _ = client_tx.send(AxumMessage::Close(close)).await;
                    break;
                }
                TungMessage::Frame(_) => {}
            },
            RelayEvent::FromUpstream(Some(Err(_))) | RelayEvent::FromUpstream(None) => {
                let _ = client_tx.send(AxumMessage::Close(None)).await;
                break;
            }
        }
    }

    Ok((bytes_in, bytes_out))
}

enum RelayEvent {
    FromClient(Option<Result<AxumMessage, axum::Error>>),
    FromUpstream(Option<Result<TungMessage, tokio_tungstenite::tungstenite::Error>>),
}

fn sanitize_model_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(96)
        .collect()
}

fn header_or_default(headers: &HeaderMap, name: &str, default: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default.to_string())
}

fn header_or_uuid(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn insert_header(
    map: &mut tokio_tungstenite::tungstenite::http::HeaderMap,
    name: &'static str,
    val: &str,
) -> Result<(), Box<Response>> {
    let header_name = HeaderName::from_static(name);
    let header_val = TungHeaderValue::from_str(val).map_err(|_| {
        Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_header",
            format!("invalid header value for {name}"),
        ))
    })?;
    map.insert(header_name, header_val);
    Ok(())
}

#[allow(dead_code)]
fn _assert_permit_send(_: &AudioStreamPermit) {}
