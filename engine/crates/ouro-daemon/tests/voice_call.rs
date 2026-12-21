//! `voice_call` phones someone through the voice sense: a Family turn asks the sense to place
//! the call, waits to hear whether they picked up, and is told where the call goes on. Covers
//! the tool over a real sense host with a fake voice plugin connected to it.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, DeliveryReceipt, NullSink,
    OutboundParams, RpcError, SenseClient, SenseHandler, code,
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
}

impl SenseHandler for Phone {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "not in this test"))
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        assert_eq!(req.action, ActionName::VoicePlaceCall);
        self.asked.lock().unwrap().push(req.args.clone());
        match self.answer.lock().unwrap().clone() {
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
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "voice").unwrap();
        let phone = Arc::new(Phone {
            asked: Mutex::new(Vec::new()),
            answer: Mutex::new(Ok(json!({}))),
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

fn tool_results(v: &Value, out: &mut Vec<(bool, String)>) {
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
fn a_family_turn_places_a_call_and_hears_whether_they_picked_up() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    w.answers(Ok(json!({
        "call_id": "CA1", "to": "+15550142", "from": "+15550199", "outcome": "answered"
    })));
    let (error, text) = w.call(
        Trust::Family,
        json!({"to": " +15550142 ", "purpose": "to confirm Friday's order"}),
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
    assert!(
        asked[0]["key"]
            .as_str()
            .unwrap()
            .starts_with("tool:voice_call:owner:")
    );

    // Nobody picks up, or it is still ringing: the receipt says so and what it means.
    w.answers(Ok(json!({"call_id": "CA2", "outcome": "no-answer"})));
    let (_, missed) = w.call(Trust::Family, json!({"to": "+15550143"}));
    assert!(missed.contains("they didn't pick up"), "{missed}");
    w.answers(Ok(json!({"call_id": "CA3", "outcome": "ringing"})));
    let (_, ringing) = w.call(Trust::Family, json!({"to": "+15550144"}));
    assert!(ringing.contains("still ringing"), "{ringing}");

    // The sense's refusal comes back as the tool's error, in its own words.
    w.answers(Err(RpcError::new(
        code::INVALID_PARAMS,
        "`to` must be a phone number in E.164 form",
    )));
    let (error, refused) = w.call(Trust::Family, json!({"to": "555-0142"}));
    assert!(error);
    assert!(refused.contains("E.164"), "{refused}");
}

#[test]
fn only_family_may_call_and_only_through_a_sense_that_can() {
    let w = World::new(&[ActionName::VoicePlaceCall]);
    let (error, text) = w.call(Trust::Friend, json!({"to": "+15550142"}));
    assert!(error);
    assert!(text.contains("needs Family trust"), "{text}");
    let (error, text) = w.call(Trust::Family, json!({}));
    assert!(error);
    assert!(text.contains("`to`"), "{text}");
    assert!(w.asked().is_empty());

    // A voice sense without a working media plane declares no place-call action.
    let unconfigured = World::new(&[]);
    let (error, text) = unconfigured.call(Trust::Family, json!({"to": "+15550142"}));
    assert!(error);
    assert!(text.contains("can't place calls right now"), "{text}");
    assert!(unconfigured.asked().is_empty());
}
