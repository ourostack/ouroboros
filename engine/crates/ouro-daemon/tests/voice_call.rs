//! `voice_call` phones someone through the voice sense: a Family turn asks the sense to place
//! the call, waits to hear whether they picked up, and is told where the call goes on. Covers
//! the tool over a real sense host with a fake voice plugin connected to it.

use ouro_arc::{SideEffectStatus, TurnStatus};
use ouro_core::{
    CancelToken, ContentBlock as ModelBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust,
};
use ouro_daemon::nerves::sense_checks::check_senses;
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, ContentBlock,
    DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
    code,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = crate::patience::PATIENCE;
/// How soon a call that is stopped, spoken to or cut off must be over. Far less than the 55 s after
/// which `voice_call` comes back by itself (`VOICE_CALL_WAIT`), or that would pass for it.
const AT_ONCE: Duration = Duration::from_secs(30);

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The voice plugin's side: every call it was asked to place, and what it answers.
struct Phone {
    /// How many calls it is on.
    live: AtomicUsize,
    asked: Mutex<Vec<Value>>,
    answer: Mutex<Result<Value, RpcError>>,
    /// What it answers instead when asked to hang up without a word.
    wordless: Mutex<Option<Value>>,
    refusal: Mutex<RpcError>,
    /// What a call the voice holds by itself brings, each time it is followed.
    news: Mutex<VecDeque<Result<Value, RpcError>>>,
    follows: Mutex<Vec<Value>>,
    /// The next action of this name says nothing until the test is over with it.
    held: Mutex<Option<(ActionName, Receiver<()>)>>,
    /// Drops the connection it is on now.
    hang: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl SenseHandler for Phone {
    fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(self.refusal.lock().unwrap().clone())
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let held = {
            let mut held = self.held.lock().unwrap();
            held.take_if(|(action, _)| *action == req.action)
        };
        let wait = || held.map(|(_, done)| done.recv_timeout(WAIT));
        if req.action == ActionName::VoiceFollow {
            self.follows.lock().unwrap().push(req.args.clone());
            if wait().is_some() {
                return ActionResult::ok(&req.request_id, json!({"news": "none"}));
            }
            let next = self.news.lock().unwrap().pop_front();
            return match next.unwrap_or_else(|| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(json!({"news": "none"}))
            }) {
                Ok(v) => ActionResult::ok(&req.request_id, v),
                Err(e) => ActionResult::error(&req.request_id, e),
            };
        }
        self.asked.lock().unwrap().push(req.args.clone());
        wait();
        let wordless =
            (self.wordless.lock().unwrap().clone()).filter(|_| req.args["last_words"] == "");
        match wordless.map_or_else(|| self.answer.lock().unwrap().clone(), Ok) {
            Ok(v) => ActionResult::ok(&req.request_id, v),
            Err(e) => ActionResult::error(&req.request_id, e),
        }
    }
}

fn connect(host: &Host, token: &str, phone: Arc<Phone>, actions: Vec<String>) -> SenseClient {
    let host = host.clone();
    let line = Arc::clone(&phone);
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        *line.hang.lock().unwrap() = Some(Arc::clone(&host_end.closer));
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let caps = Capabilities {
        voice_realtime: true,
        actions,
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("voice", token, caps),
        Arc::new(connector),
        phone,
        Arc::new(NullSink),
    );
    assert!(plugin.wait_connected(WAIT));
    plugin
}

fn start(
    root: &Path,
    actions: &[ActionName],
    model: Arc<dyn ModelExecutor>,
    phone: &Arc<Phone>,
) -> (Arc<Daemon>, SenseClient) {
    let daemon = Arc::new(Daemon::open(root).unwrap());
    let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(root, "voice").unwrap();
    let actions = actions.iter().map(|a| a.as_str().to_string()).collect();
    let plugin = connect(&host, &token, Arc::clone(phone), actions);
    (daemon, plugin)
}

/// Makes this one call to `voice_call`, under the same id every time, and ends its turn once it has
/// the result.
struct SameCall(Value);

impl ModelExecutor for SameCall {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let last = req.messages.last().map(|m| &m.content);
        let done = last.is_some_and(|blocks| {
            let result = |b: &ModelBlock| matches!(b, ModelBlock::ToolResult { .. });
            blocks.iter().any(result)
        });
        let events = match done {
            true => vec![
                ModelEvent::Block(ModelBlock::text("Done.")),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
            false => vec![
                ModelEvent::Block(ModelBlock::tool_use("phone", "voice_call", self.0.clone())),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// [`SameCall`], with a message that comes in just before the call is made.
struct SteersFirst(SameCall, CancelToken, AtomicUsize);

impl ModelExecutor for SteersFirst {
    fn complete(&self, req: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let events = self.0.complete(req, c)?;
        if self.2.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(events);
        }
        let turn = self.1.clone();
        Ok(Box::new(events.inspect(move |event| {
            if matches!(event, Ok(ModelEvent::Stop(_))) {
                turn.steer("Are you there?");
            }
        })))
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    plugin: Option<SenseClient>,
    phone: Arc<Phone>,
    turns: AtomicUsize,
}

impl World {
    /// A daemon whose voice sense declares `actions`.
    fn new(actions: &[ActionName]) -> World {
        World::with_model(actions, Arc::new(SyntheticModel))
    }

    fn with_model(actions: &[ActionName], model: Arc<dyn ModelExecutor>) -> World {
        let senses = json!({"cli": {"enabled": true}, "voice": {"enabled": true}});
        World::with_senses(senses, actions, model)
    }

    fn with_senses(senses: Value, actions: &[ActionName], model: Arc<dyn ModelExecutor>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        write(&root, ".gitignore", "state/\n");
        write(
            &root,
            "agent.json",
            &json!({
                "name": "companion",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": senses,
            })
            .to_string(),
        );
        write(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
        let phone = Arc::new(Phone {
            live: AtomicUsize::new(1),
            asked: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(json!({}))),
            wordless: Mutex::new(None),
            refusal: Mutex::new(RpcError::new(code::UNSUPPORTED, "not in this test")),
            news: Mutex::default(),
            follows: Mutex::default(),
            held: Mutex::default(),
            hang: Mutex::default(),
        });
        let (daemon, plugin) = start(&root, actions, model, &phone);
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            phone,
            turns: AtomicUsize::new(0),
        }
    }

    /// The daemon starts again on the same bundle; the voice sense and its calls live on.
    fn restarts(&mut self, actions: &[ActionName]) {
        self.restarts_with(actions, Arc::new(SyntheticModel));
    }

    fn restarts_with(&mut self, actions: &[ActionName], model: Arc<dyn ModelExecutor>) {
        self.plugin.take().unwrap().shutdown();
        self.daemon.sense_host().unwrap().shutdown();
        let (daemon, plugin) = start(&self.root, actions, model, &self.phone);
        self.daemon = daemon;
        self.plugin = Some(plugin);
    }

    /// Runs a turn whose model makes the very same call to `voice_call` each time: its result.
    fn repeats(&self, call: &Value) -> (bool, String) {
        let mut req = TurnRequest::new("owner", "Phone them");
        req.trust = Trust::Family;
        let model = Arc::new(SameCall(call.clone()));
        self.daemon.run_turn_arc(&req, model).unwrap();
        self.last_result()
    }

    fn answers(&self, answer: Result<Value, RpcError>) {
        *self.phone.answer.lock().unwrap() = answer;
    }

    /// Runs a turn at `trust` whose model calls `voice_call` with `call`: (is_error, text).
    fn call(&self, trust: Trust, call: Value) -> (bool, String) {
        let session = "owner";
        let mut req = TurnRequest::new(session, &format!("/tool voice_call {call}"));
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
        self.last_result()
    }

    fn last_result(&self) -> (bool, String) {
        let path = self.root.join("state/sessions/owner.history.json");
        let history: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut results = Vec::new();
        tool_results(&history, &mut results);
        results.pop().expect("the turn called voice_call")
    }

    /// Something said on the call `id`, by someone the agent doesn't know: the results of the
    /// tools its turn called.
    fn on_call(&self, id: &str, text: &str) -> Vec<(bool, String)> {
        let n = self.turns.fetch_add(1, Ordering::SeqCst);
        let heard = InboundParams {
            idempotency_key: format!("heard-{n}"),
            transport: "voice_pstn".into(),
            conversation_id: id.into(),
            thread_id: None,
            sender_external_id: "caller".into(),
            sent_at: 1,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta: json!({"admitted": true}),
        };
        self.plugin.as_ref().unwrap().send_inbound(&heard).unwrap();
        assert!(self.daemon.sense_host().unwrap().wait_idle(WAIT));
        let sessions = std::fs::read_dir(self.root.join("state/sessions")).unwrap();
        let mut files = sessions.map(|f| f.unwrap().path());
        let name = format!("voice_pstn_{id}");
        let file = files.find(|f| f.file_name().unwrap().to_string_lossy().starts_with(&name));
        let history: Value =
            serde_json::from_slice(&std::fs::read(file.unwrap()).unwrap()).unwrap();
        let mut results = Vec::new();
        tool_results(&history, &mut results);
        results
    }

    fn asked(&self) -> Vec<Value> {
        self.phone.asked.lock().unwrap().clone()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(plugin) = self.plugin.take() {
            plugin.shutdown();
        }
    }
}

pub fn tool_results(v: &Value, out: &mut Vec<(bool, String)>) {
    match v {
        Value::Object(m) => {
            if m.get("type").and_then(Value::as_str) == Some("tool_result") {
                out.push((
                    m.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    m["content"].as_str().unwrap_or_default().to_string(),
                ));
            }
            m.values().for_each(|x| tool_results(x, out));
        }
        Value::Array(items) => items.iter().for_each(|x| tool_results(x, out)),
        _ => {}
    }
}

#[test]
fn a_reply_after_hangup_is_resolved_without_a_receipt_or_a_resend() {
    let w = World::new(&[]);
    let host = w.daemon.sense_host().unwrap();
    let live = json!({"senses": {"senses": [{"id": "voice", "connected": true}]}});
    let reply = |id: &str, refusal: RpcError| {
        *w.phone.refusal.lock().unwrap() = refusal;
        w.plugin
            .as_ref()
            .unwrap()
            .send_inbound(&InboundParams {
                idempotency_key: id.into(),
                transport: "voice_pstn".into(),
                conversation_id: id.into(),
                thread_id: None,
                sender_external_id: "caller".into(),
                sent_at: 1,
                content_blocks: vec![ContentBlock::Text { text: "Hi".into() }],
                attachments: vec![],
                transport_meta: json!({"admitted": true}),
            })
            .unwrap();
        assert!(host.wait_idle(WAIT));
        let key = format!("voice:voice_pstn:{id}");
        let store = host.store();
        assert_eq!(
            store.turn_attempt(&key).unwrap().unwrap().status,
            TurnStatus::Completed
        );
        store
            .get_side_effect(&format!("out:{key}:1"))
            .unwrap()
            .unwrap()
    };

    let mut ended = RpcError::new(
        code::TERMINAL,
        "The call ended before the reply could be spoken.",
    );
    ended.data = Some(json!({"reason": "call_ended"}));
    let row = reply("late", ended.clone());
    assert_eq!(row.status, SideEffectStatus::Cleared);
    assert_eq!(row.attempts, 1);
    assert!(row.resolved_at_ms.is_some() && row.receipt.is_none());
    assert!(host.take_alerts().is_empty());
    let voice = &check_senses(&w.daemon, Some(&live))[0];
    assert!(voice.ok(), "{voice:?}");
    assert_eq!(voice.activity.last_reply_ms, None);
    assert_eq!(voice.activity.unconfirmed_sends, 0);

    for _ in 0..2 {
        let error = host
            .send_proactive("voice", "late", "Bye", "direct")
            .unwrap_err();
        assert!(error.contains("call ended"), "{error}");
    }
    let direct = host.store().get_side_effect("direct").unwrap().unwrap();
    assert_eq!(direct.status, SideEffectStatus::Cleared);
    assert_eq!(direct.attempts, 1);
    assert!(direct.receipt.is_none());

    // Identical wording without the sense's explicit evidence is still ambiguous.
    ended.data = None;
    assert_eq!(reply("uncertain", ended).status, SideEffectStatus::Unknown);
    let voice = &check_senses(&w.daemon, Some(&live))[0];
    assert_eq!(voice.activity.unconfirmed_sends, 1);
    let problem = voice.problem.as_ref().unwrap();
    assert_eq!(problem.code, "sense_sends_unconfirmed");
    assert!(!problem.fix.contains("resend"), "{}", problem.fix);
}

#[test]
fn on_a_call_the_agent_hangs_up_after_its_last_words_and_is_told_how_it_went() {
    let w = World::new(&[ActionName::VoiceEndCall]);
    let bye = r#"/tool rest {"reason":"we're done","hang_up":" Thanks, bye! "}"#;
    let last = |id: &str, text: &str| w.on_call(id, text).pop().unwrap();

    // Anyone may be on the line: hanging up needs no trust in them.
    let (error, said) = last("CA1", bye);
    assert!(!error, "{said}");
    assert!(said.contains("they heard your last words"), "{said}");
    let asked = w.asked();
    assert_eq!(asked[0]["call_id"], "CA1");
    assert_eq!(asked[0]["last_words"], "Thanks, bye!");

    let quiet = r#"/tool rest {"reason":"said goodbye already.","hang_up_silently":true}"#;
    assert!(
        last("CA2", quiet)
            .1
            .ends_with("already; you hung up without another word")
    );
    assert_eq!(w.asked()[1]["last_words"], "");
    // Last words are heard, whatever else is filled in.
    let both = r#"/tool rest {"reason":"done","hang_up":"Bye!","hang_up_silently":true}"#;
    assert!(last("CA2b", both).1.contains("they heard your last words"));
    assert_eq!(w.asked()[2]["last_words"], "Bye!");

    // Some models fill every field, and a call cut off can't be taken back.
    for blank in [
        json!({"hang_up": ""}),
        json!({"hang_up": "  ", "hang_up_silently": false}),
        json!({"hang_up": null, "hang_up_silently": null}),
        json!({"hang_up": "", "hang_up_silently": "", "react": "", "react_to": ""}),
    ] {
        let mut input = blank.clone();
        input["reason"] = json!("listening");
        let (error, said) = last("CA7", &format!("/tool rest {input}"));
        assert!(!error, "{said}");
        assert!(said.ends_with("listening; you didn't hang up"), "{said}");
        assert_eq!(w.asked().len(), 3, "{blank}");
    }

    // They hung up first: nothing went wrong.
    w.answers(Err(RpcError::call_ended()));
    let (error, said) = last("CA3", bye);
    assert!(
        !error && said.ends_with("they had already hung up"),
        "{said}"
    );

    // The line didn't drop, so the turn isn't over: it hears why.
    w.answers(Err(RpcError::new(code::RETRYABLE, "Twilio is down")));
    let (error, said) = last("CA4", bye);
    assert!(error);
    assert!(said.starts_with("Twilio is down. To hear them"), "{said}");
    assert!(said.contains("hang_up_silently: true"), "{said}");
    // The next turn starts afresh, so its words are tried.
    last("CA4", both);
    assert_eq!(w.asked().last().unwrap()["last_words"], "Bye!");
    let (error, said) = last("CA5", r#"/tool rest {"reason":"bye","hang_up":true}"#);
    assert!(error && said.contains("last words"), "{said}");
    let (error, said) = last("CA5", r#"/tool rest {"hang_up_silently":"soon"}"#);
    assert!(error && said.contains("true or false"), "{said}");

    // Off a call there is nothing to hang up.
    let w = World::new(&[]);
    let (error, said) = w.on_call("CA6", bye).pop().unwrap();
    assert!(error && said.contains("not on a phone call"), "{said}");
}

/// The updater reads this before it restarts an agent, so losing it would cut calls off.
#[test]
fn the_status_says_how_many_calls_the_voice_sense_is_on() {
    let world = World::new(&[]);
    let voice = || {
        let status = world.daemon.senses_snapshot(None);
        let senses = status["senses"].as_array().unwrap();
        senses.iter().find(|s| s["id"] == "voice").unwrap().clone()
    };
    let asked = std::time::Instant::now();
    while voice()["health"]["live"] != 1 {
        assert!(asked.elapsed() < WAIT, "{}", voice());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        (&voice()["connected"], &voice()["enabled"]),
        (&json!(true), &json!(true))
    );
}

#[test]
fn the_board_counts_what_was_sent_in_calls_that_are_over() {
    use crate::one_being::{Recording, delivered_on, turn_context};
    let world = World::new(&[]);
    let send = |key, call| delivered_on("voice_pstn", &world.daemon, key, call, "See you Friday.");
    send("out:voice:1", "CA1");
    send("out:voice:2", "CA1");
    send("out:voice:3", "CA2");
    // The board a session starts with once the voice says it is on `calls`.
    let board = |calls: usize| {
        world.phone.live.store(calls, Ordering::SeqCst);
        let host = world.daemon.sense_host().unwrap();
        let asked = std::time::Instant::now();
        while host.health("voice").is_none_or(|h| h.live != calls) {
            assert!(asked.elapsed() < WAIT);
            std::thread::sleep(Duration::from_millis(5));
        }
        let model = Recording(Mutex::default());
        let mut req = TurnRequest::new(&format!("reader-{calls}"), "Morning!");
        req.trust = Trust::Family;
        world.daemon.run_turn(&req, &model).unwrap();
        turn_context(&model.0.lock().unwrap()[0])
    };
    let over = "phone calls that are over";
    // Which of them still goes on isn't known, so each keeps its words.
    let seen = board(1);
    assert!(!seen.contains(over), "{seen}");
    assert_eq!(seen.matches("See you Friday.").count(), 2, "{seen}");
    let seen = board(0);
    assert!(
        seen.contains(&format!(
            "- {over}: 2; messages sent in them: 3, the last <1m ago. "
        )),
        "{seen}"
    );
    assert!(seen.contains("voice_pstn:CA1") && seen.contains("voice_pstn:CA2"));
    assert!(!seen.contains("See you Friday."), "{seen}");
    // A call that sent something since the voice said so may still go on, and what this session
    // has read already still counts.
    send("out:voice:4", "CA4");
    let seen = board(0);
    assert!(
        seen.contains("to voice_pstn:CA4: \"See you Friday.\""),
        "{seen}"
    );
    assert!(
        seen.contains(&format!("- {over}: 2; messages sent in them: 3, ")),
        "{seen}"
    );
}

#[test]
fn a_family_turn_places_a_call_and_hears_whether_they_picked_up() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    w.answers(Ok(json!({
        "call_id": "CA1", "to": "+15550142", "from": "+15550199", "outcome": "answered"
    })));
    let (error, text) = w.call(
        Trust::Family,
        json!({"to": " +15550142 ", "purpose": "to confirm Friday's order", "opening": " Hi, it's Robin. "}),
    );
    assert!(!error, "{text}");
    let receipt: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["outcome"], "answered");
    assert!(
        receipt["note"]
            .as_str()
            .unwrap()
            .contains("`voice_pstn:CA1`"),
        "{receipt}"
    );
    let asked = w.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["to"], "+15550142");
    assert_eq!(asked[0]["purpose"], "to confirm Friday's order");
    assert_eq!(asked[0]["opening"], "Hi, it's Robin.");
    assert!(
        asked[0]["key"]
            .as_str()
            .unwrap()
            .starts_with("tool:voice_call:owner:")
    );

    // They ring back, with no friend record: the turn hears which call it is about.
    let mut back = InboundParams {
        idempotency_key: "ring".into(),
        transport: "voice_pstn".into(),
        conversation_id: "CA-BACK".into(),
        thread_id: None,
        sender_external_id: "+15550142".into(),
        sent_at: 1,
        content_blocks: vec![ContentBlock::Text {
            text: "[call connected]".into(),
        }],
        attachments: vec![],
        transport_meta: json!({"direction": "inbound"}),
    };
    let plugin = w.plugin.as_ref().unwrap();
    assert!(plugin.send_inbound(&back).unwrap().accepted);
    assert!(w.daemon.sense_host().unwrap().wait_idle(WAIT));
    let heard = std::fs::read_dir(w.root.join("state/sessions")).unwrap();
    let mut heard = heard.filter_map(|f| std::fs::read_to_string(f.unwrap().path()).ok());
    assert!(heard.any(|h| h.contains("You called to: to confirm Friday's order.")));
    back.sender_external_id = "+15550146".into();
    back.conversation_id = "CA-WHO".into();
    back.idempotency_key = "ring-2".into();
    assert!(!plugin.send_inbound(&back).unwrap().accepted);

    // Nobody picks up, or it is still ringing: the receipt says so and what it means.
    w.answers(Ok(json!({"call_id": "CA2", "outcome": "no-answer"})));
    let (_, missed) = w.call(Trust::Family, json!({"to": "+15550143", "opening": "Hi!"}));
    assert!(missed.contains("they didn't pick up"), "{missed}");
    w.answers(Ok(json!({"call_id": "CA3", "outcome": "ringing"})));
    let (_, ringing) = w.call(Trust::Family, json!({"to": "+15550144", "opening": "Hi!"}));
    assert!(ringing.contains("still ringing"), "{ringing}");

    // The sense's refusal comes back as the tool's error, in its own words.
    w.answers(Err(RpcError::new(
        code::INVALID_PARAMS,
        "`to` must be a phone number in E.164 form",
    )));
    let (error, refused) = w.call(Trust::Family, json!({"to": "555-0142", "opening": "Hi!"}));
    assert!(error);
    assert!(
        refused.contains("E.164") && !refused.contains("rung"),
        "{refused}"
    );
    // When it can't say whether it dialed, the agent hears what that means.
    w.answers(Err(RpcError::new(
        code::UNCONFIRMED,
        "could not reach Twilio",
    )));
    let (_, unsure) = w.call(Trust::Family, json!({"to": "+15550145", "opening": "Hi!"}));
    assert!(unsure.contains("may have rung"), "{unsure}");
}

#[test]
fn a_call_refused_before_dialing_can_be_retried_but_an_unconfirmed_call_cannot() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    let call = json!({"to": "+15550142", "opening": "Hi!"});
    w.answers(Err(RpcError::new(
        code::TERMINAL,
        "nobody was called: the answer callback reaches another phone line",
    )));
    let (error, refusal) = w.repeats(&call);
    assert!(
        error && refusal.starts_with("nobody was called"),
        "{refusal}"
    );
    assert!(!refusal.contains("may have rung"), "{refusal}");

    w.answers(Ok(json!({"call_id": "CA1", "outcome": "answered"})));
    let (error, answered) = w.repeats(&call);
    assert!(!error && answered.contains("answered"), "{answered}");
    let asked = w.asked();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["key"], asked[1]["key"]);

    for (number, code) in [
        ("+15550143", code::UNCONFIRMED),
        ("+15550144", code::RETRYABLE),
    ] {
        let uncertain = json!({"to": number, "opening": "Hi!"});
        w.answers(Err(RpcError::new(code, "could not reach Twilio")));
        assert!(w.repeats(&uncertain).1.contains("may have rung"));
        w.answers(Ok(json!({"call_id": "CA2", "outcome": "answered"})));
        let (error, refusal) = w.repeats(&uncertain);
        assert!(error && refusal.contains("may have rung"), "{refusal}");
    }
    assert_eq!(w.asked().len(), 4);
}

#[test]
fn only_family_may_call_and_only_through_a_sense_that_can() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    let (error, text) = w.call(Trust::Friend, json!({"to": "+15550142", "opening": "Hi!"}));
    assert!(error);
    assert!(text.contains("needs Family trust"), "{text}");
    let (error, text) = w.call(Trust::Family, json!({}));
    assert!(error);
    assert!(text.contains("`to`"), "{text}");
    // Whoever picks up won't wait for the first words to be written.
    let (error, text) = w.call(Trust::Family, json!({"to": "+15550142"}));
    assert!(error);
    assert!(text.contains("`opening`"), "{text}");
    assert!(w.asked().is_empty());

    // A voice sense without a working media plane declares no place-call action.
    let unconfigured = World::new(&[]);
    let (error, text) =
        unconfigured.call(Trust::Family, json!({"to": "+15550142", "opening": "Hi!"}));
    assert!(error);
    assert!(text.contains("can't place calls right now"), "{text}");
    assert!(unconfigured.asked().is_empty());
}

/// Fills in both fields every time, whatever it is told.
struct FillsBoth;

impl ModelExecutor for FillsBoth {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let input = json!({"reason": "bye", "hang_up": "Bye!", "hang_up_silently": true});
        let events = vec![
            ModelEvent::Block(ModelBlock::tool_use("bye", "rest", input)),
            ModelEvent::Stop(StopReason::ToolUse),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[test]
fn an_agent_that_gives_last_words_too_can_still_end_a_call_they_cannot_be_spoken_on() {
    let w = World::with_model(&[ActionName::VoiceEndCall], Arc::new(FillsBoth));
    w.answers(Err(RpcError::new(code::RETRYABLE, "The voice broke off")));
    *w.phone.wordless.lock().unwrap() = Some(json!({"ended": true}));
    let results = w.on_call("CA1", "Bye!");
    assert!(results[0].0, "{results:?}");
    assert!(
        results[1]
            .1
            .ends_with("bye; you hung up without another word"),
        "{results:?}"
    );
    let asked = w.asked();
    let words: Vec<_> = asked.iter().map(|a| &a["last_words"]).collect();
    assert_eq!(words, ["Bye!", ""]);
}

/// A daemon whose voice may hold a call by itself, and which picks up one that brings `news`.
fn a_voice_that_talks(news: Vec<Value>) -> World {
    let w = World::new(&[ActionName::VoicePlaceCall, ActionName::VoiceFollow]);
    w.answers(Ok(
        json!({"call_id": "CA1", "to": "+15550142", "from": "+15550199",
        "outcome": "answered", "talks": true}),
    ));
    w.phone
        .news
        .lock()
        .unwrap()
        .extend(news.into_iter().map(Ok));
    w
}

fn asks(id: &str, question: &str, said: &str) -> Value {
    json!({"news": "asks", "question": {"id": id, "text": question}, "said": [said]})
}

#[test]
fn a_call_the_voice_holds_brings_its_questions_and_then_all_that_was_said() {
    let said = json!(["You: Hi!", "They: What name?", "You: Rivers."]);
    let w = a_voice_that_talks(vec![
        json!({"news": "none"}),
        asks("q1", "What name is it for?", "They: What name?"),
    ]);
    let place = json!({"to": "+15550142", "purpose": "to book dinner", "opening": "Hi!"});
    let (error, text) = w.call(Trust::Family, place.clone());
    assert!(!error, "{text}");
    assert_eq!(w.asked()[0]["follow"], true);
    let asked: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(asked["call_id"], "CA1");
    assert_eq!(asked["outcome"], "asks");
    assert_eq!(asked["question"], "What name is it for?");
    assert_eq!(asked["said"], json!(["They: What name?"]));

    // The answer goes to the question it was given for, and the next news comes back.
    let key = w.asked()[0]["key"].clone();
    w.phone
        .news
        .lock()
        .unwrap()
        .extend([Ok(json!({"news": "over", "said": said,
        "seconds": 42, "ended_by": "you", "key": key,
        "unheard": "what came of \"What name is it for?\""}))]);
    let (error, text) = w.call(
        Trust::Family,
        json!({"call_id": "CA1", "answer": " Rivers "}),
    );
    assert!(!error, "{text}");
    let over: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (
            &over["outcome"],
            &over["said"],
            &over["seconds"],
            &over["ended_by"]
        ),
        (&json!("over"), &said, &json!(42), &json!("you"))
    );
    let note = over["note"].as_str().unwrap();
    assert!(note.contains("may not have heard what came of"), "{note}");
    let follows = w.phone.follows.lock().unwrap().clone();
    assert!(follows[0].get("answer").is_none(), "{follows:?}");
    let given = &follows.last().unwrap()["answer"];
    assert_eq!(
        (&given["id"], &given["text"]),
        (&json!("q1"), &json!("Rivers"))
    );
    assert_eq!(w.asked().len(), 1, "it rang once");

    // The words are written down under the call's own key, which a repeat brings back.
    let host = w.daemon.sense_host().unwrap();
    let row = host
        .store()
        .get_side_effect(key.as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(row.status, SideEffectStatus::Receipt);
    assert_eq!(row.receipt.unwrap()["said"], said);
}

#[test]
fn an_answer_to_a_call_from_before_a_restart_finds_its_question() {
    let w = a_voice_that_talks(vec![
        json!({"news": "none"}),
        asks("q4", "And the time?", "They: At?"),
        json!({"news": "none"}),
        json!({"news": "none"}),
        json!({"news": "over", "said": [], "seconds": 9, "ended_by": "you"}),
    ]);
    let say = |text: &str| {
        let answer = json!({"call_id": "CA1", "answer": text});
        let (error, text) = w.call(Trust::Family, answer);
        assert!(!error, "{text}");
        text
    };
    // Nothing here knows what was asked, so the voice takes it for whatever it waits for.
    let text = say("Friday");
    assert!(text.contains("And the time?"), "{text}");
    let given = |at: usize| w.phone.follows.lock().unwrap()[at]["answer"].clone();
    assert_eq!(given(0)["text"], "Friday");
    assert_eq!((given(0).get("id"), given(0).get("note")), (None, None));
    assert!(given(1).is_null(), "it is given once");

    // Then it is known again, and what answers no question is a note, never the answer to one the
    // agent hasn't seen.
    w.phone.news.lock().unwrap().pop_front();
    let (_, over) = w.call(
        Trust::Family,
        json!({"call_id": "CA1", "answer": "At eight"}),
    );
    assert!(over.contains("over"), "{over}");
    assert_eq!(given(2)["id"], "q4");
    assert_ne!(given(2)["once"], given(0)["once"]);

    // A call the sense knows nothing of says so.
    let gone = RpcError::new(code::TERMINAL, "nothing is known of that call any more");
    w.phone.news.lock().unwrap().push_back(Err(gone));
    let (error, text) = w.call(Trust::Family, json!({"call_id": "CA9"}));
    assert!(error && text.contains("nothing is known"), "{text}");
    assert!(text.contains("CA9"), "{text}");
    let (error, text) = w.call(Trust::Friend, json!({"call_id": "CA1", "answer": "Friday"}));
    assert!(error && text.contains("needs Family trust"), "{text}");
}

/// The agent can put the voice right without being asked anything.
#[test]
fn a_word_nobody_asked_for_reaches_the_voice_as_a_note() {
    let quiet = || Ok(json!({"news": "none"}));
    let over = || Ok(json!({"news": "over", "said": [], "seconds": 9, "ended_by": "you"}));
    let w = a_voice_that_talks(vec![asks("q1", "Which day?", "They: When?")]);
    let (_, text) = w.call(Trust::Family, json!({"to": "+15550142", "opening": "Hi!"}));
    assert!(text.contains("Which day?"), "{text}");
    let more = |news: Vec<Result<Value, RpcError>>| w.phone.news.lock().unwrap().extend(news);
    let cancel = CancelToken::new();
    // Answered, and then a message comes before there is news.
    let answer = json!({"call_id": "CA1", "answer": "Friday"});
    let mut req = TurnRequest::new("owner", &format!("/tool voice_call {answer}"));
    req.trust = Trust::Family;
    more(vec![quiet()]);
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| {
            let model = Arc::new(SyntheticModel);
            w.daemon
                .run_turn_unjournaled_arc(&req, model, cancel.clone())
        });
        let until = std::time::Instant::now() + WAIT;
        while w.phone.follows.lock().unwrap().len() < 3 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        cancel.steer("It's the wrong number!");
        turn.join().unwrap().unwrap();
    });
    let before = w.phone.follows.lock().unwrap().len();
    more(vec![quiet(), over()]);
    let wrong = json!({"call_id": "CA1", "answer": "Wrong number: apologise and hang up"});
    let (error, text) = w.call(Trust::Family, wrong);
    assert!(!error && text.contains("over"), "{text}");
    let follows = w.phone.follows.lock().unwrap().clone();
    let given = &follows[before]["answer"];
    assert_eq!(given["note"], true, "{given}");
    assert_eq!(given.get("id"), None);
}

/// A daemon that stopped during a call only knows that it asked for one.
#[test]
fn a_call_asked_for_again_after_a_restart_goes_on_and_rings_nobody() {
    let can = [ActionName::VoicePlaceCall, ActionName::VoiceFollow];
    let mut w = a_voice_that_talks(vec![]);
    let broke = RpcError::new(code::TERMINAL, "the daemon stopped here");
    w.phone.news.lock().unwrap().push_back(Err(broke));
    let place = json!({"to": "+15550142", "purpose": "to book dinner", "opening": "Hi!"});
    assert!(w.repeats(&place).0);
    let key = w.asked()[0]["key"].as_str().unwrap().to_string();
    let row = |w: &World| {
        let host = w.daemon.sense_host().unwrap();
        host.store().get_side_effect(&key).unwrap().unwrap()
    };
    assert_eq!(row(&w).status, SideEffectStatus::Unknown);

    w.restarts(&can);
    let from = w.phone.follows.lock().unwrap().len();
    let more = |w: &World, news: Value| w.phone.news.lock().unwrap().push_back(Ok(news));
    more(&w, json!({"news": "none", "call_id": "CA1"}));
    let mut question = asks("q1", "Which day?", "They: When?");
    question["call_id"] = json!("CA1");
    more(&w, question);
    let (error, text) = w.repeats(&place);
    assert!(!error, "{text}");
    let asked: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (&asked["call_id"], &asked["question"]),
        (&json!("CA1"), &json!("Which day?"))
    );
    let follows = w.phone.follows.lock().unwrap()[from..].to_vec();
    assert_eq!(follows[0], json!({"key": key}));
    assert_eq!(follows[1], json!({"call_id": "CA1"}));
    // Nothing is settled before the end, or all that was said would be lost.
    assert_eq!(row(&w).receipt, None);

    // Once more, at its end; then from what was written down.
    let said = json!(["You: Hi!", "They: Friday it is."]);
    more(
        &w,
        json!({"news": "over", "call_id": "CA1", "said": said, "seconds": 9,
        "ended_by": "them", "key": key}),
    );
    let (error, text) = w.repeats(&place);
    assert!(!error && text.contains("Friday it is."), "{text}");
    assert_eq!(row(&w).receipt.unwrap()["said"], said);
    let looks = w.phone.follows.lock().unwrap().len();
    let (_, text) = w.repeats(&place);
    assert!(
        text.contains("Friday it is.") && text.contains("replayed"),
        "{text}"
    );
    assert_eq!(w.phone.follows.lock().unwrap().len(), looks);
    assert_eq!(w.asked().len(), 1, "it rang once");
}

#[test]
fn a_call_nothing_is_known_of_is_not_dialed_again() {
    let w = a_voice_that_talks(vec![]);
    let gone = || RpcError::new(code::TERMINAL, "nothing is known of that call any more");
    w.phone
        .news
        .lock()
        .unwrap()
        .extend([Err(gone()), Err(gone())]);
    let place = json!({"to": "+15550142", "opening": "Hi!"});
    assert!(w.repeats(&place).0);
    let (error, text) = w.repeats(&place);
    assert!(error && text.contains("may have rung"), "{text}");
    assert!(text.contains("nothing is known"), "{text}");
    assert_eq!(w.asked().len(), 1);
}

/// What the voice says to a daemon it has lost is lost, so it is asked again at once.
#[test]
fn a_lost_connection_is_not_waited_on() {
    for during in [ActionName::VoicePlaceCall, ActionName::VoiceFollow] {
        let w = a_voice_that_talks(vec![json!({"news": "over", "call_id": "CA1",
            "said": ["You: Hi!"], "seconds": 9, "ended_by": "them"})]);
        let (done, held) = channel();
        *w.phone.held.lock().unwrap() = Some((during, held));
        std::thread::scope(|scope| {
            let call = scope.spawn(|| {
                let place = json!({"to": "+15550142", "opening": "Hi!"});
                w.call(Trust::Family, place)
            });
            crate::patience::until("the phone was asked", || {
                w.phone.held.lock().unwrap().is_none()
            });
            let hang = w.phone.hang.lock().unwrap().clone();
            let began = std::time::Instant::now();
            hang.unwrap()();
            let (error, text) = call.join().unwrap();
            assert!(!error && text.contains("You: Hi!"), "{text}");
            assert!(
                began.elapsed() < AT_ONCE,
                "{during:?}: {:?}",
                began.elapsed()
            );
        });
        drop(done);
        assert_eq!(w.asked().len(), 1, "it rang once");
    }
}

#[test]
fn a_voice_that_cannot_talk_is_not_asked_to_or_followed() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    w.answers(Ok(json!({"call_id": "CA1", "outcome": "answered"})));
    let (_, text) = w.call(Trust::Family, json!({"to": "+15550142", "opening": "Hi!"}));
    assert!(text.contains("`voice_pstn:CA1`"), "{text}");
    assert_eq!(w.asked()[0].get("follow"), None);
    assert!(w.phone.follows.lock().unwrap().is_empty());
}

/// Stopping the turn that phoned leaves the call to the voice.
#[test]
fn a_stopped_turn_leaves_the_call_going() {
    let w = a_voice_that_talks(vec![]);
    let place = json!({"to": "+15550142", "opening": "Hi!"});
    let mut req = TurnRequest::new("owner", &format!("/tool voice_call {place}"));
    req.trust = Trust::Family;
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| {
            let model = Arc::new(SyntheticModel);
            w.daemon
                .run_turn_unjournaled_arc(&req, model, cancel.clone())
        });
        let until = std::time::Instant::now() + WAIT;
        while w.phone.follows.lock().unwrap().is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        cancel.cancel();
        assert!(
            !w.phone.follows.lock().unwrap().is_empty(),
            "nobody followed"
        );
        let began = std::time::Instant::now();
        let _ = turn.join().unwrap();
        assert!(began.elapsed() < AT_ONCE);
    });
}

/// Whoever writes while the agent is on the phone is read at once, and the call goes on.
#[test]
fn a_message_during_a_call_is_read_and_the_call_goes_on() {
    let w = a_voice_that_talks(vec![]);
    let place = json!({"to": "+15550142", "opening": "Hi!"});
    let mut req = TurnRequest::new("owner", &format!("/tool voice_call {place}"));
    req.trust = Trust::Family;
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| {
            let model = Arc::new(SyntheticModel);
            w.daemon
                .run_turn_unjournaled_arc(&req, model, cancel.clone())
        });
        let until = std::time::Instant::now() + WAIT;
        while w.phone.follows.lock().unwrap().is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        let began = std::time::Instant::now();
        cancel.steer("Are you there?");
        while !turn.is_finished() && began.elapsed() < AT_ONCE {
            std::thread::sleep(Duration::from_millis(20));
        }
        let read = turn.is_finished();
        cancel.cancel();
        assert!(read, "the message waited for the call to end");
        assert_eq!(turn.join().unwrap().unwrap().status, "completed");
    });
    let path = w.root.join("state/sessions/owner.history.json");
    let history: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let mut results = Vec::new();
    tool_results(&history, &mut results);
    let on: Value = serde_json::from_str(&results[0].1).unwrap();
    assert_eq!(
        (&on["outcome"], &on["call_id"]),
        (&json!("on"), &json!("CA1"))
    );
    assert_eq!(w.asked().len(), 1, "it rang once");
}

/// A message can already be waiting when a call from before a restart is picked up again.
#[test]
fn a_message_waiting_as_a_call_is_picked_up_again_does_not_lose_it() {
    let can = [ActionName::VoicePlaceCall, ActionName::VoiceFollow];
    let mut w = a_voice_that_talks(vec![]);
    let broke = RpcError::new(code::TERMINAL, "the daemon stopped here");
    w.phone.news.lock().unwrap().push_back(Err(broke));
    let place = json!({"to": "+15550142", "opening": "Hi!"});
    assert!(w.repeats(&place).0);
    w.restarts(&can);
    let named = json!({"news": "none", "call_id": "CA1"});
    w.phone.news.lock().unwrap().push_back(Ok(named));
    let mut req = TurnRequest::new("owner", "Phone them");
    req.trust = Trust::Family;
    let cancel = CancelToken::new();
    let began = std::time::Instant::now();
    let model = Arc::new(SteersFirst(
        SameCall(place),
        cancel.clone(),
        AtomicUsize::new(0),
    ));
    w.daemon
        .run_turn_unjournaled_arc(&req, model, cancel.clone())
        .unwrap();
    assert!(began.elapsed() < AT_ONCE, "{:?}", began.elapsed());
    let (error, text) = w.last_result();
    assert!(!error, "{text}");
    let on: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (&on["outcome"], &on["call_id"]),
        (&json!("on"), &json!("CA1"))
    );
    assert_eq!(w.asked().len(), 1, "it rang once");
}

/// Nobody picked up while the connection was down.
#[test]
fn a_call_nobody_answered_meanwhile_says_so_and_is_settled() {
    let w = a_voice_that_talks(vec![]);
    let broke = RpcError::new(code::TERMINAL, "the daemon stopped here");
    w.phone.news.lock().unwrap().push_back(Err(broke));
    let place = json!({"to": "+15550142", "opening": "Hi!"});
    assert!(w.repeats(&place).0);
    let key = w.asked()[0]["key"].clone();
    let missed = json!({"news": "unanswered", "call_id": "CA1", "to": "+15550142",
        "from": "+15550199", "outcome": "no-answer", "key": key});
    w.phone.news.lock().unwrap().push_back(Ok(missed));
    for replayed in [false, true] {
        let (error, text) = w.repeats(&place);
        assert!(!error, "{text}");
        assert!(
            text.contains("no-answer") && text.contains("nothing was said"),
            "{text}"
        );
        assert_eq!(text.contains("replayed"), replayed, "{text}");
    }
    assert_eq!(w.asked().len(), 1, "it rang once");
}

const NORA: &str = "+15550147";

/// Everything Nora is sent in her chats, and whether a send that was cut off is given up.
#[derive(Default)]
struct Texts(Mutex<Vec<String>>, AtomicBool);

impl SenseHandler for Texts {
    fn outbound(&self, message: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap();
        sent.push(message.text);
        Ok(DeliveryReceipt {
            external_message_id: format!("text-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }

    fn recover_outbound(&self, message: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        match self.1.load(Ordering::SeqCst) {
            true => Err(RpcError::new(code::UNSUPPORTED, "it may have gone")),
            false => self.outbound(message),
        }
    }
}

/// Keeps what is brought to a chat, and makes these calls once it has read it: Nora, by default.
#[derive(Default)]
struct RingsHer(Mutex<Vec<String>>, Mutex<Vec<Value>>);

impl ModelExecutor for RingsHer {
    fn complete(&self, req: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
        if !last.contains("[brought here by your session ") {
            return SyntheticModel.complete(req, c);
        }
        self.0.lock().unwrap().push(last);
        let mut rings = self.1.lock().unwrap().clone();
        if rings.is_empty() {
            rings.push(json!({"to": NORA, "opening": "Hi Nora, it's me."}));
        }
        let calls = rings.into_iter().enumerate().map(|(n, ring)| {
            let id = format!("ring-{n}");
            ModelEvent::Block(ModelBlock::tool_use(&id, "voice_call", ring))
        });
        let mut events: Vec<_> = calls.collect();
        events.push(ModelEvent::Stop(StopReason::ToolUse));
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// An agent that phones and texts, and knows Nora at `trust`.
struct Known {
    w: World,
    model: Arc<RingsHer>,
    texts: Arc<Texts>,
    line: SenseClient,
}

impl Known {
    fn new(trust: &str) -> Known {
        let model = Arc::new(RingsHer::default());
        let executor = Arc::clone(&model) as Arc<dyn ModelExecutor>;
        let mut k = Known::with(trust, executor);
        k.model = model;
        k
    }

    fn with(trust: &str, executor: Arc<dyn ModelExecutor>) -> Known {
        let senses = json!({"imessage": {"enabled": true}, "voice": {"enabled": true}});
        let w = World::with_senses(senses, &[ActionName::VoicePlaceCall], executor);
        let nora = json!({
            "id": "friend-nora",
            "name": "Nora",
            "trustLevel": trust,
            "externalIds": [{"provider": "imessage", "externalId": NORA}],
        });
        write(&w.root, "friends/friend-nora.json", &nora.to_string());
        w.answers(Ok(
            json!({"call_id": "CA1", "to": NORA, "outcome": "answered"}),
        ));
        let texts = Arc::new(Texts::default());
        let line = Known::line(&w, &texts);
        Known {
            w,
            model: Arc::default(),
            texts,
            line,
        }
    }

    fn line(w: &World, texts: &Arc<Texts>) -> SenseClient {
        let (_, token) = ensure_sense_token(&w.root, "imessage").unwrap();
        let host = w.daemon.sense_host().unwrap();
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        };
        let line = SenseClient::start(
            ClientConfig::new("imessage", &token, Capabilities::default()),
            Arc::new(connector),
            Arc::clone(texts) as Arc<dyn SenseHandler>,
            Arc::new(NullSink),
        );
        assert!(line.wait_connected(WAIT));
        line
    }

    /// Nora's app goes away, and the host sees it go.
    fn hangs_up(&self) {
        self.line.shutdown();
        let host = self.w.daemon.sense_host().unwrap();
        let since = std::time::Instant::now();
        while host.is_connected("imessage") {
            assert!(since.elapsed() < WAIT, "the line never closed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Nora writes `text` in `chat`, a group or her own, and its turn ends.
    fn writes(&self, chat: &str, group: bool, text: &str) {
        self.sends(chat, text, json!({"is_group": group}));
    }

    fn sends(&self, chat: &str, text: &str, transport_meta: Value) {
        self.sends_as(NORA, chat, text, transport_meta);
    }

    fn sends_as(&self, who: &str, chat: &str, text: &str, transport_meta: Value) {
        self.sends_only(who, chat, text, transport_meta);
        self.idle();
    }

    fn sends_only(&self, who: &str, chat: &str, text: &str, transport_meta: Value) {
        let n = self.w.turns.fetch_add(1, Ordering::SeqCst);
        let text = InboundParams {
            idempotency_key: format!("text-{n}"),
            transport: "imessage".into(),
            conversation_id: chat.into(),
            thread_id: None,
            sender_external_id: who.into(),
            sent_at: 1_000,
            content_blocks: vec![ContentBlock::Text { text: text.into() }],
            attachments: vec![],
            transport_meta,
        };
        self.line.send_inbound(&text).unwrap();
    }

    fn idle(&self) {
        assert!(self.w.daemon.sense_host().unwrap().wait_idle(WAIT));
    }

    /// Another session rings `to`: the result, once whatever it started is over.
    fn rung_from_elsewhere(&self, to: &str) -> Value {
        let call = json!({"to": to, "opening": "Is Friday fine?", "purpose": "to settle dinner"});
        let (error, text) = self.w.call(Trust::Family, call);
        assert!(!error, "{text}");
        self.idle();
        serde_json::from_str(&text).unwrap()
    }

    fn brought(&self) -> Vec<String> {
        self.model.0.lock().unwrap().clone()
    }
}

impl Drop for Known {
    fn drop(&mut self) {
        self.line.shutdown();
    }
}

#[test]
fn a_call_to_somebody_with_a_chat_goes_in_it_and_its_turn_rings() {
    let k = Known::new("family");
    k.writes("nora", false, "hello");
    let said = k.rung_from_elsewhere(NORA);
    assert_eq!(
        (&said["handed"], &said["sense"], &said["conversation_id"]),
        (&json!(true), &json!("imessage"), &json!("nora")),
        "{said}"
    );
    let brought = k.brought();
    assert_eq!(brought.len(), 1);
    for part in ["session owner", NORA, "Is Friday fine?", "to settle dinner"] {
        assert!(brought[0].contains(part), "{part} in {brought:?}");
    }
    assert!(
        !brought[0].contains("share this number"),
        "only she has it: {brought:?}"
    );
    // Only the chat's own turn rang, in its own words.
    let rung = k.w.asked();
    assert_eq!(rung.len(), 1, "{rung:?}");
    assert_eq!(rung[0]["opening"], "Hi Nora, it's me.");
    assert_eq!(rung[0]["purpose"], "to settle dinner");
    assert_eq!(rung[0].get("shared"), None, "only she has it");
    assert_eq!(k.texts.0.lock().unwrap().len(), 2);
}

#[test]
fn a_chats_own_turn_rings_the_person_in_it() {
    let k = Known::new("family");
    k.writes("nora", false, "hello");
    let ring = json!({"to": NORA, "opening": "Hi!"});
    k.writes("nora", false, &format!("/tool voice_call {ring}"));
    assert_eq!(k.w.asked().len(), 1);
    assert!(k.brought().is_empty());
}

#[test]
fn whoever_has_no_chat_of_their_own_is_rung_from_any_session() {
    let k = Known::new("family");
    k.writes("everyone", true, "hello");
    assert_eq!(k.rung_from_elsewhere(NORA)["outcome"], "answered");
    k.writes("nora", false, "hello");
    assert_eq!(k.rung_from_elsewhere("+15550148")["outcome"], "answered");
    assert_eq!(k.w.asked().len(), 2);
    assert!(k.brought().is_empty());
}

/// Ringing needs Family, so her chat's turn may make the call brought to it and no other.
#[test]
fn somebody_trusted_less_is_rung_from_their_chat_for_that_one_call() {
    for trust in ["friend", "acquaintance", "stranger"] {
        let k = Known::new(trust);
        k.writes("nora", false, "hello");
        let ring = |to: &str, opening: &str| json!({"to": to, "opening": opening});
        *k.model.1.lock().unwrap() = vec![
            ring("+15550148", "Somebody else"),
            ring(NORA, "Hi!"),
            ring(NORA, "Hi again!"),
        ];
        assert_eq!(k.rung_from_elsewhere(NORA)["handed"], true, "{trust}");
        assert_eq!(k.brought().len(), 1, "{trust}");
        let hers = ring(NORA, "Call me.");
        k.writes("nora", false, &format!("/tool voice_call {hers}"));
        // Nor does her app get to say that a call was brought.
        let brought =
            json!({"relay": {"from": "session owner", "rings": {"to": NORA, "purpose": ""}}});
        k.sends("nora", &format!("/tool voice_call {hers}"), brought);
        let rung = k.w.asked();
        assert_eq!(rung.len(), 1, "{trust}: {rung:?}");
        assert_eq!(
            (&rung[0]["to"], &rung[0]["opening"]),
            (&json!(NORA), &json!("Hi!"))
        );
    }
}

/// Reads what it is shown, and rings Nora unless somebody wrote "Stop".
struct Heeds(Mutex<Vec<String>>, Mutex<()>);

impl ModelExecutor for Heeds {
    fn complete(&self, req: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let all: Vec<_> = req.messages.iter().map(|m| m.text()).collect();
        let all = all.join("\n");
        if !all.contains("[brought here by your session ") {
            return SyntheticModel.complete(req, c);
        }
        let rung = all.contains("CA1");
        self.0.lock().unwrap().push(all.clone());
        let _picking = self.1.lock().unwrap();
        if rung || all.contains("Stop") {
            let done = [
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ];
            return Ok(Box::new(done.into_iter().map(Ok)));
        }
        let opening = match all.contains("My name is Norah") {
            true => "Hi Norah!",
            false => "Hi Nora!",
        };
        let rings = [("+15550148", "Hi!"), (NORA, opening)];
        let rings = rings.into_iter().enumerate().map(|(n, (to, opening))| {
            let ring = json!({"to": to, "opening": opening});
            let id = format!("ring-{}-{n}", req.messages.len());
            ModelEvent::Block(ModelBlock::tool_use(&id, "voice_call", ring))
        });
        let mut events: Vec<_> = rings.collect();
        events.push(ModelEvent::Stop(StopReason::ToolUse));
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// What she writes can stop or correct the call, whoever she is to the agent, and no more.
#[test]
fn what_she_writes_while_her_call_is_decided_is_read_before_it_rings() {
    for trust in ["friend", "stranger"] {
        for (words, opening) in [
            ("Stop, don't call me.", None),
            ("My name is Norah.", Some("Hi Norah!")),
        ] {
            let model = Arc::new(Heeds(Mutex::default(), Mutex::default()));
            let k = Known::with(trust, Arc::clone(&model) as _);
            k.writes("nora", false, "hello");
            // Her chat's turn has read what was brought, and can't go on until this is let go.
            let picking = model.1.lock().unwrap();
            let call = json!({"to": NORA, "opening": "Is Friday fine?"});
            assert!(!k.w.call(Trust::Family, call).0);
            let since = std::time::Instant::now();
            while model.0.lock().unwrap().is_empty() {
                assert!(since.elapsed() < WAIT, "{trust}: nothing was brought");
                std::thread::sleep(Duration::from_millis(20));
            }
            k.sends_only(NORA, "nora", words, json!({}));
            drop(picking);
            k.idle();
            let rung = k.w.asked();
            let said: Vec<_> = rung.iter().map(|c| (&c["to"], &c["opening"])).collect();
            let expected = opening.map(|words| (json!(NORA), json!(words)));
            let expected: Vec<_> = expected.iter().map(|(to, words)| (to, words)).collect();
            assert_eq!(said, expected, "{trust}: {words}");
            // The agent's own turns are still told that a stranger wrote: this and her hello.
            let store = k.w.daemon.sense_host().unwrap().store().clone();
            const HELD: &str = "SELECT CAST(count(*) AS TEXT) FROM side_effect_journal
                WHERE idempotency_key LIKE 'stranger:%'";
            let held = store.find_payload(HELD, &[]).unwrap();
            let strange = if trust == "stranger" { 2 } else { 0 };
            assert_eq!(held, Some(json!(strange)), "{trust}: {words}");
        }
    }
}

/// So can what she wrote before the turn began, while the call waited for it.
#[test]
fn what_she_writes_while_her_call_waits_is_read_before_it_rings() {
    for trust in ["friend", "stranger"] {
        let model = Arc::new(Heeds(Mutex::default(), Mutex::default()));
        let k = Known::with(trust, Arc::clone(&model) as _);
        k.writes("nora", false, "hello");
        let host = k.w.daemon.sense_host().unwrap();
        host.notices().set_paused(true, 1).unwrap();
        assert_eq!(k.rung_from_elsewhere(NORA)["handed"], true, "{trust}");
        k.writes("nora", false, "Stop, don't call me.");
        host.notices().set_paused(false, 2).unwrap();
        host.poll_outage_replays();
        k.idle();
        assert!(!model.0.lock().unwrap().is_empty(), "{trust}: no turn ran");
        assert!(k.w.asked().is_empty(), "{trust}: {:?}", k.w.asked());
    }
}

/// Warns the turn itself once the model has picked the call this many times, past the check that
/// starts it over.
struct Warned(Heeds, usize);

impl ModelExecutor for Warned {
    fn complete(&self, req: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let picked = self.0.complete(req, c);
        if self.0.0.lock().unwrap().len() == self.1 {
            c.steer("Stop, don't call me.");
        }
        picked
    }
}

/// The last look comes after the call is picked, since a phone can't be unrung.
#[test]
fn what_arrives_once_the_call_is_picked_is_read_before_it_rings() {
    // The second time, the first try failed before anything rang.
    for picks in [1, 2] {
        let heeds = Heeds(Mutex::default(), Mutex::default());
        let model = Arc::new(Warned(heeds, picks));
        let k = Known::with("stranger", Arc::clone(&model) as _);
        k.writes("nora", false, "hello");
        k.w.answers(Err(RpcError::new(code::INVALID_PARAMS, "no line is free")));
        assert_eq!(k.rung_from_elsewhere(NORA)["handed"], true);
        assert!(
            model.0.0.lock().unwrap().len() > picks,
            "it was never warned"
        );
        assert_eq!(k.w.asked().len(), picks - 1, "{:?}", k.w.asked());
    }
}

/// Her number may be saved for calls alone, and is the same one however it's written.
#[test]
fn a_number_written_another_way_is_still_the_call_put_there() {
    for trust in ["family", "friend"] {
        let k = Known::new(trust);
        let record = k.w.root.join("friends/friend-nora.json");
        let mut nora: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        nora["externalIds"] = json!([
            {"provider": "imessage", "externalId": "nora@example.com"},
            {"provider": "voice_pstn", "externalId": NORA},
        ]);
        std::fs::write(&record, nora.to_string()).unwrap();
        k.sends_as("nora@example.com", "nora", "hello", json!({}));
        let spaced = format!("{} {}", &NORA[..5], &NORA[5..]);
        let ring = |to: &str| json!({"to": to, "opening": "Hi!"});
        *k.model.1.lock().unwrap() = vec![ring(&spaced), ring(NORA)];
        assert_eq!(k.rung_from_elsewhere(NORA)["handed"], true, "{trust}");
        let rung = k.w.asked();
        assert_eq!(rung.len(), 1, "{trust}: {rung:?}");
        assert_eq!(rung[0]["to"], NORA);
    }
}

/// Her chat's turn always picks the first words, and only a Family one what the call is about.
#[test]
fn a_call_put_there_keeps_what_it_is_about_below_family() {
    let handed = "to settle dinner";
    for (trust, about) in [
        ("family", ["dinner", "the table on Friday", handed]),
        ("friend", [handed; 3]),
    ] {
        let k = Known::new(trust);
        k.writes("nora", false, "hello");
        k.w.answers(Err(RpcError::new(code::INVALID_PARAMS, "no line is free")));
        let ring = |why: &str| json!({"to": NORA, "opening": "Hi!", "purpose": why});
        *k.model.1.lock().unwrap() = vec![ring("dinner"), ring("the table on Friday"), ring("")];
        k.rung_from_elsewhere(NORA);
        let rung = k.w.asked();
        let why: Vec<_> = rung.iter().map(|c| c["purpose"].clone()).collect();
        assert_eq!(why, about, "{trust}");
        assert!(rung.iter().all(|c| c["opening"] == "Hi!"), "{rung:?}");
    }
}

/// It may have been rung already, by a version that rang from anywhere.
#[test]
fn a_call_that_began_before_the_chat_did_is_not_brought_there() {
    let k = Known::new("family");
    let ring = json!({"to": NORA, "opening": "Hi!"});
    assert!(!k.w.repeats(&ring).0);
    k.writes("nora", false, "hello");
    let (_, again) = k.w.repeats(&ring);
    assert!(again.contains("\"replayed\":true"), "{again}");
    assert_eq!(k.w.asked().len(), 1);
    assert!(k.brought().is_empty());
}

#[test]
fn a_call_for_a_paused_chat_waits_there_and_says_so() {
    for connected in [true, false] {
        let k = Known::new("family");
        k.writes("nora", false, "hello");
        let host = k.w.daemon.sense_host().unwrap();
        host.notices().set_paused(true, 1).unwrap();
        if !connected {
            k.hangs_up();
        }
        let said = k.rung_from_elsewhere(NORA);
        assert_eq!(said["handed"], true, "{said}");
        assert!(said["note"].as_str().unwrap().contains("paused"), "{said}");
        assert!(k.brought().is_empty() && k.w.asked().is_empty());
        host.notices().set_paused(false, 2).unwrap();
        host.poll_outage_replays();
        k.idle();
        assert_eq!(
            (k.brought().len(), k.w.asked().len()),
            (1, 1),
            "{connected}"
        );
    }
}

/// Only her app is down: its turn can think and ring, and what it writes her goes when it is back.
#[test]
fn a_chat_whose_app_is_down_still_rings() {
    for (trust, lost) in [
        ("family", false),
        ("friend", false),
        ("family", true),
        ("friend", true),
    ] {
        let mut k = Known::new(trust);
        k.texts.1.store(lost, Ordering::SeqCst);
        k.writes("nora", false, "hello");
        let before = k.texts.0.lock().unwrap().len();
        k.hangs_up();
        let said = k.rung_from_elsewhere(NORA);
        assert_eq!(said["handed"], true, "{said}");
        assert_eq!((k.brought().len(), k.w.asked().len()), (1, 1), "{trust}");
        let host = k.w.daemon.sense_host().unwrap();
        host.poll_outage_replays();
        k.idle();
        k.line = Known::line(&k.w, &k.texts);
        k.idle();
        // When what it wrote is given up as lost, it writes again, and doesn't ring again.
        assert_eq!(k.brought().len(), 1 + usize::from(lost), "{trust} {lost}");
        assert_eq!(k.w.asked().len(), 1, "{trust} {lost}");
        assert_eq!(
            k.texts.0.lock().unwrap().len(),
            before + 1,
            "{trust} {lost}"
        );
    }
}

/// A restart forgets what was waiting, and her app isn't there to bring it back.
#[test]
fn a_call_that_waited_in_a_chat_is_rung_after_a_restart_though_its_app_is_down() {
    for trust in ["family", "friend"] {
        let mut k = Known::new(trust);
        k.writes("nora", false, "hello");
        let pause = |k: &Known, on, at| {
            let host = k.w.daemon.sense_host().unwrap();
            host.notices().set_paused(on, at).unwrap();
        };
        pause(&k, true, 1);
        k.hangs_up();
        assert_eq!(k.rung_from_elsewhere(NORA)["handed"], true);
        let model = Arc::clone(&k.model) as Arc<dyn ModelExecutor>;
        k.w.restarts_with(&[ActionName::VoicePlaceCall], model);
        k.idle();
        assert!(k.brought().is_empty() && k.w.asked().is_empty());
        pause(&k, false, 2);
        k.w.daemon.sense_host().unwrap().poll_outage_replays();
        k.idle();
        assert_eq!((k.brought().len(), k.w.asked().len()), (1, 1), "{trust}");
        k.line = Known::line(&k.w, &k.texts);
        k.idle();
        assert_eq!((k.brought().len(), k.w.asked().len()), (1, 1), "{trust}");
    }
}

/// Whoever picks up could be either of them, so the call is settled with the one it is for.
#[test]
fn a_call_to_a_number_two_people_share_says_who_it_is_for() {
    let k = Known::new("family");
    k.writes("nora", false, "hello");
    let (error, why) = k.w.call(
        Trust::Family,
        json!({"to": NORA, "opening": "Hi!", "for": "Omar"}),
    );
    assert!(error && why.contains("Nora"), "one person has it: {why}");
    let omar = json!({
        "id": "friend-omar",
        "name": "Omar",
        "trustLevel": "family",
        "externalIds": [
            {"provider": "voice", "externalId": NORA},
            {"provider": "imessage", "externalId": "omar@example.com"},
        ],
    });
    write(&k.w.root, "friends/friend-omar.json", &omar.to_string());
    let ring = |who: Value| json!({"to": NORA, "opening": "Hi!", "for": who});
    for nobody in [Value::Null, json!("Kit")] {
        let (error, why) = k.w.call(Trust::Family, ring(nobody));
        assert!(error, "{why}");
        for part in ["Nobody was rung", "Nora", "Omar", "`for`"] {
            assert!(why.contains(part), "{part} in {why}");
        }
    }
    k.idle();
    assert!(k.brought().is_empty() && k.w.asked().is_empty());

    // He has no chat yet, so there is none to ask in.
    let (error, rang) = k.w.call(Trust::Family, ring(json!("Omar")));
    assert!(!error && rang.contains("answered"), "{rang}");
    let asked = k.w.asked();
    assert_eq!(asked.len(), 1);
    let told = |call: &Value, whose: &str| {
        let purpose = call["purpose"].as_str().unwrap();
        for part in [
            "Nora and Omar",
            whose,
            "who it is before you say anything private",
        ] {
            assert!(purpose.contains(part), "{part} in {purpose}");
        }
    };
    told(&asked[0], "for Omar");
    assert_eq!(asked[0]["shared"], true, "{}", asked[0]);

    k.sends_as(
        "omar@example.com",
        "omar",
        "hello",
        json!({"is_group": false}),
    );
    for (who, chat) in [("omar", "omar"), ("friend-nora", "nora")] {
        let (error, said) = k.w.call(Trust::Family, ring(json!(who)));
        assert!(!error, "{said}");
        let said: Value = serde_json::from_str(&said).unwrap();
        assert_eq!(said["conversation_id"], chat, "{said}");
        k.idle();
    }
    assert_eq!((k.brought().len(), k.w.asked().len()), (2, 3));
    // The chat's turn hears it before it picks the first words, and so does the voice on the call.
    for brought in k.brought() {
        for part in ["Nora and Omar", "anything private"] {
            assert!(brought.contains(part), "{part} in {brought}");
        }
    }
    told(&k.w.asked()[1], "for Omar");
    told(&k.w.asked()[2], "for Nora");
}

#[test]
fn a_call_brought_to_a_chat_that_shut_since_is_not_rung_as_well() {
    let k = Known::new("family");
    k.writes("nora", false, "hello");
    let ring = json!({"to": NORA, "opening": "Hi!"});
    assert!(k.w.repeats(&ring).1.contains("handed"));
    k.idle();
    let host = k.w.daemon.sense_host().unwrap();
    host.notices().set_paused(true, 1).unwrap();
    let (_, again) = k.w.repeats(&ring);
    assert!(again.contains("handed"), "{again}");
    assert_eq!(k.w.asked().len(), 1, "only her chat's turn rang");
}

#[test]
fn a_vouched_stranger_can_talk_and_sees_nothing_else() {
    const PIP: &str = "+15550100007";
    let k = Known::new("friend");
    let texts = || k.texts.0.lock().unwrap().clone();
    let group = || json!({"is_group": true, "participants": [NORA, PIP]});
    k.writes("nora", false, "The surprise is a red canoe");
    k.sends_as(PIP, "dinner", "What time is dinner?", group());
    assert_eq!(texts().len(), 1, "a stranger starts nothing: {:?}", texts());

    // Pip can't vouch for himself, and Nora can.
    let word = format!("/tool vouch_for {}", json!({"address": PIP}));
    k.sends_as(PIP, "dinner", &word, group());
    assert_eq!(texts().len(), 1, "{:?}", texts());
    k.sends("dinner", &word, group());
    assert_eq!(texts().len(), 2);
    k.sends_as(PIP, "dinner", "What time is dinner?", group());
    assert_eq!(texts().len(), 3, "{:?}", texts());

    // Nothing from Nora's own chat reaches him, by any way of reading other chats.
    for tool in [
        "peek_session {\"session\": \"imessage:nora\"}",
        "desk_search {\"query\": \"canoe\"}",
        "arc_query {\"table\": \"sessions\"}",
    ] {
        let before = results(&k.w.root).len();
        k.sends_as(PIP, "dinner", &format!("/tool {tool}"), group());
        let made = results(&k.w.root);
        assert!(made.len() > before, "{tool} was never called");
        let refused = made.iter().filter(|(error, _)| *error).count();
        assert!(refused >= made.len() - before, "{tool}: {made:?}");
    }
    assert!(
        !texts()[1..].iter().any(|t| t.contains("canoe")),
        "{:?}",
        texts()
    );

    // Writing directly from the same number, he is a stranger still.
    let before = texts().len();
    k.sends_as(PIP, "pip", "And where?", Value::Null);
    assert_eq!(texts().len(), before);

    // Once Nora takes it back, he is one in the group too.
    let back = json!({"address": PIP, "take_back": true});
    k.sends("dinner", &format!("/tool vouch_for {back}"), group());
    let before = texts().len();
    k.sends_as(PIP, "dinner", "Hello?", group());
    assert_eq!(texts().len(), before);
}

/// What every tool call in the group at dinner came to.
fn results(root: &Path) -> Vec<(bool, String)> {
    let mut all = Vec::new();
    for file in std::fs::read_dir(root.join("state/sessions")).unwrap() {
        let path = file.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name.contains("dinner") && name.ends_with(".history.json") {
            let history = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            tool_results(&history, &mut all);
        }
    }
    all
}
