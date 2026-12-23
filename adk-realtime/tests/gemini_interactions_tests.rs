//! Mock HTTP + WebSocket integration tests for Gemini Live Interactions
//! (`feature = "gemini-interactions"`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adk_core::{
    ApprovalScope, InMemorySpendLedger, RunConfig, SpendKey, SpendLedger, SpendLimits, SpendPeriod,
};
use adk_realtime::audio::{AudioChunk, AudioEncoding, AudioFormat};
use adk_realtime::config::{
    FunctionResponseScheduling, LanguageCode, RealtimeConfig, SessionUpdateConfig, ToolBehavior,
    ToolDefinition,
};
use adk_realtime::events::{ClientEvent, ServerEvent, ToolResponse};
use adk_realtime::gemini::{GeminiInteractionsBackend, GeminiInteractionsModel};
use adk_realtime::metering::RealtimePricing;
use adk_realtime::model::BoxedModel;
use adk_realtime::recovery::{DeliveryCertainty, RecoveryContinuity, RecoveryPolicy};
use adk_realtime::{RealtimeError, RealtimeModel, RealtimeRunner, RealtimeSession};
use base64::Engine;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

type WsHandler = Arc<
    dyn Fn(
            tokio_tungstenite::WebSocketStream<TcpStream>,
            usize,
        ) -> futures::future::BoxFuture<'static, ()>
        + Send
        + Sync,
>;

struct MockInteractionsServer {
    http_base_url: String,
    ws_url: String,
    create_requests: Arc<Mutex<Vec<Value>>>,
    create_api_keys: Arc<Mutex<Vec<Option<String>>>>,
    ws_connections: Arc<AtomicUsize>,
    _http_task: tokio::task::JoinHandle<()>,
    _ws_task: tokio::task::JoinHandle<()>,
}

impl MockInteractionsServer {
    async fn start(interaction_id: &'static str, ws_handler: WsHandler) -> Self {
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();

        let create_requests = Arc::new(Mutex::new(Vec::new()));
        let create_api_keys = Arc::new(Mutex::new(Vec::new()));
        let create_requests_clone = Arc::clone(&create_requests);
        let create_api_keys_clone = Arc::clone(&create_api_keys);

        let http_task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = http_listener.accept().await else {
                    break;
                };
                let reqs = Arc::clone(&create_requests_clone);
                let keys = Arc::clone(&create_api_keys_clone);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                    let mut content_length = 0usize;
                    let mut api_key = None;
                    for line in headers_str.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(rest) = lower.strip_prefix("content-length:") {
                            content_length = rest.trim().parse().unwrap_or(0);
                        } else if lower.starts_with("x-goog-api-key:") {
                            api_key = line.split_once(':').map(|(_, v)| v.trim().to_string());
                        }
                    }
                    while buf.len() < header_end + content_length {
                        let Ok(n) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let body_bytes = &buf[header_end..header_end + content_length];
                    if let Ok(parsed) = serde_json::from_slice::<Value>(body_bytes) {
                        reqs.lock().push(parsed);
                    }
                    keys.lock().push(api_key);

                    let resp_body = json!({ "id": interaction_id }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        let ws_connections = Arc::new(AtomicUsize::new(0));
        let ws_connections_clone = Arc::clone(&ws_connections);
        let ws_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = ws_listener.accept().await else {
                    break;
                };
                let conn_idx = ws_connections_clone.fetch_add(1, Ordering::SeqCst);
                let handler = Arc::clone(&ws_handler);
                tokio::spawn(async move {
                    if let Ok(ws) = accept_async(stream).await {
                        handler(ws, conn_idx).await;
                    }
                });
            }
        });

        Self {
            http_base_url: format!("http://{http_addr}/v1beta"),
            ws_url: format!("ws://{ws_addr}/v1beta/interactions/live"),
            create_requests,
            create_api_keys,
            ws_connections,
            _http_task: http_task,
            _ws_task: ws_task,
        }
    }

    fn backend(&self) -> GeminiInteractionsBackend {
        GeminiInteractionsBackend::studio_with_endpoints(
            "test-live-api-key",
            &self.http_base_url,
            &self.ws_url,
        )
    }
}

async fn read_client_json(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>) -> Option<Value> {
    while let Some(Ok(msg)) = ws.next().await {
        if let Message::Text(text) = msg {
            return serde_json::from_str(&text).ok();
        }
    }
    None
}

async fn send_server_json(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>, payload: Value) {
    let _ = ws.send(Message::Text(payload.to_string().into())).await;
}

#[tokio::test]
async fn full_lifecycle_tools_step_ignore_and_quiescent_mutate_context() {
    let received_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let received_clone = Arc::clone(&received_frames);

    let server = MockInteractionsServer::start(
        "int-lifecycle-001",
        Arc::new(move |mut ws, _conn_idx| {
            let received = Arc::clone(&received_clone);
            Box::pin(async move {
                let connect = read_client_json(&mut ws).await.unwrap();
                received.lock().push(connect);
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;

                // Expect PCM16 audio chunk
                let audio = read_client_json(&mut ws).await.unwrap();
                received.lock().push(audio);

                // Emit step.* and unknown events that must be ignored cleanly,
                // followed by user transcript (interim skipped + final), then function_call.
                send_server_json(&mut ws, json!({ "event_type": "step.start", "step_id": "s1" }))
                    .await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "step.delta", "step_id": "s1", "delta": {} }),
                )
                .await;
                send_server_json(&mut ws, json!({ "event_type": "step.stop", "step_id": "s1" }))
                    .await;
                send_server_json(&mut ws, json!({ "event_type": "future.experimental.event" }))
                    .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.start",
                        "transcript_id": "ut-1",
                        "source": "user"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.delta",
                        "transcript_id": "ut-1",
                        "source": "user",
                        "transcription_type": "interim",
                        "text": "book"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.delta",
                        "transcript_id": "ut-1",
                        "source": "user",
                        "transcription_type": "final",
                        "text": "book callback"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.stop",
                        "transcript_id": "ut-1",
                        "source": "user"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "function_call",
                        "call_id": "call-42",
                        "name": "submit_result",
                        "arguments": { "kind": "callback" }
                    }),
                )
                .await;

                // Receive interaction.update (stage swap before function_result), then
                // function_result, then interaction.complete.
                while let Some(frame) = read_client_json(&mut ws).await {
                    let etype = frame["event_type"].as_str().unwrap_or_default().to_string();
                    received.lock().push(frame);
                    if etype == "interaction.complete" {
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "interaction.completed",
                                "usage": {
                                    "total_input_tokens": 1200,
                                    "total_cached_tokens": 800,
                                    "total_output_tokens": 50,
                                    "total_tokens": 1250,
                                    "input_tokens_by_modality": [
                                        { "modality": "text", "tokens": 1000 },
                                        { "modality": "audio", "tokens": 200 }
                                    ],
                                    "cached_tokens_by_modality": [
                                        { "modality": "text", "tokens": 800 }
                                    ]
                                }
                            }),
                        )
                        .await;
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let tool = ToolDefinition::new("submit_result")
        .with_description("Submit structured intake")
        .with_behavior(ToolBehavior::Blocking)
        .with_parameters(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "kind": { "type": "string", "enum": ["callback", "info"] } },
            "required": ["kind"]
        }));
    let config = RealtimeConfig::default()
        .with_instruction("Stage 1")
        .with_voice("Puck")
        .with_language(LanguageCode::parse("en-US").unwrap())
        .with_transcription_language_codes(vec![LanguageCode::parse("en-US").unwrap()])
        .with_tool(tool.clone());

    let session = model.connect(config.clone()).await.expect("connect succeeds");
    assert_eq!(session.session_id(), "int-lifecycle-001");

    // Verify POST /v1beta/interactions payload & header
    assert_eq!(server.create_api_keys.lock().as_slice(), &[Some("test-live-api-key".to_string())]);
    let create_req = server.create_requests.lock()[0].clone();
    assert_eq!(create_req["model"], json!("models/gemini-live-1"));
    assert_eq!(create_req["store"], json!(false));
    assert_eq!(
        create_req["generation_config"]["speech_config"],
        json!([{ "voice": "Puck", "language": "en-US" }])
    );
    assert!(create_req["tools"][0].get("behavior").is_none());

    // Initial SessionCreated event
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    // Reject non-user role injection
    let role_err = session
        .send_event(ClientEvent::Message {
            role: "model".to_string(),
            parts: vec![adk_core::types::Part::Text { text: "fake".to_string() }],
        })
        .await
        .unwrap_err();
    assert!(matches!(role_err, RealtimeError::ConfigError(_)), "{role_err:?}");

    // Send 20ms 16kHz PCM16 chunk (640 bytes)
    let pcm = vec![0u8; 640];
    session.send_audio(&AudioChunk::new(pcm.clone(), AudioFormat::pcm16_16khz())).await.unwrap();

    // step.* and unknown frames skipped transparently -> InputTranscriptDelta (active speech)
    match session.next_event().await.unwrap().unwrap() {
        ServerEvent::InputTranscriptDelta { delta, .. } => assert_eq!(delta, "book callback"),
        other => panic!("expected InputTranscriptDelta, got {other:?}"),
    }
    // Active caller speech blocks quiescence
    assert!(!session.is_quiescent());
    let stage2 = config.clone().with_instruction("Stage 2");
    assert!(matches!(
        session.mutate_context(stage2.clone()).await,
        Err(RealtimeError::NotQuiescent)
    ));

    match session.next_event().await.unwrap().unwrap() {
        ServerEvent::InputTranscriptCompleted { transcript, .. } => {
            assert_eq!(transcript, "book callback")
        }
        other => panic!("expected InputTranscriptCompleted, got {other:?}"),
    }
    match session.next_event().await.unwrap().unwrap() {
        ServerEvent::FunctionCallDone { call_id, name, .. } => {
            assert_eq!(call_id, "call-42");
            assert_eq!(name, "submit_result");
        }
        other => panic!("expected FunctionCallDone, got {other:?}"),
    }

    // Paused awaiting function_result is quiescent for stage-transition interaction.update
    // (update sent before function_result so Stage 2 persona governs the model's reply).
    assert!(session.is_quiescent());
    assert!(matches!(
        session.mutate_context(stage2.clone()).await.unwrap(),
        adk_realtime::session::ContextMutationOutcome::Applied
    ));

    // Answering the tool call omits `scheduling` and re-arms model_turn_active until idle.
    session
        .send_tool_response(
            ToolResponse::new("call-42", json!({ "status": "accepted" }))
                .with_scheduling(FunctionResponseScheduling::Silent),
        )
        .await
        .unwrap();
    assert!(!session.is_quiescent());
    assert!(matches!(
        session.mutate_context(stage2.with_instruction("Stage 3")).await,
        Err(RealtimeError::NotQuiescent)
    ));

    // Complete silently -> drains interaction.completed and buffers final usage
    assert!(session.complete_silently().await.unwrap());
    match session.next_event().await.unwrap().unwrap() {
        ServerEvent::Usage { usage, .. } => {
            assert!(usage.cumulative);
            assert_eq!(usage.prompt_token_count, Some(1200));
            assert_eq!(usage.cached_content_token_count, Some(800));
        }
        other => panic!("expected final ServerEvent::Usage, got {other:?}"),
    }
    assert!(session.next_event().await.is_none());

    let frames = received_frames.lock().clone();
    assert_eq!(
        frames[0],
        json!({ "event_type": "interaction.connect", "id": "int-lifecycle-001" })
    );
    assert_eq!(frames[1]["event_type"], json!("input.audio.append"));
    assert_eq!(frames[1]["data"], json!(base64::engine::general_purpose::STANDARD.encode(&pcm)));
    assert_eq!(frames[2]["event_type"], json!("interaction.update"));
    assert_eq!(frames[2]["system_instruction"], json!("Stage 2"));
    assert_eq!(frames[3]["event_type"], json!("function_result"));
    assert_eq!(frames[3]["name"], json!("submit_result"));
    assert!(frames[3].get("scheduling").is_none());
    assert_eq!(frames[4]["event_type"], json!("interaction.complete"));
}

#[tokio::test]
async fn complete_silently_uses_cancel_under_low_thinking_and_drops_trailing_audio() {
    let seen_terminal_cmd: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cmd_clone = Arc::clone(&seen_terminal_cmd);

    let server = MockInteractionsServer::start(
        "int-thinking-low",
        Arc::new(move |mut ws, _| {
            let cmd = Arc::clone(&cmd_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if let Some(frame) = read_client_json(&mut ws).await {
                    let etype = frame["event_type"].as_str().unwrap_or_default().to_string();
                    *cmd.lock() = Some(etype);
                    // Send a stray audio frame before interaction.cancelled; client must discard it.
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.audio.append",
                            "data": base64::engine::general_purpose::STANDARD.encode([1u8; 320])
                        }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "interaction.canceled",
                            "usage": {
                                "total_input_tokens": 300,
                                "total_output_tokens": 10,
                                "total_thought_tokens": 88,
                                "total_tokens": 398
                            }
                        }),
                    )
                    .await;
                }
            })
        }),
    )
    .await;

    let mut cfg = RealtimeConfig::default().with_instruction("Think low");
    cfg.extra = Some(json!({ "thinking_level": "low" }));
    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).config(cfg).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    assert!(runner.complete_silently().await.unwrap());
    assert_eq!(seen_terminal_cmd.lock().as_deref(), Some("interaction.cancel"));

    // Stray audio was discarded; only final usage (including thoughts) arrives, then clean None.
    match runner.next_event().await.unwrap().unwrap() {
        ServerEvent::Usage { usage, .. } => {
            assert_eq!(usage.total_token_count, Some(398));
            assert_eq!(usage.thoughts_token_count, Some(88));
        }
        other => panic!("expected final usage, got {other:?}"),
    }
    assert!(runner.next_event().await.is_none());
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn close_sends_cancel_while_suspend_detached_preserves_interaction_for_warm_attach() {
    let conn_commands: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let cmds_clone = Arc::clone(&conn_commands);
    let conn0_done = Arc::new(Notify::new());
    let conn0_done_clone = Arc::clone(&conn0_done);
    let conn1_done = Arc::new(Notify::new());
    let conn1_done_clone = Arc::clone(&conn1_done);

    let server = MockInteractionsServer::start(
        "int-detach-warm",
        Arc::new(move |mut ws, conn_idx| {
            let cmds = Arc::clone(&cmds_clone);
            let done0 = Arc::clone(&conn0_done_clone);
            let done1 = Arc::clone(&conn1_done_clone);
            Box::pin(async move {
                let mut log = Vec::new();
                if let Some(connect) = read_client_json(&mut ws).await {
                    log.push(connect["event_type"].as_str().unwrap_or_default().to_string());
                }
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;

                if conn_idx == 1 {
                    // Warm re-attach: omit output.audio.start and emit bare output.audio.append!
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.audio.append",
                            "stream_id": "s-warm",
                            "data": base64::engine::general_purpose::STANDARD.encode([7u8; 480])
                        }),
                    )
                    .await;
                }

                while let Some(frame) = read_client_json(&mut ws).await {
                    let etype = frame["event_type"].as_str().unwrap_or_default().to_string();
                    log.push(etype.clone());
                    if matches!(etype.as_str(), "interaction.disconnect" | "interaction.cancel") {
                        break;
                    }
                }
                {
                    let mut guard = cmds.lock();
                    if guard.len() <= conn_idx {
                        guard.resize_with(conn_idx + 1, Vec::new);
                    }
                    guard[conn_idx] = log;
                }
                if conn_idx == 0 {
                    done0.notify_one();
                } else if conn_idx == 1 {
                    done1.notify_one();
                }
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let s1 = model.connect(RealtimeConfig::default()).await.unwrap();
    let id = s1.session_id().to_string();
    assert!(s1.suspend_detached().await.unwrap());
    // Calling close() after suspend_detached() must NOT emit interaction.cancel.
    s1.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), conn0_done.notified())
        .await
        .expect("conn0 server task should observe interaction.disconnect");

    // Warm re-attach directly to the same interaction ID (zero second POST /interactions).
    let s2 = model.attach(&id, RealtimeConfig::default()).await.unwrap();
    assert_eq!(server.create_requests.lock().len(), 1);
    assert!(matches!(s2.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    // Bare output.audio.append must synthesize ResponseCreated BEFORE AudioDelta.
    assert!(matches!(s2.next_event().await, Some(Ok(ServerEvent::ResponseCreated { .. }))));
    match s2.next_event().await.unwrap().unwrap() {
        ServerEvent::AudioDelta { delta, item_id, .. } => {
            assert_eq!(delta, vec![7u8; 480]);
            assert_eq!(item_id, "s-warm");
        }
        other => panic!("expected AudioDelta, got {other:?}"),
    }

    // Active close() must send interaction.cancel.
    s2.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), conn1_done.notified())
        .await
        .expect("conn1 server task should observe interaction.cancel");

    let log = conn_commands.lock().clone();
    assert_eq!(log[0], vec!["interaction.connect", "interaction.disconnect"]);
    assert_eq!(log[1], vec!["interaction.connect", "interaction.cancel"]);
}

#[tokio::test]
async fn planned_reconnection_detaches_without_cancelling_and_resumes_same_interaction_id() {
    let conn0_saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let conn0_saw_cancel_clone = Arc::clone(&conn0_saw_cancel);
    let conn0_saw_disconnect = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let conn0_saw_disconnect_clone = Arc::clone(&conn0_saw_disconnect);
    let (conn0_disconnected_tx, mut conn0_disconnected_rx) = tokio::sync::watch::channel(false);
    let conn0_disconnected_tx = Arc::new(conn0_disconnected_tx);
    let conn0_disconnected_rx_server = conn0_disconnected_rx.clone();
    let conn1_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let conn1_id_clone = Arc::clone(&conn1_id);

    let server = MockInteractionsServer::start(
        "int-planned-rot",
        Arc::new(move |mut ws, conn_idx| {
            let saw_cancel = Arc::clone(&conn0_saw_cancel_clone);
            let saw_disconnect = Arc::clone(&conn0_saw_disconnect_clone);
            let disconnected_tx = Arc::clone(&conn0_disconnected_tx);
            let mut disconnected_rx = conn0_disconnected_rx_server.clone();
            let c1_id = Arc::clone(&conn1_id_clone);
            Box::pin(async move {
                if conn_idx == 1 {
                    // Wait for conn0's `interaction.disconnect` AND socket EOF
                    // before reading `interaction.connect` / answering
                    // `interaction.connected`: this avoids multi-task loopback
                    // read flakes while strictly proving break-before-make
                    // (the client blocks on `interaction.connected` and would
                    // time out if conn0 had not already detached and closed).
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        disconnected_rx.wait_for(|&done| done),
                    )
                    .await
                    .expect("conn0 must detach and close before conn1 finishes attaching")
                    .unwrap();
                    assert!(
                        saw_disconnect.load(Ordering::SeqCst),
                        "conn0 must detach before conn1 connects"
                    );
                }
                let connect = read_client_json(&mut ws).await.unwrap();
                if conn_idx == 1 {
                    *c1_id.lock() = connect["id"].as_str().map(str::to_owned);
                }
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if conn_idx == 0 {
                    send_server_json(
                        &mut ws,
                        json!({ "event_type": "interaction.requires_reconnection", "time_left": "30s" }),
                    )
                    .await;
                    while let Some(frame) = read_client_json(&mut ws).await {
                        if frame["event_type"] == "interaction.cancel" {
                            saw_cancel.store(true, Ordering::SeqCst);
                        }
                        if frame["event_type"] == "interaction.disconnect" {
                            saw_disconnect.store(true, Ordering::SeqCst);
                        }
                    }
                    // Signal only after EOF so conn0 is completely torn down.
                    if saw_disconnect.load(Ordering::SeqCst) {
                        let _ = disconnected_tx.send_replace(true);
                    }
                } else {
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.audio.append",
                            "data": base64::engine::general_purpose::STANDARD.encode([9u8; 64])
                        }),
                    )
                    .await;
                    let _ = read_client_json(&mut ws).await;
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(RecoveryPolicy::default().with_deadline(Duration::from_secs(5)))
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    let mut gen_rx = runner.subscribe_generation();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    // Planned rotation triggers automatic single-client handoff to generation 1.
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::PlannedRotation { .. }))));
    tokio::time::timeout(Duration::from_secs(3), gen_rx.wait_for(|&g| g == 1))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), conn0_disconnected_rx.wait_for(|&done| done))
        .await
        .expect("conn0 must observe interaction.disconnect during planned handoff")
        .unwrap();
    assert_eq!(*gen_rx.borrow(), 1);
    assert_eq!(runner.active_generation_continuity().await, Some(RecoveryContinuity::Resumed));
    assert_eq!(runner.reconnected_epoch(), 0);
    assert!(conn0_saw_disconnect.load(Ordering::SeqCst));
    assert!(!conn0_saw_cancel.load(Ordering::SeqCst));
    assert_eq!(conn1_id.lock().as_deref(), Some("int-planned-rot"));

    // Generation 1 delivers synthesized ResponseCreated + AudioDelta seamlessly.
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::ResponseCreated { .. }))));
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::AudioDelta { .. }))));
    runner.close().await.unwrap();
}

#[tokio::test]
async fn expired_interaction_maps_to_interaction_expired_and_fails_fast() {
    let server = MockInteractionsServer::start(
        "int-expired-999",
        Arc::new(move |mut ws, conn_idx| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                if conn_idx == 0 {
                    send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                        .await;
                    // Abruptly drop TCP connection after handshake.
                    drop(ws);
                } else {
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "error",
                            "error": {
                                "code": "invalid_request",
                                "message": "Interaction has already ended and cannot be reconnected."
                            }
                        }),
                    )
                    .await;
                }
            })
        }),
    )
    .await;

    // Direct attach to expired ID fails immediately with InteractionExpired.
    let model = Arc::new(GeminiInteractionsModel::with_default_model(server.backend()));
    let runner = RealtimeRunner::builder()
        .model(Arc::clone(&model) as BoxedModel)
        .recovery_policy(
            RecoveryPolicy::default()
                .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                .with_deadline(Duration::from_secs(3)),
        )
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    // Abrupt drop triggers recovery -> attempt 1 gets InteractionExpired -> Fatal
    // (no retry #2 or #3) and surfaces RealtimeError::InteractionExpired directly to the caller!
    let next = runner.next_event().await;
    assert!(
        matches!(next, Some(Err(RealtimeError::InteractionExpired))),
        "expected Some(Err(InteractionExpired)), got {next:?}"
    );
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 2);

    let err = model.attach("int-expired-999", RealtimeConfig::default()).await.err().unwrap();
    assert!(matches!(err, RealtimeError::InteractionExpired), "{err:?}");
    assert_eq!(err.kind(), "interaction_expired");
}

#[tokio::test]
async fn response_meter_handles_cumulative_status_usage_and_incremental_usage_update() {
    let server = MockInteractionsServer::start(
        "int-meter-001",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Turn 1 cumulative status_update usage: 1M text input, 0 output -> $1.00
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "idle",
                        "usage": {
                            "total_input_tokens": 1_000_000,
                            "total_output_tokens": 0,
                            "total_tokens": 1_000_000
                        }
                    }),
                )
                .await;
                // Turn 2 cumulative status_update usage: 1.5M cumulative -> +0.5M delta -> +$0.50
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "idle",
                        "usage": {
                            "total_input_tokens": 1_500_000,
                            "total_output_tokens": 0,
                            "total_tokens": 1_500_000
                        }
                    }),
                )
                .await;
                // Standalone incremental usage_update: 500k per-turn delta -> +$0.50 (no baseline subtraction)
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "usage_update",
                        "usage": {
                            "total_input_tokens": 500_000,
                            "total_output_tokens": 0,
                            "total_tokens": 500_000
                        }
                    }),
                )
                .await;
                let _ = read_client_json(&mut ws).await;
            })
        }),
    )
    .await;

    let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
    let run_cfg = RunConfig::builder().spend_ledger(ledger.clone()).build();
    let pricing = RealtimePricing {
        input_text_micro_usd_per_million: 1_000_000,
        ..RealtimePricing::default()
    };
    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .tool_governance(run_cfg, ApprovalScope::new("voice", "u1", "c1"))
        .realtime_pricing(pricing)
        .build()
        .unwrap();

    runner.connect().await.unwrap();
    let mut usage_events = 0usize;
    const MAX_EVENTS: usize = 32;
    for _ in 0..MAX_EVENTS {
        if usage_events >= 3 {
            break;
        }
        let next = tokio::time::timeout(Duration::from_secs(3), runner.next_event())
            .await
            .expect("timed out waiting for metering usage events");
        match next {
            Some(Ok(ServerEvent::Usage { .. })) => usage_events += 1,
            Some(Ok(_)) => {}
            Some(Err(err)) => panic!("unexpected error while awaiting usage events: {err:?}"),
            None => panic!("stream ended early after {usage_events}/3 usage events"),
        }
    }
    assert_eq!(usage_events, 3);
    let key = SpendKey::org("voice").with_vendor("gemini");
    // $1.00 + $0.50 + $0.50 = $2.00 = 2_000_000 micro-USD
    assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 2_000_000);
    // Also verify update_session with identical instruction is a clean no-op Applied
    runner.update_session(SessionUpdateConfig(RealtimeConfig::default())).await.unwrap();
    runner.close().await.unwrap();
}

#[tokio::test]
async fn recovery_retries_after_transient_attach_failure_on_same_interaction_id() {
    let seen_connect_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let ids_clone = Arc::clone(&seen_connect_ids);

    let server = MockInteractionsServer::start(
        "int-retry-multi",
        Arc::new(move |mut ws, conn_idx| {
            let ids = Arc::clone(&ids_clone);
            Box::pin(async move {
                if let Some(connect) = read_client_json(&mut ws).await
                    && let Some(id) = connect["id"].as_str()
                {
                    ids.lock().push(id.to_string());
                }
                match conn_idx {
                    0 => {
                        send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                            .await;
                        // Abrupt transport drop triggers recovery.
                        drop(ws);
                    }
                    1 => {
                        // Attempt 1 fails transiently before sending `interaction.connected`.
                        drop(ws);
                    }
                    _ => {
                        // Attempt 2 succeeds on the same interaction ID.
                        send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                            .await;
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "output.audio.append",
                                "data": base64::engine::general_purpose::STANDARD.encode([5u8; 32])
                            }),
                        )
                        .await;
                        let _ = read_client_json(&mut ws).await;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(
            RecoveryPolicy::default()
                .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                .with_initial_delay(Duration::from_millis(10))
                .with_deadline(Duration::from_secs(5)),
        )
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    // Must recover on Attempt 2 without aborting on Attempt 1's transient drop.
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::ResponseCreated { .. }))));
    match runner.next_event().await.unwrap().unwrap() {
        ServerEvent::AudioDelta { delta, .. } => assert_eq!(delta, vec![5u8; 32]),
        other => panic!("expected AudioDelta after retry recovery, got {other:?}"),
    }
    assert_eq!(server.create_requests.lock().len(), 1);
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 3);
    assert_eq!(
        seen_connect_ids.lock().as_slice(),
        &["int-retry-multi", "int-retry-multi", "int-retry-multi"]
    );
    assert_eq!(runner.active_generation_continuity().await, Some(RecoveryContinuity::Resumed));
    runner.close().await.unwrap();
}

#[tokio::test]
async fn pcm16_8khz_audio_is_upsampled_to_16khz_for_input_stream() {
    let received_audio: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let audio_clone = Arc::clone(&received_audio);
    let audio_received = Arc::new(Notify::new());
    let audio_received_clone = Arc::clone(&audio_received);

    let server = MockInteractionsServer::start(
        "int-upsample-8k",
        Arc::new(move |mut ws, _| {
            let received = Arc::clone(&audio_clone);
            let notified = Arc::clone(&audio_received_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if let Some(frame) = read_client_json(&mut ws).await
                    && frame["event_type"] == "input.audio.append"
                {
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(frame["data"].as_str().unwrap())
                        .unwrap();
                    *received.lock() = Some(decoded);
                    notified.notify_one();
                }
                let _ = read_client_json(&mut ws).await;
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let session = model.connect(RealtimeConfig::default()).await.unwrap();

    let pcm16_8khz = AudioFormat::new(8000, 1, 16, AudioEncoding::Pcm16);

    // Odd-byte 8 kHz PCM16 fails closed.
    let odd_err =
        session.send_audio(&AudioChunk::new(vec![1, 2, 3], pcm16_8khz.clone())).await.unwrap_err();
    assert!(matches!(odd_err, RealtimeError::AudioFormatError(_)), "{odd_err:?}");

    // Two 8 kHz samples [0x01, 0x02] and [0x03, 0x04] upsample to four 16 kHz samples.
    let pcm_8k = vec![0x01, 0x02, 0x03, 0x04];
    session.send_audio(&AudioChunk::new(pcm_8k, pcm16_8khz)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), audio_received.notified())
        .await
        .expect("server should receive upsampled audio frame");
    assert_eq!(
        received_audio.lock().as_deref(),
        Some(&[0x01, 0x02, 0x01, 0x02, 0x03, 0x04, 0x03, 0x04][..])
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn server_initiated_interaction_completed_terminates_cleanly_without_reconnect() {
    let server = MockInteractionsServer::start(
        "int-server-done",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Emit a function_call that is then cancelled by caller barge-in
                // (`output.interrupted`), followed by a new model audio turn.
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "function_call",
                        "call_id": "abandoned-call",
                        "name": "lookup",
                        "arguments": {}
                    }),
                )
                .await;
                send_server_json(&mut ws, json!({ "event_type": "output.interrupted" })).await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.start", "stream_id": "s2" }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.stop", "stream_id": "s2" }),
                )
                .await;
                // Server ends the interaction unilaterally with final usage.
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.completed",
                        "usage": {
                            "total_input_tokens": 500,
                            "total_output_tokens": 25,
                            "total_tokens": 525
                        }
                    }),
                )
                .await;
                let _ = ws.close(None).await;
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(
            RecoveryPolicy::default()
                .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                .with_deadline(Duration::from_secs(3)),
        )
        .build()
        .unwrap();
    runner.connect().await.unwrap();

    let mut saw_audio_done = false;
    let mut saw_final_usage = false;
    while let Some(ev) = runner.next_event().await {
        match ev.expect("server-initiated completion must not surface InteractionExpired") {
            ServerEvent::AudioDone { .. } => {
                saw_audio_done = true;
                // Because `output.interrupted` cleared the abandoned `call_names` entry,
                // this later turn's `output.audio.stop` must NOT prematurely clear
                // `model_turn_active` before `interaction.status_update("idle")`.
                let res = runner
                    .update_session(SessionUpdateConfig(
                        RealtimeConfig::default().with_instruction("Too early"),
                    ))
                    .await;
                assert!(
                    matches!(res, Err(RealtimeError::NotQuiescent)),
                    "expected NotQuiescent after abandoned tool call was interrupted, got {res:?}"
                );
            }
            ServerEvent::Usage { usage, .. } => {
                assert_eq!(usage.total_token_count, Some(525));
                saw_final_usage = true;
            }
            _ => {}
        }
    }
    assert!(saw_audio_done, "expected AudioDone before server-initiated completion");
    assert!(saw_final_usage, "final usage from server-initiated interaction.completed must arrive");
    assert!(
        runner.next_event().await.is_none(),
        "subsequent next_event() after server-initiated completion must stay clean None"
    );
    assert_eq!(
        server.ws_connections.load(Ordering::SeqCst),
        1,
        "server-initiated completion must not trigger spurious reconnects"
    );
}

#[tokio::test]
async fn planned_rotation_break_before_make_rejects_writes_and_retries_transient_attach() {
    let conn1_entered = Arc::new(Notify::new());
    let conn1_entered_clone = Arc::clone(&conn1_entered);
    let release_conn1 = Arc::new(Notify::new());
    let release_conn1_clone = Arc::clone(&release_conn1);

    let server = MockInteractionsServer::start(
        "int-bbm-retry",
        Arc::new(move |mut ws, conn_idx| {
            let c1_entered = Arc::clone(&conn1_entered_clone);
            let c1_release = Arc::clone(&release_conn1_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                match conn_idx {
                    0 => {
                        send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                            .await;
                        send_server_json(
                            &mut ws,
                            json!({ "event_type": "interaction.requires_reconnection", "time_left": "30s" }),
                        )
                        .await;
                        while let Some(frame) = read_client_json(&mut ws).await {
                            if frame["event_type"] == "interaction.disconnect" {
                                break;
                            }
                        }
                    }
                    1 => {
                        // Hold inside break-before-make recovery window so the test can assert
                        // writes fail closed with NotAttempted, then drop transiently so Attempt 2
                        // recovers cleanly on the same interaction_id.
                        c1_entered.notify_one();
                        c1_release.notified().await;
                        drop(ws);
                    }
                    _ => {
                        send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                            .await;
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "output.audio.append",
                                "data": base64::engine::general_purpose::STANDARD.encode([3u8; 32])
                            }),
                        )
                        .await;
                        let _ = read_client_json(&mut ws).await;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(
            RecoveryPolicy::default()
                .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                .with_initial_delay(Duration::from_millis(10))
                .with_deadline(Duration::from_secs(5)),
        )
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    let mut gen_rx = runner.subscribe_generation();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::PlannedRotation { .. }))));

    tokio::time::timeout(Duration::from_secs(2), conn1_entered.notified())
        .await
        .expect("break-before-make recovery should start conn1");

    // During break-before-make handoff, the old generation is already failed so writes must
    // fail closed as NotAttempted instead of writing onto the detached socket.
    let write_err = runner
        .send_audio_chunk(&AudioChunk::new(vec![0u8; 640], AudioFormat::pcm16_16khz()))
        .await
        .unwrap_err();
    assert_eq!(
        write_err.delivery_certainty(),
        Some(DeliveryCertainty::NotAttempted),
        "expected NotAttempted during break-before-make recovery, got {write_err:?}"
    );

    release_conn1.notify_one();
    tokio::time::timeout(Duration::from_secs(3), gen_rx.wait_for(|&g| g == 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runner.active_generation_continuity().await, Some(RecoveryContinuity::Resumed));
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 3);
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::ResponseCreated { .. }))));
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::AudioDelta { .. }))));
    runner.close().await.unwrap();
}

#[tokio::test]
async fn concurrent_next_event_and_complete_silently_ends_cleanly_without_exhausted() {
    let reader_entered = Arc::new(Notify::new());
    let server = MockInteractionsServer::start(
        "int-concurrent-complete",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if let Some(frame) = read_client_json(&mut ws).await
                    && frame["event_type"] == "interaction.complete"
                {
                    // Trailing audio frame after `interaction.complete` must be suppressed
                    // even while a concurrent `next_event()` reader holds the WS receiver.
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.audio.append",
                            "stream_id": "s-trailing",
                            "data": base64::engine::general_purpose::STANDARD.encode([0x55u8; 320])
                        }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "interaction.completed",
                            "usage": {
                                "total_input_tokens": 300,
                                "total_output_tokens": 40,
                                "total_tokens": 340
                            }
                        }),
                    )
                    .await;
                    // Deliberately keep the server WebSocket open awaiting client `Close`:
                    // proves `complete_silently()` wakes via the monotonic drain latch in
                    // < 1 s instead of stalling on the 5 s drain timeout.
                    while let Some(Ok(msg)) = ws.next().await {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = Arc::new(
        RealtimeRunner::builder()
            .model(model)
            .recovery_policy(
                RecoveryPolicy::default()
                    .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                    .with_deadline(Duration::from_secs(3)),
            )
            .build()
            .unwrap(),
    );
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let reader_runner = Arc::clone(&runner);
    let reader_ready = Arc::clone(&reader_entered);
    let reader = tokio::spawn(async move {
        reader_ready.notify_one();
        let mut saw_usage = false;
        let mut saw_audio_delta = false;
        while let Some(ev) = reader_runner.next_event().await {
            match ev.expect("concurrent complete_silently must not surface UnexpectedEof/Exhausted")
            {
                ServerEvent::Usage { usage, .. } => {
                    assert_eq!(usage.total_token_count, Some(340));
                    saw_usage = true;
                }
                ServerEvent::AudioDelta { .. } => {
                    saw_audio_delta = true;
                }
                _ => {}
            }
        }
        (saw_usage, saw_audio_delta)
    });

    reader_entered.notified().await;
    tokio::task::yield_now().await;

    let completed = tokio::time::timeout(Duration::from_secs(1), runner.complete_silently())
        .await
        .expect("complete_silently must wake immediately without hitting 5 s drain timeout")
        .unwrap();
    assert!(completed);

    let (saw_usage_in_reader, saw_audio_in_reader) =
        tokio::time::timeout(Duration::from_secs(2), reader)
            .await
            .expect("reader must exit promptly after complete_silently")
            .unwrap();
    assert!(!saw_audio_in_reader, "trailing AudioDelta must never leak after complete_silently");
    let mut saw_usage = saw_usage_in_reader;
    while let Some(ev) = runner.next_event().await {
        match ev.unwrap() {
            ServerEvent::Usage { usage, .. } => {
                assert_eq!(usage.total_token_count, Some(340));
                saw_usage = true;
            }
            ServerEvent::AudioDelta { .. } => {
                panic!("trailing AudioDelta must never leak after complete_silently");
            }
            _ => {}
        }
    }
    assert!(saw_usage, "final usage from interaction.completed must be delivered");
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);

    // Subsequent graceful-end calls on an already-ended runner return NotAttempted.
    let err = runner.suspend_detached().await.unwrap_err();
    assert_eq!(
        err.delivery_certainty(),
        Some(DeliveryCertainty::NotAttempted),
        "expected WriteFailed(NotAttempted) after runner ended, got {err:?}"
    );
}

#[tokio::test]
async fn concurrent_next_event_and_complete_silently_on_silent_peer_ends_cleanly() {
    let reader_entered = Arc::new(Notify::new());
    let server = MockInteractionsServer::start(
        "int-concurrent-silent-peer",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if let Some(frame) = read_client_json(&mut ws).await
                    && frame["event_type"] == "interaction.complete"
                {
                    // Silent peer: acknowledge receipt by holding socket open without replying
                    // until the client closes after its drain timeout.
                    while let Some(Ok(msg)) = ws.next().await {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                    }
                }
            })
        }),
    )
    .await;

    let model = Arc::new(
        GeminiInteractionsModel::with_default_model(server.backend())
            .with_complete_drain_timeout(Duration::from_millis(100)),
    ) as BoxedModel;
    let runner = Arc::new(
        RealtimeRunner::builder()
            .model(model)
            .recovery_policy(
                RecoveryPolicy::default()
                    .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                    .with_deadline(Duration::from_secs(3)),
            )
            .build()
            .unwrap(),
    );
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let reader_runner = Arc::clone(&runner);
    let reader_ready = Arc::clone(&reader_entered);
    let reader = tokio::spawn(async move {
        reader_ready.notify_one();
        let next = reader_runner.next_event().await;
        assert!(
            next.is_none(),
            "silent-peer complete_silently must end concurrent reader cleanly with None, got {next:?}"
        );
    });

    reader_entered.notified().await;
    tokio::task::yield_now().await;

    let completed = tokio::time::timeout(Duration::from_secs(2), runner.complete_silently())
        .await
        .expect("complete_silently on silent peer must bound by complete_drain_timeout")
        .expect("complete_silently after send_control_frame must stay monotonic Ok(true)");
    assert!(completed);

    tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("concurrent reader must unblock and exit cleanly with None")
        .unwrap();
    assert_eq!(
        server.ws_connections.load(Ordering::SeqCst),
        1,
        "silent-peer complete_silently must not trigger spurious reconnects"
    );
}

#[tokio::test]
async fn explicit_stream_id_audio_stop_clears_active_stream_and_allows_stage2_update() {
    let saw_update = Arc::new(Notify::new());
    let saw_update_clone = Arc::clone(&saw_update);
    let server = MockInteractionsServer::start(
        "int-explicit-stop",
        Arc::new(move |mut ws, _| {
            let updated = Arc::clone(&saw_update_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.start", "stream_id": "s-stage1" }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "function_call",
                        "call_id": "c-submit",
                        "name": "submit_conversational_result",
                        "arguments": { "ok": true }
                    }),
                )
                .await;
                // Explicit matching stream_id on output.audio.stop must clear active_audio_stream_id
                // so the session becomes turn-quiescent for Stage 2 interaction.update.
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.stop", "stream_id": "s-stage1" }),
                )
                .await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.update" {
                        updated.notify_one();
                    }
                    if frame["event_type"] == "interaction.cancel" {
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();

    let mut saw_audio_done = false;
    for _ in 0..8 {
        if let Some(Ok(ServerEvent::AudioDone { item_id, .. })) = runner.next_event().await {
            assert_eq!(item_id, "s-stage1");
            saw_audio_done = true;
            break;
        }
    }
    assert!(saw_audio_done);

    runner
        .update_session(SessionUpdateConfig(
            RealtimeConfig::default().with_instruction("Stage 2 persona"),
        ))
        .await
        .expect("explicit stream_id output.audio.stop must make session quiescent for Stage 2");
    tokio::time::timeout(Duration::from_secs(2), saw_update.notified())
        .await
        .expect("server must receive Stage 2 interaction.update");
    runner.close().await.unwrap();
}

#[tokio::test]
async fn close_unblocks_stalled_reader_on_silent_peer() {
    let keep_open = Arc::new(Notify::new());
    let keep_open_clone = Arc::clone(&keep_open);
    let server = MockInteractionsServer::start(
        "int-stalled-reader",
        Arc::new(move |mut ws, _| {
            let hold = Arc::clone(&keep_open_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Deliberately hold socket open without ever replying or sending Close.
                hold.notified().await;
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let session = Arc::new(model.connect(RealtimeConfig::default()).await.unwrap());
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let reader_session = Arc::clone(&session);
    let reader = tokio::spawn(async move { reader_session.next_event().await });
    tokio::task::yield_now().await;

    session.close().await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("close() must cancel stalled next_event() reader promptly")
        .unwrap();
    assert!(res.is_none(), "expected None after close(), got {res:?}");
    keep_open.notify_one();
}

#[tokio::test]
async fn complete_silently_and_suspend_detached_fail_closed_when_transport_dropped() {
    let server = MockInteractionsServer::start(
        "int-dropped-tx",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                let _ = ws.close(None).await;
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());

    let s1 = model.connect(RealtimeConfig::default()).await.unwrap();
    assert!(matches!(s1.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    // Wait until server close propagates and marks session disconnected.
    let _ = s1.next_event().await;
    assert!(
        s1.complete_silently().await.is_err(),
        "complete_silently must return Err when transport is closed"
    );

    let s2 = model.connect(RealtimeConfig::default()).await.unwrap();
    assert!(matches!(s2.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    let _ = s2.next_event().await;
    assert!(
        s2.suspend_detached().await.is_err(),
        "suspend_detached must return Err when transport is closed"
    );
}

#[tokio::test]
async fn active_session_close_frame_with_expired_reason_surfaces_interaction_expired() {
    let server = MockInteractionsServer::start(
        "int-active-close-expired",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                let _ = ws
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "Interaction has expired".into(),
                    })))
                    .await;
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(
            RecoveryPolicy::default()
                .with_max_attempts(std::num::NonZeroU32::new(3).unwrap())
                .with_deadline(Duration::from_secs(3)),
        )
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    let ev = tokio::time::timeout(Duration::from_secs(3), runner.next_event())
        .await
        .expect("expired active Close frame must fail fast without looping reconnects");
    assert!(
        matches!(ev, Some(Err(RealtimeError::InteractionExpired))),
        "expected InteractionExpired from active Close frame, got {ev:?}"
    );
    assert_eq!(
        server.ws_connections.load(Ordering::SeqCst),
        1,
        "expired active Close frame must fail fast without doomed reconnects"
    );
}

#[tokio::test]
async fn send_text_emits_content_array_on_live_interactions_wire() {
    let seen_input: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let seen_clone = Arc::clone(&seen_input);
    let server = MockInteractionsServer::start(
        "int-send-text-array",
        Arc::new(move |mut ws, _| {
            let seen = Arc::clone(&seen_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if let Some(frame) = read_client_json(&mut ws).await {
                    *seen.lock() = Some(frame);
                }
                let _ = read_client_json(&mut ws).await;
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    runner.send_text("nudge").await.unwrap();
    runner.close().await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(frame) = seen_input.lock().clone() {
            assert_eq!(
                frame,
                json!({
                    "event_type": "input",
                    "content": [{ "type": "text", "text": "nudge" }],
                })
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for server to receive input frame"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn complete_silently_returns_interaction_expired_on_drain_error_frame() {
    let server = MockInteractionsServer::start(
        "int-complete-drain-expired",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.complete" {
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "error",
                                "error": {
                                    "code": "invalid_request",
                                    "message": "Interaction has expired."
                                }
                            }),
                        )
                        .await;
                        let _ = ws.send(Message::Close(None)).await;
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let session = model.connect(RealtimeConfig::default()).await.unwrap();
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let res = session.complete_silently().await;
    assert!(
        matches!(res, Err(RealtimeError::InteractionExpired)),
        "expected InteractionExpired from drain error frame, got {res:?}"
    );
    assert!(!session.is_gracefully_ended());
}

#[tokio::test]
async fn complete_silently_drain_error_propagates_with_concurrent_reader() {
    let reader_holding_lock = Arc::new(Notify::new());
    let reader_holding_lock_srv = Arc::clone(&reader_holding_lock);
    let server = MockInteractionsServer::start(
        "int-complete-drain-concurrent-expired",
        Arc::new(move |mut ws, _| {
            let reader_holding_lock = Arc::clone(&reader_holding_lock_srv);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Wait until the client's `receive_raw()` has locked `self.receiver`
                // and answered our Ping with Pong (deterministic barrier, no sleep).
                ws.send(Message::Ping(b"lock".to_vec().into())).await.unwrap();
                while let Some(Ok(frame)) = ws.next().await {
                    if matches!(frame, Message::Pong(_)) {
                        reader_holding_lock.notify_one();
                        break;
                    }
                }
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.complete" {
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "error",
                                "error": {
                                    "code": "invalid_request",
                                    "message": "Interaction has expired."
                                }
                            }),
                        )
                        .await;
                        let _ = ws.send(Message::Close(None)).await;
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let session = Arc::new(model.connect(RealtimeConfig::default()).await.unwrap());
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let reader_session = Arc::clone(&session);
    let reader_task = tokio::spawn(async move { reader_session.next_event().await });
    tokio::time::timeout(Duration::from_secs(2), reader_holding_lock.notified())
        .await
        .expect("concurrent reader must acquire receiver and answer Ping before complete_silently");

    let complete_res = session.complete_silently().await;
    let read_res = reader_task.await.unwrap();
    assert!(
        matches!(complete_res, Err(RealtimeError::InteractionExpired)),
        "complete_silently must propagate drain InteractionExpired, got {complete_res:?}"
    );
    assert!(
        matches!(read_res, Some(Err(RealtimeError::InteractionExpired))),
        "concurrent reader must observe InteractionExpired, got {read_res:?}"
    );
    assert!(!session.is_gracefully_ended());
}

#[tokio::test]
async fn server_completed_rejects_subsequent_write_as_not_attempted_while_draining_usage() {
    let server = MockInteractionsServer::start(
        "int-server-completed-fence",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.completed",
                        "usage": {
                            "total_input_tokens": 111,
                            "total_output_tokens": 22,
                            "total_tokens": 133
                        }
                    }),
                )
                .await;
                let _ = read_client_json(&mut ws).await;
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    // Read final Usage emitted by server-initiated `interaction.completed`.
    match runner.next_event().await {
        Some(Ok(ServerEvent::Usage { usage, .. })) => {
            assert_eq!(usage.total_token_count, Some(133));
        }
        other => panic!("expected final Usage before EOF, got {other:?}"),
    }

    // Subsequent write must be rejected before raw invocation (`NotAttempted`),
    // never turning the graceful end into `Exhausted`.
    let write_err =
        runner.send_text("too late").await.expect_err("write after completion must fail");
    assert!(
        matches!(
            write_err,
            RealtimeError::WriteFailed { certainty: DeliveryCertainty::NotAttempted, .. }
        ),
        "expected NotAttempted write rejection, got {write_err:?}"
    );
    assert!(
        runner.next_event().await.is_none(),
        "graceful EOF must stay clean None after rejected write"
    );
}

#[tokio::test]
async fn planned_rotation_expired_surfaces_interaction_expired_to_later_reader() {
    let server = MockInteractionsServer::start(
        "int-planned-rot-expired",
        Arc::new(move |mut ws, conn_idx| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                if conn_idx == 0 {
                    send_server_json(&mut ws, json!({ "event_type": "interaction.connected" }))
                        .await;
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "interaction.requires_reconnection",
                            "time_left": "30s"
                        }),
                    )
                    .await;
                    while let Some(frame) = read_client_json(&mut ws).await {
                        if frame["event_type"] == "interaction.disconnect" {
                            break;
                        }
                    }
                } else {
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "error",
                            "error": {
                                "code": "invalid_request",
                                "message": "Interaction has expired."
                            }
                        }),
                    )
                    .await;
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .recovery_policy(RecoveryPolicy::default().with_deadline(Duration::from_secs(5)))
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::PlannedRotation { .. }))));

    // Give the background rotation task time to fail with `InteractionExpired`.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let ev = runner.next_event().await;
    assert!(
        matches!(ev, Some(Err(RealtimeError::InteractionExpired))),
        "expected InteractionExpired projected from Exhausted state, got {ev:?}"
    );

    // Subsequent managed writes (`invoke_write`, `update_session`, `complete_silently`)
    // also preserve bare `RealtimeError::InteractionExpired` directly rather than
    // burying `"interaction_expired"` inside `WriteFailed`.
    assert!(matches!(
        runner.send_text("after expiry").await,
        Err(RealtimeError::InteractionExpired)
    ));
    assert!(matches!(
        runner.update_session(SessionUpdateConfig(RealtimeConfig::default())).await,
        Err(RealtimeError::InteractionExpired)
    ));
    assert!(matches!(runner.complete_silently().await, Err(RealtimeError::InteractionExpired)));
}

#[tokio::test]
async fn complete_silently_failure_on_dead_writer_returns_err_and_not_graceful() {
    let server = MockInteractionsServer::start(
        "int-writer-dead-before-complete",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Drop socket abruptly without sending a Close frame so the writer
                // fails on its next write while `session.is_connected()` starts true.
                drop(ws);
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let session = model.connect(RealtimeConfig::default()).await.unwrap();
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Force a write failure on the aborted peer; either send_text or complete_silently fails.
    let _ = session.send_text("trigger writer close").await;
    let res = session.complete_silently().await;
    assert!(res.is_err(), "complete_silently must fail when writer cannot flush frame: {res:?}");
    assert!(!session.is_gracefully_ended());
}

#[tokio::test]
async fn graceful_eof_after_response_created_without_usage_releases_spend_hold() {
    let server = MockInteractionsServer::start(
        "int-eof-releases-hold",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.start", "stream_id": "s-1" }),
                )
                .await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.completed" })).await;
            })
        }),
    )
    .await;

    let key = SpendKey::org("voice").with_vendor("gemini");
    // Default per-call hold is 50_000 micro-USD.
    let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new().limit(key.clone(), 50_000)));
    let run_cfg = RunConfig::builder().spend_ledger(ledger.clone()).build();
    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .tool_governance(run_cfg, ApprovalScope::new("voice", "u1", "c1"))
        .realtime_pricing(RealtimePricing::default())
        .build()
        .unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::ResponseCreated { .. }))));
    assert!(runner.next_event().await.is_none());

    // The open hold must be released on graceful EOF even before calling `runner.close()`,
    // leaving the entire 50_000 micro-USD budget available.
    let fresh_hold =
        ledger.reserve(&key, 50_000).await.expect("graceful EOF must release unused spend hold");
    ledger.release(fresh_hold).await.unwrap();
}

#[tokio::test]
async fn interrupt_under_auto_vad_is_non_destructive_and_keeps_session_active() {
    let saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_cancel_clone = Arc::clone(&saw_cancel);
    let server = MockInteractionsServer::start(
        "int-auto-vad-interrupt",
        Arc::new(move |mut ws, _| {
            let saw_cancel = Arc::clone(&saw_cancel_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.cancel" {
                        saw_cancel.store(true, Ordering::SeqCst);
                        break;
                    }
                    if frame["event_type"] == "input" {
                        send_server_json(
                            &mut ws,
                            json!({ "event_type": "interaction.status_update", "status": "idle" }),
                        )
                        .await;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    runner.interrupt().await.expect("auto-VAD interrupt must not fail or poison runner");
    runner.send_text("still alive").await.expect("session must stay writable after interrupt");
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::InteractionStatus { .. }))));
    assert!(!saw_cancel.load(Ordering::SeqCst));
}

#[tokio::test]
async fn delayed_planned_rotation_after_complete_silently_does_not_exhaust_session() {
    let server = MockInteractionsServer::start(
        "int-delayed-rot-after-complete",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.complete" {
                        send_server_json(
                            &mut ws,
                            json!({
                                "event_type": "interaction.completed",
                                "usage": {
                                    "total_input_tokens": 50,
                                    "total_output_tokens": 10,
                                    "total_tokens": 60
                                }
                            }),
                        )
                        .await;
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    assert!(runner.complete_silently().await.unwrap());

    match runner.next_event().await {
        Some(Ok(ServerEvent::Usage { usage, .. })) => {
            assert_eq!(usage.total_token_count, Some(60));
        }
        other => panic!("expected final Usage after complete_silently, got {other:?}"),
    }
    assert!(runner.next_event().await.is_none());
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn close_during_complete_silently_drain_aborts_completion_as_cancelled() {
    let saw_complete = Arc::new(tokio::sync::Notify::new());
    let saw_complete_srv = Arc::clone(&saw_complete);
    let release = Arc::new(tokio::sync::Notify::new());
    let release_srv = Arc::clone(&release);

    let server = MockInteractionsServer::start(
        "int-close-during-complete-drain",
        Arc::new(move |mut ws, _| {
            let saw_complete = Arc::clone(&saw_complete_srv);
            let release = Arc::clone(&release_srv);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.complete" {
                        saw_complete.notify_one();
                        // Hold the socket open without sending `interaction.completed`
                        // until `close()` tears down the connection (or the test releases).
                        tokio::select! {
                            _ = release.notified() => {}
                            _ = read_client_json(&mut ws) => {}
                        }
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let session = Arc::new(model.connect(RealtimeConfig::default()).await.unwrap());
    let session_for_complete = Arc::clone(&session);
    let complete_task = tokio::spawn(async move { session_for_complete.complete_silently().await });

    tokio::time::timeout(Duration::from_secs(2), saw_complete.notified())
        .await
        .expect("server must observe interaction.complete before close()");

    session.close().await.unwrap();
    release.notify_one();

    let complete_res = tokio::time::timeout(Duration::from_secs(2), complete_task)
        .await
        .expect("complete_silently must abort promptly on close()")
        .expect("complete_silently task must not panic");

    assert!(
        matches!(complete_res, Err(RealtimeError::SessionClosed)),
        "expected Err(SessionClosed) when close() aborts drain, got {complete_res:?}"
    );
    assert!(!session.is_gracefully_ended());
    assert!(!session.is_connected());
}

#[tokio::test]
async fn audio_turn_with_status_usage_does_not_double_bill_estimate_and_actual() {
    let server = MockInteractionsServer::start(
        "int-no-double-bill",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.start", "stream_id": "s1" }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.audio.append",
                        "stream_id": "s1",
                        "data": base64::engine::general_purpose::STANDARD.encode([1u8; 32])
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({ "event_type": "output.audio.stop", "stream_id": "s1" }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "idle",
                        "usage": {
                            "total_input_tokens": 1_000_000,
                            "total_output_tokens": 0,
                            "total_tokens": 1_000_000
                        }
                    }),
                )
                .await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.completed" })).await;
            })
        }),
    )
    .await;

    let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
    let run_cfg = RunConfig::builder()
        .spend_ledger(ledger.clone())
        .llm_spend_estimate(adk_core::LlmSpendEstimate::per_call(50_000))
        .build();
    let pricing = RealtimePricing {
        input_text_micro_usd_per_million: 1_000_000,
        ..RealtimePricing::default()
    };
    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .tool_governance(run_cfg, ApprovalScope::new("voice", "u1", "c1"))
        .realtime_pricing(pricing)
        .build()
        .unwrap();

    runner.connect().await.unwrap();
    let mut saw_response_done = false;
    let mut saw_usage = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(3), runner.next_event())
        .await
        .expect("timed out draining turn events")
    {
        match ev.expect("unexpected stream error") {
            ServerEvent::ResponseDone { .. } => saw_response_done = true,
            ServerEvent::Usage { .. } => saw_usage = true,
            _ => {}
        }
    }
    assert!(saw_response_done, "ResponseDone must still close the turn");
    assert!(saw_usage, "Usage must still be emitted");

    let key = SpendKey::org("voice").with_vendor("gemini");
    // Exact actual cost ($1.00 = 1_000_000 micro-USD), NOT estimate + actual (1_050_000).
    assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 1_000_000);
}

#[tokio::test]
async fn barge_in_drops_late_tool_response_without_wire_frame_while_unknown_call_id_errors() {
    let function_results: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let fn_results_clone = Arc::clone(&function_results);

    let server = MockInteractionsServer::start(
        "int-barge-drop-stale",
        Arc::new(move |mut ws, _| {
            let fn_results = Arc::clone(&fn_results_clone);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "function_call",
                        "call_id": "call_barge_1",
                        "name": "lookup_slots",
                        "arguments": { "day": "friday" }
                    }),
                )
                .await;
                send_server_json(&mut ws, json!({ "event_type": "output.interrupted" })).await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.start",
                        "transcript_id": "u-barge",
                        "source": "user"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.delta",
                        "transcript_id": "u-barge",
                        "source": "user",
                        "text": "actually never mind"
                    }),
                )
                .await;
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "output.transcript.stop",
                        "transcript_id": "u-barge"
                    }),
                )
                .await;

                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "function_result" {
                        fn_results.lock().push(frame);
                    } else if frame["event_type"] == "interaction.cancel" {
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let session = model.connect(RealtimeConfig::default()).await.unwrap();

    // Drain through InputTranscriptCompleted so barge-in & user turn both land.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(3), session.next_event())
            .await
            .expect("timed out draining barge-in events")
            .expect("unexpected EOF")
            .expect("unexpected stream error");
        if matches!(ev, ServerEvent::InputTranscriptCompleted { .. }) {
            break;
        }
    }
    assert!(session.is_quiescent(), "session should be idle once caller finishes speaking");

    // (a) Late tool completion for interrupted `call_barge_1` hits `DropStale`:
    // returns `Ok(())`, sends zero frames, and leaves `model_turn_active` unchanged.
    session
        .send_tool_response(ToolResponse::new("call_barge_1", json!({ "slots": [9, 10] })))
        .await
        .expect("interrupted tool response must drop cleanly without Err");
    assert!(
        session.is_quiescent(),
        "DropStale must not flip model_turn_active on an interrupted call"
    );

    // (c) Truly unknown `call_id` fails closed with `Err(Protocol)` (never `"name": ""`).
    let err = session
        .send_tool_response(ToolResponse::new("call_never_existed", json!({ "ok": true })))
        .await
        .expect_err("unknown call_id must fail closed with Protocol error");
    assert!(matches!(err, RealtimeError::Protocol(_)), "expected Protocol error, got {err:?}");

    session.close().await.unwrap();
    assert!(
        function_results.lock().is_empty(),
        "neither DropStale nor unknown call_id may emit a function_result wire frame"
    );
}

#[tokio::test]
async fn mid_tool_websocket_drop_recovers_and_delivers_tool_response_with_carried_over_name() {
    let conn1_fn_result: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let conn1_fn_clone = Arc::clone(&conn1_fn_result);

    let server = MockInteractionsServer::start(
        "int-mid-tool-drop",
        Arc::new(move |mut ws, conn_idx| {
            let fn_out = Arc::clone(&conn1_fn_clone);
            Box::pin(async move {
                let connect = read_client_json(&mut ws).await.unwrap();
                assert_eq!(connect["id"], json!("int-mid-tool-drop"));
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;

                if conn_idx == 0 {
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "function_call",
                            "call_id": "call_across_drop",
                            "name": "check_availability",
                            "arguments": { "day": "monday" }
                        }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "interaction.status_update",
                            "status": "requires_action"
                        }),
                    )
                    .await;
                    // Abrupt WebSocket EOF while server is paused in `requires_action`.
                    let _ = ws.close(None).await;
                } else {
                    // Warm re-attach on same `interaction.id` does NOT re-emit `function_call`;
                    // server awaits `function_result` directly on Generation 1.
                    while let Some(frame) = read_client_json(&mut ws).await {
                        if frame["event_type"] == "function_result" {
                            *fn_out.lock() = Some(frame);
                            send_server_json(
                                &mut ws,
                                json!({
                                    "event_type": "interaction.status_update",
                                    "status": "idle"
                                }),
                            )
                            .await;
                            break;
                        }
                    }
                    let _ = read_client_json(&mut ws).await;
                }
            })
        }),
    )
    .await;

    let model =
        Arc::new(GeminiInteractionsModel::with_default_model(server.backend())) as BoxedModel;
    let runner = Arc::new(
        RealtimeRunner::builder()
            .model(model)
            .recovery_policy(RecoveryPolicy::default().with_deadline(Duration::from_secs(5)))
            .build()
            .unwrap(),
    );
    runner.connect().await.unwrap();
    let mut gen_rx = runner.subscribe_generation();

    // Observe `FunctionCallDone` on Generation 0.
    let mut saw_call = false;
    while !saw_call {
        let ev = tokio::time::timeout(Duration::from_secs(3), runner.next_event())
            .await
            .expect("timed out awaiting FunctionCallDone")
            .expect("unexpected EOF")
            .expect("unexpected error");
        if let ServerEvent::FunctionCallDone { call_id, name, .. } = ev {
            assert_eq!(call_id, "call_across_drop");
            assert_eq!(name, "check_availability");
            saw_call = true;
        }
    }

    // Drive `next_event()` in a short background task until Generation 1 is active
    // (consumes `InteractionStatus(InProgress)` + `conn0` EOF -> triggers `recover()`).
    let runner_bg = Arc::clone(&runner);
    let pump = tokio::spawn(async move {
        let _ = runner_bg.next_event().await;
        let _ = runner_bg.next_event().await;
    });
    tokio::time::timeout(Duration::from_secs(3), gen_rx.wait_for(|&g| g == 1))
        .await
        .expect("runner must recover to Generation 1 after mid-tool WS drop")
        .unwrap();

    // (b) Send tool response on Generation 1 using carried-over `call_id -> name`.
    runner
        .send_tool_response(ToolResponse::new("call_across_drop", json!({ "slots": 3 })))
        .await
        .expect("send_tool_response after mid-tool warm recovery must succeed");

    let _ = pump.await;
    let delivered =
        conn1_fn_result.lock().clone().expect("Generation 1 must receive function_result frame");
    assert_eq!(delivered["call_id"], json!("call_across_drop"));
    assert_eq!(delivered["name"], json!("check_availability"));
    assert_eq!(delivered["result"], json!({ "slots": 3 }));
    assert!(delivered.get("scheduling").is_none());

    runner.close().await.unwrap();
}

#[tokio::test]
async fn send_audio_splits_large_16khz_burst_into_640_byte_frames_and_rejects_odd_bytes() {
    let chunks_received = Arc::new(Mutex::new(Vec::<usize>::new()));
    let chunks_done = Arc::new(tokio::sync::Notify::new());

    let rec = Arc::clone(&chunks_received);
    let done = Arc::clone(&chunks_done);
    let server = MockInteractionsServer::start(
        "int-audio-chunk",
        Arc::new(move |mut ws, _| {
            let rec = Arc::clone(&rec);
            let done = Arc::clone(&done);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                loop {
                    let frame = read_client_json(&mut ws).await.unwrap();
                    if frame["event_type"] == json!("input") {
                        break;
                    }
                    assert_eq!(frame["event_type"], json!("input.audio.append"));
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(frame["data"].as_str().unwrap())
                        .unwrap();
                    rec.lock().push(decoded.len());
                }
                done.notify_one();
                let _ = read_client_json(&mut ws).await;
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::with_default_model(server.backend());
    let session = model.connect(RealtimeConfig::default()).await.unwrap();

    // Odd-byte 16 kHz PCM16 fails closed.
    let odd_err = session
        .send_audio(&AudioChunk::new(vec![1, 2, 3], AudioFormat::pcm16_16khz()))
        .await
        .unwrap_err();
    assert!(matches!(odd_err, RealtimeError::AudioFormatError(_)), "{odd_err:?}");

    // Empty chunk is a clean no-op.
    session.send_audio(&AudioChunk::new(Vec::new(), AudioFormat::pcm16_16khz())).await.unwrap();

    // 1,920 bytes (60 ms @ 16 kHz mono PCM16LE) splits into 3 x 640-byte wire frames;
    // an ordered post-burst text frame proves no trailing duplicate audio frame was sent.
    session
        .send_audio(&AudioChunk::new(vec![0x22; 1920], AudioFormat::pcm16_16khz()))
        .await
        .unwrap();
    session.send_text("after-burst").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), chunks_done.notified())
        .await
        .expect("server should receive all 3 chunked audio frames");
    assert_eq!(*chunks_received.lock(), vec![640, 640, 640]);

    session.close().await.unwrap();
}

#[tokio::test]
async fn duplex_pre_transport_refusals_keep_runner_healthy_and_writable() {
    let saw_valid_audio = Arc::new(Notify::new());
    let saw_valid_audio_srv = Arc::clone(&saw_valid_audio);

    let server = MockInteractionsServer::start(
        "int-duplex-refusals",
        Arc::new(move |mut ws, _| {
            let saw_audio = Arc::clone(&saw_valid_audio_srv);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "input.audio.append" {
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(frame["data"].as_str().unwrap())
                            .unwrap();
                        if decoded.contains(&0x5A) {
                            saw_audio.notify_one();
                        }
                    } else if frame["event_type"] == "interaction.cancel" {
                        send_server_json(&mut ws, json!({ "event_type": "interaction.cancelled" }))
                            .await;
                        break;
                    }
                }
            })
        }),
    )
    .await;

    let model = Arc::new(
        GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
            .with_silence_keepalive(None),
    ) as BoxedModel;
    let runner = RealtimeRunner::builder().model(model).build().unwrap();
    runner.connect().await.unwrap();
    assert!(matches!(runner.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let liveness = runner.subscribe_liveness();
    assert!(runner.is_connected().await);
    assert_eq!(
        *liveness.borrow(),
        adk_realtime::recovery::TransportLiveness::Healthy { generation: 0 }
    );

    // 1. Mid-session send_text on Duplex 1 returns NotAttempted ConfigError without poisoning runner.
    let text_err = runner.send_text("disallowed on duplex").await.unwrap_err();
    assert_eq!(text_err.delivery_certainty(), Some(DeliveryCertainty::NotAttempted));
    assert!(text_err.is_pre_transport_refusal(), "got {text_err:?}");
    assert!(matches!(
        &text_err,
        RealtimeError::WriteFailed { error, certainty: DeliveryCertainty::NotAttempted }
            if matches!(error.as_ref(), RealtimeError::ConfigError(_))
    ));
    assert!(runner.is_connected().await);
    assert_eq!(
        *liveness.borrow(),
        adk_realtime::recovery::TransportLiveness::Healthy { generation: 0 }
    );

    // 2. Mid-session ClientEvent::Message on Duplex 1 also returns NotAttempted ConfigError.
    let msg_err = runner
        .send_client_event(ClientEvent::Message {
            role: "user".into(),
            parts: vec![adk_core::types::Part::Text { text: "disallowed".into() }],
        })
        .await
        .unwrap_err();
    assert_eq!(msg_err.delivery_certainty(), Some(DeliveryCertainty::NotAttempted));
    assert!(msg_err.is_pre_transport_refusal(), "got {msg_err:?}");
    assert!(runner.is_connected().await);

    // 3. Odd PCM16 byte length returns NotAttempted AudioFormatError without poisoning runner.
    let odd_err = runner
        .send_audio_chunk(&AudioChunk::new(vec![1, 2, 3], AudioFormat::pcm16_16khz()))
        .await
        .unwrap_err();
    assert_eq!(odd_err.delivery_certainty(), Some(DeliveryCertainty::NotAttempted));
    assert!(odd_err.is_pre_transport_refusal(), "got {odd_err:?}");
    assert!(matches!(
        &odd_err,
        RealtimeError::WriteFailed { error, certainty: DeliveryCertainty::NotAttempted }
            if matches!(error.as_ref(), RealtimeError::AudioFormatError(_))
    ));
    assert!(runner.is_connected().await);
    assert_eq!(
        *liveness.borrow(),
        adk_realtime::recovery::TransportLiveness::Healthy { generation: 0 }
    );

    // 4. Subsequent valid audio write succeeds on the exact same WS connection.
    runner
        .send_audio_chunk(&AudioChunk::new(vec![0x5A; 640], AudioFormat::pcm16_16khz()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), saw_valid_audio.notified())
        .await
        .expect("valid audio must still flow after pre-transport refusals");
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);

    assert!(runner.complete_silently().await.unwrap());
}

#[tokio::test]
async fn duplex_thinking_default_complete_vs_complete_silently_and_mutate_context_rules() {
    let seen_frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_frames_srv = Arc::clone(&seen_frames);

    let server = MockInteractionsServer::start(
        "int-duplex-lifecycle",
        Arc::new(move |mut ws, _| {
            let frames = Arc::clone(&seen_frames_srv);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    frames.lock().push(frame.clone());
                    match frame["event_type"].as_str() {
                        Some("interaction.cancel") => {
                            send_server_json(
                                &mut ws,
                                json!({
                                    "event_type": "interaction.cancelled",
                                    "usage": { "total_audio_seconds": 15 }
                                }),
                            )
                            .await;
                            break;
                        }
                        Some("interaction.complete") => {
                            send_server_json(
                                &mut ws,
                                json!({
                                    "event_type": "interaction.completed",
                                    "usage": { "total_audio_seconds": 30 }
                                }),
                            )
                            .await;
                            break;
                        }
                        _ => {}
                    }
                }
            })
        }),
    )
    .await;

    let tool_a = ToolDefinition::new("tool_a").with_description("First tool");
    let tool_b = ToolDefinition::new("tool_b").with_description("Second tool");

    // 1. Duplex 1 started WITH tools and omitted thinking_level (defaults active):
    //    - instruction edit -> RequiresResumption (no interaction.update sent)
    //    - tools-only edit -> Applied in place via interaction.update (system_instruction omitted)
    //    - complete_silently() -> sends interaction.cancel and drains usage
    let duplex_model = GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
        .with_silence_keepalive(None);
    let base_cfg = RealtimeConfig::default().with_instruction("Base").with_tool(tool_a.clone());
    let s1 = duplex_model.connect(base_cfg.clone()).await.unwrap();
    assert!(matches!(s1.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    let res = s1.mutate_context(base_cfg.clone().with_instruction("Changed")).await.unwrap();
    assert!(matches!(res, adk_realtime::session::ContextMutationOutcome::RequiresResumption(_)));

    let mut tools_only = base_cfg.clone();
    tools_only.tools = Some(vec![tool_a.clone(), tool_b.clone()]);
    let res = s1.mutate_context(tools_only).await.unwrap();
    assert!(matches!(res, adk_realtime::session::ContextMutationOutcome::Applied));

    assert!(s1.complete_silently().await.unwrap());
    match s1.next_event().await {
        Some(Ok(ServerEvent::Usage { usage, .. })) => assert_eq!(usage.audio_seconds, Some(15)),
        other => panic!("expected final duration Usage after complete_silently, got {other:?}"),
    }

    // 2. Explicit GeminiInteractionsSession::complete() always sends interaction.complete
    //    even on Duplex 1 with omitted (active) thinking.
    let s2 = adk_realtime::gemini::GeminiInteractionsSession::connect(
        server.backend(),
        "gemini-live-duplex-1",
        RealtimeConfig::default(),
    )
    .await
    .unwrap();
    // Tool-less session under active thinking cannot add tools in place -> RequiresResumption.
    let res = s2.mutate_context(RealtimeConfig::default().with_tool(tool_a.clone())).await.unwrap();
    assert!(matches!(res, adk_realtime::session::ContextMutationOutcome::RequiresResumption(_)));

    assert!(s2.complete().await.unwrap());
    // Consume SessionCreated then final Usage drained by complete().
    let _ = s2.next_event().await;
    match s2.next_event().await {
        Some(Ok(ServerEvent::Usage { usage, .. })) => assert_eq!(usage.audio_seconds, Some(30)),
        other => panic!("expected final duration Usage after complete(), got {other:?}"),
    }

    // 3. gemini-live-1 with active thinking ("medium") and zero initial tools also returns
    //    RequiresResumption when adding tools, without emitting interaction.update.
    let live1_model = GeminiInteractionsModel::with_default_model(server.backend());
    let thinking_cfg =
        RealtimeConfig { extra: Some(json!({ "thinking_level": "medium" })), ..Default::default() };
    let s3 = live1_model.connect(thinking_cfg.clone()).await.unwrap();
    let res = s3.mutate_context(thinking_cfg.with_tool(tool_a)).await.unwrap();
    assert!(matches!(res, adk_realtime::session::ContextMutationOutcome::RequiresResumption(_)));
    assert!(s3.complete_silently().await.unwrap());

    let recorded = seen_frames.lock().clone();
    let updates: Vec<&Value> =
        recorded.iter().filter(|f| f["event_type"] == "interaction.update").collect();
    assert_eq!(updates.len(), 1, "only Duplex tools-only update should hit wire: {updates:?}");
    assert!(updates[0].get("system_instruction").is_none());
    assert_eq!(updates[0]["tools"].as_array().unwrap().len(), 2);

    assert!(recorded.iter().any(|f| f["event_type"] == "interaction.cancel"));
    assert!(recorded.iter().any(|f| f["event_type"] == "interaction.complete"));
}

#[tokio::test]
async fn ephemeral_token_lifecycle_auth_query_and_capability_guards() {
    use secrecy::ExposeSecret;

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();

    #[derive(Clone)]
    struct RecordedHttpCall {
        method: String,
        path: String,
        api_key: Option<String>,
        body: Value,
    }
    #[derive(Clone)]
    struct RecordedWsRequest {
        uri: String,
        api_key: Option<String>,
    }

    let http_calls: Arc<Mutex<Vec<RecordedHttpCall>>> = Arc::new(Mutex::new(Vec::new()));
    let http_calls_srv = Arc::clone(&http_calls);
    let _http_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = http_listener.accept().await else {
                break;
            };
            let calls = Arc::clone(&http_calls_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = socket.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                let mut lines = headers_str.lines();
                let req_line = lines.next().unwrap_or_default();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut content_length = 0usize;
                let mut api_key = None;
                for line in lines {
                    let lower = line.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("content-length:") {
                        content_length = rest.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("x-goog-api-key:") {
                        api_key = line.split_once(':').map(|(_, v)| v.trim().to_string());
                    }
                }
                while buf.len() < header_end + content_length {
                    let Ok(n) = socket.read(&mut chunk).await else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = if content_length > 0 {
                    serde_json::from_slice(&buf[header_end..header_end + content_length])
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                calls.lock().push(RecordedHttpCall {
                    method: method.clone(),
                    path: path.clone(),
                    api_key,
                    body,
                });

                let resp_body = if method == "POST" && path.ends_with("/auth_tokens") {
                    json!({ "name": "auth_tokens/0123456789abcdef0123456789abcdef" }).to_string()
                } else {
                    json!({}).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let ws_requests: Arc<Mutex<Vec<RecordedWsRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let ws_requests_srv = Arc::clone(&ws_requests);
    let saw_update = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_update_srv = Arc::clone(&saw_update);
    let _ws_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = ws_listener.accept().await else {
                break;
            };
            let reqs = Arc::clone(&ws_requests_srv);
            let saw_upd = Arc::clone(&saw_update_srv);
            tokio::spawn(async move {
                let mut captured_uri = String::new();
                let mut captured_key = None;
                #[allow(clippy::result_large_err)]
                let callback =
                    |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                        captured_uri = req.uri().to_string();
                        captured_key = req
                            .headers()
                            .get("x-goog-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        Ok(resp)
                    };
                let ws = tokio_tungstenite::accept_hdr_async(stream, callback).await;
                let Ok(mut ws) = ws else { return };
                reqs.lock().push(RecordedWsRequest { uri: captured_uri, api_key: captured_key });
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    if frame["event_type"] == "interaction.update" {
                        saw_upd.store(true, Ordering::SeqCst);
                    }
                    if matches!(
                        frame["event_type"].as_str(),
                        Some("interaction.cancel" | "interaction.complete")
                    ) {
                        break;
                    }
                }
            });
        }
    });

    let http_base = format!("http://{http_addr}/v1beta");
    let ws_url = format!("ws://{ws_addr}/v1beta/interactions/live");

    // 1. API-key backend mints and revokes scoped auth_tokens.
    let api_backend =
        GeminiInteractionsBackend::studio_with_endpoints("real-api-key", &http_base, &ws_url);
    let token =
        api_backend.create_auth_token("int-eph-1", Some("2026-12-23T23:59:59Z")).await.unwrap();
    assert_eq!(token.expose_secret(), "auth_tokens/0123456789abcdef0123456789abcdef");

    // 2. Ephemeral backend (auto-classified from `auth_tokens/...`) redacts Debug,
    //    rejects connect() and REST token ops without HTTP traffic, and attaches via `?auth_token=...`.
    let eph_backend = GeminiInteractionsBackend::studio_with_endpoints(
        token.expose_secret(),
        &http_base,
        &ws_url,
    );
    assert!(!format!("{eph_backend:?}").contains("0123456789abcdef"));
    assert!(matches!(
        eph_backend.create_auth_token("int-eph-1", None).await,
        Err(RealtimeError::ConfigError(_))
    ));
    assert!(matches!(
        eph_backend.revoke_auth_token("int-eph-1", token.expose_secret()).await,
        Err(RealtimeError::ConfigError(_))
    ));

    let eph_model = GeminiInteractionsModel::with_default_model(eph_backend);
    assert!(matches!(
        eph_model.connect(RealtimeConfig::default()).await,
        Err(RealtimeError::ConfigError(_))
    ));
    // Only the initial POST /auth_tokens hit HTTP; connect() failed locally.
    assert_eq!(http_calls.lock().len(), 1);

    let cfg = RealtimeConfig::default().with_instruction("Initial");
    let session = eph_model.attach("int-eph-1", cfg.clone()).await.unwrap();
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));

    // Verify WS handshake carried `?auth_token=...` and NO `x-goog-api-key` header.
    let ws_reqs = ws_requests.lock().clone();
    assert_eq!(ws_reqs.len(), 1);
    assert!(ws_reqs[0].api_key.is_none(), "ephemeral attach must not send x-goog-api-key");
    let parsed_ws = url::Url::parse(&format!("ws://localhost{}", ws_reqs[0].uri)).unwrap();
    let auth_param =
        parsed_ws.query_pairs().find(|(k, _)| k == "auth_token").map(|(_, v)| v.into_owned());
    assert_eq!(auth_param.as_deref(), Some("auth_tokens/0123456789abcdef0123456789abcdef"));

    // No-op mutate_context is Applied; real changes fail fast with ConfigError and 0 wire frames.
    assert!(matches!(
        session.mutate_context(cfg.clone()).await.unwrap(),
        adk_realtime::session::ContextMutationOutcome::Applied
    ));
    assert!(matches!(
        session.mutate_context(cfg.with_instruction("Forbidden edit")).await,
        Err(RealtimeError::ConfigError(_))
    ));
    assert!(!saw_update.load(Ordering::SeqCst));
    session.close().await.unwrap();

    // 3. API-key backend revokes the ephemeral token with stripped `auth_tokens/` prefix.
    api_backend.revoke_auth_token("int-eph-1", token.expose_secret()).await.unwrap();
    let calls = http_calls.lock().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].path, "/v1beta/interactions/int-eph-1/auth_tokens");
    assert_eq!(calls[0].api_key.as_deref(), Some("real-api-key"));
    assert_eq!(calls[0].body, json!({ "expire_time": "2026-12-23T23:59:59Z" }));
    assert_eq!(calls[1].method, "DELETE");
    assert_eq!(
        calls[1].path,
        "/v1beta/interactions/int-eph-1/auth_tokens/0123456789abcdef0123456789abcdef"
    );
    assert_eq!(calls[1].api_key.as_deref(), Some("real-api-key"));
}

#[tokio::test]
async fn duplex_duration_and_token_metering_bills_exact_telescoping_total() {
    let server = MockInteractionsServer::start(
        "int-duplex-meter",
        Arc::new(move |mut ws, _| {
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // 1. Duration-only 15s heartbeat (zero tokens).
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "in_progress",
                        "usage": { "total_audio_seconds": 15 }
                    }),
                )
                .await;
                // 2. Token-only thinking report (omits total_audio_seconds).
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "in_progress",
                        "usage": {
                            "total_input_tokens": 1_000_000,
                            "total_output_tokens": 0,
                            "total_tokens": 1_000_000
                        }
                    }),
                )
                .await;
                // 3. Duration-only 30s heartbeat (zero tokens).
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.status_update",
                        "status": "idle",
                        "usage": { "total_audio_seconds": 30 }
                    }),
                )
                .await;
                // 4. Terminal completed with 600s audio + 1M input + 200k output.
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "interaction.completed",
                        "usage": {
                            "total_audio_seconds": 600,
                            "total_input_tokens": 1_000_000,
                            "total_output_tokens": 200_000,
                            "total_tokens": 1_200_000
                        }
                    }),
                )
                .await;
            })
        }),
    )
    .await;

    let ledger = Arc::new(InMemorySpendLedger::new(SpendLimits::new()));
    let run_cfg = RunConfig::builder().spend_ledger(ledger.clone()).build();
    let model = Arc::new(
        GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
            .with_silence_keepalive(None),
    ) as BoxedModel;
    let runner = RealtimeRunner::builder()
        .model(model)
        .tool_governance(run_cfg, ApprovalScope::new("voice", "u1", "c1"))
        .realtime_pricing(RealtimePricing::GEMINI_LIVE_DUPLEX_1)
        .build()
        .unwrap();
    runner.connect().await.unwrap();

    while let Some(ev) = runner.next_event().await {
        let _ = ev.unwrap();
    }

    let key = SpendKey::org("voice").with_vendor("gemini");
    // 600s audio @ 1_500 = 900_000 + 1M input @ 1_500_000 + 200k output @ 7_500_000/M (1_500_000) = 3_900_000.
    assert_eq!(ledger.spent(&key, SpendPeriod::Day).await.unwrap(), 3_900_000);
}

#[tokio::test]
async fn duplex_audio_scoped_silence_keepalive_ticks_across_non_audio_pauses_on_real_audio_and_stops_on_end()
 {
    let frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_srv = Arc::clone(&frames);
    let saw_video = Arc::new(Notify::new());
    let saw_video_srv = Arc::clone(&saw_video);
    let (server_done_tx, mut server_done_rx) = tokio::sync::watch::channel(false);

    let server = MockInteractionsServer::start(
        "int-duplex-keepalive",
        Arc::new(move |mut ws, _| {
            let frames = Arc::clone(&frames_srv);
            let saw_video = Arc::clone(&saw_video_srv);
            let server_done_tx = server_done_tx.clone();
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                // Open one pending function call so the client can legally send `function_result`.
                send_server_json(
                    &mut ws,
                    json!({
                        "event_type": "function_call",
                        "call_id": "ka-call-1",
                        "name": "slow_tool",
                        "arguments": {}
                    }),
                )
                .await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    let ev_type = frame["event_type"].as_str().unwrap_or_default().to_string();
                    frames.lock().push(frame);
                    if ev_type == "input.video.append" {
                        saw_video.notify_one();
                    }
                    if matches!(
                        ev_type.as_str(),
                        "interaction.cancel" | "interaction.complete" | "interaction.disconnect"
                    ) {
                        // Actively read during >2 keepalive intervals (160ms vs 60ms tick)
                        // while the client awaits terminal ack so any leaked post-end keepalive
                        // frame is captured instead of left unread in the socket buffer.
                        let observe_until =
                            tokio::time::Instant::now() + Duration::from_millis(160);
                        while let Ok(Some(extra)) =
                            tokio::time::timeout_at(observe_until, read_client_json(&mut ws)).await
                        {
                            frames.lock().push(extra);
                        }
                        if ev_type == "interaction.cancel" {
                            send_server_json(
                                &mut ws,
                                json!({ "event_type": "interaction.cancelled" }),
                            )
                            .await;
                        }
                        while let Some(trailing) = read_client_json(&mut ws).await {
                            frames.lock().push(trailing);
                        }
                        let _ = server_done_tx.send(true);
                        break;
                    }
                }
            })
        }),
    )
    .await;

    // Invalid interval < 50ms fails validation.
    let bad_model = GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
        .with_silence_keepalive(Some(Duration::from_millis(49)));
    assert!(matches!(
        bad_model.connect(RealtimeConfig::default()).await,
        Err(RealtimeError::ConfigError(_))
    ));

    let is_zero_pcm_frame = |frame: &Value| -> bool {
        if frame["event_type"] != "input.audio.append" {
            return false;
        }
        let Some(b64) = frame["data"].as_str() else { return false };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            return false;
        };
        decoded.len() == 640 && decoded.iter().all(|&b| b == 0)
    };

    let model = GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
        .with_silence_keepalive(Some(Duration::from_millis(60)));
    let session = model.connect(RealtimeConfig::default()).await.unwrap();
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::SessionCreated { .. }))));
    assert!(matches!(session.next_event().await, Some(Ok(ServerEvent::FunctionCallDone { .. }))));

    // Phase 1: quiet period emits 640-byte zero-PCM silence frames.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let quiet_silences = frames.lock().iter().filter(|f| is_zero_pcm_frame(f)).count();
    assert!(quiet_silences >= 1, "quiet Duplex 1 session must emit silence keepalives");

    // Phase 2: frequent non-audio writes (input.video.append + function_result every 25ms)
    //          must NOT suppress or reset silence keepalives.
    let before_non_audio = frames.lock().iter().filter(|f| is_zero_pcm_frame(f)).count();
    for i in 0..7 {
        if i == 2 {
            session
                .send_tool_response(ToolResponse {
                    call_id: "ka-call-1".into(),
                    output: json!({"ok": true}),
                    scheduling: None,
                })
                .await
                .unwrap();
        } else {
            session.send_video_frame("image/jpeg", "AAAA").await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), saw_video.notified()).await;
    let after_non_audio = frames.lock().iter().filter(|f| is_zero_pcm_frame(f)).count();
    assert!(
        after_non_audio > before_non_audio,
        "non-audio writes must not reset keepalive timer (before={before_non_audio}, after={after_non_audio})"
    );

    // Phase 3: real non-zero PCM audio every 20ms resets the timer so zero silence frames fire.
    let real_audio = AudioChunk::new(vec![0x7F; 640], AudioFormat::pcm16_16khz());
    session.send_audio(&real_audio).await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    let before_real_audio = frames.lock().iter().filter(|f| is_zero_pcm_frame(f)).count();
    for _ in 0..8 {
        session.send_audio(&real_audio).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let after_real_audio = frames.lock().iter().filter(|f| is_zero_pcm_frame(f)).count();
    assert_eq!(
        after_real_audio, before_real_audio,
        "real audio stream must pause silence keepalive emission"
    );

    // Phase 4: once complete_silently() begins, ZERO silence keepalive frames arrive after cancel.
    assert!(session.complete_silently().await.unwrap());
    tokio::time::timeout(Duration::from_secs(2), server_done_rx.wait_for(|&done| done))
        .await
        .expect("mock server must finish draining post-cancel observation window")
        .unwrap();
    let recorded = frames.lock().clone();
    let cancel_idx = recorded
        .iter()
        .position(|f| f["event_type"] == "interaction.cancel")
        .expect("complete_silently on Duplex 1 must emit interaction.cancel");
    let leaked_after_cancel =
        recorded[cancel_idx + 1..].iter().filter(|f| is_zero_pcm_frame(f)).count();
    assert_eq!(leaked_after_cancel, 0, "zero keepalive frames may leak after complete_silently");
}

#[tokio::test]
async fn duplex_suspend_detached_emits_zero_keepalive_frames_after_disconnect() {
    let frames: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_srv = Arc::clone(&frames);
    let (server_done_tx, mut server_done_rx) = tokio::sync::watch::channel(false);

    let server = MockInteractionsServer::start(
        "int-duplex-detach-ka",
        Arc::new(move |mut ws, _| {
            let frames = Arc::clone(&frames_srv);
            let server_done_tx = server_done_tx.clone();
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                while let Some(frame) = read_client_json(&mut ws).await {
                    frames.lock().push(frame);
                }
                let _ = server_done_tx.send(true);
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
        .with_silence_keepalive(Some(Duration::from_millis(50)));
    let session = model.connect(RealtimeConfig::default()).await.unwrap();
    let _ = session.next_event().await;
    assert!(session.suspend_detached().await.unwrap());
    tokio::time::timeout(Duration::from_secs(2), server_done_rx.wait_for(|&done| done))
        .await
        .expect("mock server must drain WebSocket to EOF after suspend_detached")
        .unwrap();

    let recorded = frames.lock().clone();
    let disc_idx = recorded
        .iter()
        .position(|f| f["event_type"] == "interaction.disconnect")
        .expect("suspend_detached must emit interaction.disconnect");
    assert_eq!(
        recorded[disc_idx + 1..].iter().filter(|f| f["event_type"] == "input.audio.append").count(),
        0,
        "zero keepalive frames may leak after suspend_detached"
    );
}

#[tokio::test]
async fn duplex_recover_preserves_keepalive_and_full_duplex_user_transcript_guards_quiescence() {
    let second_conn_silences = Arc::new(AtomicUsize::new(0));
    let second_conn_silences_srv = Arc::clone(&second_conn_silences);
    let second_conn_silence_notify = Arc::new(Notify::new());
    let second_conn_silence_notify_srv = Arc::clone(&second_conn_silence_notify);

    let server = MockInteractionsServer::start(
        "int-duplex-recover-ka",
        Arc::new(move |mut ws, conn_idx| {
            let silences = Arc::clone(&second_conn_silences_srv);
            let notify = Arc::clone(&second_conn_silence_notify_srv);
            Box::pin(async move {
                let _ = read_client_json(&mut ws).await;
                send_server_json(&mut ws, json!({ "event_type": "interaction.connected" })).await;
                if conn_idx == 0 {
                    // Emit overlapping user transcript + model backchannel audio.
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.transcript.start",
                            "transcript_id": "tu-1",
                            "source": "user"
                        }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({ "event_type": "output.audio.start", "stream_id": "s-1" }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({
                            "event_type": "output.audio.append",
                            "stream_id": "s-1",
                            "data": base64::engine::general_purpose::STANDARD.encode([0u8; 4])
                        }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({ "event_type": "output.audio.stop", "stream_id": "s-1" }),
                    )
                    .await;
                    send_server_json(
                        &mut ws,
                        json!({ "event_type": "interaction.status_update", "status": "idle" }),
                    )
                    .await;
                    // Hold until client sends audio marker, then close user transcript.
                    while let Some(frame) = read_client_json(&mut ws).await {
                        if frame["event_type"] == "input.video.append" {
                            send_server_json(
                                &mut ws,
                                json!({
                                    "event_type": "output.transcript.stop",
                                    "transcript_id": "tu-1"
                                }),
                            )
                            .await;
                        } else if frame["event_type"] == "interaction.disconnect" {
                            break;
                        }
                    }
                } else {
                    while let Some(frame) = read_client_json(&mut ws).await {
                        if frame["event_type"] == "input.audio.append" {
                            let decoded = base64::engine::general_purpose::STANDARD
                                .decode(frame["data"].as_str().unwrap())
                                .unwrap();
                            if decoded.len() == 640 && decoded.iter().all(|&b| b == 0) {
                                silences.fetch_add(1, Ordering::SeqCst);
                                notify.notify_one();
                            }
                        } else if matches!(
                            frame["event_type"].as_str(),
                            Some("interaction.cancel" | "interaction.complete")
                        ) {
                            break;
                        }
                    }
                }
            })
        }),
    )
    .await;

    let model = GeminiInteractionsModel::new(server.backend(), "gemini-live-duplex-1")
        .with_silence_keepalive(Some(Duration::from_millis(60)));
    let session = model.connect(RealtimeConfig::default()).await.unwrap();
    // Drain SessionCreated, ResponseCreated, AudioDelta, AudioDone, GenerationComplete,
    // ResponseDone, InteractionStatus(Idle), ModelWaitingForInput.
    loop {
        match session.next_event().await {
            Some(Ok(ServerEvent::ModelWaitingForInput { .. })) => break,
            Some(Ok(_)) => {}
            other => panic!("unexpected event before ModelWaitingForInput: {other:?}"),
        }
    }

    // Even after model audio stopped and status hit idle, the open user transcript
    // keeps `is_quiescent() == false` so mutate_context refuses with NotQuiescent.
    assert!(!session.is_quiescent());
    assert!(matches!(
        session.mutate_context(RealtimeConfig::default()).await,
        Err(RealtimeError::NotQuiescent)
    ));

    // Trigger TranscriptStop; then warm recover() onto conn_idx == 1 and prove keepalive persists.
    session.send_video_frame("image/jpeg", "AAAA").await.unwrap();
    let mut attempts = 0;
    while !session.is_quiescent() && attempts < 20 {
        let _ = tokio::time::timeout(Duration::from_millis(20), session.next_event()).await;
        attempts += 1;
    }
    assert!(session.is_quiescent(), "closing user transcript must restore quiescence");

    let cfg = RealtimeConfig::default();
    let cause = adk_realtime::recovery::RecoveryCause::UnexpectedEof;
    let recovered = session
        .recovery()
        .unwrap()
        .recover(adk_realtime::recovery::RecoveryContext::new(
            std::num::NonZeroU32::new(1).unwrap(),
            &cause,
            &cfg,
            std::time::Instant::now() + Duration::from_secs(5),
        ))
        .await
        .unwrap();
    assert_eq!(recovered.continuity(), RecoveryContinuity::Resumed);
    tokio::time::timeout(Duration::from_secs(2), second_conn_silence_notify.notified())
        .await
        .expect("warm recover() must preserve configured silence_keepalive interval");
    assert!(second_conn_silences.load(Ordering::SeqCst) >= 1);
    recovered.session().close().await.unwrap();
}
