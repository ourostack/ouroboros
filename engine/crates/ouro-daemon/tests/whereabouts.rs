//! `whereabouts` says where someone is: live from Find My through the iMessage sense, or else
//! the last location they sent in a message, saying which it is and how old.

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig, ContentBlock,
    DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
    code, now_ms,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = crate::patience::PATIENCE;

/// The iMessage plugin's side: what it was asked to locate, and what it answers.
struct FindMy {
    asked: Mutex<Vec<Value>>,
    answer: Mutex<Result<Value, &'static str>>,
}

impl SenseHandler for FindMy {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "not in this test"))
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        assert_eq!(req.action, ActionName::PersonLocate);
        self.asked.lock().unwrap().push(req.args.clone());
        match self.answer.lock().unwrap().clone() {
            Ok(v) => ActionResult::ok(&req.request_id, v),
            Err(e) => ActionResult::error(&req.request_id, RpcError::new(code::TERMINAL, e)),
        }
    }
}

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Arc<Daemon>,
    plugin: Option<SenseClient>,
    find_my: Arc<FindMy>,
}

impl World {
    fn new(actions: Vec<String>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::create_dir_all(root.join("friends")).unwrap();
        let config = json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        });
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful and truthful.").unwrap();
        for (id, name, provider, handle) in [
            ("sam", "Sam Rivera", "imessage-handle", "+15550142"),
            ("pat", "Pat", "teams", "pat-aad"),
            ("lee", "Lee", "imessage-handle", "+15550143"),
            ("lee-2", "lee", "imessage-handle", "+15550144"),
        ] {
            let friend = json!({
                "id": id, "name": name, "trustLevel": "family",
                "externalIds": [{"provider": provider, "externalId": handle}],
            });
            std::fs::write(root.join(format!("friends/{id}.json")), friend.to_string()).unwrap();
        }
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let find_my = Arc::new(FindMy {
            asked: Mutex::default(),
            answer: Mutex::new(Err("Find My has no window open")),
        });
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
            ClientConfig::new("imessage", &token, caps),
            Arc::new(connector),
            Arc::clone(&find_my) as Arc<dyn SenseHandler>,
            Arc::new(NullSink),
        );
        assert!(plugin.wait_connected(WAIT));
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            find_my,
        }
    }

    /// Runs a turn at `trust` whose model calls `whereabouts` with `call`: (is_error, text).
    fn call(&self, trust: Trust, call: Value) -> (bool, String) {
        let mut req = TurnRequest::new("owner", &format!("/tool whereabouts {call}"));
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
        results.pop().expect("the turn called whereabouts")
    }

    /// `sender` texts `text` in their own chat.
    fn receives(&self, id: &str, sender: &str, text: &str) {
        let plugin = self.plugin.as_ref().unwrap();
        plugin
            .send_inbound(&InboundParams {
                idempotency_key: id.into(),
                transport: "imessage".into(),
                conversation_id: format!("iMessage;-;{sender}"),
                thread_id: None,
                sender_external_id: sender.into(),
                sent_at: now_ms(),
                content_blocks: vec![ContentBlock::Text { text: text.into() }],
                attachments: vec![],
                transport_meta: Value::Null,
            })
            .unwrap();
        assert!(self.daemon.sense_host().unwrap().wait_idle(WAIT));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(plugin) = self.plugin.take() {
            plugin.shutdown();
        }
    }
}

fn locates() -> Vec<String> {
    vec![ActionName::PersonLocate.as_str().into()]
}

#[test]
fn a_live_place_comes_from_find_my_and_an_old_pin_only_when_it_cannot() {
    let w = World::new(locates());

    // Nothing live and no pin: the error says why, and that it is worth fixing.
    let (error, text) = w.call(Trust::Family, json!({"friend_id": "sam"}));
    assert!(error);
    assert!(text.contains("Find My has no window open"), "{text}");
    assert!(text.contains("has a location from them"), "{text}");

    // Their newest pin stands in, said to be one. Someone else's never does.
    w.receives("m1", "+15550142", "[shared location: 1.0000,2.0000]");
    w.receives(
        "m2",
        "+15550142",
        "here [shared location: 39.7817,-89.6501 ±9m] see you",
    );
    w.receives("m3", "+15550177", "[shared location: 9.0000,9.0000]");
    let (error, text) = w.call(Trust::Family, json!({"friend_id": "sam"}));
    assert!(!error, "{text}");
    let pin: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(pin["place"], "[shared location: 39.7817,-89.6501 ±9m]");
    assert_eq!(pin["source"], "the last location they sent in a message");
    assert!(pin["status"].as_str().unwrap().starts_with("sent "));
    assert_eq!(pin["live_failed"], "Find My has no window open");

    *w.find_my.answer.lock().unwrap() =
        Ok(json!({"place": "Springfield, Illinois", "status": "Live", "source": "Find My app"}));
    let (error, text) = w.call(Trust::Family, json!({"friend_id": "sam"}));
    assert!(!error, "{text}");
    let live: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(live["place"], "Springfield, Illinois");
    assert_eq!(live["person"], "Sam Rivera");
    assert_eq!(live["source"], "Find My app");
    assert_eq!(
        w.find_my.asked.lock().unwrap().last().unwrap(),
        &json!({"handles": ["+15550142"], "name": "Sam Rivera"})
    );

    // Two people share this name, so only the number may say who it is.
    w.call(Trust::Family, json!({"friend_id": "lee"}));
    assert_eq!(
        w.find_my.asked.lock().unwrap().last().unwrap(),
        &json!({"handles": ["+15550143"], "name": ""})
    );
}

#[test]
fn only_family_may_ask_and_a_person_find_my_cannot_know_is_said_so() {
    let w = World::new(locates());
    let (error, text) = w.call(Trust::Friend, json!({"friend_id": "sam"}));
    assert!(error);
    assert!(text.contains("needs Family trust"), "{text}");
    let (error, text) = w.call(Trust::Family, json!({"friend_id": "nobody"}));
    assert!(error);
    assert!(text.contains("no friend `nobody`"), "{text}");
    let (error, text) = w.call(Trust::Family, json!({"friend_id": "pat"}));
    assert!(error);
    assert!(text.contains("no iMessage number or email"), "{text}");
    assert!(w.find_my.asked.lock().unwrap().is_empty());

    let old = World::new(vec![]);
    let (error, text) = old.call(Trust::Family, json!({"friend_id": "sam"}));
    assert!(error);
    assert!(text.contains("too old to look"), "{text}");
}

#[test]
fn a_pin_sent_in_a_sealed_chat_is_not_given_elsewhere() {
    let w = World::new(vec![]);
    w.receives("m1", "+15550142", "[shared location: 1.0000,2.0000]");
    let asked = || w.call(Trust::Family, json!({"friend_id": "sam"})).1;
    assert!(asked().contains("1.0000"));
    let file = w.root.join("agent.json");
    let mut agent: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    agent["sealed"] = json!({"sams": ["imessage:iMessage;-;+15550142"]});
    std::fs::write(file, agent.to_string()).unwrap();
    let seen = asked();
    assert!(!seen.contains("1.0000"), "{seen}");
}
