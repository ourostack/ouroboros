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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The voice plugin's side: every call it was asked to place, and what it answers.
struct Phone {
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
    /// Somebody is always on the line.
    fn live(&self) -> usize {
        1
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
                "senses": {"cli": {"enabled": true}, "voice": {"enabled": true}},
            })
            .to_string(),
        );
        write(&root, "psyche/SOUL.md", "Helpful, truthful, reversible.");
        let phone = Arc::new(Phone {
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
        self.plugin.take().unwrap().shutdown();
        self.daemon.sense_host().unwrap().shutdown();
        let (daemon, plugin) = start(&self.root, actions, Arc::new(SyntheticModel), &self.phone);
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
        let began = std::time::Instant::now();
        std::thread::scope(|scope| {
            let call = scope.spawn(|| {
                let place = json!({"to": "+15550142", "opening": "Hi!"});
                w.call(Trust::Family, place)
            });
            let until = began + WAIT;
            while w.phone.held.lock().unwrap().is_some() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            let hang = w.phone.hang.lock().unwrap().clone();
            hang.unwrap()();
            let (error, text) = call.join().unwrap();
            assert!(!error && text.contains("You: Hi!"), "{text}");
        });
        assert!(began.elapsed() < WAIT, "{during:?}: {:?}", began.elapsed());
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
        assert!(began.elapsed() < WAIT);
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
        while !turn.is_finished() && began.elapsed() < WAIT {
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
    assert!(began.elapsed() < WAIT, "{:?}", began.elapsed());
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
