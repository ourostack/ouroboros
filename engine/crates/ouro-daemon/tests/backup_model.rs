//! What a turn is told when its lane's own model is out and a backup answers it.

use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::{
    CancelToken, ContentBlock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, OsRng, StopReason, Trust,
};
use ouro_daemon::credentials::{CredentialLookup, CredentialManager, MemoryKeychain};
use ouro_daemon::providers::build_lane_executor;
use ouro_daemon::{Daemon, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::{Bundle, LaneName};
use ouro_providers::{
    FailoverChain, FailoverEntry, FakeResponse, FakeTransport, HttpRequest, HttpResponse,
    HttpTransport, RetryPolicy, RetryingExecutor, ThreadSleeper, TransportError,
};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, Connector, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, OutboundKind, OutboundParams, RpcError,
    SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const NOTE: &str = "[harness: backup model]";
const MENTION: &str = "you can mention it once";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// Answers "Fine." or what `next` holds, or while `out` is set, with that error, and keeps what it
/// was sent. An answer that stops for a tool calls `rest`, or `set_effort` with the effort it is
/// for.
#[derive(Default)]
struct Model {
    out: Mutex<Option<ModelError>>,
    before_failure: Mutex<Option<&'static str>>,
    next: Mutex<VecDeque<(&'static str, StopReason)>>,
    sent: Mutex<Vec<ModelRequest>>,
    /// What it counts each request as, 0 for a model that doesn't say.
    counts: u64,
    /// It counts the request and says a word, then its connection ends.
    breaks: Mutex<bool>,
}

impl Model {
    fn set(&self, out: Option<ModelError>) {
        *self.out.lock().unwrap() = out;
    }

    /// The text of the newest message it was sent.
    fn heard(&self) -> String {
        let sent = self.sent.lock().unwrap();
        sent.last().unwrap().messages.last().unwrap().text()
    }

    /// How many notes its newest request holds, history included.
    fn notes(&self) -> usize {
        let sent = self.sent.lock().unwrap();
        let all = &sent.last().unwrap().messages;
        all.iter().map(|m| m.text().matches(NOTE).count()).sum()
    }
}

impl ModelExecutor for Model {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        self.sent.lock().unwrap().push(request.clone());
        if let Some(error) = self.out.lock().unwrap().clone() {
            if let Some(text) = *self.before_failure.lock().unwrap() {
                return Ok(Box::new(
                    [Ok(ModelEvent::TextDelta(text.into())), Err(error)].into_iter(),
                ));
            }
            return Err(error);
        }
        let next = self.next.lock().unwrap().pop_front();
        let (text, stop) = next.unwrap_or(("Fine.", StopReason::EndTurn));
        let mut events = vec![ModelEvent::TextDelta(text.into())];
        if stop == StopReason::ToolUse {
            let call = match text.strip_prefix("effort ") {
                Some(effort) => ("set_effort", json!({"effort": effort})),
                None => ("rest", json!({"reason": "said it all"})),
            };
            events.push(ModelEvent::Block(ContentBlock::tool_use(
                "r", call.0, call.1,
            )));
        }
        if self.counts > 0 {
            let usage = ouro_core::Usage {
                input_tokens: self.counts,
                ..Default::default()
            };
            events.push(ModelEvent::Usage(usage));
        }
        if *self.breaks.lock().unwrap() {
            let broke = Err(ModelError::Unavailable("made-up break".into()));
            return Ok(Box::new(events.into_iter().take(1).map(Ok).chain([broke])));
        }
        events.push(ModelEvent::Stop(stop));
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn bundle(dir: &Path, more: &Value) -> PathBuf {
    let root = dir.join("kit.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let mut agent = json!({"name": "kit", "outward": lane, "inner": lane});
    for (key, value) in more.as_object().unwrap() {
        agent[key] = value.clone();
    }
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Kind.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    root
}

struct Kit {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Daemon,
    clock: Arc<ManualClock>,
    main: Arc<Model>,
    backup: Arc<Model>,
    chain: FailoverChain,
}

fn kit() -> Kit {
    kit_of(
        &json!({"senses": {"imessage": {"enabled": true}, "teams": {"enabled": true}}}),
        ("second", "small"),
    )
}

fn kit_of(more: &Value, backup_is: (&str, &str)) -> Kit {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), more);
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let (main, backup) = (Arc::new(Model::default()), Arc::new(Model::default()));
    main.set(Some(ModelError::SignInRefused {
        provider: None,
        why: "HTTP 401: made-up provider text".into(),
    }));
    let entry = |provider: &str, model: &str, with: &Arc<Model>| {
        FailoverEntry::new("outward", provider, model, with.clone())
    };
    let entries = vec![
        entry("first", "big", &main),
        entry(backup_is.0, backup_is.1, &backup),
    ];
    let chain = FailoverChain::new("outward", entries, Arc::new(NullSink), clock.clone()).unwrap();
    Kit {
        _dir: dir,
        root,
        daemon,
        clock,
        main,
        backup,
        chain,
    }
}

impl Kit {
    fn hears(&self, session: &str, trust: Trust) {
        assert_eq!(self.answer(session, trust), "Fine.");
    }

    fn answer(&self, session: &str, trust: Trust) -> String {
        let mut request = TurnRequest::new(session, "How are you?");
        request.trust = trust;
        request.friend_id = Some("frank".into());
        // Each is a new message, though the clock may not have moved.
        request.inbound_key = Some(format!("message-{}", self.main.sent.lock().unwrap().len()));
        self.daemon.run_turn(&request, &self.chain).unwrap().text
    }
}

/// What a model counts says how long the next chat is and how much of a turn's context fits. Two
/// models count the same text differently.
#[test]
fn a_stand_ins_count_is_not_kept_as_the_usual_models() {
    // Also the same model, from someone else who counts it another way.
    for (backup_model, sense) in [
        ("small", "cli"),
        ("synthetic-1", "cli"),
        ("small", "imessage"),
    ] {
        keeps_only_its_own_count(backup_model, sense);
    }
}

fn keeps_only_its_own_count(backup_model: &str, sense: &str) {
    let counts = |n| {
        Arc::new(Model {
            counts: n,
            ..Model::default()
        })
    };
    let (main, backup) = (counts(19_000), counts(12_000));
    let kit = kit();
    let entry = |provider: &str, model: &str, with: &Arc<Model>| {
        FailoverEntry::new("outward", provider, model, with.clone())
    };
    let entries = vec![
        entry("first", "synthetic-1", &main),
        entry("second", backup_model, &backup),
    ];
    let chain =
        FailoverChain::new("outward", entries, Arc::new(NullSink), kit.clock.clone()).unwrap();
    // As a lane asks it: a chat's request runs on a thread of its own.
    let model = RetryingExecutor::new(
        Arc::new(chain),
        RetryPolicy::default(),
        kit.clock.clone(),
        Arc::new(OsRng),
        Arc::new(ThreadSleeper),
        Arc::new(NullSink),
    );
    let own_chat = format!("{sense}:own");
    let kept = |file: &str| -> Option<Value> {
        let text = std::fs::read_to_string(kit.root.join("state").join(file)).ok()?;
        serde_json::from_str(&text).ok()
    };
    let asks = |session: &str, key: &str| {
        let mut request = TurnRequest::new(session, "How are you?");
        request.trust = Trust::Family;
        request.inbound_key = Some(key.into());
        if sense == "imessage" {
            request.transport = Some(sense.into());
            request.friend_id = Some("frank".into());
            request.reply_to = Some(ouro_sense_host::runner::ReplyTo {
                sense: sense.into(),
                conversation_id: session.into(),
                message_id: None,
                in_reply_to: None,
            });
        }
        kit.daemon.run_turn(&request, &model).unwrap();
    };
    asks(&own_chat, "1");
    let own = kept("opening.json").unwrap();
    assert_eq!(own["model"], "synthetic-1");
    let chat = || {
        let dir = std::fs::read_dir(kit.root.join("state/session-usage")).unwrap();
        let of = dir.map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap());
        of.collect::<Vec<_>>()
    };
    let chats = chat();
    assert_eq!(chats.len(), 1);

    let out = ModelError::Unavailable("made-up outage".into());
    for (key, partway) in [("2", false), ("3", true)] {
        main.set((!partway).then(|| out.clone()));
        *main.breaks.lock().unwrap() = partway;
        for session in [own_chat.clone(), format!("{sense}:short-{key}")] {
            asks(&session, &format!("{key} {session}"));
        }
        assert_eq!(
            kept("opening.json").unwrap(),
            own,
            "{backup_model} {sense}, partway: {partway}"
        );
        assert_eq!(chat(), chats, "{backup_model} {sense}, partway: {partway}");
    }
    assert_eq!(backup.sent.lock().unwrap().len(), 4);

    main.set(None);
    *main.breaks.lock().unwrap() = false;
    asks(&own_chat, "4");
    assert_ne!(chat(), chats, "its own count is kept");
}

#[test]
fn the_agent_is_told_which_model_is_answering() {
    let kit = kit();
    kit.hears("frank", Trust::Family);
    let heard = kit.backup.heard();
    assert!(heard.contains(NOTE), "{heard}");
    assert!(heard.contains("second/small is answering"), "{heard}");
    assert!(
        heard.contains("first/big (it refused the sign-in)"),
        "{heard}"
    );
    assert!(!heard.contains("made-up provider text"), "{heard}");
    assert!(!kit.main.heard().contains(NOTE), "it isn't the backup");

    // The next turn has its own note and not the last one's, which was never saved.
    kit.hears("frank", Trust::Family);
    assert_eq!(kit.backup.notes(), 1);

    kit.main.set(None);
    kit.hears("frank", Trust::Family);
    assert_eq!(kit.main.notes(), 0);
}

/// What `set_effort` tells an agent whose own model is `own`, in a step that `backup` answers or,
/// when that is out of the way, the model itself.
fn effort_told(own: (&str, &str), backup: (&str, &str), main_is_out: bool) -> String {
    let lane = json!({"provider": own.0, "model": own.1});
    let kit = kit_of(&json!({"outward": lane, "inner": lane}), backup);
    let answers = if main_is_out { &kit.backup } else { &kit.main };
    if !main_is_out {
        kit.main.set(None);
    }
    let asks = ("effort high", StopReason::ToolUse);
    answers.next.lock().unwrap().push_back(asks);
    kit.answer("frank", Trust::Family);
    let sent = answers.sent.lock().unwrap();
    let results = sent.last().unwrap().messages.iter();
    let results = results.flat_map(|m| m.content.iter());
    let results: Vec<String> = results
        .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
        .map(|b| format!("{b:?}"))
        .collect();
    assert_eq!(sent.len(), 2, "{results:?}");
    results.concat()
}

#[test]
fn set_effort_answers_for_the_model_that_is_answering() {
    let (thinks, plain) = (("synthetic", "synthetic-1"), ("openai", "gpt-4o"));
    let told = effort_told(thinks, plain, true);
    let only_if = "Effort is high for your next step only if synthetic-1 is back to answer. \
                   openai/gpt-4o is answering in its place now and has no effort setting, so \
                   there it changes nothing.";
    assert!(told.contains(only_if), "{told}");

    let told = effort_told(plain, thinks, true);
    let on_backup = "Effort is high for your next step on synthetic/synthetic-1, which is \
                     answering in place of gpt-4o.";
    assert!(told.contains(on_backup), "{told}");

    let told = effort_told(plain, ("openai", "gpt-4o-mini"), true);
    let nowhere = "openai/gpt-4o-mini, which is answering in place of gpt-4o, has no effort \
                   setting, so nothing changed.";
    assert!(told.contains(nowhere), "{told}");

    let told = effort_told(thinks, plain, false);
    assert!(
        told.contains("for your next step on synthetic-1."),
        "{told}"
    );
}

/// A guest's turn is sent the chat without what family said in it, as a copy of the request. One
/// cut to fit the model's window is copied the same way.
#[test]
fn it_is_told_when_the_request_leaves_some_of_the_chat_out() {
    let kit = kit();
    kit.hears("frank", Trust::Family);
    kit.hears("frank", Trust::Friend);
    assert_eq!(kit.backup.notes(), 1);
}

#[test]
fn it_is_told_once_not_every_turn() {
    let kit = kit();
    // Someone who isn't family hears nothing of it, and doesn't use up the one mention.
    kit.hears("nora", Trust::Friend);
    assert!(kit.backup.heard().contains(NOTE));
    assert!(!kit.backup.heard().contains(MENTION));

    kit.hears("frank", Trust::Family);
    assert!(kit.backup.heard().contains(MENTION));
    kit.hears("frank", Trust::Family);
    assert!(kit.backup.heard().contains(NOTE));
    assert!(!kit.backup.heard().contains(MENTION));

    // The same outage days later, and after a restart, which reads the same file.
    kit.clock.advance(3 * DAY_MS);
    let restarted = Kit {
        daemon: Daemon::open(&kit.root)
            .unwrap()
            .with_clock(kit.clock.clone()),
        ..kit
    };
    restarted.hears("frank", Trust::Family);
    assert!(!restarted.backup.heard().contains(MENTION));

    // The main model came back and went out again: a new outage, over a day after it was said.
    restarted.main.set(None);
    restarted.hears("frank", Trust::Family);
    restarted
        .main
        .set(Some(ModelError::Unavailable("503".into())));
    restarted.hears("frank", Trust::Family);
    assert!(restarted.backup.heard().contains(MENTION));

    // One that comes and goes within the day is not said again.
    restarted.main.set(None);
    restarted.hears("frank", Trust::Family);
    restarted
        .main
        .set(Some(ModelError::Unavailable("503".into())));
    restarted.hears("frank", Trust::Family);
    assert!(!restarted.backup.heard().contains(MENTION));
}

/// The backup said it all just as it reached its token limit, so its next step adds nothing.
#[test]
fn a_mention_in_a_reply_that_ends_blank_is_not_made_again() {
    let kit = kit();
    let steps = [("Fine.", StopReason::MaxTokens), ("", StopReason::EndTurn)];
    kit.backup.next.lock().unwrap().extend(steps);
    kit.hears("frank", Trust::Family);
    assert!(kit.backup.heard().contains(MENTION));
    assert_eq!(kit.backup.sent.lock().unwrap().len(), 2);
    kit.hears("frank", Trust::Family);
    assert!(!kit.backup.heard().contains(MENTION));
}

/// Nothing a turn writes beside `rest` is sent here, so it leaves the mention for the next one.
#[test]
fn a_turn_that_rests_does_not_use_up_the_mention() {
    let kit = kit();
    for text in ["", "Fine."] {
        let rests = (text, StopReason::ToolUse);
        kit.backup.next.lock().unwrap().push_back(rests);
        kit.answer("frank", Trust::Family);
        assert!(kit.backup.heard().contains(MENTION));
    }

    kit.hears("frank", Trust::Family);
    assert!(kit.backup.heard().contains(MENTION));
    kit.hears("frank", Trust::Family);
    assert!(!kit.backup.heard().contains(MENTION));
}

#[test]
fn a_reporting_jobs_final_text_reaches_nobody() {
    let kit = kit();
    let mut request = TurnRequest::new("scheduled:handoff-synthetic", "Report the result.");
    request.trust = Trust::Family;
    request.friend_id = Some("frank".into());
    kit.daemon.run_turn(&request, &kit.chain).unwrap();
    kit.hears("frank", Trust::Family);
    assert!(kit.backup.heard().contains(MENTION));
}

struct ChatConnector(Host);

impl Connector for ChatConnector {
    fn connect(&self) -> std::io::Result<Connection> {
        let (client, server) = duplex();
        let host = self.0.clone();
        std::thread::spawn(move || host.serve_connection(server));
        Ok(client)
    }
}

#[derive(Default)]
struct ChatSends {
    error: Mutex<Option<RpcError>>,
    sent: Mutex<Vec<OutboundParams>>,
    live: bool,
    main_only: bool,
    buffered: bool,
}

impl SenseHandler for ChatSends {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let visible = self.live
            && (!self.main_only || params.text.trim_start() == "Main-only visible words.")
            && matches!(
                params.kind,
                OutboundKind::StreamStart | OutboundKind::StreamUpdate
            );
        self.sent.lock().unwrap().push(params);
        if !visible && let Some(error) = self.error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(DeliveryReceipt {
            external_message_id: "fictional-reply".into(),
            delivered_at: if self.buffered && visible {
                ouro_sense_sdk::DELIVERY_UNCONFIRMED
            } else {
                1_000
            },
            other_message_ids: vec![],
        })
    }
}

#[test]
fn a_final_reply_counts_only_while_it_may_have_reached_them() {
    for (sense, live, main_only, data, uncertain, owed) in [
        (
            "imessage",
            false,
            false,
            json!({"nothing_sent": true}),
            false,
            true,
        ),
        (
            "imessage",
            false,
            false,
            json!({"nothing_sent": true, "partial": true}),
            false,
            false,
        ),
        (
            "imessage",
            false,
            false,
            json!({"nothing_sent": true, "not_sent": true}),
            false,
            false,
        ),
        ("imessage", false, false, json!({}), true, false),
        ("imessage", false, false, json!({}), false, false),
        (
            "teams",
            false,
            false,
            json!({"nothing_sent": true}),
            false,
            true,
        ),
        (
            "teams",
            true,
            false,
            json!({"nothing_sent": true}),
            false,
            false,
        ),
        (
            "teams",
            true,
            true,
            json!({"nothing_sent": true}),
            false,
            true,
        ),
        ("teams", true, false, json!({"rest": true}), false, false),
        (
            "teams",
            true,
            false,
            json!({"leading": true, "nothing_sent": true}),
            false,
            false,
        ),
    ] {
        let Kit {
            _dir,
            root,
            daemon,
            clock: _,
            main,
            backup,
            chain,
        } = kit();
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::write(
            root.join("friends/frank.json"),
            json!({
                "id": "frank", "name": "Frank", "kind": "human", "trustLevel": "family",
                "externalIds": [{"provider": sense, "externalId": "fictional-frank"}]
            })
            .to_string(),
        )
        .unwrap();
        let daemon = Arc::new(daemon);
        let host =
            build_sense_host(daemon.clone(), Arc::new(chain), LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let handler = Arc::new(ChatSends {
            live,
            main_only,
            buffered: data["rest"] == true,
            ..ChatSends::default()
        });
        if data["rest"] == true {
            backup
                .next
                .lock()
                .unwrap()
                .push_back(("Fine.", StopReason::ToolUse));
        }
        if main_only || data["leading"] == true {
            *main.before_failure.lock().unwrap() = Some(if data["leading"] == true {
                "                                Main-only visible words."
            } else {
                "Main-only visible words."
            });
        }
        if data["nothing_sent"] == true || uncertain {
            let code = if uncertain {
                code::UNCONFIRMED
            } else {
                code::TERMINAL
            };
            let mut error = RpcError::new(code, "synthetic send result");
            error.data = Some(data);
            *handler.error.lock().unwrap() = Some(error);
        }
        let (_, token) = ensure_sense_token(&root, sense).unwrap();
        let client = SenseClient::start(
            ClientConfig::new(
                sense,
                token.trim(),
                Capabilities {
                    streaming_edits: live,
                    typing: live,
                    ..Capabilities::default()
                },
            ),
            Arc::new(ChatConnector(host.clone())),
            handler.clone(),
            Arc::new(NullSink),
        );
        assert!(client.wait_connected(crate::patience::PATIENCE));
        let writes = |id: &str| {
            let before = backup.sent.lock().unwrap().len();
            let params = serde_json::from_value(json!({
                "idempotency_key": id, "transport": sense, "conversation_id": "fictional-family",
                "sender_external_id": "fictional-frank", "sent_at": 0,
                "content_blocks": [{"kind": "text", "text": "How are you?"}],
                "transport_meta": {"message_id": id}
            }))
            .unwrap();
            assert!(client.send_inbound(&params).unwrap().accepted);
            assert!(host.wait_idle(crate::patience::PATIENCE));
            backup.sent.lock().unwrap()[before]
                .messages
                .iter()
                .map(Message::text)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first = writes("first");
        assert!(
            first.contains(MENTION),
            "{sense}, live={live}, main_only={main_only}, buffered={}: {first}",
            handler.buffered
        );
        *handler.error.lock().unwrap() = None;
        *main.before_failure.lock().unwrap() = None;
        let second = writes("second");
        assert_eq!(second.contains(MENTION), owed, "{second}");
        assert!(!writes("third").contains(MENTION));
        daemon.detach_sense_host();
        client.shutdown();
        host.shutdown();
    }
}

/// A mention that can't be recorded is a warning in the log, never a failed turn.
#[test]
fn a_mention_that_cannot_be_saved_is_logged_and_the_turn_goes_on() {
    let kit = kit();
    std::fs::create_dir_all(kit.root.join("state/backup-model-told.json")).unwrap();
    kit.hears("frank", Trust::Family);
    let logged = kit.daemon.telemetry();
    assert!(logged.iter().any(|e| e.name == "backup_model_told_unsaved"));
}

#[test]
fn a_backup_that_shares_the_login_is_named() {
    let lane = |provider: &str| json!({"provider": provider, "model": "m"});
    let status = |main: &str, backups: Value| {
        let dir = tempfile::tempdir().unwrap();
        let more = json!({"outward": lane(main), "providerFallback": {"outward": backups}});
        let root = bundle(dir.path(), &more);
        Daemon::open(&root).unwrap().status().unwrap()
    };
    let shared = status(
        "github-copilot",
        json!([lane("copilot"), lane("github-copilot")]),
    );
    assert_eq!(
        shared["backups_share_sign_in"],
        json!([{"lane": "outward", "provider": "github-copilot"}])
    );
    let says = shared["message"].as_str().unwrap();
    assert!(
        says.contains(
            "Every backup model of the outward lane signs in to github-copilot, as its own"
        ),
        "{says}"
    );

    for (main, backups) in [
        (
            "github-copilot",
            json!([lane("copilot"), lane("anthropic")]),
        ),
        ("github-copilot", json!([])),
        ("synthetic", json!([lane("synthetic")])),
    ] {
        let status = status(main, backups);
        assert_eq!(status["backups_share_sign_in"], Value::Null, "{main}");
        assert!(!status["message"].as_str().unwrap().contains("backup"));
    }
}

/// Copilot turning every sign-in away with one answer, and Anthropic answering.
struct Turned(u16, &'static str);

impl HttpTransport for Turned {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let one = FakeTransport::new();
        one.push(if req.url.contains("anthropic.com") {
            let events = [
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "From the backup."}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
                json!({"type": "message_stop"}),
            ];
            let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
            FakeResponse::sse(&body)
        } else {
            FakeResponse::new(self.0, self.1)
        });
        one.send(req)
    }
}

#[test]
fn with_every_sign_in_of_one_provider_refused_the_last_backup_answers() {
    for turned in [
        Turned(401, "Bad credentials"),
        Turned(403, "unauthorized: not licensed to use Copilot\n"),
    ] {
        let what = turned.1;
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(
            dir.path(),
            &json!({
                "outward": {"provider": "github-copilot", "model": "claude-opus-4.6"},
                "providerFallback": {"outward": [
                    {"provider": "github-copilot", "model": "claude-sonnet-4.6"},
                    {"provider": "anthropic", "model": "claude-x"},
                ]},
            }),
        );
        let creds = CredentialManager::new("kit", Arc::new(SecretRedactor::new()))
            .with_keychain(Arc::new(MemoryKeychain::new()));
        creds
            .store("github-copilot", "gho_made_up_0123456789")
            .unwrap();
        creds.store("anthropic", "sk-ant-made-up-key").unwrap();
        let model = build_lane_executor(
            &Bundle::load(&root).unwrap().agent,
            LaneName::Outward,
            &Arc::new(creds),
            &CredentialLookup::default(),
            Arc::new(turned),
            Arc::new(ManualClock::new(1_000_000)),
            Arc::new(NullSink),
        )
        .unwrap();
        let request = ModelRequest::new(
            "outward",
            "claude-opus-4.6",
            vec![Message::user_text("Hi?")],
        );
        let answer = model.complete(&request, &CancelToken::new());
        let said: String = answer
            .unwrap_or_else(|e| panic!("{what}: {e}"))
            .filter_map(|event| match event.unwrap() {
                ModelEvent::TextDelta(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(said, "From the backup.", "{what}");
    }
}
