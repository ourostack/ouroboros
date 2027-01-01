//! The host and sense die together while BlueBubbles holds the HTTP response.
//! A second process reopens the synthetic bundle. Only the loopback chat stays up.

use ouro_arc::{ArcStore, SideEffectAttempt, SideEffectRecord, SideEffectStatus};
use ouro_core::exec::{CancelToken, Clock, ManualClock, SystemClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_core::{ContentBlock as Block, Message, ModelError, ModelEvent, Role, StopReason};
use ouro_daemon::{ControlConfig, ControlServer, Daemon, TurnRequest as RequestTurn};
use ouro_mind::prompt::turn_context_of;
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
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Method, Request, Response, Server};

const CHAT: &str = "iMessage;-;+15550100";
// Only the chat's own sessions write in it, so what sends here is a thread of it.
const TRIP: &str = "imessage:iMessage;-;+15550100#trip";
const SAM: &str = "sam@example.com";
const QUESTION: &str = "Where should we meet?";
const FILE: &str = "Meet at dock A.";
const FILES: &[(&str, &str)] = &[
    ("meeting.txt", FILE),
    ("route.txt", "Take the ferry."),
    ("return.txt", "Back by train."),
];
const REPLY_KEY: &str = "out:imessage:imessage:question:1";
const WAIT: Duration = crate::patience::PATIENCE;
// Match restart_resumes_turns' polling interval to notice an exited child between HTTP requests.
const POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
enum Send {
    Reply,
    Tool,
    Startup,
    StartupFile,
    Shutdown,
    File,
    Files,
    /// A file and its text in one message.
    Together,
}

impl Send {
    fn files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Reply | Self::Tool | Self::Startup | Self::Shutdown => &[],
            Self::File | Self::StartupFile | Self::Together => &FILES[..1],
            Self::Files => FILES,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Phase {
    Send(String),
    Recover(String),
    Sweep(String),
    FailOwed(String),
}

#[derive(Default)]
struct Agent {
    answer: Option<String>,
    heard: Mutex<Vec<String>>,
    fail_owed: bool,
}

impl TurnRunner for Agent {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        self.heard.lock().unwrap().push(req.text.clone());
        if self.fail_owed && !req.clean_context {
            return TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "synthetic replay failure".into(),
            };
        }
        self.answer
            .clone()
            .map_or(TurnReply::Silent, TurnReply::Text)
    }

    fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        panic!("no approval in this chat")
    }
}

fn new_host(root: &Path, agent: Arc<Agent>, log: Arc<MemorySink>) -> Host {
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
            external_id: SAM.into(),
            tenant_id: None,
        }],
    };
    Host::new(HostParts {
        config,
        store: ArcStore::open_bundle(root).unwrap(),
        friends: Arc::new(StaticFriends(vec![friend])),
        runner: agent,
        clock: Arc::new(SystemClock),
        telemetry: log,
    })
}

fn connect(root: &Path, port: u16, host: &Host) -> IMessageSense {
    connect_with_timeout(root, port, host, None)
}

fn connect_with_timeout(
    root: &Path,
    port: u16,
    host: &Host,
    timeout: Option<Duration>,
) -> IMessageSense {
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
    // Its query names no chat, which `Chat` refuses, so keep it out of even the slowest test.
    cfg.catch_up_every = Duration::from_secs(60 * 60);
    // Use the sense's normal verdict budget for loopback HTTP, below the host's send timeout.
    cfg.request_timeout = timeout.unwrap_or(cfg.outbound.verdict_wait);
    let sense =
        IMessageSense::start(cfg, "test-token", Arc::new(connector), Arc::new(NullSink)).unwrap();
    assert!(sense.client().wait_connected(WAIT));
    assert!(host.wait_idle(WAIT));
    sense
}

fn daemon(root: &Path, host: &Host) -> Daemon {
    let daemon = Daemon::open(root)
        .unwrap()
        .with_messages_home(root)
        .with_machine("test");
    daemon.attach_sense_host(host.clone());
    daemon
}

#[test]
fn send_message_explains_an_ambiguous_reply_before_uploading_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    let lane = json!({"provider":"synthetic","model":"synthetic-1"});
    let agent = json!({"name":"testagent","outward":lane,"inner":lane,
        "senses":{"imessage":{"enabled":true}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("meeting.txt"), FILE).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let host = new_host(&root, Arc::default(), Arc::default());
    let sense = connect(&root, port, &host);
    let daemon = daemon(&root, &host);
    let input = json!({
        "sense":"imessage", "conversation_id":CHAT, "in_reply_to":"garden",
        "text":"Here is the plan.", "attachments":[root.join("meeting.txt")]
    });
    let model = ScriptedModel::new(Box::new(move |_, step| {
        Ok(if step == 0 {
            vec![
                ModelEvent::Block(Block::tool_use("share", "send_message", input.clone())),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("Noted.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    }));
    let mut turn = RequestTurn::new(TRIP, "Reply with the plan.");
    turn.trust = Trust::Family;
    turn.inbound_key = Some("trip:reply".into());
    // Each heartbeat may read the account's own addresses, which sends nothing.
    let next = |until: Instant| loop {
        let wait = until.saturating_duration_since(Instant::now());
        let request = server.recv_timeout(wait).unwrap()?;
        if !request.url().starts_with("/api/v1/icloud/account?") {
            break Some(request);
        }
        request.respond(Response::from_string("{}")).unwrap();
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut request = next(Instant::now() + WAIT).unwrap();
            assert!(request.url().starts_with("/api/v1/message/query?"));
            let ask: Value = serde_json::from_reader(request.as_reader()).unwrap();
            assert_eq!(ask["chatGuid"], CHAT);
            assert_eq!(ask["where"][0]["args"]["prefix"], "garden%");
            let reply = json!({"status":200, "metadata":{
                "offset":0, "limit":ask["limit"], "total":2, "count":2
            }, "data":[
                {"originalROWID":1,"guid":"garden-east","chats":[{"guid":CHAT}]},
                {"originalROWID":2,"guid":"garden-west","chats":[{"guid":CHAT}]}
            ]});
            request
                .respond(Response::from_string(reply.to_string()))
                .unwrap();
        });
        let report = daemon.run_turn(&turn, &model).unwrap();
        assert!(report.delivered.is_empty());
        worker.join().unwrap();
    });
    let requests = model.requests();
    let refusal = requests[1]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            Block::ToolResult {
                is_error: true,
                content,
                ..
            } => Some(content),
            _ => None,
        })
        .expect("the caller should hear why the send was stopped");
    eprintln!("send_message tool result: {refusal}");
    for expected in ["Nothing was sent", "garden-east", "garden-west", "full ID"] {
        assert!(refusal.contains(expected), "{refusal}");
    }
    assert!(!refusal.contains("unconfirmed"), "{refusal}");
    let extra = next(Instant::now());
    assert!(
        extra.is_none(),
        "the service saw another request: {extra:?}"
    );
    sense.stop();
    host.shutdown();
}

fn use_tool(root: &Path, host: &Host, text: &str, send: Send) {
    let daemon = daemon(root, host);
    // As on server startup, mark this as a served turn, not a one-shot CLI command.
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    let mut input = json!({
        "sense": "imessage", "conversation_id": format!("imessage:{CHAT}"), "in_reply_to": "original", "text": text
    });
    if send == Send::Files {
        input["in_reply_to"] = json!("orig");
    }
    if !send.files().is_empty() {
        input["attachments"] = json!(
            send.files()
                .iter()
                .map(|(name, _)| root.join(name))
                .collect::<Vec<_>>()
        );
    }
    let model = ScriptedModel::new(Box::new(move |_, step| {
        assert_eq!(step, 0);
        Ok(vec![
            ModelEvent::Block(Block::tool_use("share", "send_message", input.clone())),
            ModelEvent::Stop(StopReason::ToolUse),
        ])
    }));
    let mut turn = RequestTurn::new(TRIP, "Send the update.");
    turn.trust = Trust::Family;
    turn.inbound_key = Some("mcp-v1:trip:1".into());
    daemon.run_turn(&turn, &model).unwrap();
}

fn check_tool_result(messages: &[Message], confirmed: Option<&str>) {
    let mut results = messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } if tool_use_id == "share" => Some((content, *is_error)),
            _ => None,
        });
    let (content, error) = results.next().expect("the interrupted call needs a result");
    assert!(results.next().is_none(), "the same call was answered twice");
    if let Some(id) = confirmed {
        assert!(
            !error,
            "the chat confirmed {id} but the agent saw: {content}"
        );
        let result: Value = serde_json::from_str(content).unwrap();
        assert_eq!(result["delivered"], true);
        assert_eq!(result["replayed"], true);
        assert_eq!(result["message_id"], id);
        assert_eq!(result["conversation_id"], CHAT);
        assert_eq!(result["sense"], "imessage");
    } else {
        assert!(
            error && content.contains("may or may not have finished") && content.contains("check"),
            "the agent wasn't told to check the interrupted send: {content}"
        );
    }
}

fn check_interrupted_tool(root: &Path, host: &Host, confirmed: Option<&str>) {
    let daemon = daemon(root, host);
    let pending = daemon.interrupted_turns().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session, TRIP);
    let model = ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("Noted.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let report = daemon.run_turn(&pending[0], &model).unwrap();
    assert_eq!(report.status, "completed");
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    check_tool_result(&requests[0].messages, confirmed);
    if let Some(id) = confirmed {
        assert_eq!(report.delivered.len(), 1);
        assert!(report.delivered[0].is_to("imessage", CHAT));
        assert_eq!(report.delivered[0].message_id.as_deref(), Some(id));
    } else {
        assert!(report.delivered.is_empty());
    }
    drop(daemon);
    let saved = host.store().session_history_blob(TRIP).unwrap().unwrap();
    check_tool_result(
        &serde_json::from_str::<Vec<Message>>(&saved).unwrap(),
        confirmed,
    );
}

fn recover(root: &Path, port: u16, send: Send, key: &str, sweep: bool, fail_owed: bool) {
    let agent = Arc::new(Agent {
        fail_owed,
        ..Agent::default()
    });
    let log = Arc::new(MemorySink::default());
    let connected = root.join("sweep.ouro");
    let host = new_host(
        if sweep { &connected } else { root },
        agent.clone(),
        log.clone(),
    );
    let startup = matches!(send, Send::Startup | Send::StartupFile | Send::Shutdown).then(|| {
        let daemon = Arc::new(daemon(root, &host));
        let model = Arc::new(ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ModelEvent::TextDelta("Noted.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
        let server = ControlServer::start(
            daemon.clone(),
            model.clone(),
            Some(host.clone()),
            ControlConfig::default(),
        )
        .unwrap();
        let deadline = Instant::now() + WAIT;
        while !log
            .names()
            .iter()
            .any(|n| n == "waiting_for_imessage_recovery")
        {
            assert_eq!(
                model.call_count(),
                0,
                "the turn ran before the sense connected"
            );
            assert!(
                Instant::now() < deadline,
                "the interrupted call never waited for its receipt"
            );
            std::thread::sleep(POLL);
        }
        assert_eq!(model.call_count(), 0);
        let competing = server
            .client()
            .with_turn_timeout(WAIT)
            .post_message(
                TRIP,
                &json!({"message":"Send the update.", "inbound_key":"mcp-v1:trip:1"}),
            )
            .unwrap();
        assert_eq!(competing["status"], "in_progress", "{competing}");
        assert_eq!(model.call_count(), 0);
        (daemon, model, server)
    });
    if send == Send::Shutdown {
        let (_, model, mut server) = startup.unwrap();
        server.shutdown();
        let deadline = Instant::now() + WAIT;
        loop {
            let turn = host.store().turn_attempt("mcp-v1:trip:1").unwrap().unwrap();
            if turn.status == ouro_arc::TurnStatus::Pending {
                assert_eq!(turn.attempts, 1);
                assert!(turn.last_error.is_none());
                break;
            }
            assert!(Instant::now() < deadline, "{turn:?}");
            std::thread::sleep(POLL);
        }
        assert_eq!(model.call_count(), 0);
        assert_eq!(
            host.store().get_side_effect(key).unwrap().unwrap().status,
            SideEffectStatus::Attempted
        );
        let saved = host.store().session_history_blob(TRIP).unwrap().unwrap();
        let history: Vec<Message> = serde_json::from_str(&saved).unwrap();
        assert!(history.last().is_some_and(Message::has_tool_use), "{saved}");
        assert!(
            !history.iter().flat_map(|m| &m.content).any(
                |b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "share")
            ),
            "{saved}"
        );
        return;
    }
    let sense = connect(root, port, &host);
    if sweep {
        // Move the actual attempt into an already connected host so the handshake
        // cannot recover it first, and age it as in ouro-sense-host/tests/delivery.
        let (Some(before), Some(stored)) = ArcStore::open_bundle(root)
            .unwrap()
            .get_side_effect_and_payload(key)
            .unwrap()
        else {
            panic!("missing interrupted send")
        };
        host.store()
            .begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key: key,
                    action: &before.action,
                    digest: &before.digest,
                    supports_idempotency: before.supports_idempotency,
                    can_reconcile: before.can_reconcile,
                },
                &stored.payload,
                None,
                now_ms() - 60_000,
            )
            .unwrap();
        assert_eq!(host.sweep_stuck_outbound(), 1);
        assert_eq!(host.sweep_stuck_outbound(), 0);
    }
    let row = host.store().get_side_effect(key).unwrap().unwrap();
    let confirmed = match row.status {
        SideEffectStatus::Receipt => Some(
            row.receipt.as_ref().unwrap()["external_message_id"]
                .as_str()
                .unwrap(),
        ),
        SideEffectStatus::Unknown => {
            assert!(row.receipt.is_none());
            let errors = log.events();
            assert!(
                errors.iter().any(|event| event.name == "outbound_uncertain"
                    && event.attrs["key"] == key
                    && event.attrs["error"]
                        .as_str()
                        .is_some_and(|e| e.contains(&code::UNCONFIRMED.to_string()))),
                "{errors:?}"
            );
            None
        }
        _ => panic!("recovery left the send unsettled: {row:?}"),
    };
    let heard = agent.heard.lock().unwrap().clone();
    if send == Send::Reply && confirmed.is_none() {
        assert_eq!(heard.len(), if fail_owed { 2 } else { 1 }, "{heard:?}");
        for prompt in &heard {
            assert!(
                prompt.contains("may not have") && prompt.contains(QUESTION),
                "{prompt}"
            );
            assert!(
                prompt.contains("Check the chat") && prompt.contains("Do not resend"),
                "{prompt}"
            );
            for unsafe_advice in [
                "say it again",
                "answer them now",
                "Answering is the default",
                "nothing was sent",
                "Now answer them",
                "answering is the default",
            ] {
                assert!(!prompt.contains(unsafe_advice), "{prompt}");
            }
        }
        if fail_owed {
            assert!(heard[1].contains("synthetic replay failure"), "{heard:?}");
        }
    } else {
        assert!(heard.is_empty(), "unexpected wake: {heard:?}");
    }
    if let Some((daemon, model, mut server)) = startup {
        let mut turn = RequestTurn::new(TRIP, "Send the update.");
        turn.inbound_key = Some("mcp-v1:trip:1".into());
        let deadline = Instant::now() + WAIT;
        let report = loop {
            if let Some(report) = daemon.turn_end(&turn).unwrap() {
                break report;
            }
            assert!(
                Instant::now() < deadline,
                "the interrupted tool never finished"
            );
            std::thread::sleep(POLL);
        };
        assert_eq!(report.status, "completed");
        assert_eq!(model.call_count(), 1);
        assert_eq!(report.delivered.len(), usize::from(confirmed.is_some()));
        if let Some(id) = confirmed {
            assert!(report.delivered[0].is_to("imessage", CHAT));
            assert_eq!(report.delivered[0].message_id.as_deref(), Some(id));
        }
        check_tool_result(&model.requests()[0].messages, confirmed);
        let saved = host.store().session_history_blob(TRIP).unwrap().unwrap();
        check_tool_result(
            &serde_json::from_str::<Vec<Message>>(&saved).unwrap(),
            confirmed,
        );
        server.shutdown();
    } else if send != Send::Reply {
        check_interrupted_tool(root, &host, confirmed);
    }
    sense.stop();
    host.shutdown();
}

#[test]
#[ignore = "run twice by restart(), first to send and then to recover"]
fn participant() {
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).unwrap() == 0 {
        return;
    }
    let (port, send, phase): (u16, Send, Phase) = serde_json::from_str(&line).unwrap();
    let root = std::env::current_dir().unwrap();
    for name in ["HOME", "USERPROFILE"] {
        assert_eq!(
            std::fs::canonicalize(std::env::var_os(name).unwrap()).unwrap(),
            root.parent().unwrap().canonicalize().unwrap()
        );
    }
    let text = match phase {
        Phase::Send(text) => text,
        Phase::Recover(key) => return recover(&root, port, send, &key, false, false),
        Phase::Sweep(key) => return recover(&root, port, send, &key, true, false),
        Phase::FailOwed(key) => return recover(&root, port, send, &key, false, true),
    };
    let agent = Arc::new(Agent {
        answer: Some(text.clone()),
        ..Agent::default()
    });
    let host = new_host(&root, agent, Arc::default());
    let sense = connect(&root, port, &host);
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
                sender_external_id: SAM.into(),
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
    Sweep,
    Competing,
    Legacy,
    MissingLast,
    FailOwed,
    Offline,
    Stalled,
    TwoMatches,
    DeliveredFlag,
    DeliveredFlagWithError,
    Changed(&'static str, Value),
    OtherFile,
    MalformedPeer,
    Pagination(Value),
}

#[derive(Default)]
struct Chat {
    posts: Vec<String>,
    uploads: Vec<(usize, String)>,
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
            "isFromMe": true, "error": 0, "dateCreated": now_ms(),
            "dateDelivered": now_ms(), "isDelivered": false, "text": null, "attachments": []
        });
        let upload = req.url().starts_with("/api/v1/message/attachment?");
        if upload {
            assert!(body.contains(&format!("name=\"chatGuid\"\r\n\r\n{CHAT}\r\n")));
            assert!(body.contains("name=\"selectedMessageGuid\"\r\n\r\noriginal\r\n"));
            let name = body
                .split_once("filename=\"")
                .unwrap()
                .1
                .split_once("\"\r\n")
                .unwrap()
                .0;
            self.uploads.push((self.posts.len(), name.into()));
            let bytes = body
                .split_once("Content-Type: text/plain\r\n\r\n")
                .unwrap()
                .1
                .split_once("\r\n--")
                .unwrap()
                .0;
            self.posts.push(bytes.to_owned());
            row["attachments"] = json!([{
                "guid": format!("blob-{}", self.posts.len()), "transferName": name, "mimeType": "text/plain",
                "totalBytes": bytes.len()
            }]);
        } else if req.url().starts_with("/api/v1/message/multipart?") {
            let sent: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(sent["chatGuid"], CHAT);
            assert_eq!(sent["selectedMessageGuid"], json!(reply_to));
            let (name, bytes) = send.files()[0];
            assert_eq!(sent["parts"][0]["name"], name);
            self.uploads.push((self.posts.len(), name.into()));
            self.posts.push(bytes.into());
            row["text"] = json!(format!(
                "\u{fffc}{}",
                sent["parts"][1]["text"].as_str().unwrap()
            ));
            row["attachments"] = json!([{
                "guid": format!("blob-{}", self.posts.len()), "transferName": name, "mimeType": "text/plain",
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
        if matches!(
            view,
            History::DeliveredFlag | History::DeliveredFlagWithError
        ) {
            let row = self.rows.last_mut().unwrap();
            row["dateDelivered"] = Value::Null;
            row["isDelivered"] = json!(true);
            if matches!(view, History::DeliveredFlagWithError) {
                row["error"] = json!(22);
            }
        }
        let mut rows = self.rows.clone();
        match view {
            History::Actual
            | History::Sweep
            | History::Competing
            | History::OtherFile
            | History::DeliveredFlag
            | History::DeliveredFlagWithError
            | History::Pagination(_) => {}
            History::Legacy => return (200, json!([])),
            History::Stalled => unreachable!("held before the read is answered"),
            History::Offline => return (503, Value::Null),
            History::MissingLast | History::FailOwed => {
                let hidden = rows.pop().unwrap();
                if let Some(earlier) = rows.last_mut() {
                    // The two identical bubbles share a timestamp; only the GUID distinguishes them.
                    earlier["dateCreated"] = hidden["dateCreated"].clone();
                }
            }
            History::Changed(field, value) => rows.last_mut().unwrap()[*field] = value.clone(),
            History::TwoMatches | History::MalformedPeer => {
                let mut other = rows.last().unwrap().clone();
                other["guid"] = json!("another-device");
                other["originalROWID"] = json!(rows.len() + 1);
                if matches!(view, History::MalformedPeer) {
                    other["dateCreated"] = json!("unreadable");
                }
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
            "/api/v1/message/query" => {
                let ask: Value = serde_json::from_reader(req.as_reader()).unwrap();
                assert_eq!(ask["chatGuid"], CHAT);
                let prefix = if send == Send::Files {
                    "orig%"
                } else {
                    "original%"
                };
                assert_eq!(ask["where"][0]["args"]["prefix"], prefix);
                let reply = json!({"status":200, "metadata":{
                    "offset":0, "limit":ask["limit"], "total":1, "count":1
                }, "data":[{"originalROWID":100,"guid":"original","chats":[{"guid":CHAT}]}]});
                req.respond(Response::from_string(reply.to_string()))
                    .unwrap();
                return None;
            }
            "/api/v1/attachment/upload" if send == Send::Together => {
                (200, json!({"path": "kept/meeting.txt"}))
            }
            // Without it, files and text go out apart.
            "/api/v1/attachment/upload" => (404, Value::Null),
            "/api/v1/message/text" | "/api/v1/message/attachment" | "/api/v1/message/multipart" => {
                let row = self.accept(&mut req, send);
                if self.posts.len() == stop_at {
                    return Some(req);
                }
                (200, row)
            }
            "/api/v1/chat/iMessage%3B-%3B%2B15550100" => {
                (200, json!({"participants": [{"address": "+15550100"}]}))
            }
            "/api/v1/chat/iMessage%3B-%3B%2B15550100/message" => {
                assert_eq!(req.method(), &Method::Get);
                if matches!(view, History::Stalled) {
                    self.reads_after.push(self.posts.len());
                    return Some(req);
                }
                self.history(view)
            }
            p if p.starts_with("/api/v1/attachment/blob-") => {
                assert_eq!(req.method(), &Method::Get);
                let n: usize = p
                    .strip_prefix("/api/v1/attachment/blob-")
                    .unwrap()
                    .strip_suffix("/download")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(
                    self.rows[n - 1]["attachments"][0]["guid"],
                    format!("blob-{n}")
                );
                let bytes = if matches!(view, History::OtherFile) {
                    "Meet at dock B."
                } else {
                    &self.posts[n - 1]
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
            "/api/v1/icloud/account" if req.method() == &Method::Get => (200, json!({})),
            "/api/v1/server/info" if req.method() == &Method::Get => {
                (200, json!({"server_version": "1.9.9"}))
            }
            _ => panic!("unexpected BlueBubbles request: {path}"),
        };
        let mut response = json!({"status": status, "data": data});
        if path.ends_with("/message")
            && let History::Pagination(metadata) = view
        {
            response["metadata"] = metadata.clone();
        }
        req.respond(Response::from_string(response.to_string()).with_status_code(status))
            .unwrap();
        None
    }
}

struct Participant(Child);

impl Participant {
    fn start(root: &Path, port: u16, send: Send, phase: Phase) -> Self {
        let home = root.parent().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear();
        #[cfg(windows)]
        if let Some(system) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system);
        }
        let mut child = Self(
            command
                .args([
                    "--ignored",
                    "--exact",
                    "imessage_restart::participant",
                    "--nocapture",
                ])
                .current_dir(root)
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("XDG_CONFIG_HOME", home.join("config"))
                .env("XDG_DATA_HOME", home.join("data"))
                .env("XDG_CACHE_HOME", home.join("cache"))
                .env("TMPDIR", home)
                .env("TMP", home)
                .env("TEMP", home)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        // It reads one line. On macOS another test's process can hold the pipe open, so closing it
        // isn't enough to end the line.
        let told = serde_json::to_string(&(port, send, phase)).unwrap();
        writeln!(child.0.stdin.take().unwrap(), "{told}").unwrap();
        child
    }
}

impl Drop for Participant {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Recovery {
    posts: Vec<String>,
    row: SideEffectRecord,
}

fn setup(root: &Path) {
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "testagent", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
}

fn tool(daemon: &Daemon, id: &str, name: &'static str, input: Value) -> (bool, String) {
    let model = ScriptedModel::new(Box::new(move |_, step| {
        Ok(if step == 0 {
            vec![
                ModelEvent::Block(Block::tool_use("call", name, input.clone())),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("Noted.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        })
    }));
    let mut turn = RequestTurn::new(TRIP, "Check the update.");
    turn.trust = Trust::Family;
    turn.inbound_key = Some(id.into());
    daemon.run_turn(&turn, &model).unwrap();
    model.requests()[1]
        .messages
        .iter()
        .rev()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            Block::ToolResult {
                content, is_error, ..
            } => Some((*is_error, content.clone())),
            _ => None,
        })
        .expect("the caller must get a result")
}

fn next_turn(daemon: &Daemon, id: &str) -> Vec<Message> {
    next_turn_as(daemon, id, Trust::Friend)
}

fn next_turn_as(daemon: &Daemon, id: &str, trust: Trust) -> Vec<Message> {
    let model = ScriptedModel::new(Box::new(|_, _| {
        Ok(vec![
            ModelEvent::TextDelta("Noted.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ])
    }));
    let mut turn = RequestTurn::new(&format!("imessage:{CHAT}"), "Which dock?");
    turn.trust = trust;
    turn.transport = Some("imessage".into());
    turn.inbound_key = Some(id.into());
    daemon.run_turn(&turn, &model).unwrap();
    model.requests()[0].messages.clone()
}

fn refused_turn(daemon: &Daemon, id: &str) -> Vec<Message> {
    let model = ScriptedModel::new(Box::new(|_, step| {
        if step == 0 {
            Ok(vec![
                ModelEvent::Block(Block::tool_use(
                    "peek",
                    "peek_session",
                    json!({"session": format!("imessage:{CHAT}")}),
                )),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        } else {
            Err(ModelError::Refused("withheld refused reply".into()))
        }
    }));
    let mut turn = RequestTurn::new(&format!("imessage:{CHAT}"), "Check the update.");
    turn.trust = Trust::Family;
    turn.transport = Some("imessage".into());
    turn.inbound_key = Some(id.into());
    assert_eq!(daemon.run_turn(&turn, &model).unwrap().status, "refused");
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(b, Block::ToolResult { tool_use_id, .. } if tool_use_id == "peek")),
        "the refused turn must have called a tool"
    );
    requests[0].messages.clone()
}

fn live_send(
    view: Option<History>,
    stop_at: usize,
    check: impl FnOnce(&Daemon, &Mutex<History>, bool, &str, Value),
) {
    live_send_with_context(view, stop_at, None, check);
}

fn live_send_with_context(
    view: Option<History>,
    stop_at: usize,
    max_tokens: Option<usize>,
    check: impl FnOnce(&Daemon, &Mutex<History>, bool, &str, Value),
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    setup(&root);
    if let Some(max_tokens) = max_tokens {
        let path = root.join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        agent["context"]["maxTokens"] = json!(max_tokens);
        std::fs::write(path, agent.to_string()).unwrap();
    }
    let file = root.join("map.txt");
    let bytes = "x".repeat(148 * 1024);
    std::fs::write(&file, &bytes).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let host = new_host(
        &root,
        Arc::new(Agent::default()),
        Arc::new(MemorySink::default()),
    );
    let daemon = daemon(&root, &host);
    let late = view.is_none();
    let view = Arc::new(Mutex::new(view.unwrap_or(History::Actual)));
    let replies = view.clone();
    let (stop, stopped) = std::sync::mpsc::channel();
    let receiver = std::thread::spawn(move || {
        let mut chat = Chat::default();
        while matches!(
            stopped.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ) {
            let Some(req) = server.recv_timeout(POLL).unwrap() else {
                continue;
            };
            let (held, hangs) = {
                let view = replies.lock().unwrap();
                let held = chat.answer(req, Send::File, &view, stop_at);
                (held, matches!(*view, History::Stalled))
            };
            if let Some(held) = held {
                if late {
                    // Both posts are already in the chat. Hold the answer past the sense's 10 s wait,
                    // so the host has to find them there.
                    std::thread::sleep(Duration::from_secs(11));
                    held.respond(Response::from_string(
                        json!({"status":200, "data":chat.rows[1]}).to_string(),
                    ))
                    .unwrap();
                } else {
                    if hangs {
                        // Past the 3 s a look at the chat waits, and inside the sense's own 10 s.
                        std::thread::sleep(Duration::from_secs(9));
                        *replies.lock().unwrap() = History::Offline;
                    }
                    held.respond(Response::empty(503)).unwrap();
                }
            }
        }
        chat
    });
    let sense = connect_with_timeout(&root, port, &host, Some(WAIT));
    let input = json!({
        "sense":"imessage", "conversation_id":CHAT, "in_reply_to":"original",
        "text":"Map attached.", "attachments":[file]
    });
    let (error, result) = tool(&daemon, "share", "send_message", input.clone());
    check(&daemon, &view, error, &result, input);
    sense.stop();
    host.shutdown();
    stop.send(()).unwrap();
    let chat = receiver.join().unwrap();
    assert_eq!(chat.posts.len(), stop_at, "a receipt check posted again");
    assert!(chat.posts[0] == bytes);
    if stop_at == 2 {
        assert_eq!(chat.posts[1], "Map attached.");
    }
    assert_eq!(chat.uploads.len(), 1);
    eprintln!(
        "uploads: {}; captions: {}; history checks after post: {:?}",
        chat.uploads.len(),
        chat.posts.len() - chat.uploads.len(),
        chat.reads_after
    );
}

#[test]
fn an_agent_hears_that_a_picture_and_its_text_arrived_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("testagent.ouro");
    setup(&root);
    let (name, bytes) = FILES[0];
    std::fs::write(root.join(name), bytes).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let host = new_host(
        &root,
        Arc::new(Agent::default()),
        Arc::new(MemorySink::default()),
    );
    let daemon = daemon(&root, &host);
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let receiver = std::thread::spawn(move || {
        let mut chat = Chat::default();
        while stopped.try_recv().is_err() {
            if let Some(req) = server.recv_timeout(POLL).unwrap() {
                let held = chat.answer(req, Send::Together, &History::Actual, usize::MAX);
                assert!(held.is_none());
            }
        }
        chat
    });
    let sense = connect_with_timeout(&root, port, &host, Some(WAIT));
    let input = json!({
        "sense":"imessage", "conversation_id":CHAT, "in_reply_to":"original",
        "text":"Map attached.", "attachments":[root.join(name)]
    });
    let (error, result) = tool(&daemon, "share", "send_message", input);
    assert!(!error, "it arrived but the caller heard: {result}");
    let receipt: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(receipt["delivered"], true);
    assert_eq!(receipt["message_id"], "message-1");
    assert_eq!(peek(&daemon, "peek")["id"], "message-1");
    sense.stop();
    host.shutdown();
    stop.send(()).unwrap();
    assert_eq!(receiver.join().unwrap().posts.len(), 1);
}

fn peek(daemon: &Daemon, id: &str) -> Value {
    let (error, result) = tool(
        daemon,
        id,
        "peek_session",
        json!({"session":format!("imessage:{CHAT}")}),
    );
    assert!(!error, "peek: {result}");
    let result: Value = serde_json::from_str(&result).unwrap();
    let sends: Vec<_> = result["newest_first"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| matches!(m["kind"].as_str(), Some("sent" | "unconfirmed")))
        .collect();
    assert_eq!(sends.len(), 1, "{result}");
    sends[0].clone()
}

#[test]
fn a_late_imessage_receipt_is_not_a_failed_send() {
    live_send(None, 2, |daemon, _, error, result, _| {
        assert!(
            !error,
            "both parts arrived once but the caller heard: {result}"
        );
        let receipt: Value = serde_json::from_str(result).unwrap();
        assert_eq!(receipt["message_id"], "message-2");
        assert_eq!(receipt["delivered"], true);
        assert_eq!(receipt["attachments"][0]["bytes"], 148 * 1024);
        assert_eq!(peek(daemon, "peek")["id"], "message-2");
        let context = next_turn(daemon, "answer");
        let records: Vec<_> = context.iter().filter(|m| m.proactive_outbound).collect();
        assert_eq!(records.len(), 1);
        let words = records[0].text();
        assert!(
            words.contains("map.txt") && words.contains("Map attached."),
            "{words}"
        );
        eprintln!("caller: {result}; next turn: {words}");
    });
}

#[test]
fn a_look_at_an_imessage_chat_answers_while_bluebubbles_hangs() {
    live_send(
        Some(History::MissingLast),
        1,
        |daemon, view, error, result, _| {
            assert!(error && result.contains("unconfirmed"), "{result}");
            *view.lock().unwrap() = History::Stalled;
            assert_eq!(peek(daemon, "hung")["kind"], "unconfirmed");
            let waited_for = !matches!(*view.lock().unwrap(), History::Stalled);
            assert!(!waited_for, "the look waited for BlueBubbles");
        },
    );
}

#[test]
fn an_imessage_receipt_check_can_find_the_file_but_must_not_send_its_caption() {
    live_send(
        Some(History::MissingLast),
        1,
        |daemon, view, error, result, _| {
            assert!(error && result.contains("unconfirmed"), "{result}");
            *view.lock().unwrap() = History::Actual;
            let found = peek(daemon, "found-file");
            assert_eq!(found["kind"], "unconfirmed");
            let evidence = found["text"].as_str().unwrap();
            assert!(
                evidence.contains("Accepted: file 1") && evidence.contains("text 1"),
                "{found}"
            );
            let context = next_turn(daemon, "after-upload");
            assert!(context.last().unwrap().text().contains("Accepted: file 1"));
            eprintln!("partial receipt: {found}");
        },
    );
}

#[test]
fn each_trust_is_told_once_what_became_of_an_unconfirmed_imessage() {
    live_send(
        Some(History::MissingLast),
        2,
        |daemon, view, error, _, _| {
            assert!(error);
            let last = |id: &str, trust| {
                let context = next_turn_as(daemon, id, trust);
                context.last().unwrap().text()
            };
            // A guest's turn is not sent what a Family turn was told, so it is told itself.
            for (id, trust) in [("family", Trust::Family), ("friend", Trust::Friend)] {
                let told = last(id, trust);
                assert!(
                    told.contains("Map attached.") && told.contains("Do not resend"),
                    "{told}"
                );
                // A guest hears that a file went, not its name or which session sent it.
                let guest = trust.is_guest();
                assert_eq!(told.contains("[you sent a file here]"), guest, "{told}");
                assert_eq!(!told.contains("map.txt"), guest, "{told}");
                assert_eq!(!told.contains("iMessage from "), guest, "{told}");
            }
            assert!(!last("friend-again", Trust::Friend).contains("Map attached."));
            *view.lock().unwrap() = History::Actual;
            for (id, trust) in [("family-2", Trust::Family), ("friend-2", Trust::Friend)] {
                let told = last(id, trust);
                assert!(told.contains("now confirmed (message message-2)"), "{told}");
                assert!(!told.contains("Map attached."), "{told}");
            }
        },
    );
}

#[test]
fn an_unconfirmed_imessage_is_told_again_after_a_tool_turn_is_refused() {
    live_send(Some(History::MissingLast), 2, |daemon, _, error, _, _| {
        assert!(error);
        let refused = refused_turn(daemon, "refused-unconfirmed");
        let original = turn_context_of(refused.last().unwrap()).unwrap();
        assert!(original.contains("Map attached.") && original.contains("delivery unconfirmed"));

        let next = ouro_core::message::sendable_messages(&next_turn_as(
            daemon,
            "after-refusal",
            Trust::Family,
        ));
        let evidence = turn_context_of(next.last().unwrap()).unwrap();
        assert_eq!(evidence.matches("Map attached.").count(), 1, "{evidence}");
        assert_eq!(
            evidence.matches("delivery unconfirmed").count(),
            1,
            "{evidence}"
        );
        assert!(
            next.iter()
                .all(|message| !message.text().contains("Check the update.")
                    && message.tool_uses().iter().all(|(id, _, _)| *id != "peek")
                    && message.content.iter().all(|block| !matches!(
                        block, Block::ToolResult { tool_use_id, .. } if tool_use_id == "peek"
                    ))),
            "{next:?}"
        );
        assert_eq!(
            next.iter()
                .filter_map(turn_context_of)
                .map(|context| context.matches("Map attached.").count())
                .sum::<usize>(),
            1
        );
    });
}

#[test]
fn a_confirmation_after_refusal_keeps_the_words_with_the_latest_verdict() {
    live_send(
        Some(History::MissingLast),
        2,
        |daemon, view, error, _, _| {
            assert!(error);
            refused_turn(daemon, "refused-before-confirmation");
            *view.lock().unwrap() = History::Actual;

            let next = ouro_core::message::sendable_messages(&next_turn_as(
                daemon,
                "confirmed-after-refusal",
                Trust::Family,
            ));
            let evidence = turn_context_of(next.last().unwrap()).unwrap();
            assert_eq!(evidence.matches("Map attached.").count(), 1, "{evidence}");
            assert_eq!(
                evidence
                    .matches("now confirmed (message message-2)")
                    .count(),
                1,
                "{evidence}"
            );
            assert!(!evidence.contains("delivery unconfirmed"), "{evidence}");
            assert!(
                next.iter()
                    .all(|message| !message.text().contains("Check the update.")
                        && message.tool_uses().iter().all(|(id, _, _)| *id != "peek")
                        && message.content.iter().all(|block| !matches!(
                            block, Block::ToolResult { tool_use_id, .. } if tool_use_id == "peek"
                        ))),
                "{next:?}"
            );
            assert_eq!(
                next.iter()
                    .filter_map(turn_context_of)
                    .map(|context| context.matches("Map attached.").count())
                    .sum::<usize>(),
                1
            );
        },
    );
}

#[test]
fn a_trimmed_opening_does_not_count_as_the_next_turn_hearing_the_imessage() {
    live_send_with_context(
        Some(History::MissingLast),
        2,
        Some(12_000),
        |daemon, _, error, _, _| {
            assert!(error);
            let first = next_turn_as(daemon, "before-trim", Trust::Family);
            assert!(
                turn_context_of(first.last().unwrap())
                    .unwrap()
                    .contains("Map attached.")
            );
            let skill = daemon.bundle().root().join("skills").join("maps");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                "---\nname: maps\ndescription: Reads route maps.\n---\nRead the map.\n",
            )
            .unwrap();
            let before_trim = next_turn_as(daemon, "late-skill-before-trim", Trust::Family);
            assert!(
                turn_context_of(before_trim.last().unwrap())
                    .unwrap()
                    .contains("- maps: Reads route maps.")
            );

            let session = format!("imessage:{CHAT}");
            let arc = daemon.arc_store().unwrap();
            let stored = arc
                .session_history_blob_with_generation(&session)
                .unwrap()
                .unwrap();
            let mut history: Vec<Message> = serde_json::from_str(&stored.body).unwrap();
            for index in 0..8 {
                history.push(Message::user_text(format!("Routine update {index}.")));
                history.push(Message::assistant_text("Routine progress. ".repeat(900)));
            }
            let history = serde_json::to_string(&history).unwrap();
            assert!(
                arc.put_session_history_blob_cas(&session, &history, stored.generation)
                    .unwrap()
                    .is_some()
            );

            let model = ScriptedModel::new(Box::new(|_, _| {
                Ok(vec![
                    ModelEvent::TextDelta("Noted.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            }));
            let mut turn = RequestTurn::new(&session, "And what about the map?");
            turn.trust = Trust::Family;
            turn.transport = Some("imessage".into());
            turn.inbound_key = Some("after-trim".into());
            let report = daemon.run_turn(&turn, &model).unwrap();
            assert!(report.trimmed_messages > 0, "{report:?}");
            let request = &model.requests()[0];
            let contexts: Vec<_> = request
                .messages
                .iter()
                .filter_map(turn_context_of)
                .collect();
            let current = turn_context_of(request.messages.last().unwrap()).unwrap();
            assert!(
                !contexts
                    .iter()
                    .take(contexts.len().saturating_sub(1))
                    .any(|context| context.contains("Map attached.")),
                "the old opening should be cut: {contexts:?}"
            );
            assert!(
                current.contains("Map attached."),
                "current turn context: {current}"
            );
            assert_eq!(current.matches("Map attached.").count(), 1, "{current}");
            assert_eq!(
                current.matches("- maps: Reads route maps.").count(),
                1,
                "{current}"
            );
        },
    );
}

#[test]
fn an_overflow_retry_keeps_the_imessage_whose_opening_it_trims() {
    live_send(
        Some(History::MissingLast),
        2,
        |daemon, view, error, _, _| {
            assert!(error);
            next_turn_as(daemon, "before-overflow", Trust::Family);
            *view.lock().unwrap() = History::Actual;
            let model = ScriptedModel::new(Box::new(|_, step| {
                if step == 0 {
                    return Err(ModelError::ContextOverflow("too long".into()));
                }
                Ok(vec![
                    ModelEvent::TextDelta("Noted.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            }));
            let mut turn = RequestTurn::new(&format!("imessage:{CHAT}"), "And the map?");
            turn.trust = Trust::Family;
            turn.transport = Some("imessage".into());
            turn.inbound_key = Some("overflow".into());
            let report = daemon.run_turn(&turn, &model).unwrap();
            assert_eq!(report.overflow_retries, 1, "{report:?}");
            let requests = model.requests();
            assert_eq!(requests.len(), 2);
            let first = turn_context_of(requests[0].messages.last().unwrap()).unwrap();
            assert!(!first.contains("Map attached."), "{first}");
            assert!(
                requests[0].messages[..requests[0].messages.len() - 1]
                    .iter()
                    .filter_map(turn_context_of)
                    .any(|context| context.contains("Map attached."))
            );
            let retry = &requests[1].messages;
            assert!(
                retry[..retry.len() - 1]
                    .iter()
                    .filter_map(turn_context_of)
                    .all(|context| !context.contains("Map attached.")),
                "{retry:?}"
            );
            let current = turn_context_of(retry.last().unwrap()).unwrap();
            assert_eq!(current.matches("Map attached.").count(), 1, "{current}");
            assert_eq!(
                current.matches("now confirmed (message message-2)").count(),
                1,
                "{current}"
            );
            assert!(!current.contains("delivery unconfirmed"), "{current}");
            let next = next_turn_as(daemon, "after-overflow", Trust::Family);
            assert!(
                next.iter()
                    .filter_map(turn_context_of)
                    .any(|context| context.contains("Map attached.")
                        && context.contains("now confirmed (message message-2)")),
                "{next:?}"
            );
        },
    );
}

#[test]
fn an_imessage_an_older_build_gave_up_on_is_still_unconfirmed() {
    live_send(Some(History::MissingLast), 2, |daemon, _, error, _, _| {
        assert!(error);
        let before = peek(daemon, "before");
        assert_eq!(before["kind"], "unconfirmed");
        next_turn_as(daemon, "family", Trust::Family);

        let store = daemon.arc_store().unwrap();
        let unknown = store
            .list_side_effects(Some(SideEffectStatus::Unknown))
            .unwrap();
        assert_eq!(unknown.len(), 1);
        store
            .clear_side_effect(&unknown[0].idempotency_key, now_ms())
            .unwrap();

        assert_eq!(peek(daemon, "after"), before);
        // One turn was told while it was still being checked; the other never was.
        for (id, trust) in [("family-2", Trust::Family), ("friend", Trust::Friend)] {
            let context = next_turn_as(daemon, id, trust);
            let told: Vec<_> = context.iter().map(|m| m.text()).collect();
            assert!(
                !told.iter().any(|t| t.contains("reached nobody")),
                "{told:?}"
            );
            let warned =
                |t: &&String| t.contains("delivery unconfirmed") && t.contains("Map attached.");
            assert_eq!(told.iter().filter(warned).count(), 1, "{told:?}");
        }
    });
}

#[test]
fn incomplete_or_ambiguous_imessage_evidence_can_be_settled_without_posting() {
    for missing in [
        History::MissingLast,
        History::TwoMatches,
        History::Pagination(json!({"total": 3})),
    ] {
        live_send(Some(missing), 2, |daemon, view, error, result, input| {
            assert!(
                error
                    && result.contains("unconfirmed")
                    && result.contains("Accepted: file 1")
                    && result.contains("Do not resend")
                    && !result.contains("failed to deliver"),
                "{result}"
            );
            let original = peek(daemon, "before");
            assert_eq!(original["kind"], "unconfirmed");
            let (blocked, reason) = tool(daemon, "repeat", "send_message", input);
            assert!(blocked && reason.contains("Do not resend"), "{reason}");
            let first = next_turn(daemon, "before-proof");
            let evidence = first.last().unwrap().text();
            for expected in [
                "unconfirmed",
                "Accepted: file 1",
                "[you sent a file here]",
                "Map attached.",
                "Do not resend",
            ] {
                assert!(evidence.contains(expected), "missing {expected} in context");
            }
            assert!(!first.iter().any(|m| m.proactive_outbound));
            *view.lock().unwrap() = History::Actual;
            let confirmed = peek(daemon, "after");
            assert_eq!(confirmed["kind"], "sent");
            assert_eq!(confirmed["id"], "message-2");
            assert_eq!(confirmed["at"], original["at"]);
            assert_eq!(peek(daemon, "again"), confirmed);
            let later = next_turn(daemon, "after-proof");
            assert!(
                later
                    .last()
                    .unwrap()
                    .text()
                    .contains("now confirmed (message message-2)")
            );
            let again = next_turn(daemon, "another");
            assert_eq!(
                again
                    .iter()
                    .filter(|m| m.text().contains("Map attached."))
                    .count(),
                1
            );
            assert_eq!(
                again
                    .iter()
                    .filter(|m| m.text().contains("now confirmed (message message-2)"))
                    .count(),
                1
            );
            eprintln!("caller: {result}; peek before: {original}; after: {confirmed}");
        });
    }
}

fn restart(text: &str, send: Send, stop_at: usize, view: History) -> Recovery {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("testagent.ouro");
    let root = bundle.as_path();
    setup(root);
    for (name, bytes) in send.files() {
        std::fs::write(root.join(name), bytes).unwrap();
    }
    let staging = root.join("state/senses/imessage-staging");
    std::fs::create_dir_all(&staging).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let mut chat = Chat::default();
    let mut child = Participant::start(root, port, send, Phase::Send(text.into()));
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "missing post {stop_at} for {send:?}: {:?}",
            chat.posts
        );
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!(
                "sender exited before post {stop_at}: {status}, {:?}",
                chat.posts
            );
        }
        let Some(req) = server.recv_timeout(left.min(POLL)).unwrap() else {
            continue;
        };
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
        assert!(
            key.starts_with(&format!("tool:send_message:{TRIP}:")),
            "{key}"
        );
    }
    assert_eq!(before.action, ouro_sense_sdk::method::OUTBOUND);
    assert_eq!(before.attempts, 1);
    assert!(before.receipt.is_none() && before.supports_idempotency);
    chat.reads_after.clear();

    // Recovery must use the original staged bytes and key, never the current file at this path.
    for (name, _) in send.files() {
        std::fs::write(root.join(name), "A newer draft.").unwrap();
    }
    if matches!(view, History::Legacy) {
        // An upgrade keeps the host journal, but the old sense never wrote a delivery ledger.
        std::fs::rename(&staging, root.join("old-staging")).unwrap();
        std::fs::create_dir(&staging).unwrap();
    }
    if matches!(view, History::Competing) {
        let db = rusqlite::Connection::open(staging.join("deliveries.db")).unwrap();
        db.execute(
            "INSERT INTO sends(key,request,plan) SELECT 'competing',request,plan FROM sends",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO parts(key,slot,content,since,until_ms) SELECT 'competing',slot,content,since,until_ms FROM parts", []).unwrap();
    }
    let connected = root.join("sweep.ouro");
    let (phase, journal) = if matches!(view, History::Sweep) {
        std::fs::create_dir(&connected).unwrap();
        std::fs::write(connected.join(".gitignore"), "state/\n").unwrap();
        (Phase::Sweep(key.into()), connected.as_path())
    } else if matches!(view, History::FailOwed) {
        (Phase::FailOwed(key.into()), root)
    } else {
        (Phase::Recover(key.into()), root)
    };
    let mut next = Participant::start(root, port, send, phase);
    let deadline = Instant::now() + WAIT;
    let mut held = Vec::new();
    let status = loop {
        if let Some(status) = next.0.try_wait().unwrap() {
            break status;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "recovery stalled: {view:?}, posts: {:?}",
            chat.posts
        );
        if let Some(req) = server.recv_timeout(left.min(POLL)).unwrap()
            && let Some(pending) = chat.answer(req, send, &view, 0)
        {
            held.push(pending);
        }
    };
    if send == Send::Shutdown {
        assert!(chat.reads_after.is_empty());
    } else if !matches!(view, History::Legacy) {
        assert_eq!(
            chat.reads_after.first(),
            Some(&stop_at),
            "{view:?}: expected a chat read before any further post, got {} posts: {:?}",
            chat.posts.len(),
            chat.posts
        );
    }
    assert!(
        status.success(),
        "recovery failed: {status}, {view:?}, posts: {:?}",
        chat.posts
    );
    assert_eq!(
        chat.uploads,
        send.files()
            .iter()
            .enumerate()
            .map(|(i, (name, _))| (i, name.to_string()))
            .collect::<Vec<_>>(),
        "files must precede text, once each and in order"
    );
    let row = ArcStore::open_bundle(journal)
        .unwrap()
        .get_side_effect(key)
        .unwrap()
        .unwrap();
    assert_eq!(
        row.attempts,
        if send == Send::Shutdown { 1 } else { 2 },
        "unexpected recovery count"
    );
    Recovery {
        posts: chat.posts,
        row,
    }
}

impl Recovery {
    fn confirmed(&self, primary: &str, others: &[&str]) {
        assert_eq!(self.row.status, SideEffectStatus::Receipt);
        let receipt: DeliveryReceipt =
            serde_json::from_value(self.row.receipt.clone().unwrap()).unwrap();
        assert_eq!(receipt.external_message_id, primary);
        assert_eq!(receipt.other_message_ids, others);
        assert_ne!(receipt.delivered_at, ouro_sense_sdk::DELIVERY_UNCONFIRMED);
    }

    fn uncertain(&self) {
        assert_eq!(self.row.status, SideEffectStatus::Unknown);
        assert!(self.row.receipt.is_none());
    }
}

#[test]
fn shutdown_during_a_claimed_recovery_leaves_the_original_tool_pending() {
    let pending = restart("Meet at noon.", Send::Shutdown, 1, History::Actual);
    assert_eq!(pending.posts, ["Meet at noon."]);
    assert_eq!(pending.row.status, SideEffectStatus::Attempted);
}

#[test]
fn a_failed_owed_replay_still_warns_the_clean_turn_not_to_send_again() {
    let unknown = restart("Meet at noon.", Send::Reply, 1, History::FailOwed);
    assert_eq!(unknown.posts, ["Meet at noon."]);
    unknown.uncertain();
}

#[test]
fn a_connected_hosts_sweep_recovers_the_original_guid_without_a_second_post() {
    let recovered = restart("Meet at noon.", Send::Reply, 1, History::Sweep);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.confirmed("message-1", &[]);
}

#[test]
fn two_pending_keys_cannot_claim_one_chat_row() {
    let recovered = restart("Meet at noon.", Send::Reply, 1, History::Competing);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.uncertain();
}

#[test]
fn control_server_starts_the_interrupted_turn_before_imessage_reconnects() {
    let confirmed = restart("Meet at noon.", Send::Startup, 1, History::Actual);
    assert_eq!(confirmed.posts, ["Meet at noon."]);
    confirmed.confirmed("message-1", &[]);
    let unknown = restart("Meet at noon.", Send::Startup, 1, History::MissingLast);
    assert_eq!(unknown.posts, ["Meet at noon."]);
    unknown.uncertain();
    let file = restart("", Send::StartupFile, 1, History::Actual);
    assert_eq!(file.posts, [FILE]);
    file.confirmed("message-1", &[]);
    let other = restart("", Send::StartupFile, 1, History::OtherFile);
    assert_eq!(other.posts, [FILE]);
    other.uncertain();
}

#[test]
fn one_post_survives_a_crash_before_the_receipt() {
    let recovered = restart("**Meet at noon.**", Send::Reply, 1, History::Actual);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.confirmed("message-1", &[]);
}

#[test]
fn a_cut_off_text_with_delivery_evidence_is_recognised_without_is_sent() {
    for view in [History::Actual, History::DeliveredFlag] {
        let recovered = restart("Meet at noon.", Send::Reply, 1, view);
        assert_eq!(recovered.posts, ["Meet at noon."]);
        recovered.confirmed("message-1", &[]);
    }
}

#[test]
fn an_upgrade_never_reposts_a_legacy_attempt_without_a_sense_ledger() {
    let recovered = restart("Meet at noon.", Send::Reply, 1, History::Legacy);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.uncertain();
}

#[test]
fn an_unanswered_history_request_settles_as_unconfirmed() {
    let recovered = restart("Meet at noon.", Send::Reply, 1, History::Stalled);
    assert_eq!(recovered.posts, ["Meet at noon."]);
    recovered.uncertain();
}

#[test]
fn missing_or_ambiguous_evidence_warns_the_agent_instead_of_resending() {
    for view in [
        History::MissingLast,
        History::Offline,
        History::TwoMatches,
        History::MalformedPeer,
        History::Pagination(json!({"total":1, "hasMore":"true"})),
        History::Pagination(json!({"total":2, "offset":1})),
        History::Pagination(json!({"limit":1, "offset":0})),
        History::Pagination(json!("invalid")),
        History::Changed("dateCreated", json!(1)),
        History::Changed("isFromMe", json!(false)),
        History::Changed("tempGuid", json!("other-send")),
        History::Changed("chatGuid", json!("another-chat")),
        History::Changed("dateDelivered", Value::Null),
        History::Changed("dateDelivered", json!(0)),
        History::Changed("dateDelivered", json!(-1)),
        History::Changed("dateDelivered", json!("invalid")),
        History::Changed("error", Value::Null),
        History::Changed("error", json!("0")),
        History::DeliveredFlagWithError,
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
fn a_confirmed_tool_resumes_with_the_actual_text_message_id() {
    let text = restart("Meet at noon.", Send::Tool, 1, History::Actual);
    assert_eq!(text.posts, ["Meet at noon."]);
    text.confirmed("message-1", &[]);
}

#[test]
fn a_confirmed_file_tool_resumes_with_the_message_id_not_the_blob_id() {
    let recovered = restart("", Send::File, 1, History::Actual);
    assert_eq!(recovered.posts, [FILE]);
    recovered.confirmed("message-1", &[]);
}

#[test]
fn matching_file_bytes_release_the_caption() {
    let matched = restart("Map attached.", Send::File, 1, History::Actual);
    assert_eq!(matched.posts, [FILE, "Map attached."]);
    matched.confirmed("message-2", &["message-1"]);
}

#[test]
fn a_file_and_its_text_sent_as_one_are_found_after_a_crash() {
    let matched = restart("Map attached.", Send::Together, 1, History::Actual);
    assert_eq!(matched.posts, [FILE]);
    matched.confirmed("message-1", &[]);
    for view in [
        History::OtherFile,
        History::Changed("text", json!("\u{fffc}Other words.")),
    ] {
        let other = restart("Map attached.", Send::Together, 1, view);
        assert_eq!(other.posts, [FILE]);
        other.uncertain();
    }
}

#[test]
fn different_bytes_with_the_same_name_size_and_caption_stop_the_send() {
    let other = restart("Map attached.", Send::File, 1, History::OtherFile);
    assert_eq!(other.posts, [FILE], "no second upload or orphan caption");
    other.uncertain();
}

#[test]
fn a_different_caption_cannot_release_the_rest_of_the_text() {
    let other = restart(
        "Here is the map.\n\nMeet at noon.",
        Send::File,
        2,
        History::Changed("text", json!("Here is the key.")),
    );
    assert_eq!(other.posts, [FILE, "Here is the map."]);
    other.uncertain();
}

#[test]
fn the_middle_of_three_files_recovers_in_order_before_the_caption() {
    let recovered = restart("Your itinerary.", Send::Files, 2, History::Actual);
    assert_eq!(
        recovered.posts,
        [
            "Meet at dock A.",
            "Take the ferry.",
            "Back by train.",
            "Your itinerary."
        ]
    );
    recovered.confirmed("message-4", &["message-1", "message-2", "message-3"]);
}

#[test]
fn the_interrupted_file_tool_learns_of_an_uncertain_upload_without_a_new_wake() {
    let file = restart("", Send::File, 1, History::MissingLast);
    assert_eq!(file.posts, [FILE]);
    file.uncertain();
}

#[test]
fn the_interrupted_text_tool_learns_of_an_ambiguous_send_without_a_new_wake() {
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

const DAY: u64 = 24 * 60 * 60 * 1000;

/// A chat with iMessages nobody confirmed, in a daemon whose clock the test moves.
struct Doubts {
    _dir: tempfile::TempDir,
    daemon: Daemon,
    clock: Arc<ManualClock>,
    turns: std::cell::Cell<usize>,
}

impl Doubts {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("testagent.ouro");
        setup(&root);
        let path = root.join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        agent["context"]["maxTokens"] = json!(12_000);
        std::fs::write(path, agent.to_string()).unwrap();
        let clock = Arc::new(ManualClock::new(1_798_700_000_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_messages_home(&root)
            .with_machine("test")
            .with_clock(clock.clone());
        Self {
            _dir: dir,
            daemon,
            clock,
            turns: std::cell::Cell::new(0),
        }
    }

    fn arc(&self) -> ArcStore {
        self.daemon.arc_store().unwrap()
    }

    fn send(&self, n: usize) {
        self.clock.advance(60_000);
        let (key, now) = (format!("send-{n}"), self.clock.now_ms());
        let attempt = SideEffectAttempt {
            idempotency_key: &key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        let payload = json!({"transport": "imessage", "conversation_id": CHAT,
            "text": format!("Crate {n} is at the dock."), "kind": "message"});
        let arc = self.arc();
        arc.begin_side_effect_with_payload(&attempt, &payload, None, now)
            .unwrap();
        let detail = Some(("iMessage did not answer.", false));
        assert!(arc.expire_imessage(&key, 1, detail, now).unwrap());
    }

    fn confirm(&self, n: usize) {
        let now = self.clock.now_ms();
        let receipt = json!({"delivered_at": now, "external_message_id": format!("message-{n}")});
        self.arc()
            .record_receipt(&format!("send-{n}"), &receipt, now)
            .unwrap();
    }

    /// What a turn's own opening tells it, and the openings its request still holds from before.
    fn turn(&self, trust: Trust) -> (String, String) {
        self.turns.set(self.turns.get() + 1);
        let messages = next_turn_as(&self.daemon, &format!("turn-{}", self.turns.get()), trust);
        let mut openings: Vec<&str> = messages.iter().filter_map(turn_context_of).collect();
        let own = openings.pop().unwrap().to_owned();
        (own, openings.join("\n"))
    }

    fn rewrite(&self, change: impl FnOnce(&mut Vec<Message>)) {
        let (arc, session) = (self.arc(), format!("imessage:{CHAT}"));
        let stored = arc
            .session_history_blob_with_generation(&session)
            .unwrap()
            .unwrap();
        let mut history: Vec<Message> = serde_json::from_str(&stored.body).unwrap();
        change(&mut history);
        let history = serde_json::to_string(&history).unwrap();
        let saved = arc.put_session_history_blob_cas(&session, &history, stored.generation);
        assert!(saved.unwrap().is_some());
    }

    /// A turn that cuts all that was said before, and what it is told.
    fn cut(&self, trust: Trust) -> String {
        self.rewrite(|history| {
            for index in 0..8 {
                history.push(Message::user_text(format!("Routine update {index}.")));
                history.push(Message::assistant_text("Routine progress. ".repeat(900)));
            }
        });
        let (own, before) = self.turn(trust);
        assert!(!before.contains("Crate "), "the cut left: {before}");
        own
    }
}

fn old_sends(count: usize) -> Doubts {
    let doubts = Doubts::new();
    for n in 0..count {
        doubts.send(n);
    }
    let (own, _) = doubts.turn(Trust::Family);
    assert_eq!(own.matches(" is at the dock.").count(), count, "{own}");
    doubts.clock.advance(2 * DAY);
    doubts
}

const COUNTED: &str = "iMessages to this chat whose delivery is still unconfirmed: ";

#[test]
fn a_cut_chat_does_not_hear_again_of_every_old_doubtful_send() {
    let told = old_sends(15).cut(Trust::Family);
    assert!(!told.contains(" is at the dock."), "{told}");
    assert!(told.contains(&format!("{COUNTED}15,")), "{told}");
}

#[test]
fn the_turn_after_a_cut_does_not_either() {
    let doubts = old_sends(15);
    doubts.cut(Trust::Family);
    let (own, before) = doubts.turn(Trust::Family);
    assert!(!own.contains(" is at the dock."), "{own}");
    // It still has the line the turn before it was told.
    assert!(!own.contains(COUNTED) && before.contains(COUNTED), "{own}");
    // And once a cut takes that one out, it is told again.
    assert!(doubts.cut(Trust::Family).contains(COUNTED));
}

#[test]
fn a_doubtful_send_from_today_is_told_again_after_a_cut() {
    let doubts = old_sends(15);
    doubts.send(99);
    let (own, _) = doubts.turn(Trust::Family);
    assert!(own.contains("Crate 99 is at the dock."), "{own}");
    let told = doubts.cut(Trust::Family);
    assert!(told.contains("Crate 99 is at the dock."), "{told}");
    assert!(
        told.contains("Do not resend an unconfirmed iMessage"),
        "{told}"
    );
    assert_eq!(told.matches(" is at the dock.").count(), 1, "{told}");
}

#[test]
fn old_doubtful_sends_are_counted_with_how_to_read_them() {
    let doubts = old_sends(25);
    let told = doubts.cut(Trust::Family);
    let line = told.lines().find(|l| l.contains(COUNTED)).unwrap();
    assert!(
        line.contains("Do not resend an unconfirmed iMessage"),
        "{line}"
    );
    let call = line.split("`peek_session ").nth(1).unwrap();
    let mut call: Value = serde_json::from_str(call.split('`').next().unwrap()).unwrap();
    assert!(line.contains("`older`"), "{line}");
    let mut read = String::new();
    while call.is_object() {
        let id = format!("read-{}", read.len());
        let (error, page) = tool(&doubts.daemon, &id, "peek_session", call);
        assert!(!error, "{page}");
        call = serde_json::from_str::<Value>(&page).unwrap()["older"].clone();
        read.push_str(&page);
    }
    for n in 0..25 {
        let text = format!("Crate {n} is at the dock.");
        assert!(read.contains(&text), "{text}: {read}");
    }
}

/// No later turn is sent a refused turn's opening.
#[test]
fn a_verdict_only_a_refused_turn_was_told_comes_again() {
    let doubts = old_sends(1);
    doubts.cut(Trust::Family);
    doubts.confirm(0);
    refused_turn(&doubts.daemon, "refused");
    let verdict = "now confirmed (message message-0)";
    let (own, _) = doubts.turn(Trust::Family);
    assert!(own.contains(verdict), "{own}");
    let told = doubts.cut(Trust::Family);
    assert!(!told.contains(verdict), "{told}");
}

/// A turn can save its opening and then end before a model reads it. A send from another session
/// that follows it isn't an answer, and neither is one from a turn that wasn't sent that opening.
#[test]
fn an_opening_no_model_answered_told_nobody() {
    for after in ["nothing", "a send", "a guest's turn"] {
        let doubts = old_sends(1);
        doubts.rewrite(|history| history.retain(|m| m.role != Role::Assistant));
        if after == "a guest's turn" {
            doubts.turn(Trust::Friend);
        }
        doubts.rewrite(|history| {
            if after == "a send" {
                history.push(Message::assistant_text("The ferry is in.").with_proactive_outbound());
            }
            let long = "Routine progress. ".repeat(900);
            history.extend((0..8).map(|_| Message::user_text(&long)));
        });
        let (own, before) = doubts.turn(Trust::Family);
        assert!(!before.contains("Crate 0"), "{after}: {before}");
        assert!(own.contains("Crate 0 is at the dock."), "{after}: {own}");
    }
}

/// Only a turn that can read the chat's sends is left with a count of them.
#[test]
fn a_turn_of_the_agents_own_is_told_old_doubtful_sends_whole() {
    let told = old_sends(2).cut(Trust::Own);
    assert_eq!(told.matches(" is at the dock.").count(), 2, "{told}");
}

/// Nobody has heard its words, so a count would hide what may be out there.
#[test]
fn an_old_doubtful_send_no_turn_was_told_of_is_told_whole() {
    let doubts = old_sends(2);
    doubts.send(7);
    doubts.clock.advance(3 * DAY);
    let told = doubts.cut(Trust::Family);
    assert!(told.contains("Crate 7 is at the dock."), "{told}");
    assert_eq!(told.matches(" is at the dock.").count(), 1, "{told}");
    assert!(told.contains(&format!("{COUNTED}2,")), "{told}");
}

/// A refused turn's opening goes to no later turn.
#[test]
fn a_refused_turn_is_not_one_that_heard() {
    let doubts = Doubts::new();
    doubts.send(1);
    refused_turn(&doubts.daemon, "refused");
    doubts.clock.advance(2 * DAY);
    let (own, _) = doubts.turn(Trust::Family);
    assert!(own.contains("Crate 1 is at the dock."), "{own}");
}

/// A guest's turn can't read the chat's sends, so it gets the words.
#[test]
fn a_guest_is_told_old_doubtful_sends_whole() {
    let doubts = old_sends(2);
    doubts.turn(Trust::Friend);
    let told = doubts.cut(Trust::Friend);
    assert_eq!(told.matches(" is at the dock.").count(), 2, "{told}");
    assert!(!told.contains("peek_session"), "{told}");
}

#[test]
fn a_late_verdict_on_an_old_send_is_told_once_through_cuts() {
    let doubts = old_sends(3);
    doubts.cut(Trust::Family);
    doubts.confirm(1);
    let (own, _) = doubts.turn(Trust::Family);
    assert!(
        own.contains("now confirmed (message message-1)] Crate 1"),
        "{own}"
    );
    assert!(own.contains(&format!("{COUNTED}2,")), "{own}");
    for _ in 0..2 {
        let told = doubts.cut(Trust::Family);
        assert!(!told.contains("message-1"), "{told}");
        let (own, _) = doubts.turn(Trust::Family);
        assert!(!own.contains("message-1"), "{own}");
    }
}
