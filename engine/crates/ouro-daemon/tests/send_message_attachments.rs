//! `send_message` sends tapbacks and files. A tapback is not a text delivery. A Family turn
//! attaches local files its shell may read; the sense gets the host's staged copy; the receipt
//! lists each file; and the conversation's history names them without holding them.

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, ReactionParams,
    RpcError, SenseClient, SenseHandler,
};
use sense_a2a::{A2AConfig, A2AIdentity, A2ASense, MemorySeenLedger, PeerEndpoint};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = crate::patience::PATIENCE;
const PNG: &[u8] = b"\x89PNG\r\n\x1a\ndelivery-photo";
const CHAT: &str = "chat-owner";

fn write(root: &Path, rel: &str, bytes: &[u8]) -> PathBuf {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The plugin's side: every message the host handed it.
#[derive(Default)]
struct Phone {
    sent: Mutex<Vec<OutboundParams>>,
    reactions: Mutex<Vec<ReactionParams>>,
    lose_receipt: AtomicBool,
    refuse_text: AtomicBool,
    lose_reaction: AtomicBool,
}

impl SenseHandler for Phone {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        let parts = params.attachments.len() + usize::from(!params.text.trim().is_empty());
        sent.push(params);
        if self.refuse_text.load(Ordering::SeqCst) {
            return Err(RpcError::new(ouro_sense_sdk::code::TERMINAL, "refused").nothing_sent());
        }
        if self.lose_receipt.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                ouro_sense_sdk::code::INTERNAL_ERROR,
                "no receipt",
            ));
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("imsg-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: (1..parts)
                .map(|part| format!("imsg-{}-{part}", sent.len()))
                .collect(),
        })
    }

    fn reaction(&self, params: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        self.reactions.lock().unwrap().push(params);
        if self.lose_reaction.load(Ordering::SeqCst) {
            return Err(RpcError::new(
                ouro_sense_sdk::code::INTERNAL_ERROR,
                "no receipt",
            ));
        }
        Ok(DeliveryReceipt {
            external_message_id: "tapback".into(),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

fn connect(host: &Host, token: &str, phone: Arc<Phone>, reactions: bool) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let caps = Capabilities {
        media_upload: true,
        reactions,
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", token, caps),
        Arc::new(connector),
        phone,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    plugin
}

/// What a `send_message` call left: the tool's result and whether it was an error.
#[derive(Debug)]
struct Outcome {
    error: bool,
    text: String,
}

impl Outcome {
    fn receipt(&self) -> Value {
        assert!(!self.error, "send_message failed: {}", self.text);
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{:?}: {e}", self.text))
    }

    fn refusal(&self) -> &str {
        assert!(self.error, "send_message succeeded: {}", self.text);
        &self.text
    }
}

/// A daemon whose sense host has an `imessage` plugin that can upload files.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    plugin: Option<SenseClient>,
    phone: Arc<Phone>,
    turns: AtomicUsize,
}

impl World {
    fn new() -> World {
        Self::with_clock(Arc::new(ouro_core::SystemClock))
    }

    fn with_clock(clock: Arc<dyn ouro_core::Clock>) -> World {
        Self::with_peer(clock, Arc::new(SyntheticModel), None)
    }

    fn with_peer(
        clock: Arc<dyn ouro_core::Clock>,
        model: Arc<dyn ModelExecutor>,
        peer: Option<&str>,
    ) -> World {
        Self::build_with_peer(clock, model, peer, true)
    }

    fn build(clock: Arc<dyn ouro_core::Clock>, reactions: bool) -> World {
        Self::build_with_peer(clock, Arc::new(SyntheticModel), None, reactions)
    }

    fn build_with_peer(
        clock: Arc<dyn ouro_core::Clock>,
        model: Arc<dyn ModelExecutor>,
        peer: Option<&str>,
        reactions: bool,
    ) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        let mut agent = json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        });
        if let Some(did) = peer {
            agent["senses"]["a2a"] = json!({"enabled": true});
            let friend = json!({
                "id": "peer", "name": "Peer", "kind": "agent", "trustLevel": "family",
                "externalIds": [{"provider": "a2a", "externalId": did}],
            });
            write(&root, "friends/peer.json", friend.to_string().as_bytes());
        }
        write(&root, ".gitignore", b"state/\n");
        write(&root, "agent.json", agent.to_string().as_bytes());
        write(&root, "psyche/SOUL.md", b"Helpful, truthful, reversible.");
        let daemon = Arc::new(Daemon::open(&root).unwrap().with_clock(clock));
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let phone = Arc::new(Phone::default());
        let plugin = connect(&host, &token, Arc::clone(&phone), reactions);
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            phone,
            turns: AtomicUsize::new(0),
        }
    }

    fn a2a(&self, me: A2AIdentity, peer: &str, url: Option<String>, takes_files: bool) -> A2ASense {
        let mut cfg = A2AConfig::new("companion", "127.0.0.1:0", "http://127.0.0.1");
        cfg.staging_dir = takes_files.then(|| self.root.join("state/senses/a2a-staging"));
        cfg.peers.insert(
            peer.into(),
            PeerEndpoint {
                peer_did: peer.into(),
                direct_url: url,
                name: None,
            },
        );
        let host = self.daemon.sense_host().unwrap();
        let (_, token) = ensure_sense_token(&self.root, "a2a").unwrap();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        };
        let sense = A2ASense::start(
            cfg,
            &token,
            me,
            Arc::new(MemorySeenLedger::default()),
            None,
            Arc::new(connector),
            Arc::new(NullSink),
        )
        .unwrap();
        assert!(sense.client().wait_connected(WAIT));
        sense
    }

    /// Runs a turn in `session`, at `trust`, whose model calls `send_message` with `call`.
    fn call(&self, session: &str, trust: Trust, call: Value) -> Outcome {
        let mut req = TurnRequest::new(session, &format!("/tool send_message {call}"));
        req.trust = trust;
        req.inbound_key = Some(format!(
            "turn-{}",
            self.turns.fetch_add(1, Ordering::SeqCst)
        ));
        let report = self
            .daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        assert_eq!(report.status, "completed", "{}", report.text);
        // The model's echo of the result is clipped; the history holds all of it.
        let mut results = Vec::new();
        tool_results(&self.history_file(session), &mut results);
        results.pop().expect("the turn called send_message")
    }

    fn send(&self, session: &str, call: Value) -> Outcome {
        self.call(session, Trust::Family, call)
    }

    fn history_file(&self, session: &str) -> Value {
        let path = self
            .root
            .join("state")
            .join("sessions")
            .join(format!("{session}.history.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Loses `session`'s history, so the model's next call there gets the same call id.
    fn forget(&self, session: &str) {
        let path = self
            .root
            .join("state")
            .join("sessions")
            .join(format!("{session}.history.json"));
        std::fs::remove_file(path).unwrap();
        ouro_arc::ArcStore::open_bundle(&self.root)
            .unwrap()
            .delete_session_history_blob(session)
            .unwrap();
        // The same message is worked on again.
        rusqlite::Connection::open(ouro_arc::bundle_db_path(&self.root))
            .unwrap()
            .execute(
                "UPDATE turn_attempts SET status = 'pending', attempts = 0",
                [],
            )
            .unwrap();
        self.turns.fetch_sub(1, Ordering::SeqCst);
    }

    /// The agent's messages in `conversation` that record a proactive send.
    fn records(&self, conversation: &str) -> Vec<String> {
        let conversation = self
            .daemon
            .read_conversation(&format!("imessage:{conversation}"))
            .unwrap();
        conversation["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .map(|m| m["text"].as_str().unwrap().to_string())
            .filter(|t| t.starts_with("[you sent this "))
            .collect()
    }

    fn sent(&self) -> Vec<OutboundParams> {
        self.phone.sent.lock().unwrap().clone()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(plugin) = self.plugin.take() {
            plugin.shutdown();
        }
    }
}

#[test]
fn a_local_reaction_only_refusal_is_recalled_after_reconnecting_with_support() {
    use ouro_core::{ToolCall, ToolExecutor};
    let mut w = World::build(Arc::new(ouro_core::SystemClock), false);
    let host = w.daemon.sense_host().unwrap();
    let tools = ouro_daemon::DaemonTools::new(w.root.clone(), w.daemon.clock())
        .with_sense_host(Arc::new(Mutex::new(Some(host.clone()))))
        .with_store(Arc::new(w.daemon.arc_store().unwrap()));
    let mut ctx = ouro_mind::testing::tool_context();
    ctx.action_key = Some("same-refusal".into());
    let call = ToolCall {
        id: "react".into(),
        name: "send_message".into(),
        input: json!({"sense":"imessage","conversation_id":CHAT,"react":"heart","react_to":"photo"}),
    };
    let first = tools.execute(&call, &ctx);
    assert!(
        first.is_error && first.content.contains("does not support reactions"),
        "{}",
        first.content
    );
    w.plugin.take().unwrap().shutdown();
    let (_, token) = ensure_sense_token(&w.root, "imessage").unwrap();
    w.plugin = Some(connect(&host, &token, w.phone.clone(), true));
    let again = tools.execute(&call, &ctx);
    assert!(
        again.is_error && again.content.contains("does not support reactions"),
        "{}",
        again.content
    );
    assert!(w.phone.reactions.lock().unwrap().is_empty());
    assert!(w.phone.sent.lock().unwrap().is_empty());
}

fn tool_results(v: &Value, out: &mut Vec<Outcome>) {
    match v {
        Value::Object(m) => {
            if m.get("type").and_then(Value::as_str) == Some("tool_result") {
                out.push(Outcome {
                    error: m.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    text: m["content"].as_str().unwrap_or_default().to_string(),
                });
            }
            m.values().for_each(|x| tool_results(x, out));
        }
        Value::Array(items) => items.iter().for_each(|x| tool_results(x, out)),
        _ => {}
    }
}

#[test]
fn a2a_send_message_puts_the_picture_in_the_peers_turn_or_reports_text_only() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use ouro_mind::testing::ScriptedModel;

    for takes_files in [true, false] {
        let [a, b] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
        let receiver = Arc::new(ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use(
                    "quiet",
                    "rest",
                    json!({"reason":"read"}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        })));
        let bob = World::with_peer(
            Arc::new(ouro_core::SystemClock),
            receiver.clone(),
            Some(&a.did),
        );
        let alice = World::with_peer(
            Arc::new(ouro_core::SystemClock),
            Arc::new(SyntheticModel),
            Some(&b.did),
        );
        let listener = bob.a2a(b.clone(), &a.did, None, takes_files);
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let sender = alice.a2a(a, &b.did, Some(url), true);
        let pixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let path = write(&alice.root, "pixel.png", &STANDARD.decode(pixel).unwrap());
        let call = json!({
            "sense": "a2a", "conversation_id": b.did, "text": "Look at this pixel.",
            "attachments": [{"path": path}],
            "react": "heart", "react_to": "photo",
        });
        let receipt = alice.send("owner", call).receipt();
        assert_eq!(receipt["reacted"], false);
        assert!(
            receipt["reaction_error"]
                .as_str()
                .unwrap()
                .contains("does not support reactions")
        );
        assert!(bob.daemon.sense_host().unwrap().wait_idle(WAIT));
        let calls = receiver.requests();
        let blocks = &calls[0].messages.last().unwrap().content;
        assert!(blocks.iter().any(
            |b| matches!(b, ContentBlock::Text { text, .. } if text.contains("Look at this pixel."))
        ));
        let images: Vec<_> = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Media { handle, .. } => Some(handle.as_str()),
                _ => None,
            })
            .collect();
        let history = alice
            .daemon
            .read_conversation(&format!("a2a:{}", b.did))
            .unwrap()
            .to_string();
        assert!(history.contains("Look at this pixel."));
        if takes_files {
            assert_eq!(images, [format!("data:image/png;base64,{pixel}")]);
            assert_eq!(receipt["attachments"][0]["name"], "pixel.png");
            assert!(history.contains("[sent attachment: pixel.png]"));
        } else {
            assert!(images.is_empty());
            assert_eq!(receipt["attachments"], json!([]));
            assert!(
                receipt["attachment_error"]
                    .as_str()
                    .unwrap()
                    .contains("text")
            );
            assert!(!history.contains("[sent attachment:"));
        }
        sender.stop();
        listener.stop();
    }
}

#[test]
fn one_turn_answers_one_chat_and_reacts_twice_in_another() {
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use ouro_mind::testing::ScriptedModel;
    let w = World::new();
    let req = ask("question", "Where is dinner?");
    let model = ScriptedModel::new(Box::new(|_, step| {
        if step == 0 {
            let text = ModelEvent::Block(ContentBlock::tool_use(
                "answer",
                "send_message",
                json!({"sense":"imessage","conversation_id":CHAT,"text":"At the club.","in_reply_to":"question"}),
            ));
            let reaction = |id: &str, name: &str| {
                ModelEvent::Block(ContentBlock::tool_use(
                    id,
                    "send_message",
                    json!({"sense":"imessage","conversation_id":"other-chat","react":name,"react_to":id}),
                ))
            };
            return Ok(vec![
                text,
                reaction("photo", "heart"),
                reaction("map", "thumbs_up"),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        Ok(vec![
            ModelEvent::TextDelta("NO_REPLY".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let report = w.daemon.run_turn(&req, &model).unwrap();
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (&*sent[0].conversation_id, &*sent[0].text),
        (CHAT, "At the club.")
    );
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("question"));
    let taps = w.phone.reactions.lock().unwrap();
    let got: Vec<_> = taps
        .iter()
        .map(|tap| (&*tap.conversation_id, &*tap.target_external_id, &*tap.name))
        .collect();
    assert_eq!(
        got,
        [
            ("other-chat", "photo", "heart"),
            ("other-chat", "map", "thumbs_up")
        ]
    );
    assert_ne!(taps[0].idempotency_key, taps[1].idempotency_key);
    assert_eq!(model.call_count(), 2);
    println!(
        "two chats: {got:?}; one text: {}; result: {}",
        sent[0].text, report.text
    );
}

#[test]
fn two_tapbacks_in_one_turn_leave_the_answer_for_the_person() {
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use ouro_mind::{prompt::turn_context_of, testing::ScriptedModel};
    let w = World::new();
    let req = ask("photo", "Where is dinner?");
    let model = ScriptedModel::new(Box::new(|request, step| {
        if step == 0 {
            let tool = request
                .tools
                .iter()
                .find(|tool| tool.name == "send_message")
                .unwrap();
            let fields = &tool.input_schema["properties"];
            assert!(fields["react"].is_object() && fields["react_to"].is_object());
            let context = request
                .messages
                .iter()
                .rev()
                .find_map(turn_context_of)
                .unwrap();
            let id = context
                .lines()
                .find_map(|l| l.strip_prefix("message_id: "))
                .unwrap();
            let heart = |target: &str| {
                ModelEvent::Block(ContentBlock::tool_use(
                    target,
                    "send_message",
                    json!({
                        "sense":"imessage", "conversation_id":CHAT, "react":"heart", "react_to":target
                    }),
                ))
            };
            return Ok(vec![
                heart(id),
                heart("map"),
                ModelEvent::Stop(StopReason::ToolUse),
            ]);
        }
        Ok(vec![
            ModelEvent::TextDelta("At the club.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let report = w.daemon.run_turn(&req, &model).unwrap();
    let taps = w.phone.reactions.lock().unwrap();
    let targets: Vec<_> = taps
        .iter()
        .map(|r| (&*r.conversation_id, &*r.target_external_id, &*r.name))
        .collect();
    println!(
        "Tapbacks received: {targets:?}; final answer: {}",
        report.text
    );
    assert_eq!(targets, [(CHAT, "photo", "heart"), (CHAT, "map", "heart")]);
    assert_ne!(taps[0].idempotency_key, taps[1].idempotency_key);
    assert!(w.sent().is_empty() && report.delivered.is_empty());
    assert_eq!(model.call_count(), 2);
    assert_eq!(report.text, "At the club.");
}

#[test]
fn a_tapback_is_not_an_answer_or_an_unconfirmed_text() {
    let w = World::new();
    let tap =
        json!({"sense":"imessage", "conversation_id":CHAT, "react":"heart", "react_to":"time"});
    let refused =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","react":"heart"});
    let result = rest_after(&w, "time", "When is dinner?", vec![tap, refused]);
    assert!(
        result.contains("still owed") && result.contains("When is dinner?"),
        "{result}"
    );
    assert_eq!(w.phone.reactions.lock().unwrap().len(), 1);
    assert!(w.sent().is_empty());
}

#[test]
fn retrying_a_tapback_never_toggles_it_or_repeats_the_text() {
    use ouro_core::{ManualClock, ToolCall, ToolExecutor};
    let w = World::new();
    let tools = ouro_daemon::DaemonTools::new(w.root.clone(), Arc::new(ManualClock::new(1_000)))
        .with_sense_host(Arc::new(Mutex::new(w.daemon.sense_host())));
    let mut ctx = ouro_mind::testing::tool_context();
    ctx.trust = Trust::Friend;
    let send = |input: &Value| {
        let call = ToolCall {
            id: "same-id".into(),
            name: "send_message".into(),
            input: input.clone(),
        };
        let out = tools.execute(&call, &ctx);
        println!("send_message: {}", out.content);
        Outcome {
            text: out.content,
            error: out.is_error,
        }
    };
    let mut tap = json!({"sense":"imessage", "conversation_id":format!("imessage:{CHAT}"),
                         "react":"heart", "react_to":"photo", "text":"At seven.", "in_reply_to":"time"});
    let first = send(&tap).receipt();
    assert_eq!(first["reacted"], true);
    assert_eq!(first["delivered"], true);
    let again = send(&tap).receipt();
    assert_eq!(again["reacted"], true);
    assert_eq!(again["message_id"], first["message_id"]);
    assert_eq!(again["replayed"], true);
    tap["text"] = json!(" ");
    tap["react_to"] = json!("map");
    let only = send(&tap).receipt();
    assert_eq!(only["reacted"], true);
    assert_eq!(only["react_to"], "map");
    assert_eq!(only["react"], "heart");
    assert!(only.get("delivered").is_none() && only.get("message_id").is_none());
    assert_eq!(send(&tap).receipt()["reacted"], true);
    w.phone.lose_reaction.store(true, Ordering::SeqCst);
    tap["react"] = json!("laugh");
    for _ in 0..2 {
        assert!(send(&tap).refusal().contains("unconfirmed"));
    }
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].in_reply_to.as_deref(), Some("time"));
    assert_eq!(sent[0].text, "At seven.");
    let records = w.records(CHAT);
    assert_eq!(records.len(), 1);
    assert!(records[0].ends_with("] At seven."), "{records:?}");
    let taps = w.phone.reactions.lock().unwrap();
    let landed: Vec<_> = taps
        .iter()
        .map(|r| (&*r.target_external_id, &*r.name))
        .collect();
    println!(
        "After retries: {} text, tapback attempts: {landed:?}",
        sent.len()
    );
    assert_eq!(
        landed,
        [("photo", "heart"), ("map", "heart"), ("map", "laugh")]
    );
}

#[test]
fn interrupted_tapbacks_recover_only_the_confirmed_parts_without_resending() {
    use ouro_core::{ContentBlock, Message, ModelEvent, StopReason, ToolCall, ToolExecutor};
    use ouro_mind::testing::ScriptedModel;
    let ends = [
        "on",
        "lost",
        "refused",
        "text_lost",
        "text_refused",
        "missing_text",
    ];
    for (with_text, end) in ends.iter().flat_map(|end| [(false, *end), (true, *end)]) {
        let (lost, refused) = (end == "lost", end == "refused");
        let text_lost = end == "text_lost";
        let text_refused = end == "text_refused";
        let missing_text = end == "missing_text";
        let text_failed = text_lost || text_refused || missing_text;
        if text_failed && !with_text {
            continue;
        }
        let mut w = World::build(Arc::new(ouro_core::SystemClock), !refused);
        w.phone.lose_reaction.store(lost, Ordering::SeqCst);
        w.phone.lose_receipt.store(text_lost, Ordering::SeqCst);
        w.phone.refuse_text.store(text_refused, Ordering::SeqCst);
        let mut req = TurnRequest::new("trip", "Acknowledge the photo.");
        req.inbound_key = Some("arrival".into());
        req.trust = Trust::Family;
        let mut input =
            json!({"sense":"imessage","conversation_id":CHAT,"react_to":"photo","react":"heart"});
        if with_text {
            input["text"] = json!("See you there.");
        }
        if text_lost {
            let photo = write(&w.root, "desk/photo.png", PNG);
            input["attachments"] = json!([{"path":photo}]);
        }
        // The step made it to disk. The host ran the call but its result never reached the step.
        let saved = json!([
            Message::user_text(&req.message).with_id("turn:arrival"),
            Message::assistant(vec![ContentBlock::tool_use(
                "call_0",
                "send_message",
                input.clone()
            )])
            .with_id("step_1"),
        ]);
        let store = w.daemon.arc_store().unwrap();
        store
            .put_session_history_blob_cas_if_no_active_approval(&req.session, &saved.to_string(), 0)
            .unwrap();
        let tools = ouro_daemon::DaemonTools::new(w.root.clone(), w.daemon.clock())
            .with_sense_host(Arc::new(Mutex::new(w.daemon.sense_host())))
            .with_store(Arc::new(store));
        let mut ctx = ouro_mind::testing::tool_context();
        ctx.session_id = req.session.clone();
        ctx.action_key = Some("original-action".into());
        let call = ToolCall {
            id: "call_0".into(),
            name: "send_message".into(),
            input,
        };
        let out = tools.execute(&call, &ctx);
        assert_eq!(
            out.is_error,
            text_lost || text_refused || end == "lost" && !with_text || refused && !with_text,
            "{}",
            out.content
        );
        if missing_text {
            let key = w.phone.sent.lock().unwrap()[0].idempotency_key.clone();
            let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(&w.root)).unwrap();
            db.execute(
                "DELETE FROM side_effect_journal WHERE idempotency_key = ?1",
                [key],
            )
            .unwrap();
        }
        if end == "on" && with_text {
            w.plugin.take().unwrap().shutdown();
            let host = w.daemon.sense_host().unwrap();
            let until = std::time::Instant::now() + WAIT;
            while host.is_connected("imessage") {
                assert!(
                    std::time::Instant::now() < until,
                    "the sense never disconnected"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let retry = tools.execute(&call, &ctx);
            assert!(!retry.is_error, "{}", retry.content);
            let receipt: Value = serde_json::from_str(&retry.content).unwrap();
            assert_eq!(receipt["delivered"], true, "{receipt}");
            assert_eq!(receipt["reacted"], true, "{receipt}");
        }
        if text_failed {
            let receipt: Value = serde_json::from_str(&out.content).unwrap();
            assert_eq!(receipt["reacted"], true, "{receipt}");
            if !missing_text {
                assert!(receipt["text_error"].is_string(), "{receipt}");
            }
            let retry = tools.execute(&call, &ctx);
            assert!(retry.is_error, "{}", retry.content);
            assert_eq!(
                serde_json::from_str::<Value>(&retry.content).unwrap()["reacted"],
                true
            );
        }
        // Days later, a lost one is still unknown.
        let model = ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ModelEvent::TextDelta("Noted.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        }));
        let report = w.daemon.run_turn(&req, &model).unwrap();
        let seen = model.requests();
        let (result, error) = seen[0]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } if tool_use_id == "call_0" => Some((content, *is_error)),
                _ => None,
            })
            .expect("missing resumed result");
        println!("Resumed (text={with_text}, {end}): {result}");
        assert_eq!(error, text_failed || (lost || refused) && !with_text);
        if lost && !with_text {
            assert!(result.contains("unconfirmed") && result.contains("check"));
        } else {
            let receipt: Value = serde_json::from_str(result).unwrap();
            assert_eq!(receipt["reacted"], end == "on" || text_failed);
            assert_eq!(receipt["react_to"], "photo");
            assert_eq!(receipt["react"], "heart");
            assert_eq!(receipt["replayed"], true);
            assert_eq!(receipt["delivered"] == true, with_text && !text_failed);
            if text_failed {
                assert!(
                    receipt["text_error"]
                        .as_str()
                        .unwrap()
                        .contains("Check the chat"),
                    "{receipt}"
                );
            }
            if text_refused {
                assert!(
                    receipt["text_error"].as_str().unwrap().contains("refused"),
                    "{receipt}"
                );
            }
            let why = receipt["reaction_error"].as_str().unwrap_or("none");
            let said = match end {
                "lost" => "unconfirmed",
                "refused" => "does not support reactions",
                _ => "none",
            };
            assert!(why.contains(said), "{why}");
        }
        assert_eq!(
            report.delivered.len(),
            usize::from(with_text && !text_failed)
        );
        assert_eq!(w.sent().len(), usize::from(with_text));
        assert_eq!(
            w.phone.reactions.lock().unwrap().len(),
            usize::from(!refused)
        );
    }
}

#[test]
fn a_text_repeat_warning_does_not_stop_its_independent_reaction() {
    let w = World::new();
    assert_eq!(
        w.send(
            "before",
            json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven."})
        )
        .receipt()["delivered"],
        true
    );
    let out = w.send("after", json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","react":"heart","react_to":"photo"}));
    let receipt: Value = serde_json::from_str(out.refusal()).unwrap();
    assert_eq!(receipt["reacted"], true, "{receipt}");
    assert_eq!(receipt["delivered"], false, "{receipt}");
    assert!(
        receipt["text_error"]
            .as_str()
            .unwrap()
            .contains("not sent yet"),
        "{receipt}"
    );
    assert_eq!(w.sent().len(), 1);
    assert_eq!(w.phone.reactions.lock().unwrap().len(), 1);
}

#[test]
fn an_unsettled_text_repeat_does_not_stop_its_independent_reaction() {
    let w = World::new();
    w.phone.lose_receipt.store(true, Ordering::SeqCst);
    assert!(
        w.send(
            "before",
            json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven."})
        )
        .error
    );
    let out = w.send("after", json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","react":"heart","react_to":"photo"}));
    let receipt: Value = serde_json::from_str(out.refusal()).unwrap();
    assert_eq!(receipt["reacted"], true, "{receipt}");
    assert_eq!(receipt["delivered"], false, "{receipt}");
    assert!(receipt["text_error"].is_string(), "{receipt}");
    assert_eq!(w.sent().len(), 1);
    assert_eq!(w.phone.reactions.lock().unwrap().len(), 1);
}

#[test]
fn a_tapback_needs_friend_trust_and_a_named_message_before_anything_goes_out() {
    let w = World::new();
    let mut call = json!({"sense":"imessage","conversation_id":CHAT,"react":"heart","react_to":42});
    assert!(w.call("guest", Trust::Acquaintance, call.clone()).error);
    call["text"] = json!("Not yet.");
    for (name, target) in [
        (json!("heart"), json!(" ")),
        (Value::Null, json!("photo")),
        (json!("heart"), json!({})),
        (json!("x".repeat(65)), json!("photo")),
    ] {
        call["react"] = name;
        call["react_to"] = target;
        assert!(w.send("desk", call.clone()).refusal().contains("react"));
    }
    assert!(w.sent().is_empty() && w.phone.reactions.lock().unwrap().is_empty());
    call["react"] = json!(" ");
    call["react_to"] = json!("");
    assert_eq!(w.send("desk", call.clone()).receipt()["delivered"], true);
    call["text"] = Value::Null;
    call["react"] = json!(" heart ");
    call["react_to"] = json!(42);
    let tap = w.call("friend", Trust::Friend, call).receipt();
    assert_eq!(tap["react_to"], "42");
    assert_eq!(w.phone.reactions.lock().unwrap()[0].name, "heart");
    assert_eq!(w.sent().len(), 1);
}

#[test]
fn a_family_turn_sends_a_photo_with_its_caption() {
    let w = World::with_clock(Arc::new(ouro_core::ManualClock::new(1_000)));
    let photo = write(&w.root, "inbox/delivery.png", PNG);
    let receipt = w
        .send(
            "owner",
            json!({
                "sense": "imessage",
                "conversation_id": CHAT,
                "text": "Your package came",
                "attachments": [{"as_seen": "A box on the porch.", "path": photo}],
            }),
        )
        .receipt();
    assert_eq!(receipt["delivered"], true);
    assert_eq!(receipt["message_id"], "imsg-1");
    // What the agent saw is for itself.
    assert!(!format!("{receipt} {:?}", w.sent()).contains("porch"));
    let files = receipt["attachments"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], "delivery.png");
    assert_eq!(files[0]["mime"], "image/png");
    assert_eq!(files[0]["bytes"], PNG.len());
    assert_eq!(files[0]["sha256"].as_str().unwrap().len(), 64);

    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "Your package came");
    let staged = PathBuf::from(sent[0].attachments[0].path.clone().unwrap());
    assert!(staged.starts_with(w.root.join("state").join("media").join("outbound")));
    assert_eq!(std::fs::read(&staged).unwrap(), PNG);

    assert_eq!(
        w.records(CHAT),
        vec![
            "[you sent this to this chat via send_message from owner at 1970-01-01T00:00:01Z] \
             [sent attachment: delivery.png]\nYour package came"
        ]
    );
}

#[test]
fn a_photo_can_go_alone_under_its_own_name() {
    let w = World::with_clock(Arc::new(ouro_core::ManualClock::new(1_000)));
    let photo = write(&w.root, "IMG_0042", PNG);
    let receipt = w
        .send(
            "owner",
            json!({
                "sense": "imessage",
                "conversation_id": CHAT,
                "attachments": [{"path": photo, "name": "porch.png"}, photo.to_string_lossy()],
            }),
        )
        .receipt();
    let names: Vec<&str> = receipt["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["porch.png", "IMG_0042.png"]);
    assert_eq!(w.sent()[0].text, "");
    assert_eq!(
        w.records(CHAT),
        vec![
            "[you sent this to this chat via send_message from owner at 1970-01-01T00:00:01Z] \
             [sent attachment: porch.png]\n[sent attachment: IMG_0042.png]"
        ]
    );
}

#[test]
fn a_friend_turn_cannot_attach_files() {
    let w = World::new();
    let photo = write(&w.root, "inbox/delivery.png", PNG);
    let outcome = w.call(
        "friend",
        Trust::Friend,
        json!({"sense": "imessage", "conversation_id": CHAT, "text": "hi", "attachments": [photo]}),
    );
    assert_eq!(
        outcome.refusal(),
        "`send_message` attachments read files on this machine, which needs Family trust; \
         effective trust is Friend. Send the text alone."
    );
    assert!(w.sent().is_empty());
}

#[test]
fn a_file_anywhere_on_the_machine_can_be_attached() {
    let elsewhere = tempfile::tempdir().unwrap();
    let photo = write(elsewhere.path(), "Downloads/label.png", PNG);
    let call = json!({"sense": "imessage", "conversation_id": CHAT, "attachments": [photo]});
    let w = World::new();
    assert_eq!(w.send("owner", call).receipt()["delivered"], true);
}

#[test]
fn a_message_takes_as_many_files_as_it_is_given() {
    let w = World::new();
    let photos: Vec<_> = (0..12)
        .map(|n| write(&w.root, &format!("{n}.png"), PNG))
        .collect();
    let call = json!({"sense": "imessage", "conversation_id": CHAT, "attachments": photos});
    let receipt = w.send("owner", call).receipt();
    assert_eq!(receipt["attachments"].as_array().unwrap().len(), 12);
}

#[test]
fn bad_calls_say_what_to_change() {
    let w = World::new();
    let photo = write(&w.root, "p.png", PNG);
    let cases = [
        (
            json!({"sense": "imessage", "conversation_id": CHAT}),
            "Give `text`, `attachments`, or `react` with `react_to`.".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "text": 7}),
            "`text` must be a string".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": photo}),
            "`attachments` must be a list of files, like [{\"as_seen\": \"One face is cut off: why?\", \"path\": \"/full/path/photo.jpg\"}]"
                .to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": [{"name": "x.png"}]}),
            "attachment 1 needs a `path` (absolute path string)".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": [{"path": photo, "name": 3}]}),
            "attachment `name` must be a string".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": ["p.png"]}),
            "can't attach `p.png`: the path is not absolute; give the file's full path".to_string(),
        ),
    ];
    for (n, (call, want)) in cases.into_iter().enumerate() {
        let outcome = w.send(&format!("bad-{n}"), call);
        assert_eq!(outcome.refusal(), want);
    }
    assert!(w.sent().is_empty());
}

#[test]
fn a_retried_call_sends_once_but_a_changed_file_sends_again() {
    let w = World::new();
    let photo = write(&w.root, "chart.png", PNG);
    let call = json!({"sense": "imessage", "conversation_id": CHAT, "text": "chart", "attachments": [photo]});

    let first = w.send("retry", call.clone()).receipt();
    w.forget("retry");
    let again = w.send("retry", call.clone()).receipt();
    assert_eq!(again["message_id"], first["message_id"]);
    assert_eq!(again["replayed"], true);
    assert_eq!(w.sent().len(), 1);

    // Same call id, same caption, different picture: a different message.
    std::fs::write(&photo, [PNG, b"-redrawn"].concat()).unwrap();
    w.forget("retry");
    let changed = w.send("retry", call).receipt();
    assert_ne!(changed["message_id"], first["message_id"]);
    assert_ne!(
        changed["attachments"][0]["sha256"],
        first["attachments"][0]["sha256"]
    );
    assert_eq!(w.sent().len(), 2);
}

#[test]
fn a_second_identical_file_call_after_resume_cannot_borrow_the_first_receipt() {
    use ouro_core::{CancelToken, ContentBlock, ModelError, ModelEvent, StopReason};
    use ouro_mind::testing::ScriptedModel;
    let w = World::new();
    let file = write(&w.root, "map.txt", b"Meet here");
    let mut req = TurnRequest::new("trip", "Share the map.");
    req.trust = Trust::Family;
    req.inbound_key = Some("trip-turn".into());
    let model = |interrupt: bool| {
        let input = json!({"sense":"imessage", "conversation_id":CHAT, "attachments":[file]});
        ScriptedModel::new(Box::new(move |_, step| {
            if step == 0 {
                return Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use(
                        "share",
                        "send_message",
                        input.clone(),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]);
            }
            if interrupt {
                return Err(ModelError::Unavailable("interrupted".into()));
            }
            Ok(vec![
                ModelEvent::TextDelta("Noted.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        }))
    };
    let run = |interrupted| {
        w.daemon
            .run_turn_unjournaled(&req, &model(interrupted), CancelToken::new())
    };
    assert!(run(true).is_err());
    assert_eq!(w.sent().len(), 1);
    let report = run(false).unwrap();
    let posts = w.sent();
    assert_eq!(posts.len(), 2);
    assert_ne!(posts[0].idempotency_key, posts[1].idempotency_key);
    assert_eq!(
        report
            .delivered
            .iter()
            .map(|d| d.message_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("imsg-1"), Some("imsg-2")]
    );
}

#[test]
fn a_message_answers_one_message_inline_only_when_the_agent_names_it() {
    let w = World::new();
    let call = |text: &str, extra: Value| {
        let mut call = json!({"sense": "imessage", "conversation_id": CHAT, "text": text});
        for (key, value) in extra.as_object().unwrap() {
            call[key] = value.clone();
        }
        call
    };
    w.send("owner", call("On it.", json!({}))).receipt();
    w.send(
        "owner",
        call("Yes, Friday.", json!({"in_reply_to": " msg-5 "})),
    )
    .receipt();
    // The same words answering another message are another message, not a retry.
    w.forget("owner");
    w.send(
        "owner",
        call("Yes, Friday.", json!({"in_reply_to": "msg-6"})),
    )
    .receipt();
    // Some models fill every field, so a blank one names no message.
    w.forget("owner");
    w.send("owner", call("See you there.", json!({"in_reply_to": " "})))
        .receipt();
    let targets: Vec<Option<String>> = w.sent().into_iter().map(|p| p.in_reply_to).collect();
    assert_eq!(
        targets,
        [None, Some("msg-5".into()), Some("msg-6".into()), None]
    );

    let refusal = w.send("owner", call("hm", json!({"in_reply_to": 7})));
    assert!(
        refusal
            .refusal()
            .contains("`in_reply_to` must be a message id"),
        "{}",
        refusal.refusal()
    );
}

fn ask(id: &str, question: &str) -> TurnRequest {
    use ouro_sense_host::runner::ReplyTo;

    let mut req = TurnRequest::new(&format!("imessage:{CHAT}"), question);
    req.transport = Some("imessage".into());
    req.sender_name = Some("Sam".into());
    req.inbound_key = Some(id.into());
    req.reply_to = Some(ReplyTo {
        sense: "imessage".into(),
        conversation_id: CHAT.into(),
        message_id: Some(id.into()),
        in_reply_to: None,
    });
    req
}

/// Ask a question, make the scripted sends through the in-memory phone, then rest.
fn rest_after(w: &World, id: &str, question: &str, sends: Vec<Value>) -> String {
    rest_in(w, ask(id, question), sends)
}

fn rest_in(w: &World, req: TurnRequest, sends: Vec<Value>) -> String {
    use ouro_core::{ContentBlock, ModelEvent, StopReason};
    use ouro_mind::prompt::turn_context_of;
    use ouro_mind::testing::ScriptedModel;

    let steps = sends.len() + 1;
    let model = ScriptedModel::new(Box::new(move |_, step| {
        let call = match sends.get(step) {
            Some(input) => {
                ContentBlock::tool_use(format!("send-{step}"), "send_message", input.clone())
            }
            None => ContentBlock::tool_use("quiet", "rest", json!({"reason":"listening"})),
        };
        Ok(vec![
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let report = w.daemon.run_turn(&req, &model).unwrap();
    assert_eq!(model.call_count(), steps);
    assert!(report.rest.is_some() && ouro_core::is_silent_reply(&report.text));
    let opening = model.requests();
    let context = opening[0]
        .messages
        .iter()
        .rev()
        .find_map(turn_context_of)
        .unwrap();
    assert!(context.contains("still owed"), "{context}");
    rest_result(&w.daemon, &req.session, req.inbound_key.as_deref().unwrap())
}

fn rest_result(daemon: &Daemon, session: &str, id: &str) -> String {
    use ouro_core::ContentBlock;
    let store = daemon.arc_store().unwrap();
    let saved = store.session_history_blob(session).unwrap().unwrap();
    let history: Vec<ouro_core::Message> = serde_json::from_str(&saved).unwrap();
    let ContentBlock::ToolResult {
        content,
        is_error: false,
        ..
    } = &history.last().unwrap().content[0]
    else {
        panic!("expected the result of rest")
    };
    let receipt = store
        .get_side_effect(&format!("rest:{id}"))
        .unwrap()
        .unwrap()
        .receipt
        .unwrap();
    assert_eq!(receipt["result"], content.as_str());
    assert_eq!(
        receipt.get("owed").is_some(),
        content.contains("still owed"),
        "{receipt}"
    );
    if let Some(owed) = receipt.get("owed") {
        let owed = owed.as_str().unwrap();
        assert!(
            owed.starts_with("still owed") && content.contains(owed),
            "{receipt}"
        );
    }
    println!("{id}: {content}");
    content.clone()
}

#[test]
fn rest_after_an_interruption_remembers_the_inline_reply_without_sending_again() {
    use ouro_core::{CancelToken, ContentBlock, ModelError, ModelEvent, StopReason};
    use ouro_mind::testing::ScriptedModel;
    let w = World::new();
    rest_after(&w, "time", "When is dinner?", vec![]);
    let req = ask("place", "Where is dinner?");
    let interrupted = ScriptedModel::new(Box::new(|_, step| {
        if step != 0 {
            return Err(ModelError::Unavailable("interrupted".into()));
        }
        let send = json!({"sense":"imessage","conversation_id":CHAT,"text":"At the club.","in_reply_to":"place"});
        Ok(vec![
            ModelEvent::Block(ContentBlock::tool_use("sent", "send_message", send)),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let error = w
        .daemon
        .run_turn_unjournaled(&req, &interrupted, CancelToken::new())
        .unwrap_err();
    assert!(error.to_string().contains("interrupted"), "{error}");
    assert_eq!(w.sent()[0].in_reply_to.as_deref(), Some("place"));
    // Another turn spoke in between. Its send cannot have answered for this one.
    let other = json!({"sense":"imessage","conversation_id":CHAT,"text":"Yes."});
    rest_after(&w, "other", "Can I call?", vec![other]);
    let result = rest_after(&w, "place", &req.message, vec![]);
    assert_eq!(w.sent().len(), 2);
    assert!(
        result.contains("still owed (1)") && result.contains("When") && !result.contains("Where"),
        "{result}"
    );
}

#[test]
fn rest_after_a_reused_call_id_keeps_only_the_actual_send_receipt() {
    use ouro_core::{ContentBlock, Message};
    let w = World::new();
    let req = ask("time", "When is dinner?");
    let mut opening = Message::user_text(&req.message);
    opening.id = Some("turn:time".into());
    let input = json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven."});
    let receipt = json!({"delivered":true,"sense":"imessage","conversation_id":CHAT});
    let saved = json!([
        opening,
        Message::assistant(vec![ContentBlock::tool_use(
            "call_0",
            "send_message",
            input
        )]),
        Message::user(vec![ContentBlock::tool_result(
            "call_0",
            receipt.to_string(),
            false
        )]),
        Message::assistant(vec![ContentBlock::tool_use(
            "call_0",
            "sense_status",
            json!({})
        )]),
        Message::user(vec![ContentBlock::tool_result("call_0", "{}", false)])
    ]);
    w.daemon
        .arc_store()
        .unwrap()
        .put_session_history_blob_cas_if_no_active_approval(&req.session, &saved.to_string(), 0)
        .unwrap();
    let result = rest_after(&w, "time", &req.message, vec![]);
    assert!(
        result.contains("If it answered") && !result.contains("unconfirmed"),
        "{result}"
    );
}

#[test]
fn rest_after_a_handoff_or_an_unscoped_replay_has_no_confirmed_answer() {
    use ouro_core::{ContentBlock, Message};
    for receipt in [
        json!({"handed":true,"sense":"imessage","conversation_id":CHAT}),
        json!({"delivered":true,"sense":"imessage","conversation_id":CHAT,"replayed":true}),
    ] {
        let w = World::new();
        let req = ask("time", "When is dinner?");
        let mut opening = ouro_mind::prompt::attach_turn_context(
            &Message::user_text(&req.message),
            "sender: Sam\nmessage_id: time",
        );
        opening.id = Some("turn:time".into());
        let input = json!({"sense":"imessage","conversation_id":CHAT,"in_reply_to":"time","text":"At seven."});
        let saved = json!([
            opening,
            Message::assistant(vec![ContentBlock::tool_use("send", "send_message", input)]),
            Message::user(vec![ContentBlock::tool_result(
                "send",
                receipt.to_string(),
                false
            )])
        ]);
        w.daemon
            .arc_store()
            .unwrap()
            .put_session_history_blob_cas_if_no_active_approval(&req.session, &saved.to_string(), 0)
            .unwrap();
        let result = rest_after(&w, "time", &req.message, vec![]);
        assert!(
            result.contains("unconfirmed") && result.contains("When"),
            "{result}"
        );
        assert!(
            !result.contains("You sent") && w.sent().is_empty(),
            "{result}"
        );
    }
}

#[test]
fn rest_after_approval_remembers_the_group_and_the_question_answered_before_the_pause() {
    use ouro_core::policy::ApprovalAnswer;
    use ouro_core::{
        ContentBlock, Effect, ModelEvent, StopReason, ToolCall, ToolContext, ToolDescriptor,
        ToolExecutor, ToolOutcome,
    };
    use ouro_mind::testing::ScriptedModel;
    use ouro_sense_host::identity::{GroupChat, Participant};
    struct Reserve;
    impl ToolExecutor for Reserve {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("reserve", "Reserve a seat", json!({"type":"object"}))
                    .with_effect(Effect::Consequential, true)
                    .in_chat(),
            ]
        }
        fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            assert!(ctx.approved);
            ToolOutcome::ok("reserved")
        }
    }
    let w = World::new();
    let group = |id, text| {
        let mut req = ask(id, text);
        req.group = Some(GroupChat {
            name: Some("Dinner".into()),
            participants: vec![Participant {
                saved: None,
                handle: "Pat".into(),
                friend: None,
            }],
        });
        req
    };
    rest_in(&w, group("time", "Companion, When is dinner?"), vec![]);
    rest_in(&w, group("guest", "Pat, are you joining?"), vec![]);
    let daemon = Daemon::open(&w.root)
        .unwrap()
        .with_extra_tools(Arc::new(Reserve));
    daemon.attach_sense_host(w.daemon.sense_host().unwrap());
    let mut req = group("place", "Companion, Where is dinner?");
    let model = ScriptedModel::new(Box::new(|_, step| {
        let call = match step {
            0 => ContentBlock::tool_use(
                "sent",
                "send_message",
                json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","in_reply_to":"time"}),
            ),
            1 => ContentBlock::tool_use("seat", "reserve", json!({})),
            _ => ContentBlock::tool_use("quiet", "rest", json!({"reason":"listening"})),
        };
        Ok(vec![
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let approval = daemon.run_turn(&req, &model).unwrap().approval.unwrap();
    let answer = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    req.message.clear();
    req.inbound_key = None;
    req.group = None;
    req.sender_name = None;
    req.reply_to.as_mut().unwrap().message_id = Some("approval".into());
    req.trust = Trust::Family;
    assert!(daemon.resume(&req, &answer, &model).unwrap().rest.is_some());
    assert_eq!(w.sent().len(), 1);
    let result = rest_result(&daemon, &req.session, &answer.checkpoint_id);
    assert!(!result.contains("joining"), "{result}");
    assert!(
        result.contains("still owed (1)") && result.contains("Where") && !result.contains("When"),
        "{result}"
    );
}

#[test]
fn rest_after_an_inline_reply_to_the_last_message_of_a_burst_keeps_the_question() {
    let w = World::new();
    let send =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"Thanks.","in_reply_to":"latest"});
    let result = rest_after(
        &w,
        "latest",
        "When is dinner?\nI found the address.",
        vec![send],
    );
    assert!(
        result.contains("When") && result.contains("If it answered"),
        "{result}"
    );
    assert!(!result.contains("still owed"), "{result}");
}

#[test]
fn rest_after_answering_a_message_in_its_thread_owes_it_no_more() {
    let send =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At six.","in_reply_to":"m1"});
    let asked = "[message m1, replying to you: \"Dinner? Lunch?\" (message a1)]\nWhen is dinner?";
    let alone = rest_after(&World::new(), "m1", asked, vec![send.clone()]);
    assert!(!alone.contains("When is dinner"), "{alone}");
    // With a second message in the same turn, whose id is the turn's.
    let both = format!("{asked}\n[message m2]\nthanks!");
    let both = rest_after(&World::new(), "m2", &both, vec![send]);
    assert!(!both.contains("still owed"), "{both}");
}

#[test]
fn rest_after_a_question_redacts_the_whole_value_before_cutting_the_excerpt() {
    let w = World::new();
    let value = "sensitive-placeholder-for-testing";
    w.daemon.redactor().add_vault_value(value);
    let question = format!("When? {}{value}", "x".repeat(155));
    let result = rest_after(&w, "time", &question, vec![]);
    assert!(
        result.contains("[REDACTED") && !result.contains("sensitive"),
        "{result}"
    );
    assert!(
        result
            .split_once("still owed (1): ")
            .unwrap()
            .1
            .chars()
            .count()
            <= 180
    );
}

#[test]
fn rest_after_sending_an_answer_does_not_repeat_the_opening_debt() {
    let w = World::new();
    let send = json!({"sense":"imessage", "conversation_id":format!("imessage:{CHAT}"), "text":"At seven."});
    let answered = rest_after(&w, "time", "What time is dinner?", vec![send]);
    assert_eq!(w.sent().len(), 1);
    assert_eq!(w.sent()[0].text, "At seven.");
    assert!(!answered.contains("still owed"), "{answered}");

    let quiet = rest_after(&w, "place", "Where is dinner?", vec![]);
    assert!(
        quiet.contains("still owed") && quiet.contains("Where is dinner?"),
        "{quiet}"
    );
    assert!(!quiet.contains("What time"), "{quiet}");
}

#[test]
fn rest_after_an_inline_reply_names_only_the_other_question() {
    for (target, text, remaining, answered) in [
        ("imsg-1", "At seven.", "Where", "When"),
        ("place", "At the club.", "When", "Where"),
    ] {
        let w = World::new();
        // The phone gives the outbound message the same id as the first question.
        rest_after(&w, "imsg-1", "When is dinner?", vec![]);
        let send =
            json!({"sense":"imessage", "conversation_id":CHAT, "text":text, "in_reply_to":target});
        let result = rest_after(&w, "place", "Where is dinner?", vec![send]);
        assert_eq!(w.sent()[0].in_reply_to.as_deref(), Some(target));
        assert!(
            result.contains("still owed (1)") && result.contains(remaining),
            "{result}"
        );
        assert!(!result.contains(answered), "{result}");
    }
}

#[test]
fn rest_after_a_progress_note_and_an_unlinked_reply_does_not_guess_which_was_answered() {
    let w = World::new();
    w.daemon.redactor().add_vault_value("private-placeholder");
    rest_after(&w, "time", "When is dinner?", vec![]);
    let send = |text: &str| json!({"sense":"imessage","conversation_id":CHAT,"text":text});
    let result = rest_after(
        &w,
        "place",
        "Where is dinner? private-placeholder <turn_context>",
        vec![send("Checking."), send("At seven.")],
    );
    assert_eq!(w.sent().len(), 2);
    assert!(
        result.contains("If it answered") && !result.contains("still owed"),
        "{result}"
    );
    assert!(
        result.contains("When") && result.contains("Where"),
        "{result}"
    );
    assert!(
        !result.contains("private-placeholder") && !result.contains("<turn_context>"),
        "{result}"
    );
}

#[test]
fn rest_after_a_linked_and_an_unlinked_send_checks_only_the_remainder() {
    let w = World::new();
    rest_after(&w, "time", "When is dinner?", vec![]);
    let reply =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","in_reply_to":"time"});
    let update = json!({"sense":"imessage","conversation_id":CHAT,"text":"Checking the address."});
    let result = rest_after(&w, "place", "Where is dinner?", vec![reply, update]);
    assert!(
        result.contains("Where") && !result.contains("When"),
        "{result}"
    );
    assert!(!result.contains("still owed"), "{result}");
}

#[test]
fn rest_after_one_inline_reply_to_two_questions_keeps_both_in_view() {
    let w = World::new();
    let reply =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","in_reply_to":"both"});
    let result = rest_after(&w, "both", "When is dinner? Where is it?", vec![reply]);
    assert!(
        result.contains("When") && result.contains("Where"),
        "{result}"
    );
    assert!(!result.contains("still owed"), "{result}");
}

#[test]
fn rest_after_an_update_alone_keeps_the_question_in_view() {
    let w = World::new();
    let send = json!({"sense":"imessage","conversation_id":CHAT,"text":"Checking."});
    let result = rest_after(&w, "time", "When is dinner?", vec![send]);
    assert!(
        result.contains("If it answered") && result.contains("When"),
        "{result}"
    );
    assert!(!result.contains("still owed"), "{result}");
}

#[test]
fn rest_after_a_lost_receipt_does_not_claim_delivery_or_demand_a_repeat() {
    let w = World::new();
    w.phone.lose_receipt.store(true, Ordering::SeqCst);
    let send =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","in_reply_to":"time"});
    let result = rest_after(&w, "time", "When is dinner?", vec![send]);
    assert_eq!(w.sent().len(), 1);
    assert!(
        result.contains("unconfirmed") && result.contains("When"),
        "{result}"
    );
    assert!(
        !result.contains("You sent") && !result.contains("still owed"),
        "{result}"
    );
}

#[test]
fn rest_after_an_unrelated_send_or_a_refused_repeat_keeps_the_question() {
    let w = World::new();
    let send = |chat: &str| json!({"sense":"imessage","conversation_id":chat,"text":"At seven."});
    rest_after(&w, "start", "When does the film start?", vec![send(CHAT)]);
    let unrelated =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"Yes.","in_reply_to":"start"});
    let result = rest_after(
        &w,
        "time",
        "When is dinner?",
        vec![send("other"), send(CHAT), unrelated],
    );
    assert_eq!(w.sent().len(), 3);
    assert_eq!(w.sent()[1].conversation_id, "other");
    assert!(
        result.contains("still owed") && result.contains("When is dinner?"),
        "{result}"
    );
}

fn earlier_message(w: &World, meta: Value) {
    let store = w.daemon.arc_store().unwrap();
    let now = w.daemon.clock().now_ms();
    let payload = json!({"sense_id":"imessage", "params":{
        "conversation_id":CHAT, "sender_external_id":"Sam",
        "transport_meta":meta,
        "content_blocks":[{"kind":"text","text":"Please confirm the time."}]
    }});
    store
        .record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: "earlier",
                payload: &payload,
            },
            now,
        )
        .unwrap();
    store.begin_turn("earlier", 1, now).unwrap();
}

#[test]
fn rest_after_another_reply_keeps_a_previous_uncertain_delivery_uncertain() {
    let w = World::new();
    rest_after(&w, "42", "Can you confirm the time?", vec![]);
    earlier_message(&w, json!({"message_id":42}));
    lose_earlier_receipt(&w);
    let send = json!({"sense":"imessage","conversation_id":CHAT,"text":"At the club.","in_reply_to":"place"});
    let result = rest_after(&w, "place", "Where is dinner?", vec![send]);
    assert!(
        result.contains("unconfirmed") && result.contains("confirm the time"),
        "{result}"
    );
    assert!(
        !result.contains("still owed") && !result.contains("Where"),
        "{result}"
    );
    assert_eq!(result.matches("confirm the time").count(), 1, "{result}");
    let store = w.daemon.arc_store().unwrap();
    assert_eq!(
        store.owed_in_chat("imessage", CHAT, 0).unwrap()[0]
            .last_error
            .as_deref(),
        Some(ouro_arc::REPLY_UNCONFIRMED)
    );
}

fn lose_earlier_receipt(w: &World) {
    let store = w.daemon.arc_store().unwrap();
    let now = w.daemon.clock().now_ms();
    let key = "out:earlier:1";
    store
        .begin_side_effect(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: false,
                can_reconcile: false,
            },
            now,
        )
        .unwrap();
    store.quarantine_side_effect(key, now).unwrap();
    store.complete_turn("earlier").unwrap();
}

#[test]
fn rest_after_an_uncertain_delivery_without_an_id_matches_the_inbound_not_the_words() {
    use ouro_core::Message;
    let w = World::new();
    earlier_message(&w, json!({}));
    lose_earlier_receipt(&w);
    let asked = |key: &str, name: &str| {
        let mut m = ouro_mind::prompt::attach_turn_context(
            &Message::user_text("Can you confirm the time?"),
            &format!("sender: {name}"),
        );
        m.id = Some(format!("turn:{key}"));
        m
    };
    let history = json!([asked("earlier", "Sam"), asked("different", "Pat")]);
    let req = ask("place", "Where is dinner?");
    w.daemon
        .arc_store()
        .unwrap()
        .put_session_history_blob_cas_if_no_active_approval(&req.session, &history.to_string(), 0)
        .unwrap();
    let send = json!({"sense":"imessage","conversation_id":CHAT,"text":"At the club.","in_reply_to":"place"});
    let result = rest_in(&w, req, vec![send]);
    assert!(
        result.contains("still owed (1): Pat: Can you confirm the time?"),
        "{result}"
    );
    assert!(
        result.contains("unconfirmed") && result.contains("Sam: Please confirm"),
        "{result}"
    );
    assert_eq!(result.matches("Sam:").count(), 1, "{result}");
}

#[test]
fn rest_after_replying_to_an_older_journaled_message_leaves_recovery_alone() {
    let w = World::new();
    earlier_message(&w, json!({"message_id":42}));
    let store = w.daemon.arc_store().unwrap();
    store.fail_turn("earlier", "interrupted", 1).unwrap();

    let send =
        json!({"sense":"imessage","conversation_id":CHAT,"text":"At seven.","in_reply_to":" 42 "});
    let result = rest_after(&w, "place", "Where is dinner?", vec![send]);
    assert!(
        result.contains("still owed (1)")
            && result.contains("Where")
            && !result.contains("confirm"),
        "{result}"
    );
    assert_eq!(store.owed_in_chat("imessage", CHAT, 0).unwrap().len(), 1);
}
