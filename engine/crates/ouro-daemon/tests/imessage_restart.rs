//! The host and sense die together while BlueBubbles holds the HTTP response.
//! Only the fake chat and the temporary bundle survive. No receipt is seeded.

use ouro_arc::{ArcStore, SideEffectRecord, SideEffectStatus};
use ouro_core::exec::{CancelToken, SystemClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_core::{ContentBlock as Block, Message, ModelEvent, StopReason};
use ouro_daemon::{Daemon, TurnRequest as RequestTurn};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::config::{HostConfig, SenseBinding, TransportBinding};
use ouro_sense_host::friends::{ExternalId, FriendRecord, StaticFriends};
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::media::MediaPolicy;
use ouro_sense_host::runner::{ApprovalDecision, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{ContentBlock, DeliveryReceipt, InboundParams, NullSink, code, now_ms};
use sense_imessage::{IMessageConfig, IMessageSense};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Method, Request, Response, Server};

const CHAT: &str = "iMessage;-;+15550100";
const QUESTION: &str = "Where should we meet?";
const FILE: &str = "Meet at dock A.";
const REPLY_KEY: &str = "out:imessage:imessage:question:1";
// As in ouro-sense-host/tests/common: outlast the host's 15 s send timeout on slow CI.
const WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
enum Send {
    Reply,
    Tool,
    File,
}

#[derive(Default)]
struct Agent {
    answer: Option<String>,
    heard: Mutex<Vec<String>>,
}

impl TurnRunner for Agent {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        self.heard.lock().unwrap().push(req.text.clone());
        self.answer
            .clone()
            .map_or(TurnReply::Silent, TurnReply::Text)
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        panic!("no approval in this chat")
    }
}

fn connect(
    root: &Path,
    port: u16,
    agent: Arc<Agent>,
    log: Arc<MemorySink>,
) -> (Host, IMessageSense) {
    let mut config = HostConfig::new("testagent", MediaPolicy::new(&root.join("staging")));
    config.settle_ms = 0;
    config.senses.push(SenseBinding::new(
        "imessage",
        "test-token",
        vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Friend,
        }],
        true,
    ));
    let friend = FriendRecord {
        id: "sam".into(),
        name: "Sam".into(),
        kind: Some("human".into()),
        admission_state: None,
        trust_level: Trust::Friend,
        external_ids: vec![ExternalId {
            provider: "imessage".into(),
            external_id: "+15550100".into(),
            tenant_id: None,
        }],
    };
    let host = Host::new(HostParts {
        config,
        store: ArcStore::open_bundle(root).unwrap(),
        friends: Arc::new(StaticFriends(vec![friend])),
        runner: agent,
        clock: Arc::new(SystemClock),
        telemetry: log,
    });
    let h = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (sense_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(sense_end)
    };
    let mut cfg = IMessageConfig::new(
        "127.0.0.1:0",
        &format!("http://127.0.0.1:{port}"),
        "test-password",
        "test-hook",
        root.join("state/senses/imessage-staging"),
    );
    cfg.outbound.max_chars = 20;
    cfg.catch_up_every = WAIT;
    let sense =
        IMessageSense::start(cfg, "test-token", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(WAIT));
    assert!(host.wait_idle(WAIT));
    (host, sense)
}

fn daemon(root: &Path, host: &Host) -> Daemon {
    let daemon = Daemon::open(root)
        .unwrap()
        .with_messages_home(root)
        .with_machine("test");
    daemon.attach_sense_host(host.clone());
    daemon
}

fn use_tool(root: &Path, host: &Host, text: &str, send: Send) {
    let daemon = daemon(root, host);
    // As on server startup, mark this as a served turn, not a one-shot CLI command.
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let mut input = json!({
        "sense": "imessage", "conversation_id": CHAT, "in_reply_to": "original", "text": text
    });
    if send == Send::File {
        input["attachments"] = json!([root.join("meeting.txt")]);
    }
    let model = ScriptedModel::new(Box::new(move |_, step| {
        assert_eq!(step, 0);
        Ok(vec![
            ModelEvent::Block(Block::tool_use("share", "send_message", input.clone())),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let mut turn = RequestTurn::new("trip", "Send the update.");
    turn.trust = Trust::Family;
    turn.inbound_key = Some("mcp-v1:trip:1".into());
    daemon.run_turn(&turn, &model).unwrap();
}

fn check_interrupted_tool(root: &Path, host: &Host) {
    let daemon = daemon(root, host);
    let pending = daemon.interrupted_turns().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session, "trip");
    let model = ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("I will check first.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let report = daemon.run_turn(&pending[0], &model).unwrap();
    assert_eq!(report.status, "completed");
    assert!(report.delivered.is_empty());
    let warned = |messages: &[Message]| {
        messages.iter().flat_map(|m| &m.content).any(|b| {
            matches!(b, Block::ToolResult { tool_use_id, is_error: true, content, .. }
            if tool_use_id == "share" && content.contains("may or may not have finished")
                && content.contains("check"))
        })
    };
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        warned(&requests[0].messages),
        "the resumed agent wasn't told"
    );
    drop(daemon);
    let saved = host.store().session_history_blob("trip").unwrap().unwrap();
    assert!(
        warned(&serde_json::from_str::<Vec<Message>>(&saved).unwrap()),
        "{saved}"
    );
}

#[test]
#[ignore = "child process stopped by restart() before BlueBubbles replies"]
fn sender() {
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap() == 0 {
        return;
    }
    let (port, text, send): (u16, String, Send) = serde_json::from_str(&line).unwrap();
    let root = std::env::current_dir().unwrap();
    let agent = Arc::new(Agent {
        answer: Some(text.clone()),
        ..Agent::default()
    });
    let (host, sense) = connect(&root, port, agent, Arc::default());
    if send != Send::Reply {
        use_tool(&root, &host, &text, send);
    } else {
        sense
            .client()
            .send_inbound(&InboundParams {
                idempotency_key: "question".into(),
                transport: "imessage".into(),
                conversation_id: CHAT.into(),
                thread_id: None,
                sender_external_id: "+15550100".into(),
                sent_at: now_ms(),
                content_blocks: vec![ContentBlock::Text {
                    text: QUESTION.into(),
                }],
                attachments: vec![],
                transport_meta: Value::Null,
            })
            .unwrap();
        assert!(host.wait_idle(WAIT));
    }
    panic!("the first process finished instead of stopping mid-send");
}

#[derive(Debug)]
enum History {
    Actual,
    MissingLast,
    Offline,
    TwoMatches,
    Changed(&'static str, Value),
    OtherFile,
}

#[derive(Default)]
struct Chat {
    posts: Vec<String>,
    rows: Vec<Value>,
    reads_after: Vec<usize>,
}

impl Chat {
    fn accept(&mut self, req: &mut Request, send: Send) -> Value {
        assert_eq!(req.method(), &Method::Post);
        let mut body = String::new();
        req.as_reader().read_to_string(&mut body).unwrap();
        let reply_to = (send != Send::Reply).then_some("original");
        let mut row = json!({
            "guid": format!("message-{}", self.posts.len() + 1),
            "originalROWID": self.posts.len() + 1,
            "chatGuid": CHAT, "chats": [{"guid": CHAT}], "threadOriginatorGuid": reply_to,
            "isFromMe": true, "isSent": true, "error": 0, "dateCreated": now_ms(),
            "dateDelivered": now_ms(), "text": null, "attachments": []
        });
        let upload = req.url().starts_with("/api/v1/message/attachment?");
        assert_eq!(
            upload,
            send == Send::File && self.posts.is_empty(),
            "{body}"
        );
        if upload {
            assert!(body.contains(&format!("name=\"chatGuid\"\r\n\r\n{CHAT}\r\n")));
            assert!(body.contains("name=\"selectedMessageGuid\"\r\n\r\noriginal\r\n"));
            assert!(body.contains("filename=\"meeting.txt\"\r\nContent-Type: text/plain"));
            let bytes = body
                .split_once("Content-Type: text/plain\r\n\r\n")
                .unwrap()
                .1
                .split_once("\r\n--")
                .unwrap()
                .0;
            self.posts.push(bytes.to_owned());
            row["attachments"] = json!([{
                "guid": "blob", "transferName": "meeting.txt", "mimeType": "text/plain",
                "totalBytes": bytes.len()
            }]);
        } else {
            let sent: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(sent["chatGuid"], CHAT);
            assert_eq!(sent["selectedMessageGuid"], json!(reply_to));
            self.posts.push(sent["message"].as_str().unwrap().into());
            row["text"] = sent["message"].clone();
        }
        // A completed send has a permanent message GUID. History doesn't promise a tempGuid.
        self.rows.push(row.clone());
        row
    }

    fn history(&mut self, view: &History) -> (u16, Value) {
        self.reads_after.push(self.posts.len());
        let mut rows = self.rows.clone();
        match view {
            History::Actual | History::OtherFile => {}
            History::Offline => return (503, Value::Null),
            History::MissingLast => {
                let hidden = rows.pop().unwrap();
                if let Some(earlier) = rows.last_mut() {
                    // The two identical bubbles share a timestamp; only the GUID distinguishes them.
                    earlier["dateCreated"] = hidden["dateCreated"].clone();
                }
            }
            History::Changed(field, value) => rows.last_mut().unwrap()[*field] = value.clone(),
            History::TwoMatches => {
                let mut other = rows.last().unwrap().clone();
                other["guid"] = json!("another-device");
                other["originalROWID"] = json!(rows.len() + 1);
                rows.push(other);
            }
        }
        rows.reverse();
        (200, json!(rows))
    }

    fn answer(
        &mut self,
        mut req: Request,
        send: Send,
        view: &History,
        stop_at: usize,
    ) -> Option<Request> {
        let path = req.url().split('?').next().unwrap().to_owned();
        let (status, data) = match path.as_str() {
            "/api/v1/message/text" | "/api/v1/message/attachment" => {
                let row = self.accept(&mut req, send);
                if self.posts.len() == stop_at {
                    return Some(req);
                }
                (200, row)
            }
            "/api/v1/chat/iMessage%3B-%3B%2B15550100/message" => {
                assert_eq!(req.method(), &Method::Get);
                self.history(view)
            }
            "/api/v1/attachment/blob/download" => {
                assert_eq!(req.method(), &Method::Get);
                let bytes = if matches!(view, History::OtherFile) {
                    "Meet at dock B."
                } else {
                    FILE
                };
                req.respond(Response::from_data(bytes.as_bytes())).unwrap();
                return None;
            }
            p if p.starts_with("/api/v1/message/message-") => {
                let guid = p.strip_prefix("/api/v1/message/").unwrap();
                (
                    200,
                    self.rows
                        .iter()
                        .find(|m| m["guid"] == guid)
                        .unwrap()
                        .clone(),
                )
            }
            p if p.ends_with("/typing") => (200, Value::Null),
            _ => panic!("unexpected BlueBubbles request: {path}"),
        };
        let response = json!({"status": status, "data": data});
        req.respond(Response::from_string(response.to_string()).with_status_code(status))
            .unwrap();
        None
    }
}

struct Sender(Child);

impl Drop for Sender {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct StopServer<'a>(&'a Server);

impl Drop for StopServer<'_> {
    fn drop(&mut self) {
        self.0.unblock();
    }
}

struct Recovery {
    posts: Vec<String>,
    row: SideEffectRecord,
    turns: Vec<String>,
}

fn restart(text: &str, send: Send, stop_at: usize, view: History) -> Recovery {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("testagent.ouro");
    let root = bundle.as_path();
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "testagent", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    if send == Send::File {
        std::fs::write(root.join("meeting.txt"), FILE).unwrap();
    }
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let mut chat = Chat::default();
    let mut child = Sender(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "imessage_restart::sender",
                "--nocapture",
            ])
            .current_dir(root)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    serde_json::to_writer(child.0.stdin.take().unwrap(), &(port, text, send)).unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let req = server
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            .unwrap_or_else(|| panic!("missing post {stop_at} for {send:?}: {:?}", chat.posts));
        if let Some(held) = chat.answer(req, send, &History::Actual, stop_at) {
            child.0.kill().unwrap();
            assert!(!child.0.wait().unwrap().success());
            drop(held);
            break;
        }
    }
    let attempts = ArcStore::open_bundle(root)
        .unwrap()
        .list_side_effects(Some(SideEffectStatus::Attempted))
        .unwrap();
    let [before] = attempts.as_slice() else {
        panic!("expected one in-flight send: {attempts:?}")
    };
    let key = before.idempotency_key.as_str();
    if send == Send::Reply {
        assert_eq!(key, REPLY_KEY);
    } else {
        assert!(key.starts_with("tool:send_message:trip:"), "{key}");
    }
    assert_eq!(before.action, ouro_sense_sdk::method::OUTBOUND);
    assert_eq!(before.attempts, 1);
    assert!(before.receipt.is_none() && before.supports_idempotency);
    chat.reads_after.clear();

    let agent = Arc::new(Agent::default());
    let log = Arc::new(MemorySink::default());
    let row = std::thread::scope(|scope| {
        scope.spawn(|| {
            while let Ok(req) = server.recv() {
                assert!(chat.answer(req, send, &view, 0).is_none());
            }
        });
        let _stop = StopServer(&server);
        let (host, sense) = connect(root, port, agent.clone(), log.clone());
        let row = host.store().get_side_effect(key).unwrap().unwrap();
        if send != Send::Reply && row.status == SideEffectStatus::Unknown {
            assert!(agent.heard.lock().unwrap().is_empty(), "no extra wake");
            check_interrupted_tool(root, &host);
        }
        sense.stop();
        host.shutdown();
        row
    });
    assert_eq!(
        chat.reads_after.first(),
        Some(&stop_at),
        "{view:?}: expected a chat read before any further post, got {} posts: {:?}",
        chat.posts.len(),
        chat.posts
    );
    assert_eq!(row.attempts, 2, "the host recovered the original key once");
    if row.status == SideEffectStatus::Unknown {
        let errors = log.events();
        assert!(
            errors.iter().any(|event| event.name == "outbound_uncertain"
                && event.attrs["key"] == key
                && event.attrs["error"]
                    .as_str()
                    .is_some_and(|e| e.contains(&code::UNCONFIRMED.to_string()))),
            "{errors:?}"
        );
    }
    let turns = agent.heard.lock().unwrap().clone();
    Recovery {
        posts: chat.posts,
        row,
        turns,
    }
}

impl Recovery {
    fn confirmed(&self, primary: &str, others: &[&str]) {
        assert_eq!(self.row.status, SideEffectStatus::Receipt);
        let receipt: DeliveryReceipt =
            serde_json::from_value(self.row.receipt.clone().unwrap()).unwrap();
        assert_eq!(receipt.external_message_id, primary);
        assert_eq!(receipt.other_message_ids, others);
        assert!(self.turns.is_empty(), "answered again: {:?}", self.turns);
    }

    fn uncertain(&self) {
        assert_eq!(self.row.status, SideEffectStatus::Unknown);
        assert!(self.row.receipt.is_none());
        if self.row.idempotency_key == REPLY_KEY {
            assert_eq!(self.turns.len(), 1, "{:?}", self.turns);
            assert!(
                self.turns[0].contains("may not have") && self.turns[0].contains(QUESTION),
                "agent was not told which answer is in doubt: {:?}",
                self.turns
            );
        }
    }
}

#[test]
fn one_post_survives_a_crash_before_the_receipt() {
    let recovered = restart("**Meet at noon.**", Send::Reply, 1, History::Actual);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.confirmed("message-1", &[]);
}

#[test]
fn missing_or_ambiguous_evidence_warns_the_agent_instead_of_resending() {
    for view in [
        History::MissingLast,
        History::Offline,
        History::TwoMatches,
        History::Changed("dateCreated", json!(1)),
        History::Changed("isFromMe", json!(false)),
        History::Changed("threadOriginatorGuid", json!("different-thread")),
        History::Changed("text", json!("Meet at one.")),
        History::Changed("associatedMessageGuid", json!("p:0/another-message")),
        History::Changed("guid", json!("")),
        History::Changed("error", json!(22)),
    ] {
        let recovered = restart("Meet at noon.", Send::Reply, 1, view);
        assert_eq!(recovered.posts, ["Meet at noon."]);
        recovered.uncertain();
    }
}

#[test]
fn a_split_reply_recovers_the_middle_and_only_posts_the_unsent_tail() {
    let recovered = restart(
        "Meet at noon.\n\n**Bring the map.**\n\nTake the bridge.",
        Send::Reply,
        2,
        History::Actual,
    );
    assert_eq!(
        recovered.posts,
        ["Meet at noon.", "Bring the map.", "Take the bridge."]
    );
    recovered.confirmed("message-1", &["message-2", "message-3"]);
}

#[test]
fn an_earlier_identical_part_cannot_confirm_the_next_or_release_the_tail() {
    let recovered = restart(
        "Once more.\n\nOnce more.\n\nLast words.",
        Send::Reply,
        2,
        History::MissingLast,
    );
    assert_eq!(recovered.posts, ["Once more.", "Once more."]);
    recovered.uncertain();
}

#[test]
fn a_file_needs_matching_bytes_and_its_receipt_names_the_message_not_the_blob() {
    let recovered = restart("", Send::File, 1, History::Actual);
    assert_eq!(recovered.posts, [FILE]);
    recovered.confirmed("message-1", &[]);

    let other = restart("Map attached.", Send::File, 1, History::OtherFile);
    assert_eq!(other.posts, [FILE], "no second upload or orphan caption");
    other.uncertain();
}

#[test]
fn the_interrupted_tool_turn_learns_of_an_uncertain_send_without_a_new_wake() {
    let file = restart("", Send::File, 1, History::MissingLast);
    assert_eq!(file.posts, [FILE]);
    file.uncertain();
    let text = restart("Meet at noon.", Send::Tool, 1, History::TwoMatches);
    assert_eq!(text.posts, ["Meet at noon."]);
    text.uncertain();
}

#[test]
fn a_split_caption_keeps_the_file_id_and_the_first_text_as_primary() {
    let recovered = restart(
        "Here is the map.\n\nMeet at noon.",
        Send::File,
        2,
        History::Actual,
    );
    assert_eq!(recovered.posts, [FILE, "Here is the map.", "Meet at noon."]);
    recovered.confirmed("message-2", &["message-1", "message-3"]);
}
