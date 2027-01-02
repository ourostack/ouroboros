//! Synthetic stock-helper reads, including indistinguishable dropped and slow accepted sends.

use crate::patience::PATIENCE;
use ouro_sense_sdk::{
    HostMeta, NullSink, OutboundKind, OutboundParams, SenseHandler, TypingParams, TypingState,
    code, now_ms,
};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, IMessageHandler, OutboundConfig, ShutdownSignal,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

const CHAT: &str = "iMessage;-;synthetic";
const TEXT: &str = "The synthetic reply";

#[derive(Default)]
struct State {
    queued: Vec<Value>,
    executed: Vec<String>,
    posts: usize,
    delivered: usize,
    accepted: Option<Value>,
    rows: Vec<Value>,
    observations: Vec<String>,
    refuse: bool,
    unknown_post: bool,
    response_delay: Duration,
}

struct Transport {
    state: Arc<Mutex<State>>,
    handler: IMessageHandler,
    server: Arc<tiny_http::Server>,
    worker: Option<JoinHandle<()>>,
    answered: mpsc::Receiver<()>,
}

impl Transport {
    fn new(accept_first: bool, timeout: Duration) -> Self {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let url = format!("http://{}", server.server_addr());
        let state = Arc::new(Mutex::new(State::default()));
        let (serving, script) = (Arc::clone(&server), Arc::clone(&state));
        let (answer, answered) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            while let Ok(mut request) = serving.recv() {
                let path = request.url().split('?').next().unwrap().to_string();
                let mut raw = String::new();
                request.as_reader().read_to_string(&mut raw).unwrap();
                let mut state = script.lock().unwrap();
                let mut status = 200;
                let body = if path.ends_with("/typing") {
                    let action = if request.method() == &tiny_http::Method::Post {
                        "start-typing"
                    } else {
                        "stop-typing"
                    };
                    if state.posts == 0 {
                        state.queued.push(json!({"action":action}));
                    } else {
                        state.executed.push(action.into());
                    }
                    state.observations.push(format!("{action}:200"));
                    json!({"status":200})
                } else if path == "/api/v1/message/text" {
                    let posted: Value = serde_json::from_str(&raw).unwrap();
                    state.posts += 1;
                    if state.refuse {
                        status = 400;
                        json!({"status":400, "data":{
                            "chatGuid":CHAT, "tempGuid":posted["tempGuid"],
                            "isFromMe":true, "isSent":false
                        }})
                    } else if state.posts == 1 {
                        state
                            .queued
                            .push(json!({"action":"send-message","data":posted}));
                        let commands = state
                            .queued
                            .iter()
                            .map(|command| format!("{command}\n"))
                            .collect::<Vec<_>>();
                        let reads = if accept_first {
                            commands
                        } else {
                            vec![commands.concat()]
                        };
                        for read in reads {
                            // 0.0.21 handleMessage truncates at the first "}\n{".
                            let first = read.split("}\n{").next().unwrap();
                            let first = if read.contains("}\n{") {
                                format!("{first}}}")
                            } else {
                                first.into()
                            };
                            let command: Value = serde_json::from_str(first.trim()).unwrap();
                            state
                                .executed
                                .push(command["action"].as_str().unwrap().into());
                            if command["action"] == "send-message" {
                                state.delivered += 1;
                                state.accepted = Some(row(&posted, "original", now_ms()));
                            }
                        }
                        state.queued.clear();
                        // An accepted send delayed before database visibility has the same REST evidence.
                        state.observations.push("text:500".into());
                        status = 500;
                        json!({"status":500, "error":{"message":"Message Send Error -> Transaction timeout"}})
                    } else if state.unknown_post {
                        status = 500;
                        json!({"status":500,"error":{"message":"Transaction timeout"},"data":{
                            "chatGuid":CHAT, "tempGuid":posted["tempGuid"],
                            "isFromMe":true, "isSent":false, "error":0
                        }})
                    } else {
                        state.delivered += 1;
                        state.rows.push(row(&posted, "retry", now_ms()));
                        json!({"status":200,"data":{"guid":"retry"}})
                    }
                } else if path.ends_with("/message") {
                    let rows = state.rows.len();
                    state.observations.push(format!("history:{rows}"));
                    json!({"status":200,"data":state.rows})
                } else {
                    json!({"status":200,"data":{}})
                };
                let delay = if path == "/api/v1/message/text" && state.posts == 1 {
                    state.response_delay
                } else {
                    Duration::ZERO
                };
                drop(state);
                std::thread::sleep(delay);
                let _ = request.respond(
                    tiny_http::Response::from_string(body.to_string()).with_status_code(status),
                );
                if path == "/api/v1/message/text" {
                    let _ = answer.send(());
                }
            }
        });
        let api = Arc::new(
            BlueBubblesApi::new(BlueBubblesConfig {
                base_url: url,
                password: "synthetic-only".into(),
                allow_loopback_http: true,
                timeout,
            })
            .unwrap(),
        );
        let handler = IMessageHandler::new(
            api,
            OutboundConfig {
                verdict_wait: Duration::ZERO,
                ..Default::default()
            },
            Arc::new(NullSink),
            Arc::new(ShutdownSignal::default()),
        );
        Self {
            state,
            handler,
            server,
            worker: Some(worker),
            answered,
        }
    }

    fn typing(&self, state: TypingState) {
        self.handler.typing(TypingParams {
            meta: HostMeta {
                nonce: "synthetic".into(),
                seq: 1,
            },
            transport: "imessage".into(),
            conversation_id: CHAT.into(),
            thread_id: None,
            state,
        });
    }

    fn send_behind_typing(&self) -> ouro_sense_sdk::RpcError {
        self.typing(TypingState::Start);
        self.typing(TypingState::Stop);
        self.typing(TypingState::Start);
        let error = self.handler.outbound(message("reply")).unwrap_err();
        assert_eq!(error.code, code::UNCONFIRMED);
        assert!(error.message.contains("Delivery is unknown"));
        assert!(error.data.is_none());
        error
    }

    fn reveal(&self) {
        let mut state = self.state.lock().unwrap();
        state.rows = state.accepted.clone().into_iter().collect();
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.server.unblock();
        self.worker.take().unwrap().join().unwrap();
    }
}

fn message(key: &str) -> OutboundParams {
    OutboundParams {
        meta: HostMeta {
            nonce: "synthetic".into(),
            seq: 1,
        },
        idempotency_key: key.into(),
        transport: "imessage".into(),
        conversation_id: CHAT.into(),
        thread_id: None,
        in_reply_to: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: TEXT.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn row(posted: &Value, guid: &str, at: u64) -> Value {
    json!({
        "guid":guid, "chatGuid":CHAT, "tempGuid":posted["tempGuid"],
        "text":posted["message"], "isFromMe":true, "dateCreated":at,
        "isDelivered":true, "error":0, "attachments":[]
    })
}

#[test]
fn stock_drop_and_slow_accept_are_indistinguishable_without_a_resend() {
    let mut traces = Vec::new();
    for accepted in [false, true] {
        let bb = Transport::new(accepted, Duration::from_secs(5));
        bb.send_behind_typing();
        assert_eq!(bb.state.lock().unwrap().executed[0], "start-typing");
        // A later helper command succeeds, but it is not an acceptance barrier for the send.
        bb.typing(TypingState::Start);
        bb.typing(TypingState::Stop);
        for _ in 0..2 {
            assert_eq!(
                bb.handler
                    .recover_outbound(message("reply"))
                    .unwrap_err()
                    .code,
                code::UNCONFIRMED
            );
        }
        traces.push(bb.state.lock().unwrap().observations.clone());
        bb.reveal();
        if accepted {
            let receipt = bb.handler.recover_outbound(message("reply")).unwrap();
            assert_eq!(receipt.external_message_id, "original");
            assert_eq!(bb.handler.outbound(message("reply")).unwrap(), receipt);
        } else {
            assert_eq!(
                bb.handler
                    .recover_outbound(message("reply"))
                    .unwrap_err()
                    .code,
                code::UNCONFIRMED
            );
        }
        let state = bb.state.lock().unwrap();
        assert_eq!(state.posts, 1, "uncertain recovery must not post again");
        assert_eq!(state.delivered, usize::from(accepted));
        assert_eq!(state.rows.len(), usize::from(accepted));
    }
    assert_eq!(
        traces[0], traces[1],
        "the stock client's observations cannot prove a drop"
    );
}

#[test]
fn a_delayed_sent_receipt_recovers_the_original_reply_exactly_once() {
    let bb = Transport::new(true, Duration::from_secs(5));
    bb.send_behind_typing();
    bb.reveal();
    bb.state.lock().unwrap().rows[0]["isDelivered"] = json!(false);
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    bb.state.lock().unwrap().rows[0]["isDelivered"] = json!(true);
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap()
            .external_message_id,
        "original"
    );
    let state = bb.state.lock().unwrap();
    assert_eq!((state.posts, state.delivered, state.rows.len()), (1, 1, 1));
}

#[test]
fn a_transport_timeout_does_not_release_a_dropped_or_accepted_send() {
    for accepted in [false, true] {
        let bb = Transport::new(accepted, Duration::from_millis(100));
        bb.state.lock().unwrap().response_delay = Duration::from_millis(250);
        bb.send_behind_typing();
        bb.answered.recv_timeout(PATIENCE).unwrap();
        assert_eq!(
            bb.handler
                .recover_outbound(message("reply"))
                .unwrap_err()
                .code,
            code::UNCONFIRMED
        );
        bb.reveal();
        // The accepted row may be outside this short request window. It still cannot justify a repost.
        let _ = bb.handler.recover_outbound(message("reply"));
        let state = bb.state.lock().unwrap();
        assert_eq!((state.posts, state.delivered), (1, usize::from(accepted)));
    }
}

#[test]
fn an_identical_reply_from_another_send_is_not_our_receipt() {
    let bb = Transport::new(true, Duration::from_secs(5));
    bb.send_behind_typing();
    bb.reveal();
    {
        let mut state = bb.state.lock().unwrap();
        let mut other = state.rows[0].clone();
        other["guid"] = json!("another-device");
        other["tempGuid"] = json!("another-send");
        state.rows = vec![other];
    }
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    {
        let mut state = bb.state.lock().unwrap();
        let ours = state.accepted.clone().unwrap();
        state.rows.push(ours);
    }
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    assert_eq!(bb.state.lock().unwrap().posts, 1);
}

#[test]
fn a_row_outside_the_original_send_window_stays_uncertain() {
    let bb = Transport::new(true, Duration::from_secs(5));
    bb.send_behind_typing();
    bb.reveal();
    // Synthetic timestamps, not a real wait: acceptance may happen after the REST budget.
    bb.state.lock().unwrap().rows[0]["dateCreated"] = json!(now_ms() + 60_000);
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    assert_eq!(bb.state.lock().unwrap().posts, 1);
}

#[test]
fn two_pending_sends_with_identical_text_cannot_share_one_receipt() {
    let bb = Transport::new(true, Duration::from_secs(5));
    bb.send_behind_typing();
    bb.state.lock().unwrap().unknown_post = true;
    assert_eq!(
        bb.handler.outbound(message("second")).unwrap_err().code,
        code::UNCONFIRMED
    );
    bb.reveal();
    bb.state.lock().unwrap().rows[0]["tempGuid"] = Value::Null;
    assert_eq!(
        bb.handler
            .recover_outbound(message("reply"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    assert_eq!(
        bb.handler
            .recover_outbound(message("second"))
            .unwrap_err()
            .code,
        code::UNCONFIRMED
    );
    let state = bb.state.lock().unwrap();
    assert_eq!((state.posts, state.delivered), (2, 1));
}

#[test]
fn only_an_affirmative_refusal_allows_another_post() {
    let bb = Transport::new(false, Duration::from_secs(5));
    bb.state.lock().unwrap().refuse = true;
    let refused = bb.handler.outbound(message("reply")).unwrap_err();
    assert_eq!(refused.code, code::TERMINAL);
    assert_eq!(refused.data.unwrap()["nothing_sent"], true);
    bb.state.lock().unwrap().refuse = false;
    assert_eq!(
        bb.handler
            .outbound(message("reply"))
            .unwrap()
            .external_message_id,
        "retry"
    );
    assert_eq!(
        bb.handler
            .outbound(message("reply"))
            .unwrap()
            .external_message_id,
        "retry"
    );
    let state = bb.state.lock().unwrap();
    assert_eq!((state.posts, state.delivered, state.rows.len()), (2, 1, 1));
}

mod captured_reads {
    use serde_json::{Value, json};

    // Source model only, not Objective-C execution:
    // BlueBubblesApp/bluebubbles-helper at 2163c5aa39e56077d2f3e510808ac20b0703843b,
    // NetworkController.m:97-104 logs the decoded read before dispatch;
    // BlueBubblesHelper.m:166-185 cuts at "}\n{", logs the prefix, then parses it.
    #[derive(Clone)]
    struct Capture {
        raw: Option<String>,
        kept: Option<String>,
        complete: bool,
        stock_021: bool,
    }

    #[derive(Default)]
    struct RecordingSink {
        parsed: Vec<Value>,
        pending: Vec<Value>,
        completed: Vec<Value>,
    }

    impl RecordingSink {
        fn read(&mut self, bytes: &[u8]) -> Capture {
            let raw = std::str::from_utf8(bytes).ok().map(str::to_owned);
            let kept = raw.as_deref().map(stock_prefix).map(str::to_owned);
            if let Some(command) = kept
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
            {
                self.parsed.push(command.clone());
                if command["action"] == "send-message" {
                    self.pending.push(command);
                }
            }
            Capture {
                raw,
                kept,
                complete: true,
                stock_021: true,
            }
        }

        fn finish_pending(&mut self) {
            self.completed.append(&mut self.pending);
        }
    }

    fn stock_prefix(raw: &str) -> &str {
        match raw.find("}\n{") {
            Some(end) => &raw[..=end],
            None => raw,
        }
    }

    #[derive(Debug, PartialEq)]
    enum ReadLocalEvidence {
        DroppedFromCapturedRead,
        ParsedFromCapturedRead,
        Unknown,
    }

    // Completeness, pairing and source identity are supplied by the fictional harness.
    // Stock log lines do not themselves certify these properties or global non-acceptance.
    fn compare(captures: &[Capture], target: &Value) -> ReadLocalEvidence {
        let Some(identity) = target["transactionId"].as_str().filter(|id| !id.is_empty()) else {
            return ReadLocalEvidence::Unknown;
        };
        let mut occurrences = Vec::new();
        for capture in captures {
            if !capture.complete || !capture.stock_021 {
                return ReadLocalEvidence::Unknown;
            }
            let (Some(raw), Some(kept)) = (&capture.raw, &capture.kept) else {
                return ReadLocalEvidence::Unknown;
            };
            if !raw.ends_with('\n') || kept != stock_prefix(raw) {
                return ReadLocalEvidence::Unknown;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(kept) else {
                return ReadLocalEvidence::Unknown;
            };
            for (index, line) in raw.trim_end_matches('\n').split('\n').enumerate() {
                let Ok(command) = serde_json::from_str::<Value>(line) else {
                    return ReadLocalEvidence::Unknown;
                };
                if command["transactionId"] == identity {
                    if command != *target {
                        return ReadLocalEvidence::Unknown;
                    }
                    occurrences.push((index, parsed.clone()));
                }
            }
        }
        match occurrences.as_slice() {
            [(0, parsed)] if parsed == target => ReadLocalEvidence::ParsedFromCapturedRead,
            [(index, _)] if *index > 0 => ReadLocalEvidence::DroppedFromCapturedRead,
            _ => ReadLocalEvidence::Unknown,
        }
    }

    fn send(identity: &str) -> Value {
        json!({
            "action":"send-message", "transactionId":identity,
            "data":{"chatGuid":"iMessage;-;fictional", "message":"Fictional reply"}
        })
    }

    fn read(commands: &[Value]) -> Vec<u8> {
        commands
            .iter()
            .map(|command| format!("{command}\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn combined(target: &Value) -> Vec<u8> {
        read(&[
            json!({"action":"start-typing","transactionId":"typing-1"}),
            json!({"action":"stop-typing","transactionId":"typing-2"}),
            json!({"action":"start-typing","transactionId":"typing-3"}),
            target.clone(),
        ])
    }

    #[test]
    fn complete_captures_distinguish_a_read_local_drop_from_a_pending_send() {
        let target = send("fictional-send-1");
        let mut dropped = RecordingSink::default();
        let mut slow = RecordingSink::default();
        let dropped_capture = dropped.read(&combined(&target));
        let slow_capture = slow.read(&read(std::slice::from_ref(&target)));
        assert_eq!(
            compare(&[dropped_capture], &target),
            ReadLocalEvidence::DroppedFromCapturedRead
        );
        assert_eq!(
            compare(&[slow_capture], &target),
            ReadLocalEvidence::ParsedFromCapturedRead
        );
        assert_eq!(dropped.parsed.len(), 1);
        assert_eq!(dropped.parsed[0]["action"], "start-typing");
        assert!(dropped.pending.is_empty());
        assert_eq!(slow.parsed, vec![target.clone()]);
        assert_eq!(slow.pending, vec![target.clone()]);
        assert!(dropped.completed.is_empty());
        assert!(slow.completed.is_empty(), "parsing is not delivery");
        // No clock, recipient or resend: completion is held until the comparison has finished.
        slow.finish_pending();
        dropped.finish_pending();
        assert_eq!(slow.completed, vec![target]);
        assert!(dropped.completed.is_empty());
        assert_eq!((dropped.parsed.len(), slow.parsed.len()), (1, 1));
    }

    #[test]
    fn individually_damaged_capture_twins_never_certify_a_drop_or_acceptance() {
        let target = send("fictional-send-1");
        for bytes in [combined(&target), read(std::slice::from_ref(&target))] {
            let mut sink = RecordingSink::default();
            let valid = sink.read(&bytes);
            assert_ne!(
                compare(std::slice::from_ref(&valid), &target),
                ReadLocalEvidence::Unknown
            );
            let parsed_before = sink.parsed.clone();
            let mut cases = Vec::new();
            let mut capture = valid.clone();
            capture.raw = None;
            cases.push(("missing read", capture));
            let mut capture = valid.clone();
            capture.kept = None;
            cases.push(("missing parser line", capture));
            let mut capture = valid.clone();
            capture.complete = false;
            cases.push(("capture completeness unknown", capture));
            let mut capture = valid.clone();
            capture.stock_021 = false;
            cases.push(("source identity unknown", capture));
            let mut capture = valid.clone();
            capture.raw.as_mut().unwrap().pop();
            cases.push(("truncated read", capture));
            let mut capture = valid.clone();
            capture.kept.as_mut().unwrap().pop();
            cases.push(("truncated parser line", capture));
            let mut capture = valid.clone();
            capture.kept = Some(send("different-send").to_string());
            cases.push(("unpaired parser line", capture));
            for (case, capture) in cases {
                assert_eq!(
                    compare(&[capture], &target),
                    ReadLocalEvidence::Unknown,
                    "{case}"
                );
                assert_eq!(
                    sink.parsed, parsed_before,
                    "comparison cannot execute: {case}"
                );
                assert!(sink.completed.is_empty());
            }
        }
    }

    #[test]
    fn repeated_or_conflicting_identity_and_text_only_matches_stay_unknown() {
        let target = send("fictional-send-1");
        let mut sink = RecordingSink::default();
        let dropped = sink.read(&combined(&target));
        assert_eq!(
            compare(std::slice::from_ref(&dropped), &target),
            ReadLocalEvidence::DroppedFromCapturedRead
        );
        assert_eq!(
            compare(&[dropped.clone(), dropped.clone()], &target),
            ReadLocalEvidence::Unknown,
            "a repeated capture is not another proof"
        );
        let parsed = sink.read(&read(std::slice::from_ref(&target)));
        assert_eq!(
            compare(&[dropped.clone(), parsed], &target),
            ReadLocalEvidence::Unknown,
            "a drop in one read does not exclude another execution"
        );
        let duplicate = sink.read(&read(&[target.clone(), target.clone()]));
        assert_eq!(compare(&[duplicate], &target), ReadLocalEvidence::Unknown);
        let mut changed = target.clone();
        changed["data"]["message"] = json!("Different fictional reply");
        let conflict = sink.read(&combined(&changed));
        assert_eq!(compare(&[conflict], &target), ReadLocalEvidence::Unknown);
        let other = sink.read(&combined(&send("fictional-send-2")));
        assert_eq!(
            compare(&[other], &target),
            ReadLocalEvidence::Unknown,
            "identical words do not identify a transaction"
        );
        let mut no_identity = target.clone();
        no_identity.as_object_mut().unwrap().remove("transactionId");
        assert_eq!(
            compare(&[dropped], &no_identity),
            ReadLocalEvidence::Unknown
        );
        assert!(sink.completed.is_empty());
    }

    #[test]
    fn partial_and_split_utf8_reads_are_not_complete_command_evidence() {
        let mut target = send("fictional-send-1");
        target["data"]["message"] = json!("Fictional \u{e9} reply");
        let bytes = read(std::slice::from_ref(&target));
        let split = bytes.iter().position(|byte| *byte == 0xc3).unwrap() + 1;
        for split in [bytes.len() / 2, split] {
            let mut sink = RecordingSink::default();
            let captures = [sink.read(&bytes[..split]), sink.read(&bytes[split..])];
            assert_eq!(compare(&captures, &target), ReadLocalEvidence::Unknown);
            assert!(sink.parsed.is_empty());
            assert!(sink.pending.is_empty());
            assert!(sink.completed.is_empty());
        }
    }
}
