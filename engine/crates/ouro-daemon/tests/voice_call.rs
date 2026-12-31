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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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
}

impl SenseHandler for Phone {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(self.refusal.lock().unwrap().clone())
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        self.asked.lock().unwrap().push(req.args.clone());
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
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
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
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "voice").unwrap();
        let phone = Arc::new(Phone {
            asked: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(json!({}))),
            wordless: Mutex::new(None),
            refusal: Mutex::new(RpcError::new(code::UNSUPPORTED, "not in this test")),
        });
        let actions = actions.iter().map(|a| a.as_str().to_string()).collect();
        let plugin = connect(&host, &token, Arc::clone(&phone), actions);
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            phone,
            turns: AtomicUsize::new(0),
        }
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
        let path = self
            .root
            .join("state/sessions")
            .join(format!("{session}.history.json"));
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
    let live = json!({"senses": [{"id": "voice", "connected": true}]});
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
