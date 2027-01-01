//! `mail_sender` lets a mail sender in or turns them away through the mail sense, for Family.

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, DeliveryReceipt, NullSink,
    OutboundParams, RpcError, SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The mail plugin's side: what it was asked to decide. It refuses `down@example.com`.
#[derive(Default)]
struct Mail(Mutex<Vec<Value>>);

impl SenseHandler for Mail {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "not in this test"))
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        assert_eq!(req.action, ActionName::MailDecideSender);
        self.0.lock().unwrap().push(req.args.clone());
        if req.args["sender"] == "down@example.com" {
            let why = RpcError::new(code::RETRYABLE, "the mail service didn't answer");
            return ActionResult::error(&req.request_id, why);
        }
        ActionResult::ok(
            &req.request_id,
            match req.args["sender"].as_str().unwrap() {
                "old@example.com" => json!({"changed": true}),
                "again@example.com" => json!({"changed": false, "started": 0}),
                "much@example.com" => {
                    json!({"changed": true, "started": 25, "could_not_start": 1, "more": true})
                }
                _ => json!({"changed": true, "started": 2}),
            },
        )
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    plugin: Option<SenseClient>,
    mail: Arc<Mail>,
}

impl World {
    fn new(actions: Vec<String>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let config = json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "mail": {"enabled": true}},
        });
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful and truthful.").unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "mail").unwrap();
        let mail = Arc::new(Mail::default());
        let connector = move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        };
        let caps = Capabilities {
            actions,
            ..Capabilities::default()
        };
        let plugin = SenseClient::start(
            ClientConfig::new("mail", &token, caps),
            Arc::new(connector),
            Arc::clone(&mail) as Arc<dyn SenseHandler>,
            Arc::new(NullSink),
        );
        assert!(plugin.wait_connected(crate::patience::PATIENCE));
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            mail,
        }
    }

    /// Runs a turn at `trust` whose model calls `mail_sender`: (is_error, text).
    fn call(&self, trust: Trust, sender: &str, decision: &str) -> (bool, String) {
        let call = json!({"sender": sender, "decision": decision, "reason": "Ari asked"});
        self.call_with(trust, &call)
    }

    fn call_with(&self, trust: Trust, call: &Value) -> (bool, String) {
        let mut req = TurnRequest::new("owner", &format!("/tool mail_sender {call}"));
        req.trust = trust;
        let report = self
            .daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        assert_eq!(report.status, "completed", "{}", report.text);
        let history = self.root.join("state/sessions/owner.history.json");
        let history: Value = serde_json::from_slice(&std::fs::read(history).unwrap()).unwrap();
        let mut results = Vec::new();
        crate::voice_call::tool_results(&history, &mut results);
        results.pop().expect("the turn called mail_sender")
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
fn family_lets_a_sender_in_or_turns_them_away_with_one_call() {
    let w = World::new(vec![ActionName::MailDecideSender.as_str().into()]);
    for (decision, action) in [("let_in", "allow"), ("turn_away", "discard")] {
        let (error, text) = w.call(Trust::Family, "bo@example.com", decision);
        assert!(!error, "{text}");
        let done: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(done["sender"], "bo@example.com");
        assert_eq!(done["decision"], decision);
        assert_eq!(done["changed"], true);
        assert_eq!(
            w.mail.0.lock().unwrap().pop().unwrap(),
            json!({"sender": "bo@example.com", "action": action, "reason": "Ari asked"})
        );
    }

    // Letting someone in says how much of what they wrote starts turns.
    for (sender, started, says) in [
        (
            "bo@example.com",
            json!(2),
            "The 2 messages they had waiting",
        ),
        ("again@example.com", json!(0), "No waiting message"),
        ("much@example.com", json!(25), "1 could not"),
        ("much@example.com", json!(25), "repeat this"),
        ("old@example.com", Value::Null, "older version"),
    ] {
        let (error, text) = w.call(Trust::Family, sender, "let_in");
        assert!(!error, "{text}");
        let done: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(done["waiting_messages_started"], started);
        assert!(done["next"].as_str().unwrap().contains(says), "{text}");
    }

    // A decision needs no reason, and what's kept says there was none.
    let call = json!({"sender": "bo@example.com", "decision": "let_in"});
    let (error, text) = w.call_with(Trust::Family, &call);
    assert!(!error, "{text}");
    let kept = w.mail.0.lock().unwrap().pop().unwrap();
    assert_eq!(kept["reason"], "No reason given.");

    let (error, text) = w.call(Trust::Family, "down@example.com", "let_in");
    assert!(error);
    assert!(text.contains("the mail service didn't answer"), "{text}");
}

#[test]
fn what_it_cannot_decide_it_says_before_asking_the_mail_sense() {
    let w = World::new(vec![ActionName::MailDecideSender.as_str().into()]);
    for (trust, sender, decision, says) in [
        (
            Trust::Friend,
            "bo@example.com",
            "let_in",
            "needs Family trust",
        ),
        (
            Trust::Family,
            "bo@example.com",
            "maybe",
            "`let_in` or `turn_away`",
        ),
        (
            Trust::Family,
            "bo@example.com (unverified)",
            "let_in",
            "nothing proves",
        ),
    ] {
        let (error, text) = w.call(trust, sender, decision);
        assert!(error);
        assert!(text.contains(says), "{text}");
    }
    assert!(w.mail.0.lock().unwrap().is_empty());

    let old = World::new(vec![]);
    let (error, text) = old.call(Trust::Family, "bo@example.com", "let_in");
    assert!(error);
    assert!(text.contains("too old to decide"), "{text}");
}
