use ouro_arc::TurnStatus;
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::control_api::{ControlConfig, ControlServer};
use ouro_daemon::hands::tools::DaemonTools;
use ouro_daemon::{Daemon, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::{NullSink, now_ms, transport::duplex};
use sense_a2a::crypto::{random_id, seal_envelope_as};
use sense_a2a::handoff::{self, PeerFiles};
use sense_a2a::{
    A2AConfig, A2AIdentity, A2ASense, FriendsKind, MemorySeenLedger, PeerEndpoint, RelayClient,
    SealedEnvelope, open_sealed_envelope,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);
const RECEIVED_AT: u64 = 10_000;

#[derive(Default)]
pub(super) struct Unavailable(pub(super) AtomicUsize);

impl ModelExecutor for Unavailable {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ModelError::Unavailable("synthetic outage".into()))
    }
}

fn lookup(url: &str, from: &A2AIdentity, to: &A2AIdentity, task: &str) -> Value {
    let id = random_id().unwrap();
    let sealed = seal_envelope_as(
        &json!({"issuedAtMs": now_ms(), "statusFor": task}),
        FriendsKind::Coordination,
        from,
        &to.did,
        &to.x25519_public,
        &id,
    )
    .unwrap();
    let request = json!({
        "jsonrpc": "2.0", "id": id, "method": "tasks/get", "params": {"sealed": sealed},
    });
    let response = ureq::post(url)
        .set("Content-Type", "application/json")
        .send_string(&request.to_string());
    let text = match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r.into_string().unwrap(),
        Err(e) => panic!("status request failed: {e}"),
    };
    let response: Value = serde_json::from_str(&text).unwrap();
    let sealed: SealedEnvelope =
        serde_json::from_value(response["result"].clone()).unwrap_or_else(|_| panic!("{response}"));
    let answer = open_sealed_envelope(&sealed, from).unwrap();
    assert_eq!(answer.signer_did, to.did);
    answer.envelope["taskStatus"].clone()
}

pub(super) fn start(
    root: &std::path::Path,
    identity: &A2AIdentity,
    friend: &A2AIdentity,
    model: Arc<dyn ModelExecutor>,
    clock: Arc<ManualClock>,
) -> (Arc<Daemon>, Host, A2ASense, String) {
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "receiver",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"a2a": {"enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir(root.join("friends")).unwrap();
    std::fs::write(
        root.join("friends").join("sender.json"),
        json!({
            "id": "sender", "name": "Sender", "kind": "agent", "trustLevel": "family",
            "externalIds": [{"provider": "a2a-agent", "externalId": friend.did}],
        })
        .to_string(),
    )
    .unwrap();
    let daemon = Arc::new(
        Daemon::open(root)
            .unwrap()
            .with_machine("receiver")
            .with_clock(clock),
    );
    let host = build_sense_host(daemon.clone(), model, LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let sense = connect(root, &host, identity, None);
    let url = format!("http://{}/", sense.local_addr().unwrap());
    (daemon, host, sense, url)
}

fn connect(
    root: &std::path::Path,
    host: &Host,
    identity: &A2AIdentity,
    relay: Option<Arc<RelayClient>>,
) -> A2ASense {
    let (_, token) = ensure_sense_token(root, "a2a").unwrap();
    let connector_host = host.clone();
    let connector = move || {
        let (client, server) = duplex();
        let host = connector_host.clone();
        std::thread::spawn(move || host.serve_connection(server));
        Ok(client)
    };
    let mut config = A2AConfig::new("receiver", "127.0.0.1:0", "");
    config.own_handoffs = handoff::own_handoffs(root).unwrap();
    let sense = A2ASense::start(
        config,
        &token,
        identity.clone(),
        Arc::new(MemorySeenLedger::default()),
        relay,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(WAIT));
    sense
}

pub(super) fn sending_chat(session: &str) -> ToolContext {
    ToolContext {
        bundle_id: "sender".into(),
        session_id: session.into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
    }
}

pub(super) fn call(
    tools: &DaemonTools,
    ctx: &ToolContext,
    name: &str,
    input: Value,
) -> ToolOutcome {
    tools.execute(
        &ToolCall {
            id: name.into(),
            name: name.into(),
            input,
        },
        ctx,
    )
}

pub(super) fn value(outcome: ToolOutcome) -> Value {
    assert!(!outcome.is_error, "{}", outcome.content);
    serde_json::from_str(&outcome.content).unwrap()
}

#[test]
fn sent_message_status_reads_abandonment_by_the_original_sender_without_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let from = tempfile::tempdir().unwrap();
    let sender = A2AIdentity::generate().unwrap();
    let receiver = A2AIdentity::generate().unwrap();
    let unrelated = A2AIdentity::generate().unwrap();
    let clock = Arc::new(ManualClock::new(RECEIVED_AT));
    let model = Arc::new(Unavailable::default());
    let (_, host, sense, url) = start(dir.path(), &receiver, &sender, model.clone(), clock.clone());
    let sender_model = Arc::new(Unavailable::default());
    let (_, sender_host, sender_sense, _) = start(
        from.path(),
        &sender,
        &receiver,
        sender_model.clone(),
        clock.clone(),
    );
    sender_sense.handler().register_peer(PeerEndpoint {
        peer_did: receiver.did.clone(),
        direct_url: Some(url.clone()),
        name: None,
    });
    let tools = DaemonTools::new(from.path().into(), clock.clone())
        .with_sense_host(Arc::new(Mutex::new(Some(sender_host.clone()))));
    let ctx = sending_chat("cli:outage");
    let receipt = value(call(
        &tools,
        &ctx,
        "send_message",
        json!({
            "sense": "a2a", "conversation_id": receiver.did, "text": "A synthetic request",
        }),
    ));
    assert_eq!(receipt["submission"], "receiver_accepted");
    assert!(receipt["delivered"].is_null());
    let read = || {
        value(call(
            &tools,
            &ctx,
            "sent_message_status",
            json!({"message_id": receipt["message_id"]}),
        ))
    };
    let assert_wrong_chat = || {
        assert!(
            call(
                &tools,
                &sending_chat("cli:unrelated"),
                "sent_message_status",
                json!({"message_id": receipt["message_id"]}),
            )
            .is_error
        );
    };
    assert!(host.wait_idle(WAIT));
    let turns = host.store().recent_turns(0, 10).unwrap();
    assert_eq!(turns.len(), 1);
    let key = &turns[0].key;
    let task = key.rsplit(':').next().unwrap();
    let waiting = read();
    assert_eq!(waiting["state"], "waiting");
    assert_eq!(waiting["attempts"], 1);
    assert_eq!(waiting["elapsed_since_received_ms"], 0);
    assert_wrong_chat();
    for delay in [15_000, 60_000] {
        clock.advance(delay);
        host.poll_outage_replays();
        assert!(host.wait_idle(WAIT));
    }
    let attempt = host.store().turn_attempt(key).unwrap().unwrap();
    assert_eq!(
        (attempt.status, attempt.attempts),
        (TurnStatus::Abandoned, 3)
    );
    assert_eq!(model.0.load(Ordering::SeqCst), 3);

    let before = host.store().recent_turns(0, 10).unwrap();
    let status = read();
    assert_eq!(status["state"], "abandoned");
    assert_eq!(status["attempts"], 3);
    assert_eq!(status["elapsed_since_received_ms"], 75_000);
    assert_wrong_chat();
    assert_eq!(lookup(&url, &unrelated, &receiver, task), Value::Null);
    assert_eq!(
        lookup(&url, &sender, &receiver, &random_id().unwrap()),
        Value::Null
    );
    let rotated = A2AIdentity::generate().unwrap();
    handoff::keep_own_handoff(from.path(), &sender, &rotated, now_ms()).unwrap();
    let carried = json!(handoff::own_handoffs(from.path()).unwrap());
    assert_eq!(
        handoff::follow(
            &PeerFiles {
                bundle: dir.path().into(),
                peers_file: None
            },
            &rotated.did,
            &carried
        )
        .unwrap(),
        Some(sender.did.clone())
    );
    assert_eq!(lookup(&url, &sender, &receiver, task), Value::Null);
    sender_sense.stop();
    let rotated_sense = connect(from.path(), &sender_host, &rotated, None);
    rotated_sense.handler().register_peer(PeerEndpoint {
        peer_did: receiver.did.clone(),
        direct_url: Some(url.clone()),
        name: None,
    });
    assert_eq!(read(), status);
    assert_wrong_chat();
    assert_eq!(lookup(&url, &unrelated, &receiver, task), Value::Null);
    assert!(host.wait_idle(WAIT));
    assert_eq!(model.0.load(Ordering::SeqCst), 3);
    assert_eq!(host.store().turn_attempt(key).unwrap(), Some(attempt));
    assert_eq!(host.store().recent_turns(0, 10).unwrap(), before);
    assert!(sender_host.store().recent_turns(0, 10).unwrap().is_empty());
    assert_eq!(sender_model.0.load(Ordering::SeqCst), 0);
    rotated_sense.stop();
    sender_host.shutdown();
    sense.stop();
    host.shutdown();
}

struct AtRest {
    started: mpsc::Sender<()>,
    finish: Mutex<mpsc::Receiver<()>>,
}

impl ModelExecutor for AtRest {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.started.send(()).unwrap();
        self.finish.lock().unwrap().recv_timeout(WAIT).unwrap();
        let events = [
            ModelEvent::Block(ContentBlock::tool_use(
                "rest-1",
                "rest",
                json!({"reason":"NO_REPLY"}),
            )),
            ModelEvent::Stop(StopReason::ToolUse),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[test]
fn sent_message_status_uses_the_tool_receipt_and_distinguishes_running_completed_old_and_offline() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let sender = A2AIdentity::generate().unwrap();
    let receiver = A2AIdentity::generate().unwrap();
    let sender_model = Arc::new(Unavailable::default());
    let sender_clock = Arc::new(ManualClock::new(8_000_000));
    let (sender_daemon, sender_host, sender_sense, _) = start(
        from.path(),
        &sender,
        &receiver,
        sender_model.clone(),
        sender_clock.clone(),
    );
    let receiver_clock = Arc::new(ManualClock::new(RECEIVED_AT));
    let (started, running) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let model = Arc::new(AtRest {
        started,
        finish: Mutex::new(release),
    });
    let (_, receiver_host, receiver_sense, url) =
        start(to.path(), &receiver, &sender, model, receiver_clock.clone());
    let contact = |url| PeerEndpoint {
        peer_did: receiver.did.clone(),
        direct_url: url,
        name: Some("Receiver".into()),
    };
    sender_sense.handler().register_peer(contact(Some(url)));
    let tools = DaemonTools::new(from.path().into(), sender_clock.clone())
        .with_sense_host(Arc::new(Mutex::new(Some(sender_host.clone()))));
    let ctx = ToolContext {
        bundle_id: "sender".into(),
        session_id: "cli:sender-chat".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
    };
    let run = |name: &str, input, ctx: &ToolContext| {
        tools.execute(
            &ToolCall {
                id: name.into(),
                name: name.into(),
                input,
            },
            ctx,
        )
    };
    let parse = |outcome: ToolOutcome| -> Value {
        assert!(!outcome.is_error, "{}", outcome.content);
        serde_json::from_str(&outcome.content).unwrap()
    };
    let send = parse(run(
        "send_message",
        json!({
            "sense": "a2a", "conversation_id": receiver.did, "text": "A synthetic reminder",
        }),
        &ctx,
    ));
    assert_eq!(send["submission"], "receiver_accepted");
    assert!(send["delivered"].is_null());
    running.recv_timeout(WAIT).unwrap();
    let read = |ctx| {
        run(
            "sent_message_status",
            json!({"message_id": send["message_id"]}),
            ctx,
        )
    };
    let check = |state: &str, age: u64| {
        let result = parse(read(&ctx));
        assert_eq!(result["state"], state);
        assert_eq!(result["attempts"], 1);
        assert_eq!(result["elapsed_since_received_ms"], age);
        assert_eq!(result["message_id"], send["message_id"]);
    };
    receiver_clock.advance(1234);
    check("running", 1234);
    let mut other_chat = ctx.clone();
    other_chat.session_id = "cli:another-chat".into();
    assert!(read(&other_chat).is_error);
    // The control servers' background habits are not status reads.
    sender_host
        .store()
        .set_flag("paused", true, sender_daemon.clock().now_ms())
        .unwrap();
    let api = ControlServer::start(
        sender_daemon,
        sender_model.clone(),
        Some(sender_host.clone()),
        ControlConfig::default(),
    )
    .unwrap();
    let action = |session: &str| {
        api.client().action(
            "sent_message_status",
            &json!({
                "conversationId": session, "messageId": send["message_id"],
            }),
        )
    };
    let result = action(&ctx.session_id).unwrap();
    assert_eq!(result["state"], "running");
    assert_eq!(result["attempts"], 1);
    assert_eq!(result["elapsedSinceReceivedMs"], 1234);
    assert_eq!(result["messageId"], send["message_id"]);
    let path = "/v1/actions/sent_message_status";
    let valid = json!({"conversationId":ctx.session_id,"messageId":send["message_id"]});
    let without_bearer = ureq::post(&format!("{}{path}", api.base_url()))
        .set("Content-Type", "application/json")
        .send_string(&valid.to_string());
    assert!(matches!(without_bearer, Err(ureq::Error::Status(401, _))));
    let missing = send["message_id"]
        .as_str()
        .unwrap()
        .rsplit_once(':')
        .unwrap()
        .0;
    let another = format!("{}{}", ctx.session_id, ouro_core::waiting::BESIDE);
    for (chat, message_id) in [
        (
            other_chat.session_id.as_str(),
            send["message_id"].as_str().unwrap().to_string(),
        ),
        (ctx.session_id.as_str(), format!("{missing}:unknown")),
        (
            another.as_str(),
            send["message_id"].as_str().unwrap().to_string(),
        ),
    ] {
        let (http, error) = api
            .client()
            .post(path, &json!({"conversationId":chat,"messageId":message_id}))
            .unwrap();
        assert_eq!(http, 400, "{error}");
        assert_eq!(error["error"]["code"], "invalid_action_input");
    }
    let seq = receiver_host.store().recent_turns(0, 10).unwrap();
    assert_eq!(seq.len(), 1);
    finish.send(()).unwrap();
    assert!(receiver_host.wait_idle(WAIT));
    check("completed", 1234);
    assert_eq!(receiver_host.store().recent_turns(0, 10).unwrap().len(), 1);
    assert!(
        running.try_recv().is_err(),
        "lookup started another receiving turn"
    );
    assert_eq!(sender_model.0.load(Ordering::SeqCst), 0);

    receiver_sense.stop();
    receiver_host.shutdown();
    let offline = read(&ctx);
    assert!(
        offline.is_error && offline.content.contains("could not be reached"),
        "{offline:?}"
    );
    let (http, error) = api.client().post(path, &valid).unwrap();
    assert_eq!(http, 409, "{error}");
    assert_eq!(error["error"]["code"], "message_status_unknown");
    let disconnected = ControlServer::start(
        // By the real clock the heartbeat would be long overdue and run at once.
        Arc::new(Daemon::open(from.path()).unwrap().with_clock(sender_clock)),
        sender_model.clone(),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    assert_eq!(disconnected.client().post(path, &valid).unwrap().0, 409);
    let invalid = json!({"conversationId":ctx.session_id,"messageId":format!("{missing}:unknown")});
    let (http, error) = disconnected.client().post(path, &invalid).unwrap();
    assert_eq!(http, 400, "{error}");
    assert_eq!(error["error"]["code"], "invalid_action_input");
    sender_sense.handler().register_peer(contact(None));
    let relay_only = read(&ctx);
    assert!(
        relay_only.is_error && relay_only.content.contains("no direct address"),
        "{relay_only:?}"
    );

    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let older_url = format!("http://{}/", server.server_addr());
    sender_sense
        .handler()
        .register_peer(contact(Some(older_url)));
    let older = std::thread::spawn(move || {
        let mut req = server.recv_timeout(WAIT).unwrap().unwrap();
        let mut body = String::new();
        req.as_reader().read_to_string(&mut body).unwrap();
        let rpc: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(rpc["method"], "tasks/get");
        assert_eq!(rpc["params"].as_object().unwrap().len(), 1);
        let answer = json!({
            "jsonrpc": "2.0", "id": rpc["id"], "error": {"code": -32601, "message": "unsupported method"}
        });
        req.respond(tiny_http::Response::from_string(answer.to_string()).with_status_code(400))
            .unwrap();
    });
    let unsupported = read(&ctx);
    older.join().unwrap();
    assert!(
        unsupported.is_error && unsupported.content.contains("does not support"),
        "{unsupported:?}"
    );
    // Long enough for a turn that a daemon here starts by itself to ask the model.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(sender_model.0.load(Ordering::SeqCst), 0);
    sender_sense.stop();
    sender_host.shutdown();
}

#[test]
fn sent_message_status_keeps_relay_submission_distinct_in_reports_and_recovered_receipts() {
    struct Sending {
        input: Value,
        expect_status_tool: bool,
    }
    impl ModelExecutor for Sending {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            if self.expect_status_tool {
                assert!(
                    req.tools
                        .iter()
                        .any(|tool| tool.name == "sent_message_status")
                );
            }
            let result =
                req.messages
                    .iter()
                    .flat_map(|m| &m.content)
                    .find_map(|block| match block {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } if tool_use_id == "relay-send" => {
                            assert!(!is_error, "{content}");
                            Some(serde_json::from_str::<Value>(content).unwrap())
                        }
                        _ => None,
                    });
            let events = if let Some(result) = result {
                assert_eq!(result["submission"], "relay_queued");
                assert!(result["delivered"].is_null());
                vec![
                    ModelEvent::Block(ContentBlock::text("Submitted to the relay.")),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            } else {
                vec![
                    ModelEvent::Block(ContentBlock::tool_use(
                        "relay-send",
                        "send_message",
                        self.input.clone(),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            };
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }

    let root = tempfile::tempdir().unwrap();
    let sender = A2AIdentity::generate().unwrap();
    let receiver = A2AIdentity::generate().unwrap();
    let clock = Arc::new(ManualClock::new(RECEIVED_AT));
    let (daemon, host, first, _) = start(
        root.path(),
        &sender,
        &receiver,
        Arc::new(Unavailable::default()),
        clock.clone(),
    );
    first.stop();
    let relay = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let relay_url = format!("http://{}", relay.server_addr());
    let accepted = AtomicUsize::new(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let relay_worker = scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let Some(req) = relay.recv_timeout(Duration::from_millis(100)).unwrap() else {
                    continue;
                };
                let (code, response) = match req.method() {
                    tiny_http::Method::Post if req.url() == format!("/a2a/{}", receiver.did) => {
                        accepted.fetch_add(1, Ordering::SeqCst);
                        (202, json!({"taskId":"fixture-queued"}))
                    }
                    tiny_http::Method::Put => (200, json!({"ok":true})),
                    tiny_http::Method::Get => (200, json!({"messages":[]})),
                    _ => (404, json!({"error":"unsupported fixture request"})),
                };
                let _ = req.respond(
                    tiny_http::Response::from_string(response.to_string()).with_status_code(code),
                );
            }
        });
        struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let stop_on_exit = Stop(&stop);
        let sense = connect(
            root.path(),
            &host,
            &sender,
            Some(Arc::new(RelayClient::new(&relay_url, &sender).unwrap())),
        );
        sense.handler().register_peer(PeerEndpoint {
            peer_did: receiver.did.clone(),
            direct_url: None,
            name: None,
        });
        let input = json!({"sense":" a2a ", "conversation_id":receiver.did, "text":"Synthetic relay submission"});
        let mut req = TurnRequest::new("cli:relay-fixture", "Submit once.");
        req.trust = Trust::Friend;
        let report = daemon
            .run_turn(
                &req,
                &Sending {
                    input: input.clone(),
                    expect_status_tool: true,
                },
            )
            .unwrap()
            .to_json();
        assert_eq!(report["delivered"], json!([]));
        let submitted = &report["submitted"][0];
        assert_eq!(submitted["submission"], "relay_queued");
        let tools = DaemonTools::new(root.path().into(), clock.clone())
            .with_sense_host(Arc::new(Mutex::new(Some(host.clone()))))
            .with_store(Arc::new(daemon.arc_store().unwrap()));
        let ctx = sending_chat("cli:relay-fixture");
        let replay = value(tools.execute(
            &ToolCall {
                id: "relay-send".into(),
                name: "send_message".into(),
                input: input.clone(),
            },
            &ctx,
        ));
        assert_eq!(replay["submission"], "relay_queued");
        assert!(replay["delivered"].is_null());
        assert_eq!(replay["message_id"], submitted["message_id"]);
        let read = call(
            &tools,
            &ctx,
            "sent_message_status",
            json!({"message_id": replay["message_id"]}),
        );
        assert!(read.is_error && read.content.contains("no direct address"));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        let duplicate = call(&tools, &ctx, "send_message", input.clone());
        assert!(duplicate.is_error && duplicate.content.contains("queued by the relay"));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        use ouro_daemon::heart::scheduler::{BackgroundScheduler, SchedulerConfig};
        let mut task = crate::lanes_reminders_checkpoints::reminder("relay-reminder", RECEIVED_AT);
        task.target_sense = Some("a2a".into());
        task.target_conversation_id = Some(receiver.did.clone());
        let store = daemon.arc_store().unwrap();
        let target = format!("a2a:{}", receiver.did);
        assert!(
            !store
                .session_history_blob(&target)
                .unwrap()
                .is_some_and(|history| history.contains("Synthetic relay submission"))
        );
        store.create_scheduled_task(&task).unwrap();
        let mut scheduled_input = input;
        scheduled_input["text"] = json!("Scheduled relay submission");
        let bus = Arc::new(ouro_daemon::control_api::EventBus::new());
        let (_, events) = bus.subscribe();
        let scheduler = BackgroundScheduler::new(
            daemon.clone(),
            Arc::new(Sending {
                input: scheduled_input,
                expect_status_tool: false,
            }),
            SchedulerConfig::default(),
        )
        .with_events(bus);
        let tick = scheduler.tick();
        assert!(tick.errors.is_empty(), "{:?}", tick.errors);
        assert_eq!(tick.tasks_ran, ["relay-reminder"]);
        let frame = events
            .try_iter()
            .map(|event| serde_json::from_str::<Value>(&event).unwrap())
            .find(|event| event["type"] == "scheduler_task_ran")
            .unwrap();
        assert_eq!(frame["data"]["submission"], "relay_queued");
        assert_eq!(frame["data"]["delivered"], false);
        assert!(frame["data"]["retry_at_ms"].is_null());
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        assert_eq!(
            store
                .get_scheduled_task("relay-reminder")
                .unwrap()
                .unwrap()
                .body
                .status,
            "submitted"
        );
        let run = format!("scheduled:busy-relay:{RECEIVED_AT}");
        let (_, send_key) =
            ouro_sense_sdk::A2aSubmission::from_receipt(replay["message_id"].as_str().unwrap())
                .unwrap();
        task.id = "busy-relay".into();
        store.create_scheduled_task(&task).unwrap();
        store
            .claim_due_scheduled_task(RECEIVED_AT, "busy-claim", false, &[])
            .unwrap()
            .unwrap();
        store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport: "scheduler",
                    idempotency_key: &run,
                    payload: &json!({"session":"scheduled:busy-relay"}),
                },
                RECEIVED_AT,
            )
            .unwrap();
        store.begin_turn(&run, 3, RECEIVED_AT).unwrap();
        let relay_key = "a2a:a2a:relay:synthetic-busy-relay";
        store
            .record_inbound_for_reminder(
                &ouro_arc::InboundEvent {
                    transport: "a2a",
                    idempotency_key: relay_key,
                    payload: &json!({"sense_id":"a2a","params":{"conversation_id":receiver.did}}),
                },
                RECEIVED_AT,
                Some((&run, send_key)),
            )
            .unwrap();
        store.begin_turn(relay_key, 3, RECEIVED_AT).unwrap();
        store.complete_turn(relay_key).unwrap();
        store
            .set_flag(&format!("relay-sent:{relay_key}"), true, RECEIVED_AT)
            .unwrap();
        store.complete_turn(&run).unwrap();
        store
            .record_scheduled_receipt(
                &run,
                &ouro_arc::HabitReceipt::new(
                    format!("rcpt-busy-relay-{RECEIVED_AT}-relay"),
                    "busy-relay",
                    "scheduled_task",
                    RECEIVED_AT,
                    "handed",
                    1,
                    "The busy chat has it.",
                    true,
                ),
                true,
                None,
            )
            .unwrap();
        assert!(scheduler.tick().errors.is_empty());
        let settled = events
            .try_iter()
            .map(|event| serde_json::from_str::<Value>(&event).unwrap())
            .find(|event| event["type"] == "scheduler_task_settled")
            .unwrap();
        assert_eq!(settled["data"]["submission"], "relay_queued");
        assert_eq!(settled["data"]["delivered"], false);
        assert_eq!(
            store
                .get_record(
                    "habit_receipts",
                    &format!("rcpt-busy-relay-{RECEIVED_AT}-relay")
                )
                .unwrap()
                .unwrap()
                .body["scheduled_key"],
            run
        );
        assert_eq!(
            store
                .get_scheduled_task("busy-relay")
                .unwrap()
                .unwrap()
                .body
                .status,
            "submitted"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        // The API starts its own scheduler. Keep it separate from the manual ticks above.
        let api = ControlServer::start(
            daemon.clone(),
            Arc::new(Unavailable::default()),
            Some(host.clone()),
            ControlConfig::default(),
        )
        .unwrap();
        let (_, api_events) = api.events().subscribe();
        let sent = api
            .client()
            .send_sense_message(
                "a2a",
                &json!({"conversation_id": receiver.did,"text":"API relay submission"}),
            )
            .unwrap();
        assert_eq!(sent["submission"], "relay_queued");
        assert!(sent["delivered"].is_null());
        let event: Value = serde_json::from_str(&api_events.recv_timeout(WAIT).unwrap()).unwrap();
        assert_eq!(event["type"], "sense_outbound");
        assert_eq!(event["data"], sent);
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        sense.stop();
        drop(stop_on_exit);
        relay_worker.join().unwrap();
    });
    host.shutdown();
}
