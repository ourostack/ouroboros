//! `send_message` sends files. A Family turn attaches local files its shell may read; the sense
//! gets the host's staged copy; the receipt lists each file; and the conversation's history
//! names them without holding them.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);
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
}

impl SenseHandler for Phone {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        sent.push(params);
        Ok(DeliveryReceipt {
            external_message_id: format!("imsg-{}", sent.len()),
            delivered_at: 1_000,
        })
    }
}

fn connect(host: &Host, token: &str, phone: Arc<Phone>) -> SenseClient {
    let host = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let caps = Capabilities {
        media_upload: true,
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
        Self::with_shell(None)
    }

    /// `shell` is `agent.json`'s `shell` section, if any.
    fn with_shell(shell: Option<Value>) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("companion.ouro");
        let mut agent = json!({
            "name": "companion",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        });
        if let Some(shell) = shell {
            agent["shell"] = shell;
        }
        write(&root, ".gitignore", b"state/\n");
        write(&root, "agent.json", agent.to_string().as_bytes());
        write(&root, "psyche/SOUL.md", b"Helpful, truthful, reversible.");
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let model: Arc<dyn ModelExecutor> = Arc::new(SyntheticModel);
        let host = build_sense_host(Arc::clone(&daemon), model, LaneName::Outward, vec![]).unwrap();
        daemon.attach_sense_host(host.clone());
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let phone = Arc::new(Phone::default());
        let plugin = connect(&host, &token, Arc::clone(&phone));
        World {
            _dir: dir,
            root,
            daemon,
            plugin: Some(plugin),
            phone,
            turns: AtomicUsize::new(0),
        }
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
            .filter(|t| t.starts_with("[you sent this via "))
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
fn a_family_turn_sends_a_photo_with_its_caption() {
    let w = World::new();
    let photo = write(&w.root, "inbox/delivery.png", PNG);
    let receipt = w
        .send(
            "owner",
            json!({
                "sense": "imessage",
                "conversation_id": CHAT,
                "text": "Your package came",
                "attachments": [{"path": photo}],
            }),
        )
        .receipt();
    assert_eq!(receipt["delivered"], true);
    assert_eq!(receipt["message_id"], "imsg-1");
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
        vec!["[you sent this via send_message] [sent attachment: delivery.png]\nYour package came"]
    );
}

#[test]
fn a_photo_can_go_alone_under_its_own_name() {
    let w = World::new();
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
            "[you sent this via send_message] [sent attachment: porch.png]\n[sent attachment: IMG_0042.png]"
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
fn a_file_the_shell_cannot_read_is_refused_with_the_way_forward() {
    let elsewhere = tempfile::tempdir().unwrap();
    let photo = write(elsewhere.path(), "Downloads/label.png", PNG);
    let call = json!({"sense": "imessage", "conversation_id": CHAT, "attachments": [photo]});

    let w = World::new();
    let refusal = w.send("owner", call.clone()).refusal().to_string();
    assert!(
        refusal.starts_with(&format!(
            "can't attach `{}`: it is outside the folders",
            photo.display()
        )),
        "{refusal}"
    );
    assert!(
        refusal.contains("Save the file inside the workspace"),
        "{refusal}"
    );
    assert!(refusal.contains("`shell.extraReadRoots`"), "{refusal}");
    assert!(w.sent().is_empty());
    drop(w);

    // The owner lets the shell read that folder: the file can go.
    let w = World::with_shell(Some(json!({"extraReadRoots": [elsewhere.path()]})));
    assert_eq!(w.send("owner", call.clone()).receipt()["delivered"], true);
    drop(w);

    // Or lets the owner's turns read anywhere.
    let w = World::with_shell(Some(json!({"ownerExecution": "unrestricted_read"})));
    assert_eq!(w.send("owner", call).receipt()["delivered"], true);
}

#[test]
fn bad_calls_say_what_to_change() {
    let w = World::new();
    let photo = write(&w.root, "p.png", PNG);
    let cases = [
        (
            json!({"sense": "imessage", "conversation_id": CHAT}),
            "`text` (non-empty string) is required unless `attachments` names a file".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "text": 7}),
            "`text` must be a string".to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": photo}),
            "`attachments` must be a list of files, like [{\"path\": \"/full/path/photo.jpg\"}]"
                .to_string(),
        ),
        (
            json!({"sense": "imessage", "conversation_id": CHAT, "attachments": vec![photo.clone(); 11]}),
            "`attachments` lists 11 files; send at most 10 per message".to_string(),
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
    let targets: Vec<Option<String>> = w.sent().into_iter().map(|p| p.in_reply_to).collect();
    assert_eq!(targets, [None, Some("msg-5".into()), Some("msg-6".into())]);

    let refusal = w.send("owner", call("hm", json!({"in_reply_to": 7})));
    assert!(
        refusal
            .refusal()
            .contains("`in_reply_to` must be a message id"),
        "{}",
        refusal.refusal()
    );
}
