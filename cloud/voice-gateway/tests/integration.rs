use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message as AxumMessage, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as TungMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use doso_voice_gateway::config::VoiceGatewayConfig;
use doso_voice_gateway::{AppState, build_router};

#[derive(Default)]
struct CapturedUpstream {
    chat_auth_headers: Mutex<Vec<String>>,
    asr_headers: Mutex<Vec<(String, String)>>,
    tts_headers: Mutex<Vec<(String, String)>>,
}

async fn spawn_mock_upstreams() -> (String, String, Arc<CapturedUpstream>) {
    let captured = Arc::new(CapturedUpstream::default());

    let cap_chat = Arc::clone(&captured);
    let cap_asr = Arc::clone(&captured);
    let cap_tts = Arc::clone(&captured);

    let app = Router::new()
        .route(
            "/dashscope/chat/completions",
            post(move |headers: HeaderMap, body: Bytes| {
                let cap = Arc::clone(&cap_chat);
                async move {
                    if let Some(auth) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
                        cap.chat_auth_headers.lock().await.push(auth.to_string());
                    }
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or_default();
                    if parsed.get("stream").and_then(Value::as_bool).unwrap_or(false) {
                        let sse = concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{\"content\":\"，云网关正常\"}}]}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/event-stream")
                            .body(axum::body::Body::from(sse))
                            .unwrap()
                    } else {
                        axum::Json(json!({
                            "id": "chatcmpl-upstream",
                            "model": parsed.get("model").and_then(Value::as_str).unwrap_or("qwen3.5-flash"),
                            "choices": [{"message": {"role": "assistant", "content": "upstream-json-ok"}}]
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route(
            "/volc/asr",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let cap = Arc::clone(&cap_asr);
                async move {
                    let mut list = cap.asr_headers.lock().await;
                    for (k, v) in &headers {
                        if let Ok(s) = v.to_str() {
                            list.push((k.as_str().to_string(), s.to_string()));
                        }
                    }
                    drop(list);
                    ws.on_upgrade(|mut sock| async move {
                        while let Some(Ok(msg)) = sock.next().await {
                            match msg {
                                AxumMessage::Binary(mut data) => {
                                    let mut echoed = b"ASR-ACK:".to_vec();
                                    echoed.extend_from_slice(&data);
                                    data.clear();
                                    let _ = sock.send(AxumMessage::Binary(echoed.into())).await;
                                }
                                AxumMessage::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        )
        .route(
            "/volc/tts",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let cap = Arc::clone(&cap_tts);
                async move {
                    let mut list = cap.tts_headers.lock().await;
                    for (k, v) in &headers {
                        if let Ok(s) = v.to_str() {
                            list.push((k.as_str().to_string(), s.to_string()));
                        }
                    }
                    drop(list);
                    ws.on_upgrade(|mut sock| async move {
                        while let Some(Ok(msg)) = sock.next().await {
                            match msg {
                                AxumMessage::Binary(data) => {
                                    let mut echoed = b"TTS-PCM:".to_vec();
                                    echoed.extend_from_slice(&data);
                                    let _ = sock.send(AxumMessage::Binary(echoed.into())).await;
                                }
                                AxumMessage::Close(_) => break,
                                _ => {}
                            }
                        }
                    })
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (
        format!("http://{addr}"),
        format!("ws://{addr}"),
        captured,
    )
}

async fn spawn_gateway(cfg: VoiceGatewayConfig) -> (String, String, Arc<AppState>) {
    let state = AppState::new(cfg).unwrap();
    let router = build_router(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), format!("ws://{addr}"), state)
}

fn test_config(
    up_http: &str,
    up_ws: &str,
    registry_path: Option<std::path::PathBuf>,
) -> VoiceGatewayConfig {
    VoiceGatewayConfig {
        bind: "127.0.0.1:0".to_string(),
        device_registry_path: registry_path,
        shared_token: None,
        dashscope_url: format!("{up_http}/dashscope/chat/completions"),
        dashscope_api_key: Some("vendor-dashscope-secret".to_string()),
        moonshot_url: format!("{up_http}/dashscope/chat/completions"),
        moonshot_api_key: Some("vendor-moonshot-secret".to_string()),
        volc_asr_ws_url: format!("{up_ws}/volc/asr"),
        volc_asr_api_key: None,
        volc_asr_app_id: Some("vendor-asr-app".to_string()),
        volc_asr_access_token: Some("vendor-asr-secret".to_string()),
        volc_asr_resource_id: "volc.seedasr.sauc.duration".to_string(),
        huoshan_ws_url: format!("{up_ws}/volc/tts"),
        huoshan_app_id: Some("vendor-tts-app".to_string()),
        huoshan_access_token: Some("vendor-tts-secret".to_string()),
        huoshan_resource_id: "volc.service_type.10029".to_string(),
        chat_timeout: Duration::from_secs(10),
        ws_idle_timeout: Duration::from_secs(10),
        max_body_bytes: 1024 * 1024,
        default_rpm: 2,
        max_asr_per_device: 1,
        max_tts_per_device: 1,
        max_total_audio_streams: 4,
    }
}

#[tokio::test]
async fn end_to_end_chat_sse_auth_rpm_and_ws_relays() {
    let (up_http, up_ws, captured) = spawn_mock_upstreams().await;

    let tmp_dir = std::env::temp_dir().join(format!("doso-vg-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let registry_path = tmp_dir.join("devices.json");
    std::fs::write(
        &registry_path,
        serde_json::to_string_pretty(&json!({
            "devices": {
                "dog-001": {
                    "enabled": true,
                    "token": "robot-token-001",
                    "rpm_limit": 2,
                    "allow_chat": true,
                    "allow_asr": true,
                    "allow_tts": true
                },
                "dog-disabled": {
                    "enabled": false,
                    "token": "robot-token-disabled"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = test_config(&up_http, &up_ws, Some(registry_path));
    let (gw_http, gw_ws, state) = spawn_gateway(cfg).await;
    let client = reqwest::Client::new();

    // 1. Health endpoint works without auth and leaks no secrets
    let health: Value = client
        .get(format!("{gw_http}/voice/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["upstreams"]["chat"], true);
    assert_eq!(health["upstreams"]["asr"], true);
    assert_eq!(health["upstreams"]["tts"], true);

    // 2. Reject invalid token (401) and disabled device (403)
    let bad_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer wrong-token")
        .header("X-Device-Id", "dog-001")
        .json(&json!({"model": "qwen3.5-flash", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNAUTHORIZED);

    let dis_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-disabled")
        .header("X-Device-Id", "dog-disabled")
        .json(&json!({"model": "qwen3.5-flash", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(dis_resp.status(), StatusCode::FORBIDDEN);

    // 3. Valid JSON chat request -> upstream receives vendor DashScope key, NOT robot token
    let json_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .header("X-Voice-Purpose", "search")
        .json(&json!({"model": "qwen-flash", "stream": false, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(json_resp.status(), StatusCode::OK);
    let json_body: Value = json_resp.json().await.unwrap();
    assert_eq!(json_body["choices"][0]["message"]["content"], "upstream-json-ok");

    // 4. Valid SSE streaming chat request
    let sse_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .json(&json!({"model": "qwen3.5-flash", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert_eq!(
        sse_resp.headers().get("x-accel-buffering").and_then(|v| v.to_str().ok()),
        Some("no")
    );
    let sse_text = sse_resp.text().await.unwrap();
    assert!(sse_text.contains("云网关正常"));

    let auths = captured.chat_auth_headers.lock().await.clone();
    assert_eq!(auths, vec!["Bearer vendor-dashscope-secret", "Bearer vendor-dashscope-secret"]);

    // 5. Third chat request in same minute hits per-device rpm_limit=2 (429)
    let limited = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .json(&json!({"model": "qwen3.5-flash", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // 6. ASR WebSocket bidirectional relay: strips robot token & injects Volcengine ASR credentials
    let mut asr_req = format!("{gw_ws}/voice/v1/asr").into_client_request().unwrap();
    asr_req.headers_mut().insert("authorization", HeaderValue::from_static("Bearer robot-token-001"));
    asr_req.headers_mut().insert("x-device-id", HeaderValue::from_static("dog-001"));
    asr_req.headers_mut().insert("x-api-resource-id", HeaderValue::from_static("volc.seedasr.sauc.duration"));
    asr_req.headers_mut().insert("x-api-connect-id", HeaderValue::from_static("conn-asr-1"));
    let (mut asr_ws, _) = connect_async(asr_req).await.unwrap();

    // Concurrent second ASR stream for same device is rejected (max_asr_per_device = 1)
    let mut asr_req2 = format!("{gw_ws}/voice/v1/asr").into_client_request().unwrap();
    asr_req2.headers_mut().insert("authorization", HeaderValue::from_static("Bearer robot-token-001"));
    asr_req2.headers_mut().insert("x-device-id", HeaderValue::from_static("dog-001"));
    let err_second = connect_async(asr_req2).await;
    assert!(err_second.is_err(), "second concurrent ASR stream should be rejected");

    asr_ws.send(TungMessage::Binary(b"pcm-frame-1".to_vec().into())).await.unwrap();
    let echoed = asr_ws.next().await.unwrap().unwrap();
    assert_eq!(echoed, TungMessage::Binary(b"ASR-ACK:pcm-frame-1".to_vec().into()));
    asr_ws.close(None).await.unwrap();

    // Verify upstream received vendor ASR credentials and NEVER robot token
    let asr_hdrs = captured.asr_headers.lock().await.clone();
    assert!(asr_hdrs.iter().any(|(k, v)| k == "x-api-app-key" && v == "vendor-asr-app"));
    assert!(asr_hdrs.iter().any(|(k, v)| k == "x-api-access-key" && v == "vendor-asr-secret"));
    assert!(asr_hdrs.iter().any(|(k, v)| k == "x-api-connect-id" && v == "conn-asr-1"));
    assert!(!asr_hdrs.iter().any(|(k, _)| k == "authorization"));

    // 7. TTS WebSocket bidirectional relay
    let mut tts_req = format!("{gw_ws}/voice/v1/tts").into_client_request().unwrap();
    tts_req.headers_mut().insert("authorization", HeaderValue::from_static("Bearer robot-token-001"));
    tts_req.headers_mut().insert("x-device-id", HeaderValue::from_static("dog-001"));
    tts_req.headers_mut().insert("x-api-connect-id", HeaderValue::from_static("conn-tts-1"));
    let (mut tts_ws, _) = connect_async(tts_req).await.unwrap();
    tts_ws.send(TungMessage::Binary(b"tts-hello".to_vec().into())).await.unwrap();
    let tts_echo = tts_ws.next().await.unwrap().unwrap();
    assert_eq!(tts_echo, TungMessage::Binary(b"TTS-PCM:tts-hello".to_vec().into()));
    tts_ws.close(None).await.unwrap();

    let tts_hdrs = captured.tts_headers.lock().await.clone();
    assert!(tts_hdrs.iter().any(|(k, v)| k == "x-api-app-key" && v == "vendor-tts-app"));
    assert!(tts_hdrs.iter().any(|(k, v)| k == "x-api-access-key" && v == "vendor-tts-secret"));
    assert!(!tts_hdrs.iter().any(|(k, _)| k == "authorization"));

    // Wait briefly for relay tasks to drop RAII stream permits
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(state.streams.active_counts(), (0, 0, 0));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
