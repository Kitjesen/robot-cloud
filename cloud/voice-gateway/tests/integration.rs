use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::Query;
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

use doso_voice_gateway::auth::{SignedTokenClaims, mint_signed_token};
use doso_voice_gateway::config::VoiceGatewayConfig;
use doso_voice_gateway::{AppState, build_router};

#[derive(Default)]
struct CapturedUpstream {
    chat_auth_headers: Mutex<Vec<String>>,
    chat_models: Mutex<Vec<String>>,
    backup_models: Mutex<Vec<String>>,
    asr_headers: Mutex<Vec<(String, String)>>,
    tts_headers: Mutex<Vec<(String, String)>>,
    realtime_headers: Mutex<Vec<(String, String)>>,
    realtime_models: Mutex<Vec<String>>,
    fail_primary_next: AtomicUsize,
}

async fn spawn_mock_upstreams() -> (String, String, Arc<CapturedUpstream>) {
    let captured = Arc::new(CapturedUpstream::default());

    let cap_chat = Arc::clone(&captured);
    let cap_backup = Arc::clone(&captured);
    let cap_asr = Arc::clone(&captured);
    let cap_tts = Arc::clone(&captured);
    let cap_rt = Arc::clone(&captured);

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
                    let model = parsed
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("qwen3.5-flash")
                        .to_string();
                    cap.chat_models.lock().await.push(model.clone());

                    if cap
                        .fail_primary_next
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                            if v > 0 { Some(v - 1) } else { None }
                        })
                        .is_ok()
                    {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({"error": "simulated_503"})),
                        )
                            .into_response();
                    }

                    if parsed.get("stream").and_then(Value::as_bool).unwrap_or(false) {
                        let sse = concat!(
                            "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{\"content\":\"，云网关正常\"}}]}\n\n",
                            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":15,\"total_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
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
                            "model": model,
                            "choices": [{"message": {"role": "assistant", "content": "upstream-json-ok"}}],
                            "usage": {
                                "prompt_tokens": 12,
                                "completion_tokens": 8,
                                "total_tokens": 20,
                                "prompt_tokens_details": {"cached_tokens": 6}
                            }
                        }))
                        .into_response()
                    }
                }
            }),
        )
        .route(
            "/backup/chat/completions",
            post(move |_headers: HeaderMap, body: Bytes| {
                let cap = Arc::clone(&cap_backup);
                async move {
                    let parsed: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let model = parsed
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("backup-model")
                        .to_string();
                    cap.backup_models.lock().await.push(model.clone());
                    axum::Json(json!({
                        "id": "chatcmpl-backup",
                        "model": model,
                        "choices": [{"message": {"role": "assistant", "content": "backup-failover-ok"}}],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}
                    }))
                    .into_response()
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
                                AxumMessage::Binary(data) => {
                                    let mut echoed = b"ASR-ACK:".to_vec();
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
        )
        .route(
            "/dashscope/realtime",
            get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>, ws: WebSocketUpgrade| {
                let cap = Arc::clone(&cap_rt);
                async move {
                    if let Some(m) = q.get("model") {
                        cap.realtime_models.lock().await.push(m.clone());
                    }
                    let mut list = cap.realtime_headers.lock().await;
                    for (k, v) in &headers {
                        if let Ok(s) = v.to_str() {
                            list.push((k.as_str().to_string(), s.to_string()));
                        }
                    }
                    drop(list);
                    ws.on_upgrade(|mut sock| async move {
                        while let Some(Ok(msg)) = sock.next().await {
                            match msg {
                                AxumMessage::Text(txt) => {
                                    let reply = format!("RT-ECHO:{txt}");
                                    let _ = sock.send(AxumMessage::Text(reply.into())).await;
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

    (format!("http://{addr}"), format!("ws://{addr}"), captured)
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
    state_dir: Option<std::path::PathBuf>,
    remote_config_path: Option<std::path::PathBuf>,
) -> VoiceGatewayConfig {
    let mut routes = HashMap::new();
    routes.insert(
        "purpose:digest".to_string(),
        "qwen-digest-aliased".to_string(),
    );
    VoiceGatewayConfig {
        bind: "127.0.0.1:0".to_string(),
        device_registry_path: registry_path,
        shared_token: None,
        token_signing_secret: Some("super-hmac-secret-test".to_string()),
        token_signing_keys: HashMap::new(),
        admin_token: None,
        state_dir,
        remote_config_path,
        routes_path: None,
        deepseek_api_key: None,
        deepseek_url: format!("{up_http}/deepseek/chat/completions"),
        dashscope_url: format!("{up_http}/dashscope/chat/completions"),
        dashscope_api_key: Some("vendor-dashscope-secret".to_string()),
        dashscope_fallback_model: Some("qwen-flash".to_string()),
        moonshot_url: format!("{up_http}/backup/chat/completions"),
        moonshot_api_key: None,
        fallback_chat_url: Some(format!("{up_http}/backup/chat/completions")),
        fallback_chat_api_key: Some("vendor-backup-secret".to_string()),
        fallback_chat_model: Some("backup-fast".to_string()),
        model_routes: routes,
        volc_asr_ws_url: format!("{up_ws}/volc/asr"),
        volc_asr_api_key: None,
        volc_asr_app_id: Some("vendor-asr-app".to_string()),
        volc_asr_access_token: Some("vendor-asr-secret".to_string()),
        volc_asr_resource_id: "volc.seedasr.sauc.duration".to_string(),
        huoshan_ws_url: format!("{up_ws}/volc/tts"),
        huoshan_app_id: Some("vendor-tts-app".to_string()),
        huoshan_access_token: Some("vendor-tts-secret".to_string()),
        huoshan_resource_id: "volc.service_type.10029".to_string(),
        realtime_ws_url: format!("{up_ws}/dashscope/realtime"),
        realtime_default_model: "qwen3-omni-flash-realtime".to_string(),
        realtime_api_key: Some("vendor-realtime-secret".to_string()),
        chat_timeout: Duration::from_secs(10),
        ws_idle_timeout: Duration::from_secs(10),
        max_body_bytes: 1024 * 1024,
        default_rpm: 20,
        default_daily_tokens: 100_000,
        default_daily_audio_sec: 3600,
        max_asr_per_device: 1,
        max_tts_per_device: 1,
        max_realtime_per_device: 1,
        max_total_audio_streams: 4,
        cb_failure_threshold: 2,
        cb_cooldown: Duration::from_secs(30),
    }
}

#[tokio::test]
async fn end_to_end_v2_auth_hmac_failover_metering_and_realtime_ws() {
    let (up_http, up_ws, captured) = spawn_mock_upstreams().await;

    let tmp_dir = std::env::temp_dir().join(format!("doso-vg-v2-{}", uuid::Uuid::new_v4()));
    let state_dir = tmp_dir.join("state");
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
                    "daily_token_limit": 40,
                    "allow_chat": true,
                    "allow_asr": true,
                    "allow_tts": true,
                    "allow_realtime": true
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

    let remote_cfg_path = tmp_dir.join("remote-config.json");
    std::fs::write(
        &remote_cfg_path,
        serde_json::to_string_pretty(&json!({
            "version": "2026-12-03.1",
            "global": {
                "extra_hotwords": ["寅成智能"],
                "system_prompt_patch": "今天在展厅演示，语气简洁大方。",
                "feature_flags": {"realtime_s2s": false}
            },
            "devices": {
                "dog-001": {
                    "extra_hotwords": ["一号展台"],
                    "feature_flags": {"realtime_s2s": true}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let cfg = test_config(
        &up_http,
        &up_ws,
        Some(registry_path),
        Some(state_dir.clone()),
        Some(remote_cfg_path),
    );
    let (gw_http, gw_ws, state) = spawn_gateway(cfg).await;
    let client = reqwest::Client::new();

    // 1. Health endpoint reports v2 + realtime + signed_tokens enabled
    let health: Value = client
        .get(format!("{gw_http}/voice/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["version"], "v2");
    assert_eq!(health["upstreams"]["realtime"], true);
    assert_eq!(health["auth"]["signed_tokens"], true);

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

    // 3. Valid JSON chat request with purpose:digest triggers cloud model aliasing (20 tokens) + X-Turn-Id tracing
    let json_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .header("X-Voice-Purpose", "digest")
        .header("X-Turn-Id", "turn-trace-0001")
        .json(&json!({"model": "qwen3.5-flash", "stream": false, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(json_resp.status(), StatusCode::OK);
    assert_eq!(
        json_resp
            .headers()
            .get("x-turn-id")
            .and_then(|v| v.to_str().ok()),
        Some("turn-trace-0001")
    );
    let json_body: Value = json_resp.json().await.unwrap();
    assert_eq!(json_body["model"], "qwen-digest-aliased");

    // 3b. Remote hot-config GET /voice/v1/config + ETag / 304 Not Modified
    let cfg_resp = client
        .get(format!("{gw_http}/voice/v1/config"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_resp.status(), StatusCode::OK);
    let etag = cfg_resp
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    let cfg_json: Value = cfg_resp.json().await.unwrap();
    assert_eq!(cfg_json["version"], "2026-12-03.1");
    assert_eq!(cfg_json["feature_flags"]["realtime_s2s"], true);
    assert_eq!(cfg_json["extra_hotwords"], json!(["寅成智能", "一号展台"]));

    let cfg_304 = client
        .get(format!("{gw_http}/voice/v1/config"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .header(header::IF_NONE_MATCH, etag)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_304.status(), StatusCode::NOT_MODIFIED);

    // 3c. Failure-triggered blackbox telemetry POST /voice/v1/telemetry/event
    let bb_resp = client
        .post(format!("{gw_http}/voice/v1/telemetry/event"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .header("X-Turn-Id", "turn-trace-0001")
        .json(&json!({"trigger": "slow_turn", "turn_id": "turn-trace-0001", "total_ms": 2840}))
        .send()
        .await
        .unwrap();
    assert_eq!(bb_resp.status(), StatusCode::ACCEPTED);

    // 4. Valid SSE streaming chat request records 25 tokens (total 45 > daily_token_limit 40)
    let sse_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", "Bearer robot-token-001")
        .header("X-Device-Id", "dog-001")
        .json(&json!({"model": "qwen3.5-flash", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_text = sse_resp.text().await.unwrap();
    assert!(sse_text.contains("云网关正常"));
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 5. Short-lived HMAC-SHA256 signed token tests
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let valid_signed = mint_signed_token(
        "super-hmac-secret-test",
        &SignedTokenClaims {
            did: "dog-signed-002".to_string(),
            exp: now_sec + 3600,
            kid: None,
            rpm: Some(10),
            daily_token_limit: Some(1000),
            daily_audio_sec_limit: Some(600),
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let expired_signed = mint_signed_token(
        "super-hmac-secret-test",
        &SignedTokenClaims {
            did: "dog-signed-002".to_string(),
            exp: now_sec - 10,
            kid: None,
            rpm: None,
            daily_token_limit: None,
            daily_audio_sec_limit: None,
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let revoked_signed = mint_signed_token(
        "super-hmac-secret-test",
        &SignedTokenClaims {
            did: "dog-disabled".to_string(),
            exp: now_sec + 3600,
            kid: None,
            rpm: None,
            daily_token_limit: None,
            daily_audio_sec_limit: None,
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );

    // Expired signed token -> 401
    let exp_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {expired_signed}"))
        .header("X-Device-Id", "dog-signed-002")
        .json(&json!({"model": "qwen3.5-flash", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), StatusCode::UNAUTHORIZED);

    // Kill-switch: disabled in registry overrides valid signed token -> 403
    let rev_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {revoked_signed}"))
        .header("X-Device-Id", "dog-disabled")
        .json(&json!({"model": "qwen3.5-flash", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(rev_resp.status(), StatusCode::FORBIDDEN);

    // 6. Automatic multi-provider failover: fail both DashScope primary + DashScope fallback -> hits backup!
    captured.fail_primary_next.store(2, Ordering::SeqCst);
    let fb_resp = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {valid_signed}"))
        .header("X-Device-Id", "dog-signed-002")
        .json(&json!({"model": "qwen3.5-flash", "stream": false, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(fb_resp.status(), StatusCode::OK);
    assert_eq!(
        fb_resp
            .headers()
            .get("x-doso-failover")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let fb_body: Value = fb_resp.json().await.unwrap();
    assert_eq!(
        fb_body["choices"][0]["message"]["content"],
        "backup-failover-ok"
    );

    // 7. Daily token budget guard: dog-signed-003 with limit=10 gets blocked on second call
    let tight_budget_tok = mint_signed_token(
        "super-hmac-secret-test",
        &SignedTokenClaims {
            did: "dog-tight-003".to_string(),
            exp: now_sec + 3600,
            kid: None,
            rpm: Some(10),
            daily_token_limit: Some(15),
            daily_audio_sec_limit: None,
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let first_tight = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {tight_budget_tok}"))
        .header("X-Device-Id", "dog-tight-003")
        .json(&json!({"model": "qwen3.5-flash", "stream": false, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(first_tight.status(), StatusCode::OK); // uses 20 tokens > 15
    let second_tight = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {tight_budget_tok}"))
        .header("X-Device-Id", "dog-tight-003")
        .json(&json!({"model": "qwen3.5-flash", "stream": false, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(second_tight.status(), StatusCode::TOO_MANY_REQUESTS);
    let tight_err: Value = second_tight.json().await.unwrap();
    assert_eq!(tight_err["error"]["code"], "daily_token_budget_exceeded");

    // 8. ASR, TTS, and Realtime S2S WebSocket relays
    let mut asr_req = format!("{gw_ws}/voice/v1/asr")
        .into_client_request()
        .unwrap();
    asr_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {valid_signed}")).unwrap(),
    );
    asr_req
        .headers_mut()
        .insert("x-device-id", HeaderValue::from_static("dog-signed-002"));
    let (mut asr_ws, _) = connect_async(asr_req).await.unwrap();
    asr_ws
        .send(TungMessage::Binary(b"pcm-1".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        asr_ws.next().await.unwrap().unwrap(),
        TungMessage::Binary(b"ASR-ACK:pcm-1".to_vec().into())
    );
    asr_ws.close(None).await.unwrap();

    let mut tts_req = format!("{gw_ws}/voice/v1/tts")
        .into_client_request()
        .unwrap();
    tts_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {valid_signed}")).unwrap(),
    );
    tts_req
        .headers_mut()
        .insert("x-device-id", HeaderValue::from_static("dog-signed-002"));
    let (mut tts_ws, _) = connect_async(tts_req).await.unwrap();
    tts_ws
        .send(TungMessage::Binary(b"tts-1".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        tts_ws.next().await.unwrap().unwrap(),
        TungMessage::Binary(b"TTS-PCM:tts-1".to_vec().into())
    );
    tts_ws.close(None).await.unwrap();

    // Realtime S2S WebSocket with ?model=qwen3-omni-flash-realtime
    let mut rt_req = format!("{gw_ws}/voice/v1/realtime?model=qwen3-omni-flash-realtime")
        .into_client_request()
        .unwrap();
    rt_req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {valid_signed}")).unwrap(),
    );
    rt_req
        .headers_mut()
        .insert("x-device-id", HeaderValue::from_static("dog-signed-002"));
    let (mut rt_ws, _) = connect_async(rt_req).await.unwrap();
    rt_ws
        .send(TungMessage::Text("{\"type\":\"session.update\"}".into()))
        .await
        .unwrap();
    assert_eq!(
        rt_ws.next().await.unwrap().unwrap(),
        TungMessage::Text("RT-ECHO:{\"type\":\"session.update\"}".into())
    );
    rt_ws.close(None).await.unwrap();

    let rt_hdrs = captured.realtime_headers.lock().await.clone();
    assert!(
        rt_hdrs
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer vendor-realtime-secret")
    );
    let rt_models = captured.realtime_models.lock().await.clone();
    assert_eq!(rt_models, vec!["qwen3-omni-flash-realtime"]);

    // 9. Flush & verify Prometheus metrics + persisted audit/daily ledger files
    tokio::time::sleep(Duration::from_millis(80)).await;
    state.metering.flush_now();
    assert_eq!(state.streams.active_counts(), (0, 0, 0, 0));
    assert!(state_dir.join("daily-usage.json").is_file());
    assert!(state_dir.join("usage-audit.jsonl").is_file());
    assert!(state_dir.join("blackbox-events.jsonl").is_file());
    let audit_text = std::fs::read_to_string(state_dir.join("usage-audit.jsonl")).unwrap();
    assert!(audit_text.contains("\"turn_id\":\"turn-trace-0001\""));

    let prom_text = client
        .get(format!("{gw_http}/metrics/prom"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(prom_text.contains("doso_voice_chat_failovers_total 1"));
    assert!(prom_text.contains("doso_voice_ws_sessions_total{channel=\"realtime\"} 1"));
    assert!(prom_text.contains("doso_voice_rejected_total{reason=\"budget\"} 1"));
    assert!(prom_text.contains("doso_voice_config_polls_total 2"));
    assert!(prom_text.contains("doso_voice_blackbox_events_total 1"));
    assert!(prom_text.contains("doso_voice_daily_cached_tokens_total 16"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn p0_hardening_dual_kid_rotation_multi_tenant_config_cached_tokens_and_pii_scrubbing() {
    let (up_http, up_ws, _captured) = spawn_mock_upstreams().await;

    let tmp_dir = std::env::temp_dir().join(format!("doso-vg-p0-{}", uuid::Uuid::new_v4()));
    let state_dir = tmp_dir.join("state");
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let remote_cfg_path = tmp_dir.join("remote-config.json");
    std::fs::write(
        &remote_cfg_path,
        serde_json::to_string_pretty(&json!({
            "version": "2026-12-03.p0",
            "global": {
                "extra_hotwords": ["寅成智能"],
                "rag_abstention_min_score": 0.45
            },
            "tenants": {
                "expo_a": {
                    "extra_hotwords": ["复旦新工科"],
                    "prompt_charter": "你是A展厅接待助手，严格基于知识库回答。",
                    "rag_abstention_min_score": 0.65,
                    "knowledge_pack": {
                        "version": "expo-a-v1",
                        "items": [
                            {"id": "a1", "title": "展位", "content": "位于A馆1号门"}
                        ]
                    }
                },
                "expo_b": {
                    "extra_hotwords": ["张江科学城"],
                    "prompt_charter": "你是B展厅接待助手。",
                    "knowledge_pack": {
                        "version": "expo-b-v1",
                        "items": [
                            {"id": "b1", "title": "展位", "content": "位于B馆2号门"}
                        ]
                    }
                }
            },
            "devices": {
                "dog-tenant-a": {
                    "tenant_id": "expo_a",
                    "extra_hotwords": ["一号机"]
                },
                "dog-tenant-b": {
                    "tenant_id": "expo_b"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let mut cfg = test_config(
        &up_http,
        &up_ws,
        None,
        Some(state_dir.clone()),
        Some(remote_cfg_path),
    );
    cfg.token_signing_secret = None;
    cfg.token_signing_keys
        .insert("k1".to_string(), "secret-key-k1-rotation".to_string());
    cfg.token_signing_keys
        .insert("k2".to_string(), "secret-key-k2-rotation".to_string());

    let (gw_http, _gw_ws, state) = spawn_gateway(cfg).await;
    let client = reqwest::Client::new();

    // 1. /voice/healthz reports 2 active signing keys
    let health: Value = client
        .get(format!("{gw_http}/voice/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["auth"]["signed_tokens"], true);
    assert_eq!(health["auth"]["active_signing_keys"], 2);

    // 2. Dual-key HMAC rotation: both k1 and k2 accepted; mismatched or unknown kid rejected
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let tok_k1 = mint_signed_token(
        "secret-key-k1-rotation",
        &SignedTokenClaims {
            did: "dog-tenant-a".to_string(),
            exp: now_sec + 3600,
            kid: Some("k1".to_string()),
            rpm: Some(30),
            daily_token_limit: Some(100_000),
            daily_audio_sec_limit: Some(3600),
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let tok_k2 = mint_signed_token(
        "secret-key-k2-rotation",
        &SignedTokenClaims {
            did: "dog-tenant-b".to_string(),
            exp: now_sec + 3600,
            kid: Some("k2".to_string()),
            rpm: Some(30),
            daily_token_limit: Some(100_000),
            daily_audio_sec_limit: Some(3600),
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let tok_wrong_kid = mint_signed_token(
        "secret-key-k2-rotation",
        &SignedTokenClaims {
            did: "dog-tenant-a".to_string(),
            exp: now_sec + 3600,
            kid: Some("k1".to_string()),
            rpm: None,
            daily_token_limit: None,
            daily_audio_sec_limit: None,
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );
    let tok_unknown_kid = mint_signed_token(
        "secret-key-k2-rotation",
        &SignedTokenClaims {
            did: "dog-tenant-a".to_string(),
            exp: now_sec + 3600,
            kid: Some("k99".to_string()),
            rpm: None,
            daily_token_limit: None,
            daily_audio_sec_limit: None,
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );

    let r_k1 = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {tok_k1}"))
        .header("X-Device-Id", "dog-tenant-a")
        .json(&json!({"model": "qwen3.5-flash", "stream": false, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_k1.status(), StatusCode::OK);

    let r_k2 = client
        .post(format!("{gw_http}/voice/v1/chat/completions"))
        .header("Authorization", format!("Bearer {tok_k2}"))
        .header("X-Device-Id", "dog-tenant-b")
        .json(&json!({"model": "qwen3.5-flash", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r_k2.status(), StatusCode::OK);
    let _ = r_k2.text().await.unwrap();

    for bad_tok in [&tok_wrong_kid, &tok_unknown_kid] {
        let bad = client
            .post(format!("{gw_http}/voice/v1/chat/completions"))
            .header("Authorization", format!("Bearer {bad_tok}"))
            .header("X-Device-Id", "dog-tenant-a")
            .json(&json!({"model": "qwen3.5-flash", "messages": []}))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
    }

    // 3. Multi-tenant config merge (global -> tenant -> device) + ETag isolation
    let cfg_a_resp = client
        .get(format!("{gw_http}/voice/v1/config"))
        .header("Authorization", format!("Bearer {tok_k1}"))
        .header("X-Device-Id", "dog-tenant-a")
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_a_resp.status(), StatusCode::OK);
    let etag_a = cfg_a_resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cfg_a: Value = cfg_a_resp.json().await.unwrap();
    assert_eq!(cfg_a["tenant_id"], "expo_a");
    assert_eq!(
        cfg_a["prompt_charter"],
        "你是A展厅接待助手，严格基于知识库回答。"
    );
    assert_eq!(cfg_a["rag_abstention_min_score"], 0.65);
    assert_eq!(cfg_a["knowledge_pack"]["version"], "expo-a-v1");
    assert_eq!(
        cfg_a["extra_hotwords"],
        json!(["寅成智能", "复旦新工科", "一号机"])
    );

    let cfg_b_resp = client
        .get(format!("{gw_http}/voice/v1/config"))
        .header("Authorization", format!("Bearer {tok_k2}"))
        .header("X-Device-Id", "dog-tenant-b")
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_b_resp.status(), StatusCode::OK);
    let etag_b = cfg_b_resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cfg_b: Value = cfg_b_resp.json().await.unwrap();
    assert_eq!(cfg_b["tenant_id"], "expo_b");
    assert_eq!(cfg_b["knowledge_pack"]["version"], "expo-b-v1");
    assert_eq!(cfg_b["rag_abstention_min_score"], 0.45);
    assert_ne!(etag_a, etag_b);

    // 4. Server-side PIPL PII redaction on /voice/v1/telemetry/event
    let pii_resp = client
        .post(format!("{gw_http}/voice/v1/telemetry/event"))
        .header("Authorization", format!("Bearer {tok_k1}"))
        .header("X-Device-Id", "dog-tenant-a")
        .json(&json!({
            "trigger": "pii_audit",
            "note": "联系13812345678 身份证31010119900101123X 邮箱alice@example.com",
            "debug_header": "Bearer topsecret123456 sk-abcdef1234567890 doso1.payload.signature123"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pii_resp.status(), StatusCode::ACCEPTED);

    tokio::time::sleep(Duration::from_millis(60)).await;
    state.metering.flush_now();

    let bb_text = std::fs::read_to_string(state_dir.join("blackbox-events.jsonl")).unwrap();
    assert!(!bb_text.contains("13812345678"));
    assert!(!bb_text.contains("31010119900101123X"));
    assert!(!bb_text.contains("alice@example.com"));
    assert!(!bb_text.contains("topsecret123456"));
    assert!(!bb_text.contains("sk-abcdef1234567890"));
    assert!(!bb_text.contains("doso1.payload.signature123"));
    assert!(bb_text.contains("[PHONE_REDACTED]"));
    assert!(bb_text.contains("[ID_REDACTED]"));
    assert!(bb_text.contains("[EMAIL_REDACTED]"));
    assert!(bb_text.contains("[REDACTED]"));

    // 5. FinOps cached_tokens metering in audit log + Prometheus (6 JSON + 4 SSE = 10)
    let audit_text = std::fs::read_to_string(state_dir.join("usage-audit.jsonl")).unwrap();
    assert!(audit_text.contains("\"cached_tokens\":6"));
    assert!(audit_text.contains("\"cached_tokens\":4"));

    let prom_text = client
        .get(format!("{gw_http}/metrics/prom"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(prom_text.contains("doso_voice_daily_cached_tokens_total 10"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn admin_remote_config_fail_closed_when_token_unset() {
    let (up_http, up_ws, _captured) = spawn_mock_upstreams().await;
    let tmp_dir = std::env::temp_dir().join(format!("doso-vg-admin-off-{}", uuid::Uuid::new_v4()));
    let state_dir = tmp_dir.join("state");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let remote_cfg_path = tmp_dir.join("remote-config.json");
    std::fs::write(&remote_cfg_path, r#"{"version":"v1"}"#).unwrap();

    let cfg = test_config(
        &up_http,
        &up_ws,
        None,
        Some(state_dir),
        Some(remote_cfg_path),
    );
    let (gw_http, _gw_ws, _state) = spawn_gateway(cfg).await;
    let client = reqwest::Client::new();

    let health: Value = client
        .get(format!("{gw_http}/voice/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["auth"]["admin_api"], false);

    // GET, PUT, POST rollback, PUT device tenant must all fail closed with 503 admin_api_disabled
    let get_resp = client
        .get(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", "Bearer anything")
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let get_body: Value = get_resp.json().await.unwrap();
    assert_eq!(get_body["error"]["code"], "admin_api_disabled");

    let put_resp = client
        .put(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", "Bearer anything")
        .json(&json!({"version": "v2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let put_body: Value = put_resp.json().await.unwrap();
    assert_eq!(put_body["error"]["code"], "admin_api_disabled");

    let rb_resp = client
        .post(format!("{gw_http}/voice/admin/v1/config/rollback"))
        .header("Authorization", "Bearer anything")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(rb_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let tenant_resp = client
        .put(format!("{gw_http}/voice/admin/v1/devices/dog-001/tenant"))
        .header("Authorization", "Bearer anything")
        .json(&json!({"tenant_id": "expo_a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(tenant_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn admin_remote_config_crud_live_reload_device_tenant_and_rollback() {
    let (up_http, up_ws, _captured) = spawn_mock_upstreams().await;
    let tmp_dir = std::env::temp_dir().join(format!("doso-vg-admin-on-{}", uuid::Uuid::new_v4()));
    let state_dir = tmp_dir.join("state");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let remote_cfg_path = tmp_dir.join("remote-config.json");
    let initial_cfg = json!({
        "version": "2026-12-04.1",
        "global": {
            "extra_hotwords": ["寅成智能"],
            "rag_abstention_min_score": 0.45
        },
        "tenants": {
            "expo_a": {
                "extra_hotwords": ["A展厅"],
                "prompt_charter": "A展厅接待"
            },
            "expo_b": {
                "extra_hotwords": ["B展厅"],
                "prompt_charter": "B展厅接待"
            }
        },
        "devices": {
            "thunder-001": {
                "tenant_id": "expo_a",
                "extra_hotwords": ["一号犬"]
            }
        }
    });
    std::fs::write(
        &remote_cfg_path,
        serde_json::to_string_pretty(&initial_cfg).unwrap(),
    )
    .unwrap();

    let admin_secret = "admin-control-plane-secret-999";
    let mut cfg = test_config(
        &up_http,
        &up_ws,
        None,
        Some(state_dir.clone()),
        Some(remote_cfg_path.clone()),
    );
    cfg.admin_token = Some(admin_secret.to_string());
    let (gw_http, _gw_ws, _state) = spawn_gateway(cfg).await;
    let client = reqwest::Client::new();

    // 1. Auth enforcement: missing token & wrong token -> 401 unauthorized
    for auth_hdr in [None, Some("Bearer wrong-admin-token"), Some("Basic abc")] {
        let mut req = client.get(format!("{gw_http}/voice/admin/v1/config"));
        if let Some(h) = auth_hdr {
            req = req.header("Authorization", h);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"]["code"], "unauthorized");
    }

    // Mint robot token for thunder-001 to observe live ETag & tenant changes
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let robot_tok = mint_signed_token(
        "super-hmac-secret-test",
        &SignedTokenClaims {
            did: "thunder-001".to_string(),
            exp: now_sec + 3600,
            kid: None,
            rpm: Some(60),
            daily_token_limit: Some(100_000),
            daily_audio_sec_limit: Some(3600),
            allow_chat: true,
            allow_asr: true,
            allow_tts: true,
            allow_realtime: true,
        },
    );

    let poll_robot = |c: &reqwest::Client, inm: Option<&str>| {
        let mut r = c
            .get(format!("{gw_http}/voice/v1/config"))
            .header("Authorization", format!("Bearer {robot_tok}"))
            .header("X-Device-Id", "thunder-001");
        if let Some(etag) = inm {
            r = r.header(header::IF_NONE_MATCH, etag);
        }
        r.send()
    };

    let init_poll = poll_robot(&client, None).await.unwrap();
    assert_eq!(init_poll.status(), StatusCode::OK);
    let etag_v1 = init_poll
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let body_v1: Value = init_poll.json().await.unwrap();
    assert_eq!(body_v1["version"], "2026-12-04.1");
    assert_eq!(body_v1["tenant_id"], "expo_a");
    assert_eq!(body_v1["prompt_charter"], "A展厅接待");

    // 2. GET /voice/admin/v1/config returns current config + empty snapshots
    let admin_get = client
        .get(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .send()
        .await
        .unwrap();
    assert_eq!(admin_get.status(), StatusCode::OK);
    let admin_get_json: Value = admin_get.json().await.unwrap();
    assert_eq!(admin_get_json["ok"], true);
    assert_eq!(admin_get_json["config"]["version"], "2026-12-04.1");
    assert_eq!(admin_get_json["snapshots"], json!([]));

    // 3. Validation guards: malformed JSON -> 400, unknown top-level field -> 400, >256 KiB -> 413
    let bad_json = client
        .put(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .body("{not-valid-json")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), StatusCode::BAD_REQUEST);

    let unknown_field = client
        .put(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({"version": "v-bad", "rogue_field": 123}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_field.status(), StatusCode::BAD_REQUEST);
    let uf_json: Value = unknown_field.json().await.unwrap();
    assert_eq!(uf_json["error"]["code"], "invalid_config");

    let oversized = format!(
        r#"{{"version":"big","global":{{"system_prompt_patch":"{}"}}}}"#,
        "x".repeat(270 * 1024)
    );
    let too_big = client
        .put(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .body(oversized)
        .send()
        .await
        .unwrap();
    assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let tb_json: Value = too_big.json().await.unwrap();
    assert_eq!(tb_json["error"]["code"], "payload_too_large");

    // 4. Live PUT /voice/admin/v1/config snapshots v1, replaces atomically, reloads cache immediately
    let v2_cfg = json!({
        "version": "2026-12-04.2",
        "global": {
            "extra_hotwords": ["寅成智能", "云控热更新"],
            "rag_abstention_min_score": 0.55
        },
        "tenants": {
            "expo_a": {
                "extra_hotwords": ["A展厅"],
                "prompt_charter": "A展厅接待-v2"
            },
            "expo_b": {
                "extra_hotwords": ["B展厅"],
                "prompt_charter": "B展厅接待-v2"
            }
        },
        "devices": {
            "thunder-001": {
                "tenant_id": "expo_a",
                "extra_hotwords": ["一号犬"]
            }
        }
    });
    let put_v2 = client
        .put(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&v2_cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(put_v2.status(), StatusCode::OK);
    let put_v2_json: Value = put_v2.json().await.unwrap();
    assert_eq!(put_v2_json["ok"], true);
    assert_eq!(put_v2_json["version"], "2026-12-04.2");
    let snap_v1 = put_v2_json["backup_snapshot"].as_str().unwrap().to_string();
    assert!(snap_v1.ends_with("-2026-12-04.1.json"), "snap={snap_v1}");
    assert!(
        state_dir
            .join("remote-config-history")
            .join(&snap_v1)
            .is_file()
    );

    // Robot immediately gets 200 (not 304) with old ETag, and new ETag/version/prompt_charter
    let poll_v2 = poll_robot(&client, Some(&etag_v1)).await.unwrap();
    assert_eq!(poll_v2.status(), StatusCode::OK);
    let etag_v2 = poll_v2
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert_ne!(etag_v2, etag_v1);
    let body_v2: Value = poll_v2.json().await.unwrap();
    assert_eq!(body_v2["version"], "2026-12-04.2");
    assert_eq!(body_v2["prompt_charter"], "A展厅接待-v2");
    assert_eq!(
        poll_robot(&client, Some(&etag_v2)).await.unwrap().status(),
        StatusCode::NOT_MODIFIED
    );

    // 5. PUT /voice/admin/v1/devices/{device_id}/tenant atomically moves thunder-001 -> expo_b
    let put_tenant = client
        .put(format!(
            "{gw_http}/voice/admin/v1/devices/thunder-001/tenant"
        ))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({"tenant_id": "expo_b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_tenant.status(), StatusCode::OK);
    let put_tenant_json: Value = put_tenant.json().await.unwrap();
    assert_eq!(put_tenant_json["ok"], true);
    assert_eq!(put_tenant_json["device_id"], "thunder-001");
    assert_eq!(put_tenant_json["tenant_id"], "expo_b");
    let etag_v2_b = put_tenant_json["etag"].as_str().unwrap().to_string();
    assert_ne!(etag_v2_b, etag_v2);
    assert!(put_tenant_json["backup_snapshot"].as_str().is_some());

    // Robot immediately receives expo_b charter while preserving its existing device hotwords
    let poll_v2_b = poll_robot(&client, Some(&etag_v2)).await.unwrap();
    assert_eq!(poll_v2_b.status(), StatusCode::OK);
    assert_eq!(
        poll_v2_b
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap(),
        etag_v2_b
    );
    let body_v2_b: Value = poll_v2_b.json().await.unwrap();
    assert_eq!(body_v2_b["tenant_id"], "expo_b");
    assert_eq!(body_v2_b["prompt_charter"], "B展厅接待-v2");
    assert_eq!(
        body_v2_b["extra_hotwords"],
        json!(["寅成智能", "云控热更新", "B展厅", "一号犬"])
    );

    // 6. Rollback guards (path traversal -> 400, missing -> 404)
    let bad_rb = client
        .post(format!("{gw_http}/voice/admin/v1/config/rollback"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({"snapshot": "../remote-config.json"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_rb.status(), StatusCode::BAD_REQUEST);

    let miss_rb = client
        .post(format!("{gw_http}/voice/admin/v1/config/rollback"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({"snapshot": "20990101T000000000000Z-missing.json"}))
        .send()
        .await
        .unwrap();
    assert_eq!(miss_rb.status(), StatusCode::NOT_FOUND);

    // 7. POST /rollback (default latest) reverts device tenant move back to v2 + expo_a
    let rb_latest = client
        .post(format!("{gw_http}/voice/admin/v1/config/rollback"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(rb_latest.status(), StatusCode::OK);
    let poll_after_rb1 = poll_robot(&client, None).await.unwrap();
    assert_eq!(
        poll_after_rb1
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap(),
        etag_v2
    );
    let body_after_rb1: Value = poll_after_rb1.json().await.unwrap();
    assert_eq!(body_after_rb1["tenant_id"], "expo_a");
    assert_eq!(body_after_rb1["version"], "2026-12-04.2");

    // 8. POST /rollback (explicit snap_v1) restores exact initial v1 config & ETag!
    let rb_v1 = client
        .post(format!("{gw_http}/voice/admin/v1/config/rollback"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .json(&json!({"snapshot": snap_v1}))
        .send()
        .await
        .unwrap();
    assert_eq!(rb_v1.status(), StatusCode::OK);
    let rb_v1_json: Value = rb_v1.json().await.unwrap();
    assert_eq!(rb_v1_json["restored_snapshot"], snap_v1);
    assert_eq!(rb_v1_json["version"], "2026-12-04.1");

    let poll_after_rb2 = poll_robot(&client, None).await.unwrap();
    assert_eq!(
        poll_after_rb2
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap(),
        etag_v1
    );
    let body_after_rb2: Value = poll_after_rb2.json().await.unwrap();
    assert_eq!(body_after_rb2["version"], "2026-12-04.1");
    assert_eq!(body_after_rb2["tenant_id"], "expo_a");
    assert_eq!(body_after_rb2["prompt_charter"], "A展厅接待");

    // 9. History pruning caps remote-config-history/ at 20 snapshots
    for i in 1..=23 {
        let resp = client
            .put(format!("{gw_http}/admin/v1/config"))
            .header("Authorization", format!("Bearer {admin_secret}"))
            .json(&json!({"version": format!("prune-{i:02}")}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let final_get: Value = client
        .get(format!("{gw_http}/voice/admin/v1/config"))
        .header("Authorization", format!("Bearer {admin_secret}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(final_get["snapshots"].as_array().unwrap().len(), 20);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

mod model_routing {
    use super::*;
    use axum::extract::Path;
    use reqwest::Method;

    const ADMIN: &str = "test-route-admin";

    struct Fixture {
        gateway: String,
        client: reqwest::Client,
        dir: std::path::PathBuf,
        policy: Value,
        attempts: Arc<Mutex<Vec<String>>>,
    }

    impl Fixture {
        async fn start(outcomes: &[(&'static str, StatusCode, Duration)]) -> Self {
            let outcomes: HashMap<_, _> = outcomes
                .iter()
                .map(|&(model, status, delay)| (model, (status, delay)))
                .collect();
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let captured = Arc::clone(&attempts);
            let upstreams = Router::new().route(
                "/{provider}/chat/completions",
                post(move |Path(provider): Path<String>, headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                    let captured = Arc::clone(&captured);
                    let model = body["model"].as_str().unwrap().to_owned();
                    let (status, delay) = outcomes.get(model.as_str()).copied()
                        .unwrap_or((StatusCode::OK, Duration::ZERO));
                    async move {
                        captured.lock().await.push(format!("{provider}:{model}"));
                        assert_eq!(headers[header::AUTHORIZATION], concat!("Bearer ", env!("CARGO_PKG_NAME")));
                        assert_eq!(headers["x-test-provider"], provider);
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        if status.is_success() && body["stream"] == true {
                            assert_eq!(body["stream_options"]["include_usage"], true);
                            return (
                                [(header::CONTENT_TYPE, "text/event-stream")],
                                "data: {\"choices\":[],\"usage\":{\"total_tokens\":17}}\n\ndata: [DONE]\n\n",
                            ).into_response();
                        }
                        (status, axum::Json(json!({"model":model}))).into_response()
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, upstreams).await.unwrap() });

            // Exercise the shipped chains against separate local provider endpoints.
            let mut policy: Value =
                serde_json::from_str(include_str!("../config/model-routes.example.json")).unwrap();
            for (name, provider) in policy["providers"].as_object_mut().unwrap() {
                provider["base_url"] = json!(format!("http://{addr}/{name}/chat/completions"));
                // Cargo exports this non-secret value in the test process. No shared env mutation.
                provider["api_key_env"] = json!("CARGO_PKG_NAME");
                provider["default_headers"] = json!({"x-test-provider": name});
            }
            let dir = std::env::temp_dir().join(format!("doso-routes-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let routes_path = dir.join("routes.json");
            std::fs::write(&routes_path, serde_json::to_vec(&policy).unwrap()).unwrap();
            let mut config =
                test_config(&format!("http://{addr}"), "", None, Some(dir.clone()), None);
            config.routes_path = Some(routes_path);
            config.shared_token = Some("device-token".into());
            config.admin_token = Some(ADMIN.into());
            config.cb_failure_threshold = 1;
            let (gateway, _, _) = spawn_gateway(config).await;
            Self {
                gateway,
                client: reqwest::Client::new(),
                dir,
                policy,
                attempts,
            }
        }

        fn admin(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
            self.client
                .request(method, format!("{}{path}", self.gateway))
                .bearer_auth(ADMIN)
        }

        async fn chat(&self, purpose: &str, model: &str, stream: bool) -> reqwest::Response {
            let mut req = self
                .client
                .post(format!("{}/voice/v1/chat/completions", self.gateway))
                .bearer_auth("device-token")
                .header("X-Device-Id", "route-test-dog");
            if !purpose.is_empty() {
                req = req.header("X-Voice-Purpose", purpose);
            }
            req.json(&json!({"model": model, "stream": stream, "messages":[{"role":"user","content":"test"}]}))
                .send()
                .await
                .unwrap()
        }

        async fn check_attempts(&self, expected: &[&str]) {
            let mut actual = self.attempts.lock().await;
            assert_eq!(actual.as_slice(), expected);
            actual.clear();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn check_headers(
        response: &reqwest::Response,
        purpose: &str,
        provider: &str,
        model: &str,
        failover: bool,
    ) {
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers["x-doso-route-purpose"], purpose);
        assert_eq!(headers["x-doso-provider"], provider);
        assert_eq!(headers["x-doso-model"], model);
        assert_eq!(
            headers["x-doso-failover"],
            if failover { "true" } else { "false" }
        );
    }

    #[tokio::test]
    async fn fast_chat_fails_over_within_chain_and_meters_stream() {
        let fixture = Fixture::start(&[
            ("qwen3.8-flash", StatusCode::REQUEST_TIMEOUT, Duration::ZERO),
            (
                "qwen3.5-flash",
                StatusCode::TOO_MANY_REQUESTS,
                Duration::ZERO,
            ),
        ])
        .await;
        let response = fixture.chat("chat", "", true).await;
        check_headers(&response, "chat", "deepseek", "deepseek-flash", true);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert!(response.text().await.unwrap().ends_with("data: [DONE]\n\n"));
        fixture
            .check_attempts(&[
                "dashscope:qwen3.8-flash",
                "dashscope:qwen3.5-flash",
                "deepseek:deepseek-flash",
            ])
            .await;
        let metrics = fixture
            .client
            .get(format!("{}/metrics/prom", fixture.gateway))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(metrics.contains("doso_voice_daily_tokens_total 17\n"));
    }

    #[tokio::test]
    async fn smart_failover_opens_only_failed_deployments() {
        let fixture = Fixture::start(&[
            (
                "kimi-k3.1-pro",
                StatusCode::SERVICE_UNAVAILABLE,
                Duration::ZERO,
            ),
            ("qwen4-max", StatusCode::TOO_MANY_REQUESTS, Duration::ZERO),
        ])
        .await;
        let response = fixture.chat("nav_plan", "qwen3.8-flash", false).await;
        check_headers(&response, "nav_plan", "dashscope", "qwen3.8-max", true);
        fixture
            .check_attempts(&[
                "moonshot:kimi-k3.1-pro",
                "dashscope:qwen4-max",
                "dashscope:qwen3.8-max",
            ])
            .await;
        let response = fixture.chat("nav_plan", "", false).await;
        check_headers(&response, "nav_plan", "dashscope", "qwen3.8-max", true);
        fixture.check_attempts(&["dashscope:qwen3.8-max"]).await;

        let response = fixture.chat("chat", "", false).await;
        check_headers(&response, "chat", "dashscope", "qwen3.8-flash", false);
        fixture.check_attempts(&["dashscope:qwen3.8-flash"]).await;
        let view: Value = fixture
            .admin(Method::GET, "/admin/v1/routes")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(view["circuits"]["dashscope:qwen4-max"]["state"], "open");
        assert_eq!(
            view["circuits"]["dashscope:qwen3.8-flash"]["state"],
            "closed"
        );
    }

    #[tokio::test]
    async fn route_admin_put_and_rollback_change_next_chat() {
        let fixture = Fixture::start(&[]).await;
        let view: Value = fixture
            .admin(Method::GET, "/voice/admin/v1/routes")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            view["policy"]["routes"]["chat"]["chain"],
            fixture.policy["routes"]["chat"]["chain"]
        );
        assert_eq!(view["snapshots"], json!([]));
        assert_eq!(view["providers"]["dashscope"], true);
        assert!(!view.to_string().contains(env!("CARGO_PKG_NAME")));
        assert_eq!(
            fixture
                .client
                .get(format!("{}/admin/v1/routes", fixture.gateway))
                .bearer_auth("device-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let response = fixture.chat("chat", "", false).await;
        check_headers(&response, "chat", "dashscope", "qwen3.8-flash", false);
        let mut policy = fixture.policy.clone();
        policy["routes"]["chat"]["chain"] =
            json!([{"provider":"deepseek","model":"reloaded-chat"}]);
        policy["providers"]["standby"] = json!({
            "base_url": policy["providers"]["deepseek"]["base_url"],
            "api_key_env": format!("DOSO_TEST_MISSING_{:X}", uuid::Uuid::new_v4().simple()),
        });
        let mut invalid = policy.clone();
        invalid["providers"]["deepseek"]["api_key"] = json!("invalid-inline-credential");
        let bad = fixture
            .admin(Method::PUT, "/voice/admin/v1/routes")
            .json(&invalid)
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let oversized = fixture
            .admin(Method::PUT, "/voice/admin/v1/routes")
            .body(" ".repeat(256 * 1024 + 1))
            .send()
            .await
            .unwrap();
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let put = fixture
            .admin(Method::PUT, "/voice/admin/v1/routes")
            .json(&policy)
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        let response = fixture.chat("chat", "", false).await;
        check_headers(&response, "chat", "deepseek", "reloaded-chat", false);
        let view: Value = fixture
            .admin(Method::GET, "/admin/v1/routes")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(view["providers"]["standby"], false);
        let snapshots = view["snapshots"].as_array().unwrap();
        assert_eq!(snapshots.len(), 1);
        let path = fixture
            .dir
            .join("model-routes-history")
            .join(snapshots[0].as_str().unwrap());
        let snapshot: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(snapshot, fixture.policy);

        let rollback = fixture
            .admin(Method::POST, "/voice/admin/v1/routes/rollback")
            .send()
            .await
            .unwrap();
        assert_eq!(rollback.status(), StatusCode::OK);
        let response = fixture.chat("chat", "", false).await;
        check_headers(&response, "chat", "dashscope", "qwen3.8-flash", false);
        fixture
            .check_attempts(&[
                "dashscope:qwen3.8-flash",
                "deepseek:reloaded-chat",
                "dashscope:qwen3.8-flash",
            ])
            .await;
    }

    #[tokio::test]
    async fn routes_apply_timeout_and_status_overrides() {
        let fixture = Fixture::start(&[
            ("slow", StatusCode::OK, Duration::from_secs(3)),
            ("busy", StatusCode::SERVICE_UNAVAILABLE, Duration::ZERO),
            ("conflict", StatusCode::CONFLICT, Duration::ZERO),
        ])
        .await;
        let mut policy = fixture.policy.clone();
        for primary in ["slow", "busy", "conflict"] {
            policy["routes"][primary] = json!({
                "timeout_ms": 600, "retry_on_statuses": [409],
                "chain": [{"provider":"dashscope","model":primary},{"provider":"deepseek","model":"backup"}]
            });
        }
        let put = fixture
            .admin(Method::PUT, "/admin/v1/routes")
            .json(&policy)
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        for purpose in ["slow", "conflict"] {
            let response = fixture.chat(purpose, "", false).await;
            check_headers(&response, purpose, "deepseek", "backup", true);
            fixture
                .check_attempts(&[&format!("dashscope:{purpose}"), "deepseek:backup"])
                .await;
        }
        assert_eq!(
            fixture.chat("busy", "", false).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        fixture.check_attempts(&["dashscope:busy"]).await;
    }

    #[tokio::test]
    async fn aliases_without_purpose_and_explicit_route_precedence() {
        let fixture = Fixture::start(&[]).await;
        let mut policy = fixture.policy.clone();
        policy["model_aliases"] = json!({
            "direct": {"provider": "deepseek", "model": "direct-model"},
            "by-name": "kimi-k3.1-pro",
            "new-name": "new-model"
        });
        policy["routes"]["default"] = json!({
            "chain": [{"provider": "deepseek", "model": "catch-all"}]
        });
        let put = fixture
            .admin(Method::PUT, "/admin/v1/routes")
            .json(&policy)
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        for (purpose, alias, selected_route, provider, model) in [
            ("", "direct", "chat", "deepseek", "direct-model"),
            ("", "by-name", "chat", "moonshot", "kimi-k3.1-pro"),
            ("", "new-name", "chat", "dashscope", "new-model"),
            (
                "nav_plan",
                "direct",
                "nav_plan",
                "moonshot",
                "kimi-k3.1-pro",
            ),
            ("unknown", "direct", "default", "deepseek", "catch-all"),
        ] {
            let response = fixture.chat(purpose, alias, false).await;
            check_headers(&response, selected_route, provider, model, false);
            fixture
                .check_attempts(&[&format!("{provider}:{model}")])
                .await;
        }
    }

    #[tokio::test]
    async fn route_admin_requires_token_and_file_setting() {
        let path =
            std::env::temp_dir().join(format!("doso-routes-off-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, include_bytes!("../config/model-routes.example.json")).unwrap();
        let client = reqwest::Client::new();
        for token in [None, Some(ADMIN.into())] {
            let disabled = token.is_none();
            let mut config = test_config("", "", None, None, None);
            config.admin_token = token;
            config.routes_path = disabled.then(|| path.clone());
            let (gateway, _, _) = spawn_gateway(config).await;
            for (method, path) in [
                (Method::GET, "/voice/admin/v1/routes"),
                (Method::PUT, "/admin/v1/routes"),
                (Method::POST, "/admin/v1/routes/rollback"),
            ] {
                let response = client
                    .request(method, format!("{gateway}{path}"))
                    .bearer_auth(ADMIN)
                    .body("{")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                if disabled {
                    let error: Value = response.json().await.unwrap();
                    assert_eq!(error["error"]["code"], "admin_api_disabled");
                }
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
