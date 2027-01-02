//! An answer the sense cannot deliver (the Bot Framework's `-32010` "connector unreachable:
//! Network Error", mid-stream or on the final) lands whole exactly once, or the agent hears of
//! it on its next turn, and no journal row stays `attempted`.

use crate::common::*;
use ouro_arc::{SideEffectAttempt, SideEffectStatus, TurnStatus};
use ouro_sense_host::host::{Address, PeerSender};
use ouro_sense_host::runner::{ApprovalPrompt, TurnReply};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const ANSWER: &str = "Here is the whole long answer, every word of it.";

fn network_error() -> RpcError {
    RpcError::new(code::RETRYABLE, "connector unreachable: Network Error")
}

/// Answers one outbound frame, given how many of its kind the sense has seen.
type Script = dyn Fn(&OutboundParams, usize) -> Result<(), RpcError> + Send + Sync;

/// A streaming sense whose outbound answers come from `script`; every frame it saw is kept.
struct Scripted {
    seen: Mutex<Vec<OutboundParams>>,
    script: Box<Script>,
}

impl Scripted {
    fn new(
        script: impl Fn(&OutboundParams, usize) -> Result<(), RpcError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            script: Box::new(script),
        })
    }

    fn kinds(&self) -> Vec<(OutboundKind, String)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|p| (p.kind, p.text.clone()))
            .collect()
    }

    /// Frames of `kind` that carried the whole answer.
    fn whole(&self, kind: OutboundKind) -> usize {
        self.kinds()
            .iter()
            .filter(|(k, t)| *k == kind && t == ANSWER)
            .count()
    }
}

impl SenseHandler for Scripted {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let n = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(p.clone());
            seen.iter().filter(|s| s.kind == p.kind).count()
        };
        (self.script)(&p, n)?;
        Ok(DeliveryReceipt {
            external_message_id: "ext-1".into(),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

/// A runner that streams its answer in pieces and records the text of every turn it is given.
fn streaming_runner(turns: Arc<Mutex<Vec<String>>>) -> Arc<FnRunner> {
    FnRunner::new(move |req, on_delta| {
        turns.lock().unwrap().push(req.text.clone());
        on_delta("Here is the whole ");
        on_delta("long answer, ");
        TurnReply::Text(ANSWER.into())
    })
}

fn rig_and_turns() -> (Rig, Arc<Mutex<Vec<String>>>) {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let rig = rig_with(streaming_runner(turns.clone()), |c| {
        c.outbound_retry_ms = vec![0, 0, 0];
    });
    (rig, turns)
}

fn connect_scripted(rig: &Rig, handler: Arc<Scripted>) -> SenseClient {
    connect_as(rig, "chat", handler)
}

fn connect_as(rig: &Rig, sense: &str, handler: Arc<dyn SenseHandler>) -> SenseClient {
    let caps = Capabilities {
        streaming_edits: sense == "chat",
        media_upload: matches!(sense, "imessage" | "a2a"),
        ..Capabilities::default()
    };
    connect_with(rig, sense, caps, handler)
}

fn connect_with(
    rig: &Rig,
    sense: &str,
    caps: Capabilities,
    handler: Arc<dyn SenseHandler>,
) -> SenseClient {
    let h = rig.host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let cfg = ClientConfig::new(sense, &format!("tok-{sense}"), caps);
    let client = SenseClient::start(
        cfg,
        Arc::new(connector),
        handler,
        Arc::new(ouro_core::telemetry::MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    wait_for("the host to have the sense", || {
        rig.host.is_connected(sense)
    });
    client
}

/// An error from a sense that says one thing more about the send.
fn refusal(code: i64, says: &str, also: &str) -> RpcError {
    let mut e = RpcError::new(code, says);
    e.data = Some(serde_json::json!({also: true}));
    e
}

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

fn attempted(rig: &Rig) -> usize {
    rig.store
        .list_side_effects(Some(SideEffectStatus::Attempted))
        .unwrap()
        .len()
}

fn peer_busy() -> RpcError {
    RpcError {
        code: code::RETRYABLE,
        message: "busy".into(),
        data: Some(
            serde_json::json!({"verdict":"refused", "peer_code":code::BACKPRESSURE,
            "whole_message":true}),
        ),
    }
}

fn peers(cfg: &mut ouro_sense_host::config::HostConfig) {
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    cfg.senses.push(SenseBinding::new(
        "a2a",
        "tok-a2a",
        vec![TransportBinding {
            transport: "a2a".into(),
            trust_ceiling: ouro_core::Trust::Friend,
        }],
        true,
    ));
    cfg.outbound_retry_ms = vec![10];
    cfg.outage_replay.tick = Some(std::time::Duration::from_millis(10));
}

fn send_peer(rig: &Rig) -> Result<ouro_sense_host::host::PeerDelivery, String> {
    rig.host.send_peer_message(
        "did:key:butler",
        None,
        "private test words",
        "same-key",
        None,
    )
}

fn manual_peers(config: &mut ouro_sense_host::config::HostConfig) {
    peers(config);
    config.outage_replay.tick = None;
    config.settle_ms = 0;
}

fn from_peer(key: &str, text: &str) -> InboundParams {
    let mut p = inbound("a2a", "did:key:butler", "did:key:butler", key, text);
    p.transport_meta = serde_json::json!({"peer":true});
    p
}

/// `text` as the agent reads it when [`from_peer`] brings it.
fn heard(text: &str) -> String {
    ouro_core::outside::mark("a message from another agent, did:key:butler", text)
}

#[test]
fn a_handed_busy_peer_line_waits_until_delivery_or_one_terminal_notice() {
    use ouro_core::{Clock, ManualClock, Trust};
    use ouro_sense_host::relay::{Handed, Relayed};
    for (accept, restart) in [(true, false), (false, false), (true, true)] {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let (started, running) = std::sync::mpsc::channel();
        let runner = FnRunner::new(move |_, _| {
            started.send(()).unwrap();
            held.pass();
            TurnReply::Silent
        });
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(clock.clone(), runner.clone(), manual_peers);
        let ready = Arc::new(AtomicBool::new(false));
        let takes = ready.clone();
        let peer = Scripted::new(move |_, _| {
            if takes.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(peer_busy())
            }
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        client
            .send_inbound(&from_peer("ask", "a question"))
            .unwrap();
        running.recv_timeout(T).unwrap();
        let line = Handed {
            from: "scheduled:synthetic-reminder on another machine",
            text: "The van comes at noon.",
            in_reply_to: None,
            key: "handed-send",
            asked_by: None,
        };
        assert_eq!(
            rig.host
                .relay("a2a", "did:key:butler", &line, Trust::Family),
            Ok(Relayed::Handed)
        );
        gate.release();
        assert!(rig.host.wait_idle(T));
        let waiting = rig.store.peer_waits().unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].from_session.as_deref(), Some(line.from));
        assert!(runner.left_out.lock().unwrap().is_empty());
        assert_eq!(
            rig.store
                .reminder_handoffs("forwarded:handed-send")
                .unwrap()
                .outcome,
            Some(ouro_arc::ReminderRelay::Waiting)
        );
        let rig = if restart {
            rig.store
                .complete_turn(&rig.host.handed_key("a2a", line.key))
                .unwrap();
            assert_eq!(
                rig.store
                    .reminder_handoffs("forwarded:handed-send")
                    .unwrap()
                    .outcome,
                Some(ouro_arc::ReminderRelay::Waiting),
                "a completed relay cannot settle its still-pending send"
            );
            client.shutdown();
            rig.host.shutdown();
            let Rig { dir, .. } = rig;
            rig_in(dir, runner.clone(), manual_peers, friends(), clock.clone())
        } else {
            rig
        };
        let restarted = restart.then(|| connect_as(&rig, "a2a", peer.clone()));
        ready.store(accept, Ordering::SeqCst);
        clock.advance(if accept {
            10_000
        } else {
            waiting[0].until_ms - clock.now_ms()
        });
        rig.host.sweep_stuck_outbound();
        rig.host.poll_outage_replays();
        assert!(rig.host.wait_idle(T));
        let row = rig.store.get_side_effect(line.key).unwrap().unwrap();
        assert_eq!(
            row.status,
            if accept {
                SideEffectStatus::Receipt
            } else {
                SideEffectStatus::Unknown
            }
        );
        assert_eq!(
            rig.store
                .reminder_handoffs("forwarded:handed-send")
                .unwrap()
                .outcome,
            Some(if accept {
                ouro_arc::ReminderRelay::Delivered
            } else {
                ouro_arc::ReminderRelay::Unconfirmed
            })
        );
        assert!(runner.left_out.lock().unwrap().is_empty());
        let tasks = rig.store.list_scheduled_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        if accept {
            assert!(!tasks[0].enabled);
            assert_eq!(peer.kinds().len(), 2);
        } else {
            assert!(
                tasks[0].prompt.contains("was not delivered"),
                "{:?}",
                tasks[0]
            );
            assert!(!tasks[0].prompt.contains("may have arrived"));
            assert_eq!(peer.kinds().len(), 1);
        }
        assert!(
            peer.seen
                .lock()
                .unwrap()
                .iter()
                .all(|p| p.idempotency_key == line.key)
        );
        if let Some(client) = restarted {
            client.shutdown();
        } else {
            client.shutdown();
        }
        rig.host.shutdown();
    }
}

#[test]
fn a_handed_line_the_reading_turn_sent_gets_only_its_peer_failure_notice() {
    use ouro_core::{Clock, ManualClock, Trust};
    use ouro_sense_host::relay::{Handed, Relayed};
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let finish = Arc::new(Gate::default());
    let finishing = finish.clone();
    let (started, running) = std::sync::mpsc::channel();
    let (read, reading) = std::sync::mpsc::channel();
    let runner = FnRunner::new(move |req, _| {
        started.send(req.cancel.clone()).unwrap();
        held.pass();
        assert!(!req.cancel.has_steering());
        let lines = req.cancel.take_steering();
        read.send(lines).unwrap();
        finishing.pass();
        TurnReply::Silent
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner.clone(), manual_peers);
    let peer = Scripted::new(|_, _| Err(peer_busy()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client
        .send_inbound(&from_peer("ask", "a question"))
        .unwrap();
    running.recv_timeout(T).unwrap();
    let line = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: None,
        key: "handed-send",
        asked_by: None,
    };
    assert_eq!(
        rig.host
            .relay("a2a", "did:key:butler", &line, Trust::Family),
        Ok(Relayed::Handed)
    );
    gate.release();
    assert!(
        reading
            .recv_timeout(T)
            .unwrap()
            .iter()
            .any(|s| s.contains(line.text))
    );
    for (key, text) in [
        ("own-send", line.text),
        ("other-send", "The bus comes at one."),
    ] {
        rig.host
            .send_peer_message(
                "did:key:butler",
                None,
                text,
                key,
                Some(PeerSender {
                    session: "a2a:did:key:butler",
                    turn: Some("a2a:a2a:ask"),
                }),
            )
            .unwrap();
    }
    clock.advance(rig.store.peer_waits().unwrap()[0].until_ms - clock.now_ms());
    rig.host.sweep_stuck_outbound();
    finish.release();
    assert!(rig.host.wait_idle(T));
    rig.host.poll_outage_replays();
    assert!(rig.host.wait_idle(T));
    let left_out = runner.left_out.lock().unwrap().clone();
    assert!(left_out.is_empty(), "{left_out:?}");
    assert!(runner.friction.lock().unwrap().is_empty());
    assert!(rig.store.get_side_effect(line.key).unwrap().is_none());
    let tasks = rig.store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 2, "distinct sends each keep their own notice");
    assert!(tasks.iter().all(|t| t.prompt.contains("was not delivered")));
    assert_eq!(peer.kinds().len(), 2);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_reused_peer_answer_binds_the_turn_before_its_different_final_reply() {
    use ouro_core::{ManualClock, Trust};
    use ouro_sense_host::relay::{Handed, Relayed};
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let (arrived, running) = std::sync::mpsc::channel();
    let runner = FnRunner::new(move |req, _| {
        arrived
            .send((req.session_id.clone(), req.cancel.clone()))
            .unwrap();
        held.pass();
        TurnReply::Text("A differently worded final answer.".into())
    });
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let rig = rig_on(clock.clone(), runner, manual_peers);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_with(
        &rig,
        "a2a",
        Capabilities {
            typing: true,
            ..Capabilities::default()
        },
        peer.clone(),
    );
    client
        .send_inbound(&from_peer("ask", "what time is the van?"))
        .unwrap();
    let (session, cancel) = running.recv_timeout(T).unwrap();
    clock.advance(31_000);
    let answer = Handed {
        from: "cli:dispatch",
        text: "The van comes at noon.",
        in_reply_to: Some("ask"),
        key: "dispatch",
        asked_by: None,
    };
    assert_eq!(
        rig.host
            .relay("a2a", "did:key:butler", &answer, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    rig.host
        .send_proactive_with_receipt(
            "a2a",
            "did:key:butler",
            answer.in_reply_to,
            answer.text,
            &[],
            answer.key,
        )
        .unwrap();
    rig.host
        .finish_direct_answer("a2a", "did:key:butler", answer.key);
    let own = Handed {
        from: &session,
        in_reply_to: None,
        key: "tool:send_message:original",
        ..answer
    };
    rig.host
        .reserve_turn_answer("a2a", "did:key:butler", &own, &cancel)
        .unwrap();
    rig.host
        .send_peer_message(
            "did:key:butler",
            None,
            own.text,
            own.key,
            Some(PeerSender {
                session: &session,
                turn: Some("a2a:a2a:ask"),
            }),
        )
        .unwrap();
    rig.host
        .finish_direct_answer("a2a", "did:key:butler", own.key);
    assert_eq!(
        rig.store
            .peer_submission("a2a:a2a:ask", Some("did:key:butler"), &[])
            .unwrap(),
        Some(SideEffectStatus::Receipt)
    );
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(peer.kinds().len(), 1);
    assert_eq!(peer.kinds()[0].1, answer.text);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn boundary_progress_covers_what_was_read_then_not_a_later_saved_question() {
    use ouro_core::ManualClock;
    let clock = Arc::new(ManualClock::new(100_000));
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text == heard("begin") {
            held.pass();
            assert_eq!(req.cancel.take_steering(), [heard("before")]);
            held.pass();
            assert_eq!(req.cancel.take_steering(), [heard("after")]);
            held.pass();
            TurnReply::Sent
        } else {
            TurnReply::Text(req.text.clone())
        }
    });
    let rig = rig_on(clock.clone(), runner, manual_peers);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&from_peer("early", "before")).unwrap();
    gate.release();
    gate.wait_reached(2);
    let reader = "a2a:a2a:reader";
    rig.host.turn_saved(reader);
    rig.host
        .send_peer_message(
            "did:key:butler",
            None,
            "progress",
            "tool:send_message:progress",
            Some(PeerSender {
                session: "a2a:did:key:butler",
                turn: Some(reader),
            }),
        )
        .unwrap();
    rig.host.turn_wrote("a2a:did:key:butler");
    client.send_inbound(&from_peer("late", "after")).unwrap();
    gate.release();
    gate.wait_reached(3);
    rig.host.turn_saved(reader);
    let cut = tempfile::tempdir().unwrap();
    rig.store
        .backup_to(&ouro_arc::bundle_db_path(cut.path()))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rig.host.shutdown();
    let reopened = rig_in(cut, echo_runner(), manual_peers, friends(), clock);
    let after = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&reopened, "a2a", after.clone());
    assert!(reopened.host.wait_idle(T));
    client.shutdown();
    reopened.host.shutdown();
    assert_eq!(
        after.kinds(),
        [(OutboundKind::Message, format!("echo: {}", heard("after")))]
    );
    assert_eq!(
        reopened
            .store
            .turn_attempt("a2a:a2a:early")
            .unwrap()
            .unwrap()
            .attempts,
        0
    );
    assert_eq!(
        peer.kinds(),
        [
            (OutboundKind::Message, "progress".into()),
            (OutboundKind::Message, heard("after"))
        ]
    );
}

/// When the peer's later question comes, in a turn that dies after it sent the peer a note.
#[derive(Clone, Copy, Debug)]
enum Later {
    Unread,
    ReadByTheFirstAttempt,
    InTheSecondAttempt,
}

/// The note covers what the turn had read when it sent it, in every attempt of that turn. What
/// came later gets its own answer, once.
#[test]
fn a_question_after_a_note_gets_its_answer_though_the_turn_died() {
    std::thread::scope(|s| {
        for later in [
            Later::Unread,
            Later::ReadByTheFirstAttempt,
            Later::InTheSecondAttempt,
        ] {
            for busy in [true, false] {
                s.spawn(move || later_question_is_answered(later, busy));
            }
        }
    });
}

fn later_question_is_answered(later: Later, busy: bool) {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runs = AtomicUsize::new(0);
    let runner = FnRunner::new(move |req, _| {
        if req.text == heard("after") {
            return TurnReply::Text("answer: after".into());
        }
        let first = runs.fetch_add(1, Ordering::SeqCst) == 0;
        held.pass();
        if !first {
            let read = req.cancel.take_steering();
            assert_eq!(read.last(), Some(&heard("after")), "{later:?}");
            return TurnReply::Text("not sent: the note stands in for it".into());
        }
        if matches!(later, Later::ReadByTheFirstAttempt) {
            assert_eq!(req.cancel.take_steering(), [heard("after")]);
        }
        std::thread::sleep(T);
        TurnReply::Silent
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, |config| {
        manual_peers(config);
        config.ready_stall_ms = 10_000;
    });
    let peer = Scripted::new(move |_, n| {
        if busy && n == 1 {
            Err(peer_busy())
        } else {
            Ok(())
        }
    });
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    let turn = Some("a2a:a2a:reader");
    let session = "a2a:did:key:butler";
    let sender = Some(PeerSender { session, turn });
    let note = "tool:send_message:note";
    (rig.host)
        .send_peer_message("did:key:butler", None, "on it", note, sender)
        .unwrap();
    let ask = || client.send_inbound(&from_peer("late", "after")).unwrap();
    if !matches!(later, Later::InTheSecondAttempt) {
        ask();
    }
    gate.release();
    gate.wait_reached(2);
    if matches!(later, Later::InTheSecondAttempt) {
        ask();
    }
    gate.release();
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said, ["on it", "answer: after"], "{later:?}, busy: {busy}");
    for key in ["a2a:a2a:reader", "a2a:a2a:late"] {
        let turn = rig.store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed, "{later:?}: {key}");
    }
    client.shutdown();
    rig.host.shutdown();
}

fn card() -> ouro_sense_host::runner::ApprovalPrompt {
    ouro_sense_host::runner::ApprovalPrompt {
        checkpoint_id: "cp1".into(),
        digest: "dig1".into(),
        summary: "Pay the invoice".into(),
        min_trust: ouro_core::Trust::Friend,
        expires_at_ms: u64::MAX,
    }
}

/// Sends the peer a file from its running turn `reader`.
fn send_plan(rig: &Rig) {
    let path = rig.dir.path().join("plan.txt");
    std::fs::write(&path, "the plan").unwrap();
    let file = ouro_sense_host::media::OutboundFile {
        path: path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let files = rig.host.prepare_attachments(&[file]).unwrap();
    let sender = PeerSender {
        session: "a2a:did:key:butler",
        turn: Some("a2a:a2a:reader"),
    };
    let butler = Address {
        sense_id: "a2a",
        conversation_id: "did:key:butler",
        in_reply_to: None,
        asked_by: None,
    };
    let key = "tool:send_message:file";
    (rig.host)
        .send_peer_files(&butler, "the plan", &files, key, sender)
        .unwrap();
}

/// The file may have nothing to do with what the turn read, so it silences nobody's words.
#[test]
fn a_file_does_not_silence_the_answer_to_a_question_that_runs_by_itself() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text == heard("after") {
            return TurnReply::Text("answer: after".into());
        }
        held.pass();
        assert_eq!(req.cancel.take_steering(), [heard("after")]);
        held.pass();
        TurnReply::NeedsApproval(card())
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, manual_peers);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&from_peer("late", "after")).unwrap();
    gate.release();
    gate.wait_reached(2);
    send_plan(&rig);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    let answers = said.iter().filter(|text| *text == "answer: after");
    assert_eq!(answers.count(), 1, "{said:?}");
    client.shutdown();
    rig.host.shutdown();
}

/// A file counts only for the turn that sent it, not for one that reads the question later.
#[test]
fn an_earlier_turns_file_does_not_answer_a_question_a_later_turn_reads() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |req, _| match &req.text {
        text if *text == heard("begin") => {
            held.pass();
            assert_eq!(req.cancel.take_steering(), [heard("after"), heard("third")]);
            held.pass();
            TurnReply::NeedsApproval(card())
        }
        text if *text == heard("after") => {
            held.pass();
            assert_eq!(req.cancel.take_steering(), [heard("third")]);
            TurnReply::Text("not sent: the note stands in for it".into())
        }
        text => TurnReply::Text(format!("answer: {text}")),
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, manual_peers);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&from_peer("late", "after")).unwrap();
    client.send_inbound(&from_peer("later", "third")).unwrap();
    gate.release();
    gate.wait_reached(2);
    send_plan(&rig);
    gate.release();
    gate.wait_reached(3);
    let sender = PeerSender {
        session: "a2a:did:key:butler",
        turn: Some("a2a:a2a:late"),
    };
    let note = "tool:send_message:note";
    (rig.host)
        .send_peer_message("did:key:butler", None, "on it", note, Some(sender))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said.last(), Some(&format!("answer: {}", heard("third"))));
    assert!(!said.iter().any(|text| text.starts_with("not sent")));
    client.shutdown();
    rig.host.shutdown();
}

/// A recovery turn is told what went before the failure, so what it adds still goes.
#[test]
fn a_recovery_turn_is_heard_though_the_failed_turn_had_sent_a_note() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runs = AtomicUsize::new(0);
    let runner = FnRunner::new(move |_, _| {
        if runs.fetch_add(1, Ordering::SeqCst) > 0 {
            return TurnReply::Text("Friday is free".into());
        }
        held.pass();
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "invalid request".into(),
        }
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, manual_peers);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    let sender = PeerSender {
        session: "a2a:did:key:butler",
        turn: Some("a2a:a2a:reader"),
    };
    let note = "tool:send_message:note";
    (rig.host)
        .send_peer_message("did:key:butler", None, "on it", note, Some(sender))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said, ["on it", "Friday is free"]);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn after_a_restart_a_file_does_not_settle_a_question_before_the_turn_that_read_it() {
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        held.pass();
        assert_eq!(req.cancel.take_steering(), [heard("after")]);
        held.pass();
        TurnReply::Sent
    });
    let rig = rig_on(clock.clone(), runner, manual_peers);
    let client = connect_as(&rig, "a2a", Scripted::new(|_, _| Ok(())));
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    client.send_inbound(&from_peer("late", "after")).unwrap();
    gate.release();
    gate.wait_reached(2);
    rig.host.turn_saved("a2a:a2a:reader");
    send_plan(&rig);
    let cut = tempfile::tempdir().unwrap();
    rig.store
        .backup_to(&ouro_arc::bundle_db_path(cut.path()))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rig.host.shutdown();

    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    // The question comes with the turn or joins it as it runs. Settled early, it never comes.
    let runner = FnRunner::new(move |req, _| {
        let until = std::time::Instant::now() + T / 2;
        let mut read = vec![req.text.clone()];
        while !read.iter().any(|text| text.contains("after")) {
            assert!(std::time::Instant::now() < until, "only {read:?} came");
            std::thread::sleep(std::time::Duration::from_millis(10));
            read.extend(req.cancel.take_steering());
        }
        held.pass();
        TurnReply::Text("both answered".into())
    });
    let rig = rig_in(cut, runner, manual_peers, friends(), clock);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    gate.wait_reached(1);
    let late = || rig.store.turn_attempt("a2a:a2a:late").unwrap().unwrap();
    assert_ne!(late().status, TurnStatus::Completed);
    gate.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        peer.kinds(),
        [(OutboundKind::Message, "both answered".into())]
    );
    assert_eq!(late().status, TurnStatus::Completed);
    client.shutdown();
    rig.host.shutdown();
}

/// Sends the peer `text` from its running turn `turn`, as the `send_message` tool does.
fn send_note(
    host: &ouro_sense_host::host::Host,
    turn: &str,
    text: &str,
) -> Result<ouro_sense_host::host::PeerDelivery, String> {
    let sender = PeerSender {
        session: "a2a:did:key:butler",
        turn: Some(turn),
    };
    let key = "tool:send_message:note";
    host.send_peer_message("did:key:butler", None, text, key, Some(sender))
}

fn on_disk(store: &ouro_arc::ArcStore, sql: &str) {
    rusqlite::Connection::open(store.path())
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

const NO_RETRY: &str = "CREATE TRIGGER no_retry BEFORE INSERT ON arc_records
    WHEN NEW.kind = 'busy_peer_sends' BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
const NO_OUTCOME: &str = "CREATE TRIGGER no_outcome BEFORE UPDATE OF status
    ON side_effect_journal WHEN NEW.idempotency_key = 'tool:send_message:note'
    BEGIN SELECT RAISE(ABORT, 'disk full'); END;";

/// A turn told its send failed says it in its answer, whatever could be saved of the failure.
#[test]
fn a_busy_send_that_could_not_be_kept_does_not_silence_the_answer() {
    for (outcome_saved, refusal) in [
        (true, peer_busy()),
        (false, peer_busy()),
        (false, network_error()),
    ] {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let runner = FnRunner::new(move |_, _| {
            held.pass();
            TurnReply::Text("Friday is free".into())
        });
        let clock = Arc::new(ouro_core::ManualClock::new(100_000));
        let rig = rig_on(clock, runner, manual_peers);
        let peer = Scripted::new(move |p, _| match p.text.as_str() {
            "on it" => Err(refusal.clone()),
            _ => Ok(()),
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        client.send_inbound(&from_peer("reader", "begin")).unwrap();
        gate.wait_reached(1);
        on_disk(&rig.store, NO_RETRY);
        if !outcome_saved {
            on_disk(&rig.store, NO_OUTCOME);
        }
        send_note(&rig.host, "a2a:a2a:reader", "on it").unwrap_err();
        assert_eq!(attempted(&rig), usize::from(!outcome_saved));
        gate.release();
        assert!(rig.host.wait_idle(T));
        let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
        assert_eq!(said, ["on it", "Friday is free"]);
        client.shutdown();
        rig.host.shutdown();
    }
}

/// Whether a send answered it can't be read, so it goes on with the turn that read it.
#[test]
fn after_a_restart_a_question_is_answered_though_the_note_before_it_cannot_be_read() {
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runner = FnRunner::new(move |req, _| {
        if req.text == heard("after") {
            return TurnReply::Sent;
        }
        held.pass();
        assert_eq!(req.cancel.take_steering(), [heard("after")]);
        held.pass();
        TurnReply::Sent
    });
    let rig = rig_on(clock.clone(), runner, manual_peers);
    let client = connect_as(&rig, "a2a", Scripted::new(|_, _| Ok(())));
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    send_note(&rig.host, "a2a:a2a:reader", "on it").unwrap();
    client.send_inbound(&from_peer("late", "after")).unwrap();
    gate.release();
    gate.wait_reached(2);
    rig.host.turn_saved("a2a:a2a:reader");
    let cut = tempfile::tempdir().unwrap();
    rig.store
        .backup_to(&ouro_arc::bundle_db_path(cut.path()))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rig.host.shutdown();

    // The question comes with the turn or joins it as it runs, and never runs by itself.
    let runner = FnRunner::new(move |req, _| {
        assert!(req.text.contains("begin"), "{:?} ran by itself", req.text);
        let until = std::time::Instant::now() + T / 2;
        let mut read = vec![req.text.clone()];
        while !read.iter().any(|text| text.contains("after")) {
            assert!(std::time::Instant::now() < until, "only {read:?} came");
            std::thread::sleep(std::time::Duration::from_millis(10));
            read.extend(req.cancel.take_steering());
        }
        TurnReply::Text("both answered".into())
    });
    let rig = rig_in(cut, runner, manual_peers, friends(), clock);
    on_disk(
        &rig.store,
        "PRAGMA ignore_check_constraints = ON;
         UPDATE side_effect_journal SET status = 'unreadable'
           WHERE idempotency_key = 'tool:send_message:note';",
    );
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    let late = rig.store.turn_attempt("a2a:a2a:late").unwrap().unwrap();
    assert_eq!(late.status, TurnStatus::Completed);
    assert_eq!(
        peer.kinds(),
        [(OutboundKind::Message, "both answered".into())]
    );
    client.shutdown();
    rig.host.shutdown();
}

/// The daemon stops before the turn told of the failure can say so, and still can't save it.
#[test]
fn after_a_restart_a_send_that_failed_does_not_silence_the_answer() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let runner = FnRunner::new(move |_, _| {
        held.pass();
        TurnReply::Sent
    });
    let rig = rig_on(clock.clone(), runner, manual_peers);
    let client = connect_as(&rig, "a2a", Scripted::new(|_, _| Err(peer_busy())));
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    on_disk(&rig.store, NO_RETRY);
    on_disk(&rig.store, NO_OUTCOME);
    send_note(&rig.host, "a2a:a2a:reader", "on it").unwrap_err();
    let cut = tempfile::tempdir().unwrap();
    rig.store
        .backup_to(&ouro_arc::bundle_db_path(cut.path()))
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rig.host.shutdown();

    let runner = FnRunner::new(|_, _| TurnReply::Text("Friday is free".into()));
    let rig = rig_in(cut, runner, manual_peers, friends(), clock);
    assert_eq!(attempted(&rig), 1);
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said, ["Friday is free"]);
    client.shutdown();
    rig.host.shutdown();
}

/// Its messages were settled as if no send stood in for the answer, so the refusal is said, even
/// when the send can be read a moment later.
#[test]
fn a_refusal_after_an_approval_is_told_on_the_decision_that_settled_its_messages() {
    let made: Arc<std::sync::OnceLock<(ouro_sense_host::host::Host, ouro_arc::ArcStore)>> =
        Arc::default();
    let late = made.clone();
    let mut runner = FnRunner::new(|_, _| TurnReply::NeedsApproval(card()));
    Arc::get_mut(&mut runner).unwrap().resume = Box::new(move |decision| {
        let (host, store) = late.get().unwrap();
        send_note(host, "a2a:a2a:yes", "on it").unwrap();
        store
            .retire_approval_with_disposition(
                &decision.checkpoint_id,
                ouro_core::turn::ApprovalDisposition::Executed,
            )
            .unwrap();
        // Unreadable as the mailbox closes, and delivered once the approval is recorded.
        on_disk(
            store,
            "PRAGMA ignore_check_constraints = ON;
             INSERT INTO side_effect_payloads (idempotency_key, payload)
               VALUES ('approval_refusal:cp1', '\"safety\"');
             UPDATE side_effect_journal SET status = 'unreadable'
               WHERE idempotency_key = 'tool:send_message:note';
             CREATE TRIGGER readable AFTER INSERT ON side_effect_payloads
               WHEN NEW.idempotency_key = 'decisions:resumed:a2a:a2a:yes'
             BEGIN UPDATE side_effect_journal SET status = 'receipt'
               WHERE idempotency_key = 'tool:send_message:note'; END;",
        );
        TurnReply::Failed {
            retryable: false,
            outage: false,
            detail: "unknown or already-used approval".into(),
        }
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, manual_peers);
    assert!(made.set((rig.host.clone(), rig.store.clone())).is_ok());
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("ask", "ship v7")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&from_peer("yes", "1")).unwrap();
    assert!(rig.host.wait_idle(T));
    let note = rig.store.get_side_effect("tool:send_message:note").unwrap();
    assert_eq!(note.unwrap().status, SideEffectStatus::Receipt);
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said[1..], ["on it", ouro_sense_host::runner::REFUSAL_REPLY]);
    client.shutdown();
    rig.host.shutdown();
}

/// A file answers what the turn had read when it sent it, in the attempt that goes on too.
#[test]
fn a_question_answered_with_a_file_is_not_answered_again_though_the_turn_died() {
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let runs = AtomicUsize::new(0);
    let runner = FnRunner::new(move |req, _| {
        assert_eq!(req.text, heard("begin"), "the question ran again by itself");
        let first = runs.fetch_add(1, Ordering::SeqCst) == 0;
        held.pass();
        let _ = req.cancel.take_steering();
        if !first {
            return TurnReply::Text("not sent: the note stands in for it".into());
        }
        held.pass();
        std::thread::sleep(T);
        TurnReply::Silent
    });
    let clock = Arc::new(ouro_core::ManualClock::new(100_000));
    let rig = rig_on(clock, runner, |config| {
        manual_peers(config);
        config.ready_stall_ms = 10_000;
    });
    let peer = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "a2a", peer.clone());
    client.send_inbound(&from_peer("reader", "begin")).unwrap();
    gate.wait_reached(1);
    let sender = PeerSender {
        session: "a2a:did:key:butler",
        turn: Some("a2a:a2a:reader"),
    };
    let note = "tool:send_message:note";
    (rig.host)
        .send_peer_message("did:key:butler", None, "on it", note, Some(sender))
        .unwrap();
    client.send_inbound(&from_peer("late", "after")).unwrap();
    gate.release();
    gate.wait_reached(2);
    send_plan(&rig);
    gate.release();
    gate.wait_reached(3);
    gate.release();
    assert!(rig.host.wait_idle(T));
    let said: Vec<_> = peer.kinds().into_iter().map(|(_, text)| text).collect();
    assert_eq!(said, ["on it", "the plan"]);
    for key in ["a2a:a2a:reader", "a2a:a2a:late"] {
        let turn = rig.store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed, "{key}");
    }
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn boundary_owed_recovery_tool_owns_its_queued_reply() {
    use ouro_core::ManualClock;
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let rig = rig_on(
        Arc::new(ManualClock::new(100_000)),
        FnRunner::new(move |req, _| {
            tx.send(req.inbound_key.clone().unwrap()).unwrap();
            held.pass();
            TurnReply::Text("second answer".into())
        }),
        manual_peers,
    );
    let key = "a2a:a2a:lost";
    let payload = serde_json::json!({"key":key, "sense_id":"a2a","params":from_peer("lost","where?"),"bound_approval":null});
    rig.store
        .record_inbound(
            &ouro_arc::InboundEvent {
                transport: "a2a",
                idempotency_key: key,
                payload: &payload,
            },
            99_000,
        )
        .unwrap();
    rig.store.begin_turn(key, 1, 99_000).unwrap();
    rig.store.fail_turn(key, "synthetic outage", 1).unwrap();
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    let owed = rx.recv_timeout(T).unwrap();
    assert!(owed.starts_with("owed:"));
    gate.wait_reached(1);
    rig.host
        .send_peer_message(
            "did:key:butler",
            None,
            "recovery",
            "tool:send_message:owed",
            Some(PeerSender {
                session: "a2a:did:key:butler",
                turn: Some(&owed),
            }),
        )
        .unwrap();
    gate.release();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rig.host.shutdown();
    assert_eq!(peer.kinds(), [(OutboundKind::Message, "recovery".into())]);
}

#[test]
fn busy_review_automatic_retries_leave_room_for_new_traffic_across_restart() {
    use ouro_core::ManualClock;
    let clock = Arc::new(ManualClock::new(100_000));
    let manual = |cfg: &mut ouro_sense_host::config::HostConfig| {
        peers(cfg);
        cfg.outage_replay.tick = None;
    };
    let rig = rig_on(clock.clone(), echo_runner(), manual);
    let peer = Scripted::new(|_, n| {
        if n <= 60 {
            Err(peer_busy())
        } else {
            Err(network_error())
        }
    });
    let client = connect_as(&rig, "a2a", peer.clone());
    for i in 0..59 {
        rig.host
            .send_peer_message("did:key:butler", None, "note", &format!("k{i}"), None)
            .unwrap();
    }
    client.shutdown();
    rig.host.shutdown();
    let Rig { dir, .. } = rig;
    let rig = rig_in(dir, echo_runner(), manual, friends(), clock.clone());
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    clock.advance(1_000);
    rig.host.sweep_stuck_outbound();
    let ambiguous = rig
        .store
        .list_side_effects(Some(SideEffectStatus::Unknown))
        .unwrap()
        .len();
    let due_notices = || {
        rig.store
            .list_scheduled_tasks()
            .unwrap()
            .into_iter()
            .filter(|task| {
                task.enabled
                    && task
                        .next_run_ms
                        .is_some_and(|at| at <= ouro_core::Clock::now_ms(clock.as_ref()))
            })
            .count()
    };
    let notices = due_notices();
    assert_eq!(
        ambiguous, notices,
        "every interrupted retry needs a private notice"
    );
    assert_eq!(
        peer.kinds().len(),
        59,
        "a fresh message must still fit ({ambiguous} ambiguous retries; {notices} notices)"
    );
    send_peer(&rig).unwrap();
    clock.advance(60_000);
    rig.host.sweep_stuck_outbound();
    assert_eq!(
        peer.kinds().len(),
        61,
        "not a whole window's retries at once"
    );
    assert_eq!(
        due_notices(),
        1,
        "an ambiguous retry needs a private notice"
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn busy_review_sqlite_wait_cannot_authorize_a_late_dispatch() {
    use ouro_core::{Clock, ManualClock};
    struct Observed {
        time: ManualClock,
        watching: AtomicBool,
        started: std::sync::mpsc::Sender<()>,
    }
    impl Clock for Observed {
        fn now_ms(&self) -> u64 {
            let now = self.time.now_ms();
            if self.watching.load(Ordering::SeqCst) {
                self.started.send(()).unwrap();
            }
            now
        }
    }
    let (started, at) = std::sync::mpsc::channel();
    let clock = Arc::new(Observed {
        time: ManualClock::new(1_000),
        watching: AtomicBool::new(false),
        started,
    });
    let rig = rig_on(clock.clone(), echo_runner(), |cfg| {
        peers(cfg);
        cfg.outage_replay.tick = None;
        cfg.outbound_resend_window_ms = 100;
    });
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    send_peer(&rig).unwrap();
    clock.time.advance(50);
    let writer = ouro_arc::ArcStore::open_bundle(rig.dir.path()).unwrap();
    std::thread::scope(|s| {
        writer
            .transaction(|_| {
                clock.watching.store(true, Ordering::SeqCst);
                s.spawn(|| rig.host.sweep_stuck_outbound());
                at.recv_timeout(T).unwrap();
                // Wait for the worker to reach the writer, after reading the due time.
                while at
                    .recv_timeout(std::time::Duration::from_millis(100))
                    .is_ok()
                {}
                clock.time.advance(100);
                clock.watching.store(false, Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
    });
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 1);
    let tasks = rig.store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].prompt.contains("not delivered"));
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn downgrade_quarantine_leaves_one_private_check_and_never_a_retry() {
    use ouro_core::ManualClock;
    for old_claims_first in [false, true] {
        let clock = Arc::new(ManualClock::new(100_000));
        let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
        let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
        let client = connect_as(&rig, "a2a", peer.clone());
        let ouro_sense_host::host::PeerDelivery::Retrying { until_ms } = send_peer(&rig).unwrap()
        else {
            panic!("no retry was booked");
        };
        client.shutdown();
        rig.host.shutdown();
        let Rig { dir, .. } = rig;
        // Synthetic old reader: it understands the old journal and one-shot task formats,
        // not peer waits. Its connected sweep quarantines a non-idempotent interrupted send.
        let old = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
        let recovery = old.recover_side_effects(180_000).unwrap();
        assert_eq!(
            recovery[0].decision,
            ouro_arc::RecoveryDecision::NeedsReconcile
        );
        let row = old.get_side_effect("same-key").unwrap().unwrap();
        assert!(!row.supports_idempotency);
        old.quarantine_side_effect("same-key", 180_000).unwrap();
        let claim = |arc: &ouro_arc::ArcStore, when| {
            arc.claim_due_scheduled_task(when, "notice-claim", true, &[])
                .unwrap()
        };
        assert!(claim(&old, until_ms - 1).is_none());
        if old_claims_first {
            let task = claim(&old, until_ms)
                .expect("the old scheduler must be able to deliver the notice")
                .task;
            assert!(task.target_sense.is_none() && task.target_conversation_id.is_none());
            assert_eq!(task.trust.as_deref(), Some("friend"));
            assert!(
                task.prompt.contains("private test words") && task.prompt.contains("not delivered")
            );
            old.complete_scheduled_task(&task.id, "notice-claim", "completed")
                .unwrap();
            // The legacy daily cleanup is not a refusal either.
            old.clear_side_effect("same-key", until_ms + 1).unwrap();
        }
        drop(old);
        clock.advance(until_ms);
        let rig = rig_in(dir, echo_runner(), manual_peers, friends(), clock);
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        for _ in 0..2 {
            rig.host.sweep_stuck_outbound();
        }
        let row = rig.store.get_side_effect("same-key").unwrap().unwrap();
        assert_eq!(
            row.status,
            if old_claims_first {
                SideEffectStatus::Cleared
            } else {
                SideEffectStatus::Unknown
            }
        );
        assert_eq!(row.attempts, 1);
        assert!(rig.store.peer_waits().unwrap().is_empty());
        assert!(send_peer(&rig).is_err());
        assert_eq!(peer.kinds().len(), 1);
        assert_eq!(rig.store.list_scheduled_tasks().unwrap().len(), 1);
        if !old_claims_first {
            let task = claim(&rig.store, until_ms + 100_000).unwrap().task;
            assert!(task.prompt.contains("not delivered"));
        }
        assert!(claim(&rig.store, until_ms + 100_000).is_none());
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn busy_peer_refuses_twice_then_gets_one_message_without_another_call() {
    let rig = rig_with(echo_runner(), peers);
    let peer = Scripted::new(|_, n| if n <= 2 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    let first = send_peer(&rig).unwrap();
    assert!(matches!(
        first,
        ouro_sense_host::host::PeerDelivery::Retrying { .. }
    ));
    wait_for("automatic delivery", || {
        rig.store
            .get_side_effect("same-key")
            .unwrap()
            .is_some_and(|s| s.status == SideEffectStatus::Receipt)
    });
    assert!(matches!(
        send_peer(&rig).unwrap(),
        ouro_sense_host::host::PeerDelivery::Delivered { replayed: true, .. }
    ));
    let seen = peer.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter()
            .all(|p| p.idempotency_key == "same-key" && p.text == "private test words")
    );
    let checks = rig.store.list_scheduled_tasks().unwrap();
    assert_eq!(checks.len(), 1);
    assert!(!checks[0].enabled && checks[0].status == "cancelled");
    assert!(!checks[0].prompt.contains("private test words"));
    assert!(
        rig.store
            .claim_due_scheduled_task(i64::MAX as u64, "late", true, &[])
            .unwrap()
            .is_none()
    );
    client.shutdown();
    rig.host.shutdown();
}

fn retryable(data: serde_json::Value) -> RpcError {
    let mut error = RpcError::new(code::RETRYABLE, "not now");
    error.data = Some(data);
    error
}

/// What an older peer that's restarting answers, or a proxy: it may have taken the message.
fn turned_away() -> RpcError {
    retryable(serde_json::json!({"verdict":"refused", "peer_code":-32010,
        "may_have_arrived":true, "same_key_retry":true}))
}

fn unreached() -> RpcError {
    retryable(serde_json::json!({"verdict":"unreached", "may_have_arrived":false}))
}

/// Busy, then restarting or off, then back: the same message goes until it's taken.
#[test]
fn a_busy_peer_that_then_cannot_be_reached_still_gets_the_message_once() {
    use ouro_core::{Clock, ManualClock};
    for (lost, so_far) in [
        (turned_away(), "may have arrived"),
        (unreached(), "was not delivered"),
    ] {
        let clock = Arc::new(ManualClock::new(1_000));
        let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
        let peer = Scripted::new(move |_, n| match n {
            1 => Err(peer_busy()),
            2 | 3 => Err(lost.clone()),
            _ => Ok(()),
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        send_peer(&rig).unwrap();
        clock.advance(5_000);
        rig.host.sweep_stuck_outbound();
        assert_eq!(peer.kinds().len(), 2);
        let booked = rig.store.list_scheduled_tasks().unwrap().remove(0);
        assert!(booked.prompt.contains(so_far), "{}", booked.prompt);
        client.shutdown();
        rig.host.shutdown();

        let Rig { dir, .. } = rig;
        let rig = rig_in(dir, echo_runner(), manual_peers, friends(), clock.clone());
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        for _ in 0..4 {
            clock.advance(60_000);
            rig.host.sweep_stuck_outbound();
        }
        let sent = rig.store.get_side_effect("same-key").unwrap().unwrap();
        assert_eq!(sent.status, SideEffectStatus::Receipt);
        let seen = peer.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert!(seen.iter().all(|p| p.idempotency_key == "same-key"));
        drop(seen);
        clock.advance(3_600_000);
        let late = (rig.store).claim_due_scheduled_task(clock.now_ms(), "late", true, &[]);
        assert!(late.unwrap().is_none(), "nothing to tell the agent");
        client.shutdown();
        rig.host.shutdown();
    }
}

/// Every try says whose ask it passes on, and the wake that says it failed is for them.
#[test]
fn a_message_kept_for_a_busy_peer_stays_its_askers_to_the_end() {
    use ouro_core::ManualClock;
    let kit = AskedBy {
        name: Some("Kit".into()),
        trust: Some("friend".into()),
        who: Some("b2".into()),
        ..AskedBy::default()
    };
    let for_kit = ouro_arc::MadeFor {
        asked: serde_json::json!(kit),
        agent: Some("did:key:crumpet".into()),
        whose: "b2".into(),
        chat: "a2a:did:key:crumpet".into(),
        reply: None,
    };
    let unclear = RpcError::new(code::UNCONFIRMED, "no answer");
    for (last, says) in [
        (peer_busy(), "was not delivered"),
        (unclear, "may have arrived"),
    ] {
        let clock = Arc::new(ManualClock::new(1_000));
        let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
        let peer = Scripted::new(move |_, n| Err(if n < 3 { peer_busy() } else { last.clone() }));
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        let to = Address {
            sense_id: "a2a",
            conversation_id: "did:key:butler",
            in_reply_to: None,
            asked_by: Some(&kit),
        };
        let from = PeerSender {
            session: "a2a:did:key:crumpet",
            turn: None,
        };
        let made_for = Some(for_kit.clone());
        (rig.host)
            .send_peer_to(&to, "Is it dry?", "same-key", Some(from), made_for)
            .unwrap();
        let notice = || rig.store.list_scheduled_tasks().unwrap().remove(0);
        assert_eq!(notice().made_for.as_ref(), Some(&for_kit));
        for _ in 0..2 {
            clock.advance(60_000);
            rig.host.sweep_stuck_outbound();
        }
        assert_eq!(peer.kinds().len(), 3);
        clock.advance(3_600_000);
        rig.host.sweep_stuck_outbound();
        assert!(rig.host.busy_peers().unwrap().is_empty());
        let told = notice();
        assert!(told.prompt.contains(says), "{}", told.prompt);
        assert_eq!(told.made_for.as_ref(), Some(&for_kit));
        let seen = peer.seen.lock().unwrap();
        assert!(seen.iter().all(|p| p.asked_by.as_ref() == Some(&kit)));
        drop(seen);
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn the_notice_remembers_a_try_that_may_have_arrived_through_later_ones_and_a_restart() {
    use ouro_core::{Clock, ManualClock};
    let (may, not) = ("may have arrived", "was not delivered");
    for (second, later, says, never) in [
        (turned_away(), unreached(), may, not),
        (turned_away(), peer_busy(), may, not),
        (unreached(), peer_busy(), not, may),
        (peer_busy(), unreached(), not, may),
    ] {
        let clock = Arc::new(ManualClock::new(1_000));
        let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
        let peer = Scripted::new(move |_, n| {
            Err(match n {
                1 => peer_busy(),
                2 => second.clone(),
                _ => later.clone(),
            })
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        let from = PeerSender {
            session: "cli:owner",
            turn: None,
        };
        let text = "private test words";
        (rig.host)
            .send_peer_message("did:key:butler", None, text, "same-key", Some(from))
            .unwrap();
        clock.advance(60_000);
        rig.host.sweep_stuck_outbound();
        assert_eq!(peer.kinds().len(), 2);
        client.shutdown();
        rig.host.shutdown();

        let Rig { dir, .. } = rig;
        let rig = rig_in(dir, echo_runner(), manual_peers, friends(), clock.clone());
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        for _ in 0..2 {
            clock.advance(60_000);
            rig.host.sweep_stuck_outbound();
        }
        assert_eq!(peer.kinds().len(), 4);
        clock.advance(3_600_000);
        for _ in 0..2 {
            rig.host.sweep_stuck_outbound();
        }
        let seen = peer.seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "nothing goes after the deadline");
        assert!(seen.iter().all(|p| p.idempotency_key == "same-key"));
        drop(seen);
        let claim = || {
            (rig.store)
                .claim_due_scheduled_task(clock.now_ms() + 100_000, "told", true, &[])
                .unwrap()
        };
        let told = claim().expect("one notice").task.prompt;
        for said in [says, text, "`cli:owner`"] {
            assert!(told.contains(said), "{told}");
        }
        assert!(!told.contains(never), "{told}");
        assert!(claim().is_none());
        let unconfirmed = rig.store.failures_since(0).unwrap().1;
        assert_eq!(unconfirmed.len(), usize::from(says == may), "{says}");
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn the_one_notice_says_whether_the_last_try_may_have_arrived() {
    use ouro_core::{Clock, ManualClock};
    for (last, tries, outcome) in [
        (
            serde_json::json!({"may_have_arrived":false}),
            4,
            "was not delivered",
        ),
        (
            serde_json::json!({"may_have_arrived":true}),
            2,
            "may have arrived",
        ),
    ] {
        let clock = Arc::new(ManualClock::new(1_000));
        let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
        let peer = Scripted::new(move |_, n| {
            Err(if n == 1 {
                peer_busy()
            } else {
                retryable(last.clone())
            })
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        let from = PeerSender {
            session: "cli:owner",
            turn: None,
        };
        let text = "private test words";
        (rig.host)
            .send_peer_message("did:key:butler", None, text, "same-key", Some(from))
            .unwrap();
        for _ in 0..3 {
            clock.advance(60_000);
            rig.host.sweep_stuck_outbound();
        }
        assert_eq!(peer.kinds().len(), tries);
        clock.advance(3_600_000);
        for _ in 0..2 {
            rig.host.sweep_stuck_outbound();
        }
        assert_eq!(peer.kinds().len(), tries, "nothing goes after the deadline");
        let claim = || {
            (rig.store)
                .claim_due_scheduled_task(clock.now_ms() + 100_000, "told", true, &[])
                .unwrap()
        };
        let told = claim().expect("one notice").task.prompt;
        for said in [outcome, text, "`cli:owner`"] {
            assert!(told.contains(said), "{told}");
        }
        assert!(claim().is_none());
        client.shutdown();
        rig.host.shutdown();
    }
}

/// The peer took a retry, but its receipt can't be saved until after a restart.
#[test]
fn a_retry_whose_receipt_is_saved_late_is_not_sent_again_or_called_unconfirmed() {
    use ouro_core::exec::ManualClock;
    let clock = Arc::new(ManualClock::new(1_000));
    let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    send_peer(&rig).unwrap();
    let wait = rig.store.peer_waits().unwrap().pop().unwrap();
    on_disk(
        &rig.store,
        "CREATE TRIGGER no_receipt BEFORE UPDATE ON side_effect_journal
         WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    );
    clock.advance(5_000);
    rig.host.sweep_stuck_outbound();
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 2);
    client.shutdown();
    rig.host.shutdown();

    let Rig { dir, .. } = rig;
    let rig = rig_in(dir, echo_runner(), manual_peers, friends(), clock.clone());
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    rig.host.sweep_stuck_outbound();
    assert!(rig.store.has_saved_receipt("same-key").unwrap());
    on_disk(&rig.store, "DROP TRIGGER no_receipt");
    rig.host.sweep_stuck_outbound();

    let sent = rig.store.get_side_effect("same-key").unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Receipt);
    clock.advance(wait.until_ms);
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 2);
    let late = wait.until_ms + 100_000;
    let woken = (rig.store).claim_due_scheduled_task(late, "late", true, &[]);
    assert!(woken.unwrap().is_none());
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn busy_peer_reopens_one_wait_and_never_extends_its_deadline() {
    use ouro_core::exec::ManualClock;
    for expires in [false, true] {
        let clock = Arc::new(ManualClock::new(1_000));
        let rig = rig_on(clock.clone(), echo_runner(), |cfg| {
            peers(cfg);
            cfg.outbound_resend_window_ms = 100;
            cfg.outage_replay.tick = None;
        });
        let peer = Scripted::new(move |_, n| {
            if n == 1 || expires {
                Err(peer_busy())
            } else {
                Ok(())
            }
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        let pending = send_peer(&rig).unwrap();
        assert_eq!(send_peer(&rig).unwrap(), pending);
        assert_eq!(rig.host.busy_peers().unwrap(), ["butler"]);
        client.shutdown();
        rig.host.shutdown();
        let Rig { dir, .. } = rig;
        let rig = rig_in(dir, echo_runner(), peers, friends(), clock.clone());
        rig.host.notices().set_paused(true, 1_000).unwrap();
        clock.advance(50);
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        rig.host.sweep_stuck_outbound();
        assert_eq!(peer.kinds().len(), 1);
        rig.host.notices().set_paused(false, 1_050).unwrap();
        wait_for("same-key retry after restart", || peer.kinds().len() == 2);
        if expires {
            clock.advance(50);
            // The notice already says "not delivered" while a retry waits, so wait for the send.
            wait_for("the send to be given up", || {
                let send = rig.store.get_side_effect("same-key").unwrap().unwrap();
                send.status == SideEffectStatus::Unknown
            });
            let tasks = rig.store.list_scheduled_tasks().unwrap();
            assert_eq!(tasks.len(), 1);
            assert!(tasks[0].prompt.contains("not delivered"));
            assert!(tasks[0].prompt.contains("private test words"));
            assert!(tasks[0].target_sense.is_none() && tasks[0].target_conversation_id.is_none());
            assert_eq!(rig.store.failing_counts(0).unwrap().1, 0);
            assert!(send_peer(&rig).is_err());
        } else {
            wait_for("receipt", || {
                rig.store
                    .get_side_effect("same-key")
                    .unwrap()
                    .unwrap()
                    .receipt
                    .is_some()
            });
        }
        rig.host.sweep_stuck_outbound();
        assert_eq!(peer.kinds().len(), 2);
        assert!(rig.host.busy_peers().unwrap().is_empty());
        client.shutdown();
        rig.host.shutdown();
    }
}

/// Saves a pause beside the database as a peer send is about to be written down as going out,
/// once it is `armed`.
#[derive(Default)]
struct PausesLate {
    armed: AtomicBool,
    dir: Mutex<std::path::PathBuf>,
}

impl ouro_sense_host::runner::TurnRunner for PausesLate {
    fn run(&self, _: &ouro_sense_host::runner::TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        TurnReply::Silent
    }
    fn resume(
        &self,
        _: &str,
        _: &ouro_sense_host::runner::ApprovalDecision,
        _: &ouro_core::CancelToken,
    ) -> TurnReply {
        TurnReply::Silent
    }
    fn sending(&self, _: &str) {
        if self.armed.swap(false, Ordering::SeqCst) {
            let dir = self.dir.lock().unwrap();
            ouro_arc::save_pause_beside_db(&dir, true, 2_000).unwrap();
        }
    }
}

/// Ends the sense's connection as a send to it is about to go out.
#[derive(Default)]
struct LeavesLate(Mutex<Option<(SenseClient, ouro_sense_host::host::Host)>>);

impl ouro_sense_host::runner::TurnRunner for LeavesLate {
    fn run(&self, _: &ouro_sense_host::runner::TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        TurnReply::Silent
    }
    fn resume(
        &self,
        _: &str,
        _: &ouro_sense_host::runner::ApprovalDecision,
        _: &ouro_core::CancelToken,
    ) -> TurnReply {
        TurnReply::Silent
    }
    fn sending(&self, _: &str) {
        if let Some((client, host)) = self.0.lock().unwrap().take() {
            client.shutdown();
            wait_for("the sense to be gone", || !host.is_connected("a2a"));
        }
    }
}

#[test]
fn a_retry_that_never_left_goes_again_once_the_sense_is_back() {
    use ouro_core::exec::ManualClock;
    let clock = Arc::new(ManualClock::new(1_000));
    let runner = Arc::new(LeavesLate::default());
    let rig = rig_on(clock.clone(), runner.clone(), manual_peers);
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    send_peer(&rig).unwrap();
    let wait = rig.store.peer_waits().unwrap().pop().unwrap();

    *runner.0.lock().unwrap() = Some((client, rig.host.clone()));
    clock.advance(5_000);
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 1);
    let kept = rig.store.peer_waits().unwrap().pop().unwrap();
    assert_eq!((kept.until_ms, kept.attempt), (wait.until_ms, 2));
    assert!(!kept.may_have_arrived);

    let client = connect_as(&rig, "a2a", peer.clone());
    clock.advance(60_000);
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 2);
    let sent = rig.store.get_side_effect("same-key").unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Receipt);
    client.shutdown();
    rig.host.shutdown();
}

/// The latest pause or resume decides, wherever it was saved, up to the moment a message goes.
#[test]
fn a_pause_beside_the_database_holds_a_peer_send_and_its_retry_until_the_resume() {
    use ouro_core::exec::ManualClock;
    let clock = Arc::new(ManualClock::new(1_000));
    let runner = Arc::new(PausesLate::default());
    let rig = rig_on(clock.clone(), runner.clone(), manual_peers);
    *runner.dir.lock().unwrap() = rig.dir.path().into();
    let resume = |at| ouro_arc::save_pause_beside_db(rig.dir.path(), false, at).unwrap();
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());

    // The first send: nothing goes out, and its key still works.
    runner.armed.store(true, Ordering::SeqCst);
    let held = send_peer(&rig).unwrap_err();
    assert!(held.contains("paused"), "{held}");
    assert!(rig.store.get_side_effect("same-key").unwrap().is_none());
    assert!(peer.kinds().is_empty());
    resume(3_000);
    send_peer(&rig).unwrap();
    assert_eq!(peer.kinds().len(), 1);

    // The retry: held, with its refusal and deadline kept.
    let wait = rig.store.peer_waits().unwrap().pop().unwrap();
    clock.advance(5_000);
    paused_mid_write(&rig, 4_000, || {
        rig.host.sweep_stuck_outbound();
    });
    assert_eq!(peer.kinds().len(), 1);
    let kept = rig.store.peer_waits().unwrap().pop().unwrap();
    assert_eq!((kept.until_ms, kept.attempt), (wait.until_ms, wait.attempt));

    // A pause in the database, and a later resume only beside it.
    rig.store.set_flag("paused", true, 5_000).unwrap();
    clock.advance(5_000);
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 1);
    resume(6_000);
    clock.advance(5_000);
    rig.host.sweep_stuck_outbound();
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 2);
    let sent = rig.store.get_side_effect("same-key").unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Receipt);
    client.shutdown();
    rig.host.shutdown();
}

/// A pause saved once a retry has used up its refusal still holds it, and it isn't lost.
#[test]
fn a_pause_right_after_a_retry_is_claimed_holds_it_until_the_resume() {
    use ouro_core::{Clock, ManualClock};
    /// Saves a pause at the first look at the time after the refusal is used up.
    struct PausesOnceClaimed {
        time: ManualClock,
        dir: Mutex<Option<std::path::PathBuf>>,
    }
    impl Clock for PausesOnceClaimed {
        fn now_ms(&self) -> u64 {
            let mut dir = self.dir.lock().unwrap();
            if let Some(bundle) = dir.as_ref() {
                let store = ouro_arc::ArcStore::open_bundle(bundle).unwrap();
                if store.peer_waits().unwrap().is_empty() {
                    ouro_arc::save_pause_beside_db(bundle, true, 2_000).unwrap();
                    *dir = None;
                }
            }
            self.time.now_ms()
        }
    }
    let clock = Arc::new(PausesOnceClaimed {
        time: ManualClock::new(1_000),
        dir: Mutex::new(None),
    });
    let rig = rig_on(clock.clone(), echo_runner(), manual_peers);
    let peer = Scripted::new(|_, n| if n == 1 { Err(peer_busy()) } else { Ok(()) });
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    send_peer(&rig).unwrap();
    let wait = rig.store.peer_waits().unwrap().pop().unwrap();

    clock.time.advance(5_000);
    *clock.dir.lock().unwrap() = Some(rig.dir.path().into());
    rig.host.sweep_stuck_outbound();
    assert!(clock.dir.lock().unwrap().is_none(), "the retry was claimed");
    assert_eq!(peer.kinds().len(), 1);
    let kept = rig.store.peer_waits().unwrap().pop().unwrap();
    assert_eq!(kept.until_ms, wait.until_ms);

    ouro_arc::save_pause_beside_db(rig.dir.path(), false, 3_000).unwrap();
    clock.time.advance(60_000);
    rig.host.sweep_stuck_outbound();
    rig.host.sweep_stuck_outbound();
    assert_eq!(peer.kinds().len(), 2);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn busy_peer_timeout_is_unknown_and_a_late_answer_does_not_authorize_resend() {
    let rig = rig_with(echo_runner(), peers);
    let gate = Arc::new(Gate::default());
    let held = gate.clone();
    let peer = Scripted::new(move |_, _| {
        held.pass();
        Err(peer_busy())
    });
    let client = connect_as(&rig, "a2a", peer.clone());
    let error = send_peer(&rig).unwrap_err();
    gate.release();
    assert!(error.contains("did not answer in time"), "{error}");
    assert_eq!(rig.store.failing_counts(0).unwrap().1, 1);
    assert_eq!(
        rig.store
            .get_side_effect("same-key")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Unknown
    );
    client.shutdown();
    let client = connect_as(&rig, "a2a", peer.clone());
    assert!(rig.host.wait_idle(T));
    assert!(send_peer(&rig).is_err());
    assert_eq!(peer.kinds().len(), 1);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn busy_peer_refusal_can_be_spent_once_and_a_crash_in_flight_does_not_rearm_it() {
    use ouro_core::exec::ManualClock;
    let clock = Arc::new(ManualClock::new(1_000));
    let rig = rig_on(clock.clone(), echo_runner(), |cfg| {
        peers(cfg);
        cfg.outage_replay.tick = None;
    });
    let peer = Scripted::new(|_, _| Err(peer_busy()));
    let client = connect_as(&rig, "a2a", peer.clone());
    let from = PeerSender {
        session: "cli:owner",
        turn: None,
    };
    rig.host
        .send_peer_message(
            "did:key:butler",
            None,
            "private test words",
            "same-key",
            Some(from),
        )
        .unwrap();
    const CUT_OFF: &str = "It may have arrived: `cli:owner` sent private test words";
    let wait = rig.store.peer_waits().unwrap().pop().unwrap();
    let stored = rig
        .store
        .get_side_effect_and_payload("same-key")
        .unwrap()
        .1
        .unwrap();
    assert!(
        !rig.store
            .claim_peer_retry(&wait, &stored, CUT_OFF, clock.as_ref())
            .unwrap()
    );
    clock.advance(50);
    let mut changed = stored.clone();
    changed.payload["text"] = serde_json::json!("different");
    assert!(
        !rig.store
            .claim_peer_retry(&wait, &changed, CUT_OFF, clock.as_ref())
            .unwrap()
    );
    assert!(
        rig.store
            .claim_peer_retry(&wait, &stored, CUT_OFF, clock.as_ref())
            .unwrap()
    );
    assert!(
        !rig.store
            .claim_peer_retry(&wait, &stored, CUT_OFF, clock.as_ref())
            .unwrap()
    );
    client.shutdown();
    rig.host.shutdown();
    let Rig { dir, .. } = rig;
    let rig = rig_in(dir, echo_runner(), peers, friends(), clock);
    let client = connect_as(&rig, "a2a", peer.clone());
    wait_for("interrupted retry fenced", || {
        rig.store
            .get_side_effect("same-key")
            .unwrap()
            .is_some_and(|s| s.status == SideEffectStatus::Unknown)
    });
    assert_eq!(peer.kinds().len(), 1);
    let told = rig.store.list_scheduled_tasks().unwrap().remove(0).prompt;
    for text in ["may have arrived", "private test words", "`cli:owner`"] {
        assert!(told.contains(text), "{told}");
    }
    client.shutdown();

    // The sense saved the delivery before the crash. Looking in the chat finds it.
    struct Delivered;
    impl SenseHandler for Delivered {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("sent again")
        }
        fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Ok(DeliveryReceipt {
                external_message_id: "direct:same-key".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
    }
    let chat = "a2a:did:key:butler";
    let listed = rig.store.checked_sends(chat).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, ouro_arc::MomentKind::Unconfirmed);
    let client = connect_as(&rig, "a2a", Arc::new(Delivered));
    let checked = rig.host.check_sends(chat).unwrap();
    assert_eq!(checked[0].kind, ouro_arc::MomentKind::Sent);
    assert_eq!(
        rig.store
            .get_side_effect("same-key")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Receipt
    );
    client.shutdown();
    rig.host.shutdown();
}

/// A reply, or an approval card, keeps the resend it always had: the same key after a short
/// wait, when the peer was busy and when the connection dropped alike.
#[test]
fn a_reply_to_a_peer_is_resent_under_its_own_key_after_a_fault() {
    for fault in [peer_busy as fn() -> RpcError, network_error] {
        let rig = rig_with(echo_runner(), peers);
        let peer = Scripted::new(move |_, n| if n == 1 { Err(fault()) } else { Ok(()) });
        let client = connect_as(&rig, "a2a", peer.clone());
        client.send_inbound(&from_peer("ask", "hello")).unwrap();
        assert!(rig.host.wait_idle(T));
        let keys: Vec<_> = (peer.seen.lock().unwrap().iter())
            .map(|p| p.idempotency_key.clone())
            .collect();
        assert_eq!(keys, ["out:a2a:a2a:ask:1", "out:a2a:a2a:ask:1"]);
        assert!(rig.store.list_scheduled_tasks().unwrap().is_empty());
        client.shutdown();
        rig.host.shutdown();
    }
}

/// The turn sends its peer a message that fails for good, then answers in its final text. Or it
/// says "on it" and then fails: the job is not done, so it runs again.
#[test]
fn a_failed_send_or_a_failed_turn_never_counts_as_the_answer() {
    for send_fails in [true, false] {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let runs = Arc::new(AtomicUsize::new(0));
        let ran = runs.clone();
        let rig = rig_with(
            FnRunner::new(move |_, _| {
                if ran.fetch_add(1, Ordering::SeqCst) > 0 {
                    return TurnReply::Sent;
                }
                held.pass();
                if send_fails {
                    TurnReply::Text("the answer".into())
                } else {
                    TurnReply::Failed {
                        retryable: true,
                        outage: false,
                        detail: "synthetic failure".into(),
                    }
                }
            }),
            peers,
        );
        let peer = Scripted::new(move |p, _| {
            if send_fails && p.idempotency_key.starts_with("tool:") {
                Err(RpcError::new(code::TERMINAL, "synthetic refusal"))
            } else {
                Ok(())
            }
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        client.send_inbound(&from_peer("ask", "please")).unwrap();
        gate.wait_reached(1);
        let sent = rig.host.send_peer_message(
            "did:key:butler",
            None,
            "on it",
            "tool:send_message:note",
            Some(PeerSender {
                session: "a2a:did:key:butler",
                turn: Some("a2a:a2a:ask"),
            }),
        );
        assert_eq!(sent.is_err(), send_fails);
        gate.release();
        assert!(rig.host.wait_idle(T));
        if send_fails {
            assert_eq!(peer.kinds().last().unwrap().1, "the answer");
        } else {
            wait_for("the failed turn to run again", || {
                runs.load(Ordering::SeqCst) > 1
            });
        }
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn busy_peer_never_retries_an_ambiguous_attempt_even_on_reconnect() {
    for after_busy in [false, true] {
        let rig = rig_with(echo_runner(), peers);
        let peer = Scripted::new(move |_, n| {
            if after_busy && n == 1 {
                return Err(peer_busy());
            }
            let mut ambiguous = network_error();
            ambiguous.data = Some(serde_json::json!({
                "verdict": "refused", "peer_code": -32012, "may_have_arrived": true,
            }));
            Err(ambiguous)
        });
        let client = connect_as(&rig, "a2a", peer.clone());
        assert_eq!(send_peer(&rig).is_ok(), after_busy);
        wait_for("unknown result", || {
            rig.store
                .get_side_effect("same-key")
                .unwrap()
                .is_some_and(|s| s.status == SideEffectStatus::Unknown)
        });
        client.shutdown();
        let client = connect_as(&rig, "a2a", peer.clone());
        assert!(rig.host.wait_idle(T));
        assert!(send_peer(&rig).is_err());
        rig.host.sweep_stuck_outbound();
        assert_eq!(peer.kinds().len(), if after_busy { 2 } else { 1 });
        assert_eq!(
            rig.store.list_scheduled_tasks().unwrap().len(),
            usize::from(after_busy)
        );
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn non_imessage_uncertainty_is_not_reported_as_a_refusal() {
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |_| {});
    let sense = Scripted::new(|p, _| {
        let mut error = RpcError::new(code::RETRYABLE, "synthetic peer response");
        match p.text.as_str() {
            "unknown" => error.code = code::UNCONFIRMED,
            "late" => error.data = Some(serde_json::json!({"may_have_arrived":true})),
            "partial" => {
                error.code = code::TERMINAL;
                error.data = Some(serde_json::json!({"partial":true,"verdict":"refused"}));
            }
            _ => error.data = Some(serde_json::json!({"verdict":"refused"})),
        }
        Err(error)
    });
    let client = connect_scripted(&rig, sense.clone());
    for (key, uncertain) in [
        ("unknown", true),
        ("late", true),
        ("partial", true),
        ("refused", false),
    ] {
        let error = rig.host.send_proactive("chat", "c1", key, key).unwrap_err();
        assert_eq!(error.contains("delivery unconfirmed"), uncertain, "{error}");
        assert_eq!(error.contains("failed to deliver"), !uncertain, "{error}");
        let again = rig.host.send_proactive("chat", "c1", key, key).unwrap_err();
        assert_eq!(again.contains("failed to deliver"), !uncertain, "{again}");
        assert_eq!(
            again.contains("may already have arrived"),
            uncertain,
            "{again}"
        );
        if uncertain {
            assert!(error.contains("may already have arrived"), "{error}");
            assert!(error.contains("Do not resend before checking"), "{error}");
            assert!(
                again.contains("unconfirmed") && again.contains("may already have arrived"),
                "{again}"
            );
        }
        eprintln!("{key}: {error}");
    }
    assert_eq!(sense.seen.lock().unwrap().len(), 4);
    let sends = rig.store.checked_sends("chat-dm:c1").unwrap();
    assert_eq!(sends.len(), 3);
    assert!(
        sends
            .iter()
            .any(|send| send.key == "partial" && send.kind == ouro_arc::MomentKind::Unconfirmed)
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_network_error_mid_stream_and_on_the_final_is_retried_until_the_whole_answer_lands_once() {
    let (rig, turns) = rig_and_turns();
    // An edit mid-stream fails, then the final fails twice before the network comes back.
    let sense = Scripted::new(|p, n| match p.kind {
        OutboundKind::StreamUpdate if n == 1 => Err(network_error()),
        OutboundKind::StreamFinal if n <= 2 => Err(network_error()),
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));

    assert_eq!(
        sense.whole(OutboundKind::StreamFinal),
        3,
        "{:?}",
        sense.kinds()
    );
    assert_eq!(sense.whole(OutboundKind::Message), 0, "no second copy");
    let finals: Vec<String> = sense
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.kind == OutboundKind::StreamFinal)
        .map(|p| p.idempotency_key.clone())
        .collect();
    assert!(
        finals.windows(2).all(|w| w[0] == w[1]),
        "same key: {finals:?}"
    );
    let row = rig.store.get_side_effect(&finals[0]).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Receipt);
    assert_eq!(row.attempts, 3);
    assert_eq!(attempted(&rig), 0);
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:t1")
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );

    // Nothing to tell the agent: the answer arrived.
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.lock().unwrap()[1], "thanks");
    client.shutdown();
}

#[test]
fn a_stream_that_cannot_be_finished_is_sent_whole_as_a_new_message_once() {
    let (rig, turns) = rig_and_turns();
    let sense = Scripted::new(|p, _| match p.kind {
        OutboundKind::StreamFinal => Err(network_error()),
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));

    // The first try and three retries, then the whole text once as a new message.
    assert_eq!(sense.whole(OutboundKind::StreamFinal), 4);
    assert_eq!(sense.whole(OutboundKind::Message), 1, "{:?}", sense.kinds());
    let whole = sense
        .seen
        .lock()
        .unwrap()
        .iter()
        .find(|p| p.kind == OutboundKind::Message)
        .cloned()
        .unwrap();
    assert!(whole.stream_id.is_none());
    let original = whole.idempotency_key.trim_end_matches(":whole");
    assert_eq!(
        rig.store.get_side_effect(original).unwrap().unwrap().status,
        SideEffectStatus::Unknown,
        "the streamed edit may have partly landed"
    );
    assert_eq!(
        rig.store
            .get_side_effect(&whole.idempotency_key)
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Receipt
    );
    assert_eq!(attempted(&rig), 0);

    // The person has the whole answer, so the agent is not bothered.
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.lock().unwrap()[1], "thanks");
    client.shutdown();
}

/// The message it was asked in can be gone by the time the answer is ready.
#[test]
fn an_answer_whose_thread_is_refused_goes_to_the_main_chat_once() {
    use ouro_core::exec::Trust;
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    for (sense_id, transport, who) in [
        ("chat", "chat-dm", "alice-ext"),
        ("imessage", "imessage", "dana-ext"),
    ] {
        let turns = Arc::new(Mutex::new(Vec::new()));
        let rig = rig_with(streaming_runner(turns.clone()), |c| {
            c.outbound_retry_ms = vec![0, 0, 0];
            c.senses.push(SenseBinding::new(
                "imessage",
                "tok-imessage",
                vec![TransportBinding {
                    transport: "imessage".into(),
                    trust_ceiling: Trust::Family,
                }],
                true,
            ));
        });
        let sense = Scripted::new(|p, _| match p.in_reply_to {
            Some(_) => Err(RpcError {
                code: code::TERMINAL,
                message: "Nothing was sent.".into(),
                data: Some(serde_json::json!({"nothing_sent": true})),
            }),
            None => Ok(()),
        });
        let client = connect_as(&rig, sense_id, sense.clone());
        let mut asked = inbound(transport, "c1", who, "t1", "tell me");
        asked.transport_meta["message_id"] = "m2".into();
        asked.transport_meta["reply_to"] = serde_json::json!({"message_id": "m1"});
        client.send_inbound(&asked).unwrap();
        assert!(rig.host.wait_idle(T));

        let seen = sense.seen.lock().unwrap().clone();
        let (landed, refused): (Vec<_>, Vec<_>) =
            seen.iter().partition(|p| p.in_reply_to.is_none());
        assert_eq!(landed.len(), 1, "{seen:?}");
        assert_eq!(landed[0].text, ANSWER);
        assert_eq!(landed[0].kind, OutboundKind::Message);
        assert!(!refused.is_empty());
        assert!(
            refused
                .iter()
                .all(|p| p.in_reply_to.as_deref() == Some("m2"))
        );
        assert_eq!(attempted(&rig), 0);

        // The person has the answer, so the agent is not bothered.
        let thanks = inbound(transport, "c1", who, "t2", "thanks");
        client.send_inbound(&thanks).unwrap();
        assert!(rig.host.wait_idle(T));
        assert_eq!(turns.lock().unwrap()[1], "thanks");
        client.shutdown();
    }
}

/// The sense never began it, so it has no record to look up, and the thread is still there.
#[test]
fn an_imessage_reply_or_card_that_came_too_late_is_sent_when_asked_again() {
    /// Refuses the first `late` sends before they begin, and has no record of any send.
    struct Behind {
        late: usize,
        asked: Mutex<Vec<OutboundParams>>,
        lookups: AtomicUsize,
    }
    impl SenseHandler for Behind {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            let mut asked = self.asked.lock().unwrap();
            asked.push(p);
            if asked.len() <= self.late {
                return Err(RpcError::too_late());
            }
            Ok(DeliveryReceipt {
                external_message_id: "ext-1".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
        fn recover_outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Err(RpcError::new(code::UNCONFIRMED, "no local record"))
        }
    }
    // It is asked three times at most, so the third reply is late every time.
    for (late, card) in [(1, false), (2, false), (3, false), (1, true), (2, true)] {
        let runner = FnRunner::new(move |_, _| match card {
            true => TurnReply::NeedsApproval(ApprovalPrompt {
                checkpoint_id: "cp1".into(),
                digest: "dig1".into(),
                summary: ANSWER.into(),
                min_trust: ouro_core::exec::Trust::Friend,
                expires_at_ms: u64::MAX,
            }),
            false => TurnReply::Text(ANSWER.into()),
        });
        let rig = rig_with(runner, |cfg| {
            imessage(cfg);
            cfg.outbound_retry_ms = vec![0, 0];
        });
        let phone = Arc::new(Behind {
            late,
            asked: Mutex::default(),
            lookups: AtomicUsize::new(0),
        });
        let client = connect_as(&rig, "imessage", phone.clone());
        assert!(rig.host.wait_idle(T));
        let mut question = inbound("imessage", "c1", "dana-ext", "t1", "tell me");
        question.transport_meta["message_id"] = "m2".into();
        question.transport_meta["reply_to"] = serde_json::json!({"message_id": "m1"});
        client.send_inbound(&question).unwrap();
        assert!(rig.host.wait_idle(T));

        let asked = phone.asked.lock().unwrap().clone();
        let key = &asked[0].idempotency_key;
        let same = asked.iter().filter(|p| p.idempotency_key == *key);
        assert_eq!(same.count(), 3.min(late + 1), "{asked:?}");
        // A card stays in the main chat.
        let thread = (!card).then_some("m2");
        assert!(
            (asked.iter()).all(|p| p.text.contains(ANSWER) && p.in_reply_to.as_deref() == thread),
            "{asked:?}"
        );
        let delivered = rig.store.side_effect_payload("decisions:delivered:cp1");
        assert_eq!(delivered.unwrap().is_some(), card);
        assert_eq!(phone.lookups.load(Ordering::SeqCst), 0);
        let sent = rig.store.get_side_effect(key).unwrap().unwrap();
        assert_eq!(sent.status == SideEffectStatus::Receipt, late < 3);
        client.shutdown();
        rig.host.shutdown();
    }
}

/// Recovery looks for one second copy, so one that is refused too isn't followed by a third.
#[test]
fn a_second_copy_that_is_refused_is_not_followed_by_a_third() {
    let (rig, _turns) = rig_and_turns();
    let sense = Scripted::new(|p, _| match (p.kind, &p.in_reply_to) {
        (OutboundKind::StreamFinal, _) => Err(network_error()),
        (OutboundKind::Message, Some(_)) => Err(RpcError {
            code: code::TERMINAL,
            message: "Nothing was sent.".into(),
            data: Some(serde_json::json!({"not_sent": true, "nothing_sent": true})),
        }),
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    let mut asked = dm("t1", "tell me");
    asked.transport_meta["message_id"] = "m2".into();
    asked.transport_meta["reply_to"] = serde_json::json!({"message_id": "m1"});
    client.send_inbound(&asked).unwrap();
    assert!(rig.host.wait_idle(T));

    let copies: Vec<String> = (sense.seen.lock().unwrap().iter())
        .filter(|p| p.idempotency_key.ends_with(":whole"))
        .map(|p| p.idempotency_key.clone())
        .collect();
    assert!(!copies.is_empty());
    assert!(
        copies.iter().all(|key| !key.ends_with(":whole:whole")),
        "{copies:?}"
    );
    client.shutdown();
}

#[test]
fn a_streamed_answer_partly_there_is_not_sent_whole_and_the_agent_hears_how_much() {
    let (rig, turns) = rig_and_turns();
    let sense = Scripted::new(|p, _| match p.kind {
        OutboundKind::StreamFinal if p.idempotency_key.contains(":t1:") => {
            let mut e = RpcError::new(code::RETRYABLE, "Only the first 1 of 2 parts arrived.");
            e.data = Some(serde_json::json!({"partial": true}));
            Err(e)
        }
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    // Or the end of connecting could answer t1 again, and that turn hear it instead of t2's.
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(sense.whole(OutboundKind::Message), 0, "{:?}", sense.kinds());
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert!(
        turns[1..].iter().any(
            |t| t.contains("Only the first 1 of") && t.contains("send only what didn't arrive")
        ),
        "{turns:#?}"
    );
    assert!(
        !turns.iter().any(|t| t.contains("say it again")),
        "{turns:#?}"
    );
    client.shutdown();
}

/// The last retry can be one that never began, which says nothing of the part that is there.
#[test]
fn a_streamed_answer_partly_there_is_not_sent_whole_when_a_later_try_never_began() {
    let (rig, turns) = rig_and_turns();
    let tries = std::sync::atomic::AtomicUsize::new(0);
    let sense = Scripted::new(move |p, _| {
        if p.kind != OutboundKind::StreamFinal || !p.idempotency_key.contains(":t1:") {
            return Ok(());
        }
        Err(if tries.fetch_add(1, Ordering::SeqCst) == 0 {
            let says = "Only the first 1 of 2 parts arrived.";
            refusal(code::RETRYABLE, says, "partial")
        } else {
            refusal(code::RETRYABLE, "It waited too long.", "nothing_sent")
        })
    });
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(sense.whole(OutboundKind::Message), 0, "{:?}", sense.kinds());
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert!(
        turns[1..].iter().any(|t| t.contains("Only the first 1 of")),
        "{turns:#?}"
    );
    client.shutdown();
}

#[test]
fn the_agent_hears_that_its_words_before_a_tool_call_only_partly_arrived() {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let kept = turns.clone();
    let runner = FnRunner::new(move |req, on_delta| {
        kept.lock().unwrap().push(req.text.clone());
        on_delta("I'll check ");
        on_delta("the calendar.");
        on_delta(ouro_core::turn::STEP_END);
        on_delta("You're free at noon.");
        TurnReply::Text("You're free at noon.".into())
    });
    let rig = rig_with(runner, |c| c.outbound_retry_ms = vec![0]);
    let sense = Scripted::new(|p, n| match p.kind {
        OutboundKind::StreamFinal if n == 1 => {
            let says = "Only the first 1 of 2 parts arrived.";
            Err(refusal(code::TERMINAL, says, "partial"))
        }
        _ => Ok(()),
    });
    let client = connect_with(&rig, "chat", chat_caps(), sense);
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "am I free?")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert!(
        turns[1..]
            .iter()
            .any(|t| t.contains("Only the first 1 of") && t.contains("It began: \"I'll check the")),
        "{turns:#?}"
    );
    client.shutdown();
}

/// A sense that restarted while sending cannot tell whether the answer landed.
#[test]
fn an_answer_that_may_already_be_there_is_not_sent_again_and_the_agent_hears_so() {
    let (rig, turns) = rig_and_turns();
    let sense = Scripted::new(|p, _| match p.kind {
        OutboundKind::StreamFinal if p.idempotency_key.contains(":t1:") => {
            // As Telegram says it: part or all of it may be there.
            let says = "Only the first 1 of 3 parts arrived. Part 2 may have.";
            Err(refusal(code::UNCONFIRMED, says, "partial"))
        }
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    // Or the end of connecting could answer t1 again, and that turn hear it instead of t2's.
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));
    for _ in 0..2 {
        let (_, sends) = rig.store.failures_since(0).unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].recipient.as_deref(), Some("chat-dm:c1"));
        let reason = sends[0].reason.as_deref();
        assert!(reason.is_some_and(|r| r.starts_with("Only the first 1 of 3")));
    }
    assert_eq!(sense.whole(OutboundKind::StreamFinal), 1);
    assert_eq!(sense.whole(OutboundKind::Message), 0, "{:?}", sense.kinds());
    assert_eq!(attempted(&rig), 0);
    client.send_inbound(&dm("t2", "thanks")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert!(
        turns[1..].iter().any(|t| {
            t.contains("may not have fully arrived (Only the first 1 of 3")
                && t.contains("Check the chat, then send only what isn't there")
                && !t.contains("say it again")
        }),
        "{turns:#?}"
    );
    client.shutdown();
}

#[test]
fn an_answer_goes_out_at_once_on_the_connection_a_restarted_sense_came_back_on() {
    let (begun, wait_begun) = std::sync::mpsc::channel();
    let (go, wait_go) = std::sync::mpsc::channel();
    let wait_go = Mutex::new(wait_go);
    let runner = FnRunner::new(move |_, on_delta| {
        on_delta("Here is the whole ");
        begun.send(()).unwrap();
        wait_go.lock().unwrap().recv_timeout(PARKED).unwrap();
        TurnReply::Text(ANSWER.into())
    });
    let rig = rig_with(runner, |c| c.outbound_retry_ms = vec![0, 0, 0]);
    let first = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
    first.send_inbound(&dm("t1", "tell me")).unwrap();
    wait_begun.recv_timeout(T).unwrap();
    first.shutdown();
    let back = Scripted::new(|_, _| Ok(()));
    let second = connect_scripted(&rig, back.clone());
    go.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        back.whole(OutboundKind::StreamFinal),
        1,
        "{:?}",
        back.kinds()
    );
    assert_eq!(attempted(&rig), 0, "nothing waits for the sweep");
    second.shutdown();
}

#[test]
fn when_nothing_gets_through_the_agent_is_told_on_its_next_turn_there() {
    let (rig, turns) = rig_and_turns();
    // The network is down for the first turn's answer only.
    let sense = Scripted::new(|p, _| match p.kind {
        OutboundKind::StreamFinal | OutboundKind::Message if p.idempotency_key.contains(":t1:") => {
            Err(network_error())
        }
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    // Connecting ends by answering what is owed. Run late, that would answer t1 a second time.
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));

    assert_eq!(
        sense.whole(OutboundKind::Message),
        4,
        "the whole text, retried"
    );
    assert_eq!(attempted(&rig), 0, "nothing left `attempted`");
    // The turn is over: replaying it would run the model again for a different answer.
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:t1")
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Completed
    );
    assert!(
        rig.host
            .take_alerts()
            .iter()
            .any(|a| a.kind == "outbound_failed" && a.detail.contains("Network Error"))
    );

    client.send_inbound(&dm("t2", "hello?")).unwrap();
    assert!(rig.host.wait_idle(T));
    let next = turns.lock().unwrap()[1].clone();
    assert!(
        next.contains("you replied, but it may not have arrived"),
        "{next}"
    );
    let words = format!("> tell me\n  Your reply was:\n  > {ANSWER}\n");
    assert!(next.contains(&words), "{next}");
    assert!(!next.contains("[Ouro:"), "told one way: {next}");
    assert!(next.ends_with("hello?"), "{next}");
    // Told once.
    client.send_inbound(&dm("t3", "still there?")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.lock().unwrap()[2], "still there?");
    client.shutdown();
}

/// A sense that restarts mid-turn leaves that turn's answer unconfirmed until it is resent. The
/// turn and the message that joined it are answered all the same: neither runs again.
#[test]
fn a_turn_whose_answer_is_unconfirmed_is_over_and_so_are_the_messages_that_joined_it() {
    let (began, start) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let runner = FnRunner::new(move |req, _| {
        began.send(()).unwrap();
        wait.lock().unwrap().recv().unwrap();
        assert_eq!(req.cancel.take_steering(), ["and this"]);
        TurnReply::Text(ANSWER.into())
    });
    let rig = rig_with(runner, |_| {});
    // It may have sent the answer: it says neither yes nor no.
    let lost = Scripted::new(|_, _| Err(RpcError::new(code::INTERNAL_ERROR, "closed")));
    let client = connect_scripted(&rig, lost);
    client.send_inbound(&dm("t1", "review this")).unwrap();
    start.recv_timeout(T).unwrap();
    client.send_inbound(&dm("t2", "and this")).unwrap();
    go.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(attempted(&rig), 1, "the answer waits to be resent");
    for key in ["chat:chat-dm:t1", "chat:chat-dm:t2"] {
        let turn = rig.store.turn_attempt(key).unwrap().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed, "{key}");
    }
    client.shutdown();

    let turns = Arc::new(Mutex::new(Vec::new()));
    let rig = reopen(rig, streaming_runner(turns.clone()));
    let sense = Scripted::new(|_, _| Ok(()));
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    assert_eq!(sense.whole(OutboundKind::Message), 1, "resent once");
    assert_eq!(attempted(&rig), 0);
    assert!(turns.lock().unwrap().is_empty(), "and never answered again");
    client.shutdown();
}

/// A crash mid-send on a sense that can't tell a resend from a new message. The answer is never
/// resent. The agent is woken once to decide, though the first restart finds it paused, and
/// nothing about it is held in memory.
#[test]
fn an_answer_a_crash_left_unconfirmable_wakes_the_agent_once_however_often_it_restarts() {
    let turns: Arc<Mutex<Vec<String>>> = Arc::default();
    let mut rig = rig_with(streaming_runner(Arc::default()), |c| {
        c.senses[0].idempotent_outbound = false;
    });
    let lost = Scripted::new(|_, _| Err(RpcError::new(code::INTERNAL_ERROR, "closed")));
    let client = connect_scripted(&rig, lost);
    client.send_inbound(&dm("t1", "is it safe?")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(attempted(&rig), 1);
    client.shutdown();

    for (paused, woken) in [(true, 0), (false, 1), (false, 1)] {
        rig.store.set_flag("paused", paused, now_ms()).unwrap();
        rig = reopen(rig, streaming_runner(turns.clone()));
        let client = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
        assert!(rig.host.wait_idle(T));
        assert_eq!(turns.lock().unwrap().len(), woken, "paused: {paused}");
        client.shutdown();
    }
    let brief = turns.lock().unwrap()[0].clone();
    assert!(
        brief.contains("(you replied, but it may not have arrived; if it still matters, say again what didn't):\n  > is it safe?\n  Your reply was:\n  > "),
        "{brief}"
    );
    let first = rig.store.get_side_effect("out:chat:chat-dm:t1:1").unwrap();
    assert_eq!(
        first.unwrap().status,
        SideEffectStatus::Unknown,
        "never resent"
    );
}

/// The same, for a message with another added while the agent worked. The crash comes after the
/// turn closed, or with its reply still on the way out.
#[test]
fn a_lost_answer_wakes_the_agent_once_for_its_message_and_the_one_added_to_it() {
    for mid_send in [false, true] {
        let (began, start) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let runner = FnRunner::new(move |req, _| {
            began.send(()).unwrap();
            wait.lock().unwrap().recv().unwrap();
            assert_eq!(req.cancel.take_steering(), ["and the dog?"]);
            TurnReply::Text(ANSWER.into())
        });
        let mut rig = rig_with(runner, |c| c.senses[0].idempotent_outbound = false);
        let (sending, sent) = std::sync::mpsc::channel();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let ended = Mutex::new(ended);
        let lost = Scripted::new(move |_, _| {
            sending.send(()).unwrap();
            if mid_send {
                let _ = ended.lock().unwrap().recv();
            }
            Err(RpcError::new(code::INTERNAL_ERROR, "closed"))
        });
        let before = connect_scripted(&rig, lost);
        // Dropped before the client, so a failed assertion never waits on the held send.
        let end = end;
        before.send_inbound(&dm("t1", "is it safe?")).unwrap();
        start.recv_timeout(T).unwrap();
        before.send_inbound(&dm("t2", "and the dog?")).unwrap();
        go.send(()).unwrap();
        sent.recv_timeout(T).unwrap();
        // The host whose reply is still on its way out is left as it is: only what it stored
        // reaches the next one.
        let died = rig.host.clone();
        if !mid_send {
            assert!(died.wait_idle(T));
            before.shutdown();
        }

        let turns: Arc<Mutex<Vec<String>>> = Arc::default();
        for _ in 0..2 {
            rig = reopen(rig, streaming_runner(turns.clone()));
            let client = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
            assert!(rig.host.wait_idle(T));
            client.shutdown();
        }
        let turns = turns.lock().unwrap();
        assert_eq!(turns.len(), 1, "mid send: {mid_send}: {turns:#?}");
        for asked in ["> is it safe?", "> and the dog?"] {
            assert!(turns[0].contains(asked), "{asked}: {}", turns[0]);
        }
        drop(end);
    }
}

/// Journals an answer as `attempted` at `at_ms`, as a send that timed out leaves it.
pub fn stuck_answer(rig: &Rig, key: &str, at_ms: u64) {
    stuck_on(rig, "chat-dm", key, at_ms);
}

fn stuck_on(rig: &Rig, transport: &str, key: &str, at_ms: u64) {
    stuck_sending(rig, transport, key, at_ms, true);
}

fn stuck_sending(rig: &Rig, transport: &str, key: &str, at_ms: u64, supports_idempotency: bool) {
    let params = stuck_params(transport, key);
    stuck(rig, &params, at_ms, supports_idempotency);
}

fn stuck_params(transport: &str, key: &str) -> OutboundParams {
    OutboundParams {
        asked_by: None,
        in_reply_to: None,
        meta: HostMeta {
            nonce: String::new(),
            seq: 0,
        },
        idempotency_key: key.into(),
        transport: transport.into(),
        conversation_id: "c1".into(),
        thread_id: None,
        kind: OutboundKind::Message,
        stream_id: None,
        text: ANSWER.into(),
        composed_ui: None,
        attachments: vec![],
    }
}

fn stuck(rig: &Rig, params: &OutboundParams, at_ms: u64, supports_idempotency: bool) {
    use sha2::{Digest, Sha256};
    let key = params.idempotency_key.as_str();
    let payload = serde_json::to_value(params).unwrap();
    let digest: String = Sha256::digest(canonical_json(&payload).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    rig.store
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: key,
                action: method::OUTBOUND,
                digest: &digest,
                supports_idempotency,
                can_reconcile: false,
            },
            &payload,
            None,
            at_ms,
        )
        .unwrap();
}

#[test]
fn a_recovered_unconfirmed_tool_send_is_reported_to_the_agent() {
    let turns: Arc<Mutex<Vec<String>>> = Arc::default();
    let rig = rig_with(streaming_runner(turns.clone()), |_| {});
    let key = "tool:send_message:chat:c1:call:digest";
    stuck_sending(&rig, "chat-dm", key, now_ms(), true);

    let uncertain = Scripted::new(|_, _| {
        Err(RpcError::new(
            code::UNCONFIRMED,
            "delivery may have completed",
        ))
    });
    let client = connect_scripted(&rig, uncertain);
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "what happened?")).unwrap();
    assert!(rig.host.wait_idle(T));

    let next = turns.lock().unwrap()[0].clone();
    assert!(
        next.contains("a message you sent here with `send_message` may not have fully arrived"),
        "{next}"
    );
    assert!(next.contains("delivery may have completed"), "{next}");
    client.shutdown();
}

#[test]
fn recovered_mail_and_a2a_uncertainty_warns_the_originating_turn_against_resending() {
    for transport in ["mail", "a2a"] {
        let turns: Arc<Mutex<Vec<String>>> = Arc::default();
        let rig = rig_with(streaming_runner(turns.clone()), |c| {
            c.senses[0]
                .transports
                .push(ouro_sense_host::config::TransportBinding {
                    transport: transport.into(),
                    trust_ceiling: ouro_core::exec::Trust::Family,
                });
        });
        let key = "tool:send_message:chat-dm:c1:call:digest";
        stuck_sending(&rig, transport, key, now_ms(), true);
        let uncertain = Scripted::new(|p, _| {
            if p.idempotency_key == "tool:send_message:chat-dm:c1:call:digest" {
                Err(RpcError::new(
                    code::UNCONFIRMED,
                    "delivery may have completed",
                ))
            } else {
                Ok(())
            }
        });
        let client = connect_scripted(&rig, uncertain.clone());
        assert!(rig.host.wait_idle(T));
        client.send_inbound(&dm("t1", "what happened?")).unwrap();
        assert!(rig.host.wait_idle(T));
        let next = turns.lock().unwrap()[0].clone();
        assert!(next.contains("delivery may have completed"), "{next}");
        assert!(next.contains("Do not resend"), "{next}");
        assert!(!next.contains("say it again"), "{next}");
        assert!(!next.contains("If it still matters"), "{next}");
        assert_eq!(
            uncertain
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.idempotency_key == key)
                .count(),
            1
        );
        client.shutdown();
    }
}

#[test]
fn how_a_send_ended_is_told_only_to_the_person_the_peer_asked_for_it() {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let seen = turns.clone();
    let runner = FnRunner::new(move |req, _| {
        let turn = (req.text.clone(), req.inbound_key.clone());
        seen.lock().unwrap().push(turn);
        TurnReply::Text("Done.".into())
    });
    let family = ouro_core::exec::Trust::Family;
    let mut people = friends();
    people.push(friend("synthetic-peer", family, "a2a", "peer-ext"));
    let rig = rig_with_friends(
        runner,
        |c| {
            c.senses[0]
                .transports
                .push(ouro_sense_host::config::TransportBinding {
                    transport: "a2a".into(),
                    trust_ceiling: family,
                });
            let mut phone = c.senses[0].transports[0].clone();
            phone.transport = "phone".into();
            c.senses[0].transports.push(phone);
        },
        people,
    );
    let uncertain = Scripted::new(|p, _| match p.text == ANSWER {
        true => Err(RpcError::new(
            code::UNCONFIRMED,
            "delivery may have completed",
        )),
        false => Ok(()),
    });
    let asks = |client: &SenseClient, id: &str, who: Option<&str>| {
        let mut p = inbound("a2a", "c1", "peer-ext", id, "Any news?");
        let asked = who.map(|who| serde_json::json!({"trust": "friend", "who": who}));
        p.transport_meta = serde_json::json!({"peer": true, "asked_by": asked});
        client.send_inbound(&p).unwrap();
        assert!(rig.host.wait_idle(T));
        turns.lock().unwrap().last().unwrap().clone()
    };
    let client = connect_scripted(&rig, uncertain.clone());
    let (_, kits) = asks(&client, "kit-1", Some("kit"));
    let (_, yes) = asks(&client, "yes", None);
    client.shutdown();

    // One went to the peer for Kit, and one went to another chat from Kit's turn. One more went
    // to the phone when the peer itself had said yes to what Kit asked for.
    let to_peer = "tool:send_message:chat-dm:home:1:d";
    let mut for_kit = stuck_params("a2a", to_peer);
    for_kit.asked_by = Some(AskedBy {
        trust: Some("friend".into()),
        who: Some("kit".into()),
        ..AskedBy::default()
    });
    stuck(&rig, &for_kit, now_ms(), true);
    let elsewhere = "tool:send_message:a2a:c1:1:d";
    rig.store.bind_send_turn(&kits.unwrap(), elsewhere).unwrap();
    stuck_sending(&rig, "chat-dm", elsewhere, now_ms(), true);
    let (yes, allowed) = (yes.unwrap(), "tool:send_message:a2a:c1:2:d");
    let decided = serde_json::json!({
        "kind": "approval", "session_id": "a2a:c1", "checkpoint_id": "cp", "digest": "d",
        "approved": true, "actor_trust": "family", "summary": "Send it?",
        "origin": {"key": "chat:kit-1", "friend_id": null, "trust": "friend",
                   "asked_by": {"trust": "friend", "who": "kit"}},
    });
    let fact = format!("decisions:turn:{yes}");
    rig.store.save_side_effect_payload(&fact, &decided).unwrap();
    rig.store.bind_send_turn(&yes, allowed).unwrap();
    stuck_sending(&rig, "phone", allowed, now_ms(), true);

    let client = connect_scripted(&rig, uncertain);
    assert!(rig.host.wait_idle(T));
    for (id, who) in [("zoe-1", Some("zoe")), ("own-1", None)] {
        let (read, _) = asks(&client, id, who);
        assert!(!read.contains("may not have fully arrived"), "{id}: {read}");
    }
    let (read, _) = asks(&client, "kit-2", Some("kit"));
    assert!(read.contains("a message you sent here with"), "{read}");
    for to in ["chat-dm", "phone"] {
        let note = format!("a message you sent to {to}:c1 with");
        assert!(read.contains(&note), "{read}");
    }
    client.shutdown();
}

#[test]
fn an_unconfirmed_mail_or_a2a_reply_is_not_suggested_again_in_the_owed_brief() {
    for transport in ["mail", "a2a"] {
        let turns: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = turns.clone();
        let runner = FnRunner::new(move |request, _| {
            let mut turns = seen.lock().unwrap();
            turns.push(request.text.clone());
            TurnReply::Text(if turns.len() == 1 { ANSWER } else { "NO_REPLY" }.into())
        });
        let mut people = friends();
        people.push(friend(
            "synthetic-peer",
            ouro_core::exec::Trust::Family,
            transport,
            "peer@example.invalid",
        ));
        let rig = rig_with_friends(
            runner,
            |c| {
                c.senses[0]
                    .transports
                    .push(ouro_sense_host::config::TransportBinding {
                        transport: transport.into(),
                        trust_ceiling: ouro_core::exec::Trust::Family,
                    });
            },
            people,
        );
        let uncertain = Scripted::new(|p, _| {
            if p.text == ANSWER {
                Err(RpcError::new(
                    code::UNCONFIRMED,
                    "delivery may have completed",
                ))
            } else {
                Ok(())
            }
        });
        let client = connect_scripted(&rig, uncertain.clone());
        assert!(rig.host.wait_idle(T));
        client
            .send_inbound(&inbound(
                transport,
                "c1",
                "peer@example.invalid",
                "mail-first",
                "Can you confirm?",
            ))
            .unwrap();
        assert!(rig.host.wait_idle(T));
        client
            .send_inbound(&inbound(
                transport,
                "c1",
                "peer@example.invalid",
                "mail-next",
                "ok",
            ))
            .unwrap();
        assert!(rig.host.wait_idle(T));
        let turns = turns.lock().unwrap();
        let brief = turns.last().unwrap();
        assert!(
            brief.contains("Do not resend unconfirmed mail or agent messages"),
            "{brief}"
        );
        assert!(!brief.contains("say again what didn't"), "{brief}");
        assert!(
            !brief.contains("if it still matters and you can't tell"),
            "{brief}"
        );
        assert_eq!(
            uncertain
                .seen
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.text == ANSWER)
                .count(),
            1
        );
        client.shutdown();
    }
}
#[test]
fn expiry_waits_for_the_active_imessage_attempt_but_parks_an_idle_one() {
    stalled_first(true);
}

#[test]
fn a_second_imessage_that_expires_in_the_queue_is_never_dispatched() {
    stalled_first(false);
}

fn stalled_first(wait_for_second: bool) {
    use ouro_core::exec::{CancelToken, ManualClock, Trust};
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    use ouro_sense_host::friends::StaticFriends;
    use ouro_sense_host::host::{Host, HostParts};
    use std::sync::mpsc;

    struct Held {
        entered: mpsc::Sender<String>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl SenseHandler for Held {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("a replay must not send a new message")
        }
        fn recover_outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.entered.send(p.idempotency_key.clone()).unwrap();
            if p.idempotency_key == "tool:send_message:active" {
                self.release.lock().unwrap().recv_timeout(PARKED).unwrap();
            }
            Ok(DeliveryReceipt {
                external_message_id: "original".into(),
                delivered_at: now_ms(),
                other_message_ids: vec![],
            })
        }
    }
    let at = now_ms();
    let clock = Arc::new(ManualClock::new(at));
    let mut rig = rig_with(streaming_runner(Arc::default()), |_| {});
    let mut cfg = config(rig.dir.path());
    cfg.senses = vec![SenseBinding::new(
        "imessage",
        "tok-imessage",
        vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Friend,
        }],
        true,
    )];
    let window = cfg.outbound_resend_window_ms;
    rig.host = Host::new(HostParts {
        config: cfg,
        store: rig.store.clone(),
        friends: Arc::new(StaticFriends(friends())),
        runner: streaming_runner(Arc::default()),
        clock: clock.clone(),
        telemetry: rig.sink.clone(),
    });
    let key = "tool:send_message:active";
    let idle = "tool:send_message:idle";
    // Equal timestamps: the journal plans both in key order before the first request.
    stuck_on(&rig, "imessage", key, at);
    stuck_on(&rig, "imessage", idle, at);
    let (entered, waiting) = mpsc::channel();
    let (release, stopped) = mpsc::channel();
    let client = connect_as(
        &rig,
        "imessage",
        Arc::new(Held {
            entered,
            release: Mutex::new(stopped),
        }),
    );
    assert_eq!(waiting.recv_timeout(T).unwrap(), key);
    clock.advance(window + 1);
    let host = rig.host.clone();
    let waiter = std::thread::spawn(move || {
        host.wait_for_imessage_recovery(key, &CancelToken::new())
            .unwrap()
    });
    wait_for("expiry to see the active claim", || {
        rig.sink
            .names()
            .iter()
            .any(|n| n == "waiting_for_imessage_recovery")
    });
    assert_eq!(
        rig.store.get_side_effect(key).unwrap().unwrap().status,
        SideEffectStatus::Attempted
    );
    if wait_for_second {
        assert!(
            rig.host
                .wait_for_imessage_recovery(idle, &CancelToken::new())
                .unwrap()
        );
        assert_eq!(
            rig.store.get_side_effect(idle).unwrap().unwrap().status,
            SideEffectStatus::Unknown
        );
    }
    release.send(()).unwrap();
    assert!(waiter.join().unwrap());
    assert!(rig.host.wait_idle(T));
    let settled = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(settled.receipt.unwrap()["external_message_id"], "original");
    assert!(
        waiting.try_recv().is_err(),
        "a stale tail reached the sense"
    );
    let second = rig.store.get_side_effect(idle).unwrap().unwrap();
    assert_eq!(second.status, SideEffectStatus::Unknown);
    assert_eq!(second.attempts, 1);
    assert_eq!(second.attempted_at_ms, at);
    assert!(second.receipt.is_none());
    let warnings = rig.store.checked_sends("imessage:c1").unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].key, idle);
    assert_eq!(warnings[0].at_ms, at);
    client.shutdown();
}

#[test]
fn an_unconfirmed_imessage_tool_send_is_not_echoed_as_final_text() {
    let active = Arc::new(Mutex::new(None::<ouro_sense_host::host::Host>));
    let sender = Arc::clone(&active);
    let runner = FnRunner::new(move |req, _| {
        let host = sender.lock().unwrap().take().unwrap();
        let key = "tool:send_message:imessage:room:call:digest";
        host.store()
            .bind_send_turn(req.inbound_key.as_deref().unwrap(), key)
            .unwrap();
        let result = host.send_proactive("imessage", "room", ANSWER, key);
        assert!(result.unwrap_err().contains("Do not resend"));
        TurnReply::Text(ANSWER.into())
    });
    let rig = rig_with_friends(
        runner,
        |c| {
            c.senses[0] = ouro_sense_host::config::SenseBinding::new(
                "imessage",
                "tok-imessage",
                vec![ouro_sense_host::config::TransportBinding {
                    transport: "imessage".into(),
                    trust_ceiling: ouro_core::exec::Trust::Friend,
                }],
                true,
            );
        },
        vec![friend(
            "sam",
            ouro_core::exec::Trust::Friend,
            "imessage",
            "sam-ext",
        )],
    );
    *active.lock().unwrap() = Some(rig.host.clone());
    let phone = Scripted::new(|p, _| {
        let mut error = RpcError::new(code::TERMINAL, "gateway returned 400");
        if p.text == "refused" {
            error.data = Some(serde_json::json!({"nothing_sent":true}));
        }
        Err(error)
    });
    let client = connect_as(&rig, "imessage", phone.clone());
    client
        .send_inbound(&inbound("imessage", "room", "sam-ext", "question", "When?"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(phone.whole(OutboundKind::Message), 1);
    let uncertain = rig.store.checked_sends("imessage:room").unwrap();
    assert_eq!(uncertain.len(), 1);
    assert!(uncertain[0].message_id.is_none());
    let rejected = rig
        .host
        .send_proactive("imessage", "room", "refused", "refusal")
        .unwrap_err();
    assert!(rejected.contains("refused") && !rejected.contains("unconfirmed"));
    assert_eq!(
        rig.store
            .get_side_effect("refusal")
            .unwrap()
            .unwrap()
            .status,
        SideEffectStatus::Cleared
    );
    assert_eq!(rig.store.checked_sends("imessage:room").unwrap(), uncertain);
    client.shutdown();
    rig.host.shutdown();
}

/// A phone that answers after the host's 15 s wait, and can't look its own sends up.
struct Slow;

impl SenseHandler for Slow {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        std::thread::sleep(std::time::Duration::from_secs(16));
        Ok(DeliveryReceipt {
            external_message_id: "late-1".into(),
            delivered_at: 1,
            other_message_ids: Vec::new(),
        })
    }

    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNCONFIRMED, "can't look it up"))
    }
}

#[test]
fn an_imessage_receipt_that_comes_after_the_wait_is_still_taken() {
    let (rig, _) = imessage_rig();
    let client = connect_as(&rig, "imessage", Arc::new(Slow));
    let key = "tool:send_message:trip:1:d";
    let sent = rig.host.send_proactive("imessage", "room", ANSWER, key);
    assert_eq!(sent.unwrap(), "late-1");
    client.shutdown();
    rig.host.shutdown();
}

/// A phone that never says whether a message went. A later check answers with `verdict`.
struct Unsure {
    posts: Mutex<usize>,
    verdict: Mutex<RpcError>,
}

impl SenseHandler for Unsure {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        *self.posts.lock().unwrap() += 1;
        Err(RpcError::new(code::UNCONFIRMED, "no answer"))
    }

    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(self.verdict.lock().unwrap().clone())
    }
}

fn imessage(c: &mut ouro_sense_host::config::HostConfig) {
    c.senses[0] = ouro_sense_host::config::SenseBinding::new(
        "imessage",
        "tok-imessage",
        vec![ouro_sense_host::config::TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: ouro_core::exec::Trust::Friend,
        }],
        true,
    );
}

/// A phone that says nothing when a message goes, and finds it once `found` is set.
#[derive(Default)]
struct FoundLater {
    found: AtomicBool,
    posts: AtomicUsize,
}

impl SenseHandler for FoundLater {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.posts.fetch_add(1, Ordering::SeqCst);
        Err(RpcError::new(code::UNCONFIRMED, "no answer"))
    }

    fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if !self.found.load(Ordering::SeqCst) {
            return Err(RpcError::new(code::UNCONFIRMED, "still no answer"));
        }
        Ok(DeliveryReceipt {
            external_message_id: "late-1".into(),
            delivered_at: 1,
            other_message_ids: Vec::new(),
        })
    }
}

#[test]
fn a_late_message_id_without_delivery_does_not_confirm_an_ordinary_reply() {
    #[derive(Default)]
    struct Accepted {
        posts: Mutex<usize>,
    }
    impl SenseHandler for Accepted {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            *self.posts.lock().unwrap() += 1;
            Err(RpcError::new(code::UNCONFIRMED, "stopped while sending"))
        }

        fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Ok(DeliveryReceipt {
                external_message_id: "accepted-1".into(),
                delivered_at: DELIVERY_UNCONFIRMED,
                other_message_ids: vec![],
            })
        }
    }
    let runner = FnRunner::new(|_, _| TurnReply::Text(ANSWER.into()));
    let rig = rig_with(runner.clone(), imessage);
    let phone = Arc::new(Accepted::default());
    let client = connect_as(&rig, "imessage", phone.clone());
    assert!(rig.host.wait_idle(T));
    client
        .send_inbound(&inbound("imessage", "room", "dana-ext", "q1", "When?"))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    let sends = rig.host.check_imessage_sends("imessage:room").unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].kind, ouro_arc::MomentKind::Unconfirmed);
    assert!(sends[0].text.contains("stopped while sending"));
    assert!(runner.arrived.lock().unwrap().is_empty());
    assert_eq!(*phone.posts.lock().unwrap(), 1);
    client.shutdown();
}

/// A look at the chat can find a side turn's answer long after it went. It answers what that
/// turn had read, and not what the person has written since (ouroboros#4314).
#[test]
fn an_answer_found_by_a_later_look_is_told_with_what_it_had_read() {
    let own = "side:imessage:imessage:q1";
    // One that follows up adds when it began.
    let again = "side:imessage:imessage:q1@1800000000000";
    for (key, wrote_again, failed_write) in [
        (own, false, false),
        (own, true, false),
        (again, true, false),
        (own, true, true),
        (again, true, true),
    ] {
        let runner = FnRunner::new(|_, _| TurnReply::Silent);
        let rig = rig_with(runner.clone(), imessage);
        let phone = Arc::new(FoundLater::default());
        let client = connect_as(&rig, "imessage", phone.clone());
        let write = |key: &str, id: &str, text: &str| {
            let mut said = inbound("imessage", "room", "dana-ext", key, text);
            said.transport_meta = serde_json::json!({ "message_id": id });
            client.send_inbound(&said).unwrap();
            assert!(rig.host.wait_idle(T));
        };
        write("q1", "m1", "When?");
        let sent = rig.host.send_proactive("imessage", "room", ANSWER, key);
        assert!(sent.unwrap_err().contains("unconfirmed"));
        if wrote_again {
            write("q2", "m2", "And where?");
        }
        let told = || runner.arrived.lock().unwrap().clone();
        assert!(told().is_empty(), "{:?}", told());

        phone.found.store(true, Ordering::SeqCst);
        let db = rusqlite::Connection::open(rig.store.path()).unwrap();
        if failed_write {
            db.execute_batch(
                "CREATE TRIGGER fail_receipt BEFORE UPDATE ON side_effect_journal
                WHEN NEW.status = 'receipt' BEGIN SELECT RAISE(ABORT, 'receipt unavailable'); END;",
            )
            .unwrap();
            assert!(rig.host.check_imessage_sends("imessage:room").is_err());
            rig.host.sweep_stuck_outbound();
            assert!(told().is_empty());
            db.execute_batch("DROP TRIGGER fail_receipt").unwrap();
            rig.host.sweep_stuck_outbound();
            wait_for("the saved late answer", || told().len() == 1);
        } else {
            rig.host.check_imessage_sends("imessage:room").unwrap();
        }
        rig.host.sweep_stuck_outbound();
        assert_eq!(phone.posts.load(Ordering::SeqCst), 1);
        let told = told();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].1.text, ANSWER);
        assert_eq!(told[0].1.message_id.as_deref(), Some("late-1"));
        let read = runner.arrived_read.lock().unwrap().clone();
        assert_eq!(read, [wrote_again.then(|| vec!["m1".to_string()])]);
        client.shutdown();
        rig.host.shutdown();
    }
}

fn imessage_rig() -> (Rig, Arc<ouro_core::ManualClock>) {
    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let rig = rig_on(
        clock.clone(),
        FnRunner::new(|_, _| TurnReply::Silent),
        imessage,
    );
    (rig, clock)
}

fn unsure_phone() -> (Rig, Arc<ouro_core::ManualClock>, Arc<Unsure>, SenseClient) {
    let (rig, clock) = imessage_rig();
    let phone = Arc::new(Unsure {
        posts: Mutex::new(0),
        verdict: Mutex::new(RpcError::new(code::UNCONFIRMED, "still no answer")),
    });
    let client = connect_as(&rig, "imessage", phone.clone());
    (rig, clock, phone, client)
}

#[test]
fn a_restarted_imessage_turn_does_not_echo_its_own_tool_send() {
    replay_tool_send("imessage:imessage:question", true);
}

#[test]
fn a_restarted_imessage_turn_can_answer_like_an_intervening_turn() {
    replay_tool_send("imessage:imessage:question", false);
}

#[test]
fn a_restarted_imessage_turn_with_a_back_key_does_not_echo_its_send() {
    replay_tool_send("back:imessage:imessage:question", true);
}

#[test]
fn a_restarted_imessage_turn_with_an_owed_key_does_not_echo_its_send() {
    replay_tool_send("owed:build:imessage:imessage:question", true);
}

fn replay_tool_send(turn: &str, own: bool) {
    use ouro_core::{Clock, ManualClock};

    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let seen = ran.clone();
    let rig = rig_on(
        clock.clone(),
        FnRunner::new(move |req, _| {
            seen.lock().unwrap().push(req.inbound_key.clone().unwrap());
            TurnReply::Text(ANSWER.into())
        }),
        imessage,
    );
    let asked = inbound("imessage", "c1", "dana-ext", "question", "When?");
    let start = |turn: &str| {
        rig.store
        .record_inbound(
            &ouro_arc::InboundEvent {
                transport: "imessage",
                idempotency_key: turn,
                payload: &serde_json::json!({"sense_id":"imessage", "key":turn, "params":asked}),
            },
            clock.now_ms(),
        )
        .unwrap();
        rig.store.begin_turn(turn, 3, clock.now_ms()).unwrap();
    };
    if turn.starts_with("owed:") {
        let original = "imessage:imessage:question";
        start(original);
        rig.store.fail_turn(original, "outage", 1).unwrap();
    }
    start(turn);
    let key = "tool:send_message:imessage:c1:call:digest";
    let author = if own { turn } else { "imessage:imessage:other" };
    if !own {
        rig.store.fail_turn(turn, "retry", 3).unwrap();
        clock.advance(100);
        start(author);
    }
    rig.store.bind_send_turn(author, key).unwrap();
    stuck_on(&rig, "imessage", key, clock.now_ms());
    rig.store
        .unconfirmed_send(key, "no answer", false, clock.now_ms())
        .unwrap();
    if !own {
        rig.store.complete_turn(author).unwrap();
        rig.store.bind_send_turn(turn, key).unwrap();
    }
    // A second restart must not move the guard past the original send either.
    clock.advance(1_000);
    rig.store.recover_incomplete(3).unwrap();
    rig.store.begin_turn(turn, 3, clock.now_ms()).unwrap();
    clock.advance(1_000);
    let phone = Scripted::new(|_, _| Ok(()));
    let client = connect_as(&rig, "imessage", phone.clone());
    assert!(rig.host.wait_idle(T));
    assert_eq!(*ran.lock().unwrap(), [turn]);
    assert_eq!(
        rig.store.turn_attempt(turn).unwrap().unwrap().status,
        TurnStatus::Completed
    );
    let expected = usize::from(!own);
    assert_eq!(
        phone.whole(OutboundKind::Message),
        expected,
        "wrong answer after restart"
    );
    eprintln!(
        "turn {turn}, own send: {own}, replies on replay: {}",
        phone.whole(OutboundKind::Message)
    );

    // The next question is a different turn, even when its answer is the same.
    client
        .send_inbound(&inbound(
            "imessage",
            "c1",
            "dana-ext",
            "next",
            "Say that again?",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(phone.whole(OutboundKind::Message), expected + 1);
    eprintln!(
        "replies after a new question: {}",
        phone.whole(OutboundKind::Message)
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn an_in_flight_imessage_cannot_be_repeated_directly_or_handed_to_a_turn() {
    use ouro_core::Clock;

    let (rig, clock, phone, client) = unsure_phone();
    assert!(rig.host.wait_idle(T));
    stuck_on(
        &rig,
        "imessage",
        "tool:send_message:trip:1:d",
        clock.now_ms(),
    );
    let again = "tool:send_message:trip:2:d";
    let relay = rig.host.unsettled_repeat("c1", None, ANSWER).unwrap();
    let direct = rig
        .host
        .send_proactive("imessage", "c1", ANSWER, again)
        .unwrap_err();
    eprintln!(
        "handoff: {relay:?}; direct: {direct}; posts: {}",
        *phone.posts.lock().unwrap()
    );
    assert!(relay.unwrap().contains("Do not resend"));
    assert!(direct.contains("Do not resend"));
    assert_eq!(*phone.posts.lock().unwrap(), 0);
    assert!(rig.store.get_side_effect(again).unwrap().is_none());
    assert!(rig.store.checked_sends("imessage:c1").unwrap().is_empty());
    assert!(
        rig.host
            .unsettled_repeat("c1", Some("other"), ANSWER)
            .unwrap()
            .is_none()
    );
    assert!(
        rig.host
            .unsettled_repeat("c2", None, ANSWER)
            .unwrap()
            .is_none()
    );
    let key = "tool:send_message:trip:1:d";
    rig.store
        .unconfirmed_send(key, "no answer", false, clock.now_ms())
        .unwrap();
    rig.store
        .record_receipt(
            key,
            &serde_json::json!({"external_message_id":"late"}),
            clock.now_ms(),
        )
        .unwrap();
    assert!(
        rig.host
            .unsettled_repeat("c1", None, ANSWER)
            .unwrap()
            .is_none()
    );
    let confirmed = rig
        .host
        .send_proactive("imessage", "c1", ANSWER, again)
        .unwrap_err();
    assert!(
        confirmed.contains("Already accepted as iMessage late"),
        "{confirmed}"
    );
    assert_eq!(*phone.posts.lock().unwrap(), 0);
    client.shutdown();
    rig.host.shutdown();
}

/// `peek_session` and the start of a turn in an iMessage or A2A chat ask this way.
#[test]
fn a_look_at_an_imessage_chat_does_not_wait_on_a_phone_that_hangs() {
    use ouro_arc::MomentKind;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    static FIRST_ON: Mutex<Option<String>> = Mutex::new(None);
    struct Hangs(Mutex<mpsc::Receiver<()>>);
    impl SenseHandler for Hangs {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("receipt checks never send")
        }

        fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.0.lock().unwrap().recv_timeout(T).unwrap();
            let mut error = RpcError::new(code::RETRYABLE, "nothing went");
            error.data = Some(serde_json::json!({"nothing_sent": true}));
            Err(error)
        }
    }
    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let rig = rig_on(clock, FnRunner::new(|_, _| TurnReply::Silent), imessage);
    stuck_on(&rig, "imessage", "stuck", 1_700_000_000_000);
    rig.store
        .unconfirmed_send("stuck", "no answer", false, 1_700_000_000_000)
        .unwrap();
    let (answer, waits) = mpsc::channel();
    let _client = connect_as(&rig, "imessage", Arc::new(Hangs(Mutex::new(waits))));
    let ran_first = std::cell::Cell::new(false);
    let look = || {
        let began = Instant::now();
        let sends = rig
            .host
            .check_sends_soon("imessage:c1", || {
                *FIRST_ON.lock().unwrap() = std::thread::current().name().map(String::from);
            })
            .unwrap();
        let first_on = FIRST_ON.lock().unwrap().take();
        ran_first.set(first_on.as_deref() == Some("ouro-sends-check"));
        assert!(began.elapsed() < Duration::from_secs(5));
        sends[0].kind
    };
    assert_eq!(look(), MomentKind::Unconfirmed);
    assert!(ran_first.get());
    // The check went on, and what it learnt is there for the next look.
    answer.send(()).unwrap();
    let began = Instant::now();
    while look() != MomentKind::NotSent {
        assert!(began.elapsed() < T);
    }
}

#[test]
fn concurrent_imessage_checks_do_not_queue_a_one_shot_refusal_behind_a_slow_check() {
    use ouro_core::{Clock, ManualClock};
    use std::sync::mpsc;

    struct Phone {
        clock: Arc<ManualClock>,
        started: mpsc::Sender<String>,
        wait: Mutex<mpsc::Receiver<()>>,
    }
    impl SenseHandler for Phone {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("receipt checks never send")
        }

        fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.started.send(p.idempotency_key.clone()).unwrap();
            self.clock.advance(8_000);
            if p.idempotency_key == "slow" {
                self.wait.lock().unwrap().recv_timeout(T).unwrap();
                return Err(RpcError::new(code::UNCONFIRMED, "still waiting"));
            }
            let mut error = RpcError::new(code::RETRYABLE, "nothing went");
            error.data = Some(serde_json::json!({"nothing_sent":true}));
            Err(error)
        }
    }
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let rig = rig_on(
        clock.clone(),
        FnRunner::new(|_, _| TurnReply::Silent),
        imessage,
    );
    for key in ["refused", "slow"] {
        stuck_on(&rig, "imessage", key, clock.now_ms());
        rig.store
            .unconfirmed_send(key, "no answer", false, clock.now_ms())
            .unwrap();
        clock.advance(1);
    }
    let (started, requests) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let client = connect_as(
        &rig,
        "imessage",
        Arc::new(Phone {
            clock,
            started,
            wait: Mutex::new(wait),
        }),
    );
    let check = || rig.host.check_imessage_sends("imessage:c1").unwrap();
    let (answered, deferred) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(check);
        assert_eq!(requests.recv_timeout(T).unwrap(), "slow");
        scope.spawn(|| answered.send(check()).unwrap());
        // A concurrent peek must return before the serial sense becomes available.
        let peek = deferred.recv_timeout(std::time::Duration::from_secs(3));
        release.send(()).unwrap();
        assert!(
            peek.unwrap()
                .iter()
                .all(|m| m.kind == ouro_arc::MomentKind::Unconfirmed)
        );
    });
    assert!(requests.try_recv().is_err());
    let result = check();
    assert_eq!(requests.recv_timeout(T).unwrap(), "refused");
    assert_eq!(result[1].kind, ouro_arc::MomentKind::NotSent);
    assert!(requests.try_recv().is_err());
    eprintln!(
        "concurrent peek deferred; next budget: {:?}",
        result[1].kind
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn an_imessage_check_leaves_a_late_refusal_for_the_next_budget_and_retires_old_checks() {
    use ouro_core::{Clock, ManualClock};
    use ouro_sense_host::host::REPEAT_WINDOW_MS;

    struct Phone {
        clock: Arc<ManualClock>,
        checks: Mutex<Vec<String>>,
    }
    impl SenseHandler for Phone {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("a receipt check cannot post");
        }
        fn outbound_receipt(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            let mut checks = self.checks.lock().unwrap();
            checks.push(p.idempotency_key.clone());
            if p.idempotency_key == "slow" {
                self.clock.advance(14_000);
                return Err(RpcError::new(code::UNCONFIRMED, "no answer"));
            }
            assert_eq!(checks.iter().filter(|k| *k == "refused").count(), 1);
            let mut error = RpcError::new(code::RETRYABLE, "nothing went");
            error.data = Some(serde_json::json!({"nothing_sent":true}));
            Err(error)
        }
    }
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let rig = rig_on(
        clock.clone(),
        FnRunner::new(|_, _| TurnReply::Silent),
        imessage,
    );
    let phone = Arc::new(Phone {
        clock: clock.clone(),
        checks: Mutex::default(),
    });
    for key in ["refused", "slow"] {
        stuck_on(&rig, "imessage", key, clock.now_ms());
        rig.store
            .unconfirmed_send(key, "no answer", false, clock.now_ms())
            .unwrap();
        clock.advance(1);
    }
    let client = connect_as(&rig, "imessage", phone.clone());
    let check = || rig.host.check_sends("imessage:c1").unwrap();
    let checks = || phone.checks.lock().unwrap().clone();
    let first = check();
    assert_eq!(checks(), ["slow"], "only a second remained for the refusal");
    assert!(
        first
            .iter()
            .all(|m| m.kind == ouro_arc::MomentKind::Unconfirmed)
    );
    let next = check();
    assert_eq!(next[1].kind, ouro_arc::MomentKind::NotSent);
    assert_eq!(next[0], first[0]);
    let calls = checks();
    assert_eq!(calls, ["slow", "refused", "slow"]);
    clock.advance(REPEAT_WINDOW_MS + 1);
    assert_eq!(check(), next);
    assert_eq!(check(), next);
    assert_eq!(checks(), calls);
    eprintln!(
        "receipt checks: {calls:?}; after aging: {:?}; journal: {next:?}",
        checks()
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_refusal_before_handoff_keeps_the_reason_and_releases_only_the_words() {
    let (rig, _) = imessage_rig();
    let phone = Scripted::new(|_, n| {
        if n == 1 {
            let mut error = RpcError::new(code::RETRYABLE, "helper disconnected\n?token=private");
            error.data = Some(serde_json::json!({"nothing_sent":true}));
            return Err(error);
        }
        Ok(())
    });
    let client = connect_as(&rig, "imessage", phone.clone());
    let key = "tool:send_message:trip:1:d";
    let send = |key| rig.host.send_proactive("imessage", "room", ANSWER, key);
    let error = send(key).unwrap_err();
    let row = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Cleared);
    assert!(row.receipt.is_none());
    let events = rig
        .store
        .flight_events(&ouro_arc::day_from_ms(row.attempted_at_ms))
        .unwrap();
    let failure = events
        .iter()
        .find(|e| e["event"] == "side_effect.failed" && e["idempotency_key"] == key)
        .unwrap();
    assert!(
        failure["reason"]
            .as_str()
            .unwrap()
            .contains("helper disconnected")
    );
    assert!(!failure.to_string().contains("private") && !error.contains("private"));
    assert!(send(key).is_err());
    assert_eq!(phone.whole(OutboundKind::Message), 1);
    assert_eq!(send("tool:send_message:trip:2:d").unwrap(), "ext-1");
    assert_eq!(phone.whole(OutboundKind::Message), 2);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn an_unconfirmed_imessage_holds_its_words_back_for_ten_minutes_and_not_for_good() {
    let (rig, clock, phone, client) = unsure_phone();
    let send = |key: &str| {
        rig.host
            .send_proactive("imessage", "room", ANSWER, key)
            .unwrap_err()
    };
    let repeat = || rig.host.unsettled_repeat("room", None, ANSWER).unwrap();
    assert!(send("tool:send_message:trip:1:d").contains("unconfirmed"));
    assert!(repeat().is_some());
    assert!(
        rig.host
            .unsettled_repeat("room", Some("other"), ANSWER)
            .unwrap()
            .is_none()
    );
    assert!(send("tool:send_message:trip:2:d").contains("identical"));
    assert_eq!(*phone.posts.lock().unwrap(), 1);

    clock.advance(ouro_sense_host::host::REPEAT_WINDOW_MS + 1);
    assert!(repeat().is_none());
    let mut refused = RpcError::new(code::RETRYABLE, "nothing went");
    refused.data = Some(serde_json::json!({"nothing_sent":true}));
    *phone.verdict.lock().unwrap() = refused;
    assert!(send("tool:send_message:trip:1:d").contains("unconfirmed"));
    *phone.verdict.lock().unwrap() = RpcError::new(code::UNCONFIRMED, "no answer");
    assert!(!send("tool:send_message:trip:3:d").contains("identical"));
    assert_eq!(*phone.posts.lock().unwrap(), 2);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_late_word_that_nothing_was_sent_is_kept_and_lets_the_words_go_again() {
    // The word can come from a look at the chat, or from the same call made again.
    for by_the_same_call in [false, true] {
        let (rig, _clock, phone, client) = unsure_phone();
        let key = "tool:send_message:trip:1:d";
        let send = |key: &str| {
            rig.host
                .send_proactive("imessage", "room", ANSWER, key)
                .unwrap_err()
        };
        assert!(send(key).contains("unconfirmed"));
        let mut refused = RpcError::new(code::RETRYABLE, "Messages failed it");
        refused.data = Some(serde_json::json!({"nothing_sent": true}));
        *phone.verdict.lock().unwrap() = refused;
        if by_the_same_call {
            assert!(send(key).contains("nothing was sent"));
        }
        let sends = rig.host.check_sends("imessage:room").unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].kind, ouro_arc::MomentKind::NotSent);

        // The sense says it once, then knows of no such send.
        *phone.verdict.lock().unwrap() = RpcError::new(code::UNCONFIRMED, "no pending post");
        assert_eq!(rig.host.check_sends("imessage:room").unwrap(), sends);
        assert!(send(key).contains("nothing was sent"));
        assert_eq!(*phone.posts.lock().unwrap(), 1);
        assert!(!send("tool:send_message:trip:2:d").contains("identical"));
        assert_eq!(*phone.posts.lock().unwrap(), 2);
        client.shutdown();
        rig.host.shutdown();
    }
}

/// The daemon died while a message that had waited for its chat went out, and iMessage then says
/// that nothing went. Its writer was told it goes out, so the hand-off sends it after all.
#[test]
fn a_handed_imessage_refused_after_a_crash_still_goes_out_once() {
    let (sent, status, on_record) = handed_imessage_after_a_crash(Tries::Left, false);
    assert_eq!((sent, status), (1, SideEffectStatus::Receipt));
    assert!(on_record.is_empty(), "{on_record:?}");
}

/// When that was the last try, the record waits for iMessage's word on whether it arrived.
#[test]
fn a_handed_imessage_given_up_by_a_crash_is_only_on_record_if_it_never_went() {
    // A second crash can come after it was given up and before iMessage was asked.
    for tries in [Tries::Last, Tries::GivenUp] {
        let (sent, status, on_record) = handed_imessage_after_a_crash(tries, true);
        assert_eq!((sent, status), (0, SideEffectStatus::Receipt));
        assert!(on_record.is_empty(), "{on_record:?}");
        let (sent, status, on_record) = handed_imessage_after_a_crash(tries, false);
        assert_eq!((sent, status), (0, SideEffectStatus::Cleared));
        assert_eq!(on_record.len(), 1, "{on_record:?}");
        assert!(on_record[0].contains("never went out"), "{on_record:?}");
    }
}

/// Where a crash left the hand-off of a message.
#[derive(Clone, Copy, PartialEq)]
enum Tries {
    Left,
    Last,
    GivenUp,
}

const HANDED: &str = "tool:send_message:cli:s1:0f";

/// Journals the hand-off of a message for `c1` as a crash left it.
fn crashed_hand_off(rig: &Rig, (sense, transport): (&str, &str), tries: Tries, max: u32, now: u64) {
    let line = ouro_sense_host::relay::Handed {
        from: "cli:s1",
        text: ANSWER,
        in_reply_to: None,
        key: HANDED,
        asked_by: None,
    };
    let mut params = inbound(
        transport,
        "c1",
        "dana-ext",
        &line.journal_key(),
        &line.framed(),
    );
    params.transport_meta = serde_json::json!({"relay": line.meta(ouro_core::exec::Trust::Family)});
    let key = format!("{sense}:{transport}:{}", params.idempotency_key);
    let event = ouro_arc::InboundEvent {
        transport,
        idempotency_key: &key,
        payload: &serde_json::json!({"sense_id": sense, "key": key, "params": params, "bound_approval": null}),
    };
    rig.store.record_inbound(&event, now).unwrap();
    if tries != Tries::Left {
        for _ in 1..max {
            rig.store.begin_turn(&key, max, now).unwrap();
            rig.store.fail_turn(&key, "cut off", max).unwrap();
        }
        rig.store.begin_turn(&key, max, now).unwrap();
    }
    if tries == Tries::GivenUp {
        let turn = rig.store.fail_turn(&key, "cut off", max).unwrap();
        assert_eq!(turn, TurnStatus::Abandoned);
    }
}

/// It was given up, the crash came before its send was tried again, and the sense stayed away until
/// that send was too old for it.
#[test]
fn a_given_up_message_whose_send_grew_too_old_meanwhile_is_on_record() {
    const NOW: u64 = 1_700_000_000_000;
    let runner = FnRunner::new(|_, _| TurnReply::Silent);
    let (mut max, mut window) = (0, 0);
    let rig = rig_on(
        Arc::new(ouro_core::ManualClock::new(NOW)),
        runner.clone(),
        |c| (max, window) = (c.max_turn_attempts, c.outbound_resend_window_ms),
    );
    crashed_hand_off(&rig, ("chat", "chat-dm"), Tries::GivenUp, max, NOW);
    stuck_answer(&rig, HANDED, NOW - window - 1);
    let sense = Scripted::new(|_, _| Ok(()));
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    assert_eq!(sense.whole(OutboundKind::Message), 0);
    let row = rig.store.get_side_effect(HANDED).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Unknown);
    let friction = runner.friction.lock().unwrap();
    assert_eq!(friction.len(), 1, "{friction:?}");
    let symptom = &friction[0].symptom;
    assert!(symptom.contains("may not have arrived"), "{symptom}");
    client.shutdown();
    rig.host.shutdown();
}

/// It was given up with its send still open, and the sense can't say at first what became of that.
/// Nothing goes on record until it does, and then only once, if the message didn't arrive.
#[test]
fn a_given_up_message_is_on_record_only_once_its_send_is_settled() {
    const NOW: u64 = 1_700_000_000_000;
    for arrives in [true, false] {
        let clock = Arc::new(ouro_core::ManualClock::new(NOW));
        let runner = FnRunner::new(|_, _| TurnReply::Silent);
        let mut max = 0;
        let rig = rig_on(clock.clone(), runner.clone(), |c| {
            max = c.max_turn_attempts;
        });
        crashed_hand_off(&rig, ("chat", "chat-dm"), Tries::GivenUp, max, NOW);
        stuck_answer(&rig, HANDED, NOW);
        let sense = Scripted::new(move |_, n| match (n, arrives) {
            (1, _) => Err(RpcError::new(code::INTERNAL_ERROR, "lost")),
            (_, true) => Ok(()),
            (_, false) => Err(RpcError::new(code::TERMINAL, "refused")),
        });
        let client = connect_scripted(&rig, sense.clone());
        assert!(rig.host.wait_idle(T));
        assert_eq!(sense.whole(OutboundKind::Message), 1);
        let on_record = || runner.friction.lock().unwrap().len();
        assert_eq!(on_record(), 0, "it may still arrive");
        for _ in 0..3 {
            // Past its time in flight, and not yet too old to send again.
            clock.advance(300_000);
            rig.host.sweep_stuck_outbound();
            assert!(rig.host.wait_idle(T));
        }
        let row = rig.store.get_side_effect(HANDED).unwrap().unwrap();
        assert_eq!(row.status == SideEffectStatus::Receipt, arrives);
        assert_eq!(sense.whole(OutboundKind::Message), 2);
        assert_eq!(on_record(), usize::from(!arrives));
        client.shutdown();
        rig.host.shutdown();
    }
}

/// Whichever sense comes back first settles a send that can't be asked about, and reports it.
#[test]
fn a_given_up_message_another_sense_settled_is_on_record() {
    const NOW: u64 = 1_700_000_000_000;
    let runner = FnRunner::new(|_, _| TurnReply::Silent);
    let mut max = 0;
    let clock = Arc::new(ouro_core::ManualClock::new(NOW));
    let rig = rig_on(clock, runner.clone(), |c| max = c.max_turn_attempts);
    crashed_hand_off(&rig, ("chat", "chat-dm"), Tries::GivenUp, max, NOW);
    stuck_sending(&rig, "chat-dm", HANDED, NOW, false);
    let voice = connect_as(&rig, "voice", Scripted::new(|_, _| Ok(())));
    assert!(rig.host.wait_idle(T));
    let chat = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
    assert!(rig.host.wait_idle(T));
    let row = rig.store.get_side_effect(HANDED).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Unknown);
    assert_eq!(runner.friction.lock().unwrap().len(), 1);
    voice.shutdown();
    chat.shutdown();
    rig.host.shutdown();
}

/// How often the message was sent after the crash, what became of it, and what went on record.
fn handed_imessage_after_a_crash(
    tries: Tries,
    arrived: bool,
) -> (usize, SideEffectStatus, Vec<String>) {
    use ouro_core::Clock;
    use std::sync::atomic::AtomicUsize;

    struct Phone {
        arrived: bool,
        lookups: AtomicUsize,
        sent: Mutex<Vec<String>>,
    }
    impl SenseHandler for Phone {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.sent.lock().unwrap().push(p.text);
            Ok(DeliveryReceipt {
                external_message_id: "new".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
        fn recover_outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if !self.arrived {
                return Err(RpcError::new(code::TERMINAL, "refused").nothing_sent());
            }
            Ok(DeliveryReceipt {
                external_message_id: "old".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
    }
    const NOW: u64 = 1_700_000_000_000;
    let clock = Arc::new(ouro_core::ManualClock::new(NOW));
    let runner = FnRunner::new(|_, _| TurnReply::Silent);
    let mut max = 0;
    let rig = rig_on(clock.clone(), runner.clone(), |c| {
        imessage(c);
        max = c.max_turn_attempts;
    });
    crashed_hand_off(&rig, ("imessage", "imessage"), tries, max, NOW);
    let key = HANDED;
    stuck_on(&rig, "imessage", key, clock.now_ms());

    let phone = Arc::new(Phone {
        arrived,
        lookups: AtomicUsize::new(0),
        sent: Mutex::default(),
    });
    let client = connect_as(&rig, "imessage", phone.clone());
    for _ in 0..5 {
        assert!(rig.host.wait_idle(T));
        clock.advance(60_000);
        rig.host.poll_outage_replays();
    }
    assert!(rig.host.wait_idle(T));
    assert_eq!(phone.lookups.load(Ordering::SeqCst), 1);
    let row = rig.store.get_side_effect(key).unwrap().unwrap();
    assert!(runner.left_out.lock().unwrap().is_empty());
    let sent = phone.sent.lock().unwrap().len();
    let friction = runner.friction.lock().unwrap();
    let on_record = friction.iter().map(|f| f.symptom.clone()).collect();
    client.shutdown();
    rig.host.shutdown();
    (sent, row.status, on_record)
}

#[test]
fn a_threaded_send_waits_out_a_failed_lookup_but_no_other_refusal() {
    struct Stalled {
        failures: Mutex<usize>,
        marked: bool,
        asked: Mutex<Vec<(String, Option<String>)>>,
    }
    impl SenseHandler for Stalled {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            (self.asked.lock().unwrap()).push((p.idempotency_key, p.in_reply_to));
            let mut left = self.failures.lock().unwrap();
            if *left == 0 {
                return Ok(DeliveryReceipt {
                    external_message_id: "landed".into(),
                    delivered_at: 1,
                    other_message_ids: vec![],
                });
            }
            *left -= 1;
            let mut error = RpcError::new(code::RETRYABLE, "Nothing was sent. No lookup");
            error.data = Some(
                serde_json::json!({"nothing_sent": true, "target_not_looked_up": self.marked}),
            );
            Err(error)
        }
    }
    let key = "tool:send_message:trip:1:d";
    // How many sends fail, whether only the lookup did, how often it is asked, whether it lands.
    for (failures, marked, asked, lands) in [
        (2, true, 3, true),
        (9, true, 4, false),
        (1, false, 1, false),
    ] {
        let rig = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |c| {
            imessage(c);
            c.outbound_retry_ms = vec![0, 0, 0];
        });
        let phone = Arc::new(Stalled {
            failures: Mutex::new(failures),
            marked,
            asked: Mutex::default(),
        });
        let client = connect_as(&rig, "imessage", phone.clone());
        let sent = rig.host.send_proactive_with_receipt(
            "imessage",
            "room",
            Some("question"),
            ANSWER,
            &[],
            key,
        );
        assert_eq!(sent.is_ok(), lands, "{sent:?}");
        if let Err(why) = sent {
            assert!(why.contains("Nothing was sent"), "{why}");
        }
        assert_eq!(
            *phone.asked.lock().unwrap(),
            vec![(key.to_string(), Some("question".to_string())); asked]
        );
        client.shutdown();
        rig.host.shutdown();
    }
}

/// The sense drops out while a send waits to be tried again, and is still away at the next try.
#[test]
fn a_threaded_send_that_waits_goes_out_once_its_sense_is_back() {
    struct Phone(Mutex<Vec<String>>, bool);
    impl SenseHandler for Phone {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.0.lock().unwrap().push(p.idempotency_key);
            if self.1 {
                return Ok(DeliveryReceipt {
                    external_message_id: "landed".into(),
                    delivered_at: 1,
                    other_message_ids: vec![],
                });
            }
            let mut error = RpcError::new(code::RETRYABLE, "Nothing was sent. No lookup");
            error.data =
                Some(serde_json::json!({"nothing_sent": true, "target_not_looked_up": true}));
            Err(error)
        }
    }
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Silent), |c| {
        imessage(c);
        c.outbound_retry_ms = vec![1_000, 5_000];
    });
    let away = Arc::new(Phone(Mutex::default(), false));
    let client = connect_as(&rig, "imessage", away.clone());
    let host = rig.host.clone();
    let key = "tool:send_message:drop:1:d";
    let sending = std::thread::spawn(move || {
        host.send_proactive_with_receipt("imessage", "room", Some("q"), ANSWER, &[], key)
    });
    let waits = |n: usize| {
        let events = rig.sink.events();
        events.iter().filter(|e| e.name == "outbound_retry").count() == n
    };
    wait_for("the first wait", || waits(1));
    client.shutdown();
    wait_for("the second wait", || waits(2));
    let back = Arc::new(Phone(Mutex::default(), true));
    let client = connect_as(&rig, "imessage", back.clone());
    let sent = sending.join().unwrap();
    assert_eq!(sent, Ok(("landed".to_string(), false)));
    assert_eq!(*away.0.lock().unwrap(), [key]);
    assert_eq!(*back.0.lock().unwrap(), [key]);
    client.shutdown();
}

#[test]
fn an_unstarted_retry_does_not_prove_the_previous_reply_was_lost() {
    let turns = Arc::new(AtomicUsize::new(0));
    let runner = FnRunner::new(move |_, _| {
        if turns.fetch_add(1, Ordering::SeqCst) == 0 {
            TurnReply::Text(ANSWER.into())
        } else {
            TurnReply::Silent
        }
    });
    let rig = rig_with(runner.clone(), |cfg| {
        cfg.outbound_retry_ms = vec![0];
    });
    let sense = Scripted::new(|_, n| {
        if n == 1 {
            let mut error = network_error();
            error.data = Some(serde_json::json!({"may_have_arrived": true}));
            Err(error)
        } else {
            Err(RpcError::too_late())
        }
    });
    let client = connect_with(&rig, "chat", Capabilities::default(), sense.clone());
    client.send_inbound(&dm("fictional-retry", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    let sends = sense.seen.lock().unwrap();
    assert!(sends.len() >= 2);
    let key = &sends[0].idempotency_key;
    assert!(
        !runner
            .not_sent
            .lock()
            .unwrap()
            .iter()
            .any(|lost| lost == key)
    );
    drop(sends);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_final_reply_lookup_reports_definite_loss_without_retiring_the_question() {
    struct Lookup {
        too_late: bool,
    }
    impl SenseHandler for Lookup {
        fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            panic!("a receipt lookup cannot send");
        }
        fn recover_outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Err(RpcError::new(
                code::UNCONFIRMED,
                "synthetic unknown delivery",
            ))
        }
        fn outbound_receipt(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            if self.too_late {
                return Err(RpcError::too_late());
            }
            Err(RpcError::new(code::TERMINAL, "synthetic whole refusal").nothing_sent())
        }
    }
    for too_late in [false, true] {
        let runner = FnRunner::new(|_, _| TurnReply::Silent);
        let rig = rig_with(runner.clone(), imessage);
        let key = "out:imessage:imessage:fictional:1";
        stuck_on(
            &rig,
            "imessage",
            key,
            ouro_core::Clock::now_ms(&ouro_core::SystemClock),
        );
        let client = connect_as(&rig, "imessage", Arc::new(Lookup { too_late }));
        assert!(rig.host.wait_idle(T));
        runner.not_sent.lock().unwrap().clear();
        rig.store
            .unconfirmed_send(
                key,
                "synthetic unknown delivery",
                false,
                ouro_core::Clock::now_ms(&ouro_core::SystemClock),
            )
            .unwrap();
        rig.host.check_sends("imessage:c1").unwrap();
        assert_eq!(
            runner
                .not_sent
                .lock()
                .unwrap()
                .iter()
                .any(|lost| lost == key),
            !too_late,
        );
        assert_eq!(
            rig.store.get_side_effect(key).unwrap().unwrap().status,
            SideEffectStatus::Unknown
        );
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn a_confirmed_step_notice_counts_even_when_the_turn_rests() {
    struct Buffered;
    impl SenseHandler for Buffered {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            Ok(DeliveryReceipt {
                external_message_id: "fictional-buffer".into(),
                delivered_at: if p.kind == OutboundKind::StreamFinal {
                    1
                } else {
                    DELIVERY_UNCONFIRMED
                },
                other_message_ids: vec![],
            })
        }
    }
    let runner = FnRunner::new(|_, delta| {
        delta(ANSWER);
        delta(ouro_core::turn::STEP_END);
        TurnReply::Rested
    });
    let rig = rig_with(runner.clone(), |_| {});
    let client = connect_with(
        &rig,
        "chat",
        Capabilities {
            typing: true,
            streaming_edits: true,
            ..Capabilities::default()
        },
        Arc::new(Buffered),
    );
    assert!(
        client
            .send_inbound(&dm("fictional-rest", "How are you?"))
            .unwrap()
            .accepted
    );
    assert!(rig.host.wait_idle(T));
    assert!(
        runner
            .visible
            .lock()
            .unwrap()
            .iter()
            .any(|key| key.contains("fictional-rest"))
    );
    assert!(
        rig.store
            .list_side_effects(Some(SideEffectStatus::Receipt))
            .unwrap()
            .iter()
            .any(|row| row.idempotency_key.starts_with("notice:"))
    );
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn a_definitive_imessage_recovery_refusal_releases_the_words_but_not_the_key() {
    use ouro_core::{Clock, ManualClock};
    use std::sync::atomic::AtomicUsize;

    struct Refused {
        code: i64,
        first_part_only: bool,
        too_late: bool,
        lookups: AtomicUsize,
    }
    impl SenseHandler for Refused {
        fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            assert_eq!(p.idempotency_key, "tool:send_message:trip:new:d");
            Ok(DeliveryReceipt {
                external_message_id: "new".into(),
                delivered_at: 1,
                other_message_ids: vec![],
            })
        }
        fn recover_outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if self.too_late {
                return Err(RpcError::too_late());
            }
            let mut error = RpcError::new(self.code, "refused");
            error.data =
                Some(serde_json::json!({"nothing_sent":true, "not_sent": self.first_part_only}));
            Err(error)
        }
    }
    let tool = "tool:send_message:trip:original:d";
    for (code, first_part_only, too_late, key) in [
        (code::TERMINAL, false, false, tool),
        (code::RETRYABLE, false, false, tool),
        (code::TERMINAL, true, false, tool),
        // A cleared reply would read as an answer, so a refused one stays unconfirmed.
        (code::TERMINAL, false, false, "out:imessage:imessage:ask:1"),
        (code::RETRYABLE, false, true, "out:imessage:imessage:ask:1"),
    ] {
        let clock = Arc::new(ManualClock::new(1_700_000_000_000));
        let runner = FnRunner::new(|_, _| TurnReply::Silent);
        let rig = rig_on(clock.clone(), runner.clone(), |cfg| {
            imessage(cfg);
            cfg.outbound_retry_ms = vec![0];
        });
        stuck_on(&rig, "imessage", key, clock.now_ms());
        let phone = Arc::new(Refused {
            code,
            first_part_only,
            too_late,
            lookups: AtomicUsize::new(0),
        });
        let client = connect_as(&rig, "imessage", phone.clone());
        assert!(rig.host.wait_idle(T));
        let row = rig.store.get_side_effect(key).unwrap().unwrap();
        assert_eq!(
            runner
                .not_sent
                .lock()
                .unwrap()
                .iter()
                .any(|lost| lost == key),
            !first_part_only && !too_late && key.starts_with("out:"),
        );
        // BlueBubbles may only be restarting, so a retryable refusal gets the usual wait.
        let lookups = if code == code::RETRYABLE { 2 } else { 1 };
        assert_eq!(phone.lookups.load(Ordering::SeqCst), lookups);
        if first_part_only || key != tool {
            assert_eq!(row.status, SideEffectStatus::Unknown);
            assert!(
                rig.host
                    .unsettled_repeat("c1", None, ANSWER)
                    .unwrap()
                    .is_some()
            );
            eprintln!("{key} refused: {:?}, duplicate held", row.status);
            client.shutdown();
            rig.host.shutdown();
            continue;
        }
        assert_eq!(row.status, SideEffectStatus::Cleared);
        assert_eq!(
            rig.host.check_sends("imessage:c1").unwrap()[0].kind,
            ouro_arc::MomentKind::NotSent
        );
        assert!(rig.store.flag(&format!("refused:{key}")).unwrap());
        assert!(
            rig.host
                .unsettled_repeat("c1", None, ANSWER)
                .unwrap()
                .is_none()
        );
        let sent = rig
            .host
            .send_proactive("imessage", "c1", ANSWER, "tool:send_message:trip:new:d")
            .unwrap();
        assert_eq!(sent, "new");
        eprintln!(
            "recovery {code}: {:?}, {lookups} lookups, fresh send {sent}",
            row.status
        );
        client.shutdown();
        rig.host.shutdown();
    }
}

#[test]
fn an_imessage_upload_in_progress_outlives_the_receipt_check_window() {
    long_upload(true);
}

#[test]
fn another_senses_recovery_does_not_age_out_a_live_non_idempotent_imessage() {
    long_upload(false);
}

fn long_upload(idempotent: bool) {
    use ouro_sense_host::{host::REPEAT_WINDOW_MS, media::OutboundFile};
    use std::sync::mpsc;

    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let rig = rig_on(
        clock.clone(),
        FnRunner::new(|_, _| TurnReply::Silent),
        |cfg| {
            imessage(cfg);
            cfg.senses[0].idempotent_outbound = idempotent;
        },
    );
    let path = rig.dir.path().join("map.txt");
    std::fs::write(&path, "West gate").unwrap();
    let file = OutboundFile {
        path: path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    // 41 files get 615 s, beyond the ten-minute repeat window.
    let files = rig.host.prepare_attachments(&vec![file; 41]).unwrap();
    let (started, posting) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let phone = Scripted::new(move |_, n| {
        if n == 1 {
            started.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(T).unwrap();
        }
        Err(RpcError::new(code::UNCONFIRMED, "no answer"))
    });
    let client = connect_as(&rig, "imessage", phone.clone());
    let send = |key| {
        rig.host
            .send_proactive_with_attachments("imessage", "c1", None, ANSWER, &files, key)
    };
    let (sent, response) = mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| send("tool:send_message:trip:upload:d"));
        posting.recv_timeout(T).unwrap();
        let other = (!idempotent).then(|| connect_as(&rig, "voice", Scripted::new(|_, _| Ok(()))));
        assert!(rig.host.wait_idle(T));
        clock.advance(REPEAT_WINDOW_MS + 1);
        scope.spawn(|| sent.send(send("tool:send_message:trip:again:d")).unwrap());
        let second = response.recv_timeout(std::time::Duration::from_secs(3));
        release.send(()).unwrap();
        if let Some(other) = other {
            other.shutdown();
        }
        assert!(first.join().unwrap().unwrap_err().contains("unconfirmed"));
        let why = second.unwrap().unwrap_err();
        assert!(why.contains("in progress"), "{why}");
        eprintln!(
            "41-file upload idempotent={idempotent} after {} ms: {why}",
            REPEAT_WINDOW_MS + 1
        );
    });
    assert_eq!(phone.whole(OutboundKind::Message), 1);
    client.shutdown();
    rig.host.shutdown();
}

#[test]
fn an_imessage_sender_without_recovery_never_gets_a_normal_replay() {
    for (reconnect, idempotent) in [(true, true), (false, true), (true, false)] {
        let rig = rig_with(streaming_runner(Arc::default()), imessage);
        let key = "out:imessage:imessage:legacy:1";
        let attempted = || stuck_sending(&rig, "imessage", key, now_ms() - 60_000, idempotent);
        if reconnect {
            attempted();
        }
        let old = Scripted::new(|_, _| Ok(()));
        let client = connect_as(&rig, "imessage", old.clone());
        assert!(rig.host.wait_idle(T));
        if !reconnect {
            attempted();
            assert_eq!(rig.host.sweep_stuck_outbound(), 1);
        }
        assert!(
            old.kinds().is_empty(),
            "replayed as fresh: {:?}",
            old.kinds()
        );
        let row = rig.store.get_side_effect(key).unwrap().unwrap();
        assert_eq!(row.status, SideEffectStatus::Unknown);
        assert!(row.receipt.is_none());
        let warnings = rig.store.checked_sends("imessage:c1").unwrap();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, ouro_arc::MomentKind::Unconfirmed);
        assert!(warnings[0].text.contains(ANSWER));
        assert!(
            rig.host
                .take_alerts()
                .iter()
                .any(|a| a.key == key && a.kind == "outbound_failed")
        );
        client.shutdown();
    }
}

#[test]
fn the_sweep_resends_a_recent_stuck_answer_and_gives_up_a_stale_one_telling_the_agent() {
    let (rig, turns) = rig_and_turns();
    let sense = Scripted::new(|_, _| Ok(()));
    let client = connect_scripted(&rig, sense.clone());
    // Connected is not recovered: the connect's recovery (and its owed replay) runs on, and the
    // sweep leaves every row to it until it is done.
    assert!(
        rig.host.wait_idle(T),
        "connect recovery never finished: (queued, recovering) = {:?}",
        rig.host.idle_counts()
    );
    let now = now_ms();
    stuck_answer(&rig, "out:chat-dm:recent:1", now - 60_000);
    stuck_answer(&rig, "out:chat-dm:stale:1", now - 3_600_000);
    stuck_answer(&rig, "out:chat-dm:in-flight:1", now);

    assert_eq!(rig.host.sweep_stuck_outbound(), 2);
    assert_eq!(
        sense.whole(OutboundKind::Message),
        1,
        "only the recent one is resent"
    );
    let status = |k: &str| rig.store.get_side_effect(k).unwrap().unwrap().status;
    assert_eq!(status("out:chat-dm:recent:1"), SideEffectStatus::Receipt);
    assert_eq!(status("out:chat-dm:stale:1"), SideEffectStatus::Unknown);
    assert_eq!(
        status("out:chat-dm:in-flight:1"),
        SideEffectStatus::Attempted,
        "a send still in flight is left to its worker"
    );

    client.send_inbound(&dm("t1", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    let text = turns.lock().unwrap()[0].clone();
    assert!(text.contains("too old to resend"), "{text}");
    assert!(text.ends_with("hi"), "{text}");
    client.shutdown();
}

/// Behind a long upload in its chat, a send can wait for longer than the sweep gives one. Asking for
/// it again would hold up the sweep's thread, and with it the other chats' replays.
#[test]
fn the_sweep_leaves_a_send_that_is_still_waiting_for_its_answer() {
    let clock = Arc::new(ouro_core::ManualClock::new(1_700_000_000_000));
    let runner = FnRunner::new(|_, _| TurnReply::Text(ANSWER.into()));
    let rig = rig_on(clock.clone(), runner, |_| {});
    let (arrived, sending) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = Mutex::new(held);
    let sense = Scripted::new(move |_, _| {
        arrived.send(()).unwrap();
        let _ = held.lock().unwrap().recv_timeout(T);
        Ok(())
    });
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    sending.recv_timeout(T).unwrap();

    clock.advance(120_000);
    let swept = rig.host.sweep_stuck_outbound();
    release.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(swept, 0);
    assert_eq!(sense.seen.lock().unwrap().len(), 1, "asked for once");
    client.shutdown();
}

/// A failed turn's stream is closed with nothing in it, so there is no reply to say again.
#[test]
fn the_agent_hears_nothing_of_an_empty_stream_end_that_never_got_an_answer() {
    let (rig, turns) = rig_and_turns();
    let client = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
    assert!(rig.host.wait_idle(T));
    let key = "notice:chat:chat-dm:t0:1:1";
    let end = OutboundParams {
        kind: OutboundKind::StreamFinal,
        stream_id: Some("s".into()),
        text: String::new(),
        ..stuck_params("chat-dm", key)
    };
    stuck(&rig, &end, now_ms() - 3_600_000, true);
    assert_eq!(rig.host.sweep_stuck_outbound(), 1);
    let row = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Unknown);
    client.send_inbound(&dm("t1", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.lock().unwrap()[0], "hi");
    client.shutdown();
}

/// Part of it may have arrived the first time, so the whole of it again could be a second copy.
#[test]
fn a_recovered_answer_that_is_only_ever_too_late_is_not_sent_whole() {
    let (rig, turns) = rig_and_turns();
    let sense = Scripted::new(|p, _| match p.kind {
        OutboundKind::StreamFinal if p.idempotency_key.contains(":t0:") => {
            Err(RpcError::too_late())
        }
        _ => Ok(()),
    });
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    let answer = OutboundParams {
        kind: OutboundKind::StreamFinal,
        ..stuck_params("chat-dm", "out:chat-dm:t0:1")
    };
    stuck(&rig, &answer, now_ms() - 3_600_000, true);
    assert_eq!(rig.host.sweep_stuck_outbound(), 1);
    assert_eq!(sense.whole(OutboundKind::Message), 0, "{:?}", sense.kinds());
    client.send_inbound(&dm("t1", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    let turns = turns.lock().unwrap();
    assert!(
        turns[0].contains("may not have fully arrived"),
        "{turns:#?}"
    );
    client.shutdown();
}

/// What a turn wrote before a tool call and a notice of the host's share a kind of key, and the
/// second copy of either goes as a message.
#[test]
fn the_agent_hears_of_a_lost_second_copy_only_when_it_wrote_the_words() {
    for (kind, heard) in [
        (OutboundKind::StreamFinal, true),
        (OutboundKind::Message, false),
    ] {
        let (rig, turns) = rig_and_turns();
        let client = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
        assert!(rig.host.wait_idle(T));
        let hour_ago = now_ms() - 3_600_000;
        let key = "notice:chat:chat-dm:t0:1:1";
        let first = OutboundParams {
            kind,
            ..stuck_params("chat-dm", key)
        };
        stuck(&rig, &first, hour_ago, true);
        rig.store.quarantine_side_effect(key, hour_ago).unwrap();
        let second = stuck_params("chat-dm", &format!("{key}:whole"));
        stuck(&rig, &second, hour_ago, true);
        assert_eq!(rig.host.sweep_stuck_outbound(), 1);
        client.send_inbound(&dm("t1", "hi")).unwrap();
        assert!(rig.host.wait_idle(T));
        let turn = turns.lock().unwrap()[0].clone();
        assert_eq!(turn.contains("your earlier reply here"), heard, "{turn}");
        client.shutdown();
    }
}

/// A host whose voice sense can be sent the same reply twice, as in production.
fn call_rig() -> Rig {
    rig_with(streaming_runner(Arc::default()), |c| {
        c.senses[1].idempotent_outbound = true;
    })
}

fn answer_on_call(rig: &Rig, client: &SenseClient, key: &str) -> ouro_arc::SideEffectRecord {
    let msg = inbound("phone", "CA1", "+15550100", key, "Can you hear me?");
    client.send_inbound(&msg).unwrap();
    assert!(rig.host.wait_idle(T));
    let out = format!("out:voice:phone:{key}:1");
    rig.store.get_side_effect(&out).unwrap().unwrap()
}

fn floor_held() -> RpcError {
    RpcError::new(
        code::RETRYABLE,
        "voice floor held the reply: assistant_has_floor",
    )
}

/// 2026-12-20: slugger's last reply on a call waited for the line in a 15 s gap between retries;
/// the call was hung up in that gap, and the reply stayed "uncertain" though it never played.
#[test]
fn a_reply_held_on_a_call_plays_in_the_next_pause_or_is_settled_by_the_hangup() {
    let rig = call_rig();
    let sense = Scripted::new(|p, n| match (p.idempotency_key.contains(":pause:"), n) {
        (true, 1..=2) | (false, 4..=5) => Err(floor_held()),
        (true, _) => Ok(()),
        (false, _) => Err(RpcError::call_ended()),
    });
    let client = connect_as(&rig, "voice", sense);

    let played = answer_on_call(&rig, &client, "pause");
    assert_eq!(played.status, SideEffectStatus::Receipt);
    assert_eq!(played.attempts, 3);

    let ended = answer_on_call(&rig, &client, "hangup");
    assert_eq!(ended.status, SideEffectStatus::Cleared);
    assert_eq!(ended.attempts, 3);
    assert!(ended.receipt.is_none());
    assert!(rig.host.take_alerts().is_empty(), "nobody left to tell");
    client.shutdown();
}

#[test]
fn a_reply_settled_while_it_waited_for_the_line_is_not_reported_lost() {
    let rig = call_rig();
    let store = rig.store.clone();
    let sense = Scripted::new(move |p, _| {
        let receipt = serde_json::json!({"external_message_id": "ext-1"});
        store
            .record_receipt(&p.idempotency_key, &receipt, 1)
            .unwrap();
        Err(floor_held())
    });
    let client = connect_as(&rig, "voice", sense);
    let row = answer_on_call(&rig, &client, "settled");
    assert_eq!(row.status, SideEffectStatus::Receipt);
    assert!(rig.host.take_alerts().is_empty());
    client.shutdown();
}

/// Voice knows what became of a reply, however many times it was held before the link dropped.
#[test]
fn a_held_reply_is_offered_to_voice_again_on_reconnect() {
    let rig = call_rig();
    let now = now_ms();
    for key in ["out:voice:phone:live:1", "out:voice:phone:ended:1"] {
        stuck_on(&rig, "phone", key, now);
        for _ in 0..4 {
            rig.store.retry_with_same_key(key, now).unwrap();
        }
    }
    let sense = Scripted::new(|p, _| match p.idempotency_key.contains(":live:") {
        true => Ok(()),
        false => Err(RpcError::call_ended()),
    });
    let client = connect_as(&rig, "voice", sense);
    let status = |name: &str| {
        let key = format!("out:voice:phone:{name}:1");
        rig.store.get_side_effect(&key).unwrap().unwrap().status
    };
    wait_for("both replies settled", || {
        status("live") == SideEffectStatus::Receipt && status("ended") == SideEffectStatus::Cleared
    });
    client.shutdown();
}

/// What a sense that draws typing and edits a message as it is written shows, as Teams does.
fn chat_caps() -> Capabilities {
    Capabilities {
        streaming_edits: true,
        typing: true,
        ..Capabilities::default()
    }
}

/// Each stream's kind, id and text, in the order the sense was given them.
fn streamed(rec: &Recorder) -> Vec<(OutboundKind, String, String)> {
    let sent = rec.outbound.lock().unwrap();
    sent.iter()
        .map(|p| {
            (
                p.kind,
                p.stream_id.clone().unwrap_or_default(),
                p.text.clone(),
            )
        })
        .collect()
}

/// Waits for another thread to make `done` true.
fn eventually(done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() && start.elapsed() < T {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    done()
}

/// A turn that says something, calls a tool, then answers.
fn two_step_runner() -> Arc<FnRunner> {
    FnRunner::new(|_, on_delta| {
        on_delta("I'll check ");
        on_delta("the calendar.");
        on_delta(ouro_core::turn::STEP_END);
        on_delta("\n\n");
        on_delta("You're free ");
        on_delta("at noon.");
        TurnReply::Text("You're free at noon.".into())
    })
}

#[test]
fn words_before_a_tool_call_are_a_finished_message_and_the_answer_is_a_new_one() {
    let rig = rig_with(two_step_runner(), |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "am I free?")).unwrap();
    assert!(rig.host.wait_idle(T));
    let sent = streamed(&rec);
    let shown: Vec<_> = sent.iter().map(|(k, _, t)| (*k, t.as_str())).collect();
    assert_eq!(
        shown,
        vec![
            (OutboundKind::StreamStart, "I'll check "),
            (OutboundKind::StreamUpdate, "I'll check the calendar."),
            (OutboundKind::StreamFinal, "I'll check the calendar."),
            (OutboundKind::StreamStart, "You're free "),
            (OutboundKind::StreamUpdate, "You're free at noon."),
            (OutboundKind::StreamFinal, "You're free at noon."),
        ]
    );
    assert!(sent[..3].iter().all(|s| s.1 == sent[0].1));
    assert!(sent[3..].iter().all(|s| s.1 == sent[3].1));
    assert_ne!(sent[0].1, sent[3].1, "the answer is a message of its own");
    client.shutdown();
}

#[test]
fn someone_who_writes_twice_in_one_turn_gets_the_answer_below_what_they_wrote() {
    let (reached, wrote) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (at, go) = (reached.clone(), wrote.clone());
    let rig = rig_with(
        FnRunner::new(move |req, on_delta| {
            if req.text != "am I free?" {
                return TurnReply::Text("Noted.".into());
            }
            on_delta("I'll check the calendar.");
            on_delta(ouro_core::turn::STEP_END);
            at.store(true, Ordering::SeqCst);
            assert!(eventually(|| go.load(Ordering::SeqCst)));
            on_delta("You're free at noon.");
            TurnReply::Text("You're free at noon.".into())
        }),
        |_| {},
    );
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "am I free?")).unwrap();
    assert!(eventually(|| reached.load(Ordering::SeqCst)));
    client.send_inbound(&dm("k2", "for lunch, I mean")).unwrap();
    let before = streamed(&rec);
    wrote.store(true, Ordering::SeqCst);
    assert!(rig.host.wait_idle(T));
    assert_eq!(before.last().unwrap().0, OutboundKind::StreamFinal);
    let after = streamed(&rec)[before.len()..].to_vec();
    assert_eq!(after[0].0, OutboundKind::StreamStart);
    assert_eq!(after[0].2, "You're free at noon.");
    let written_before: Vec<_> = before.iter().map(|s| &s.1).collect();
    assert!(
        after.iter().all(|s| !written_before.contains(&&s.1)),
        "nothing above the second message is written to again: {after:?}"
    );
    client.shutdown();
}

#[test]
fn a_sense_that_shows_the_turn_itself_keeps_one_reply_through_a_tool_call() {
    let rig = rig_with(two_step_runner(), |_| {});
    let caps = Capabilities {
        typing: false,
        ..chat_caps()
    };
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "am I free?")).unwrap();
    assert!(rig.host.wait_idle(T));
    let sent = streamed(&rec);
    assert!(sent.iter().all(|s| s.1 == sent[0].1), "{sent:?}");
    let finals = sent.iter().filter(|s| s.0 == OutboundKind::StreamFinal);
    assert_eq!(finals.count(), 1);
    client.shutdown();
}

#[test]
fn a_short_note_before_a_tool_call_is_shown_and_a_silent_one_is_not() {
    for (note, shown) in [("NO", 1), ("NO_REPLY", 0)] {
        let rig = rig_with(
            FnRunner::new(move |_, on_delta| {
                on_delta(note);
                on_delta(ouro_core::turn::STEP_END);
                TurnReply::Silent
            }),
            |_| {},
        );
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", chat_caps());
        assert!(client.wait_connected(T));
        client.send_inbound(&dm("k1", "hi")).unwrap();
        assert!(rig.host.wait_idle(T));
        let sent = streamed(&rec);
        assert_eq!(sent.len(), shown, "{note}: {sent:?}");
        assert!(
            sent.iter()
                .all(|s| s.0 == OutboundKind::StreamFinal && s.2 == note)
        );
        client.shutdown();
    }
}

/// The senses hold what the agent starts and let its answers go, except the answer to messages
/// owed from before an update.
#[test]
fn a_pause_holds_what_the_agent_starts_and_not_its_answers() {
    let owed = format!("out:{}2.0.1:question:1", ouro_arc::OWED_REPLAY_PREFIX);
    for (key, waits) in [
        ("out:telegram:telegram:question:1", false),
        ("notice:telegram:telegram:question:1", false),
        (
            "out:tell:owner-notice:telegram:telegram:question:1:1:1",
            true,
        ),
        ("stream:telegram:telegram:question:1", false),
        (owed.as_str(), true),
        ("owner-notice:telegram:telegram:question:1:1", true),
        ("tool:send_message:1", true),
        ("check-in", true),
    ] {
        let p: OutboundParams = serde_json::from_value(serde_json::json!({
            "agent": "a", "nonce": "n", "seq": 1, "idempotency_key": key,
            "transport": "telegram", "conversation_id": "1", "kind": "message", "text": "Hi"
        }))
        .unwrap();
        assert_eq!(p.waits_for_resume(), waits, "{key}");
    }
}

/// Holds every reply while paused, as a sense from before replies passed a pause does.
struct HoldsWhilePaused {
    paused: AtomicBool,
    /// Runs at each refusal, given how many there have been.
    refusing: Box<dyn Fn(usize) + Send + Sync>,
    refused: Mutex<usize>,
    sent: Mutex<Vec<String>>,
}

impl SenseHandler for HoldsWhilePaused {
    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        if self.paused.load(Ordering::SeqCst) {
            let mut refused = self.refused.lock().unwrap();
            *refused += 1;
            (self.refusing)(*refused);
            return Err(RpcError::new(code::RETRYABLE, "sense is paused"));
        }
        self.sent.lock().unwrap().push(p.text);
        Ok(DeliveryReceipt {
            external_message_id: "ext-1".into(),
            delivered_at: 1,
            other_message_ids: vec![],
        })
    }
}

/// A resume lets a held reply go, and the daemon freezes. The pause that follows is saved beside
/// the database, where no sense hears of it.
#[test]
fn a_pause_saved_beside_the_database_holds_a_reply_the_sense_was_told_to_let_go() {
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Text(ANSWER.into())), |c| {
        c.outbound_retry_ms = vec![0, 0, 0];
    });
    rig.store.set_flag("paused", true, 100).unwrap();
    let (host, store, bundle) = (
        rig.host.clone(),
        rig.store.clone(),
        rig.dir.path().to_path_buf(),
    );
    let resume = move |at_ms| {
        store.set_flag("paused", false, at_ms).unwrap();
        host.notify_pause(false);
    };
    let sense = Arc::new(HoldsWhilePaused {
        paused: AtomicBool::new(false),
        refusing: Box::new(move |refused| {
            if refused == 1 {
                resume(200);
                ouro_arc::save_pause_beside_db(&bundle, true, 300).unwrap();
            } else {
                resume(400);
            }
        }),
        refused: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    });
    let client = connect_as(&rig, "chat", sense.clone());
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    assert!(rig.host.wait_idle(T));

    assert_eq!(
        *sense.refused.lock().unwrap(),
        2,
        "the later pause held it too"
    );
    assert_eq!(
        *sense.sent.lock().unwrap(),
        [ANSWER],
        "sent once, after the resume"
    );
    client.shutdown();
}

/// A pause or resume that reached no sense, such as one saved while the daemon was frozen, reaches
/// it with its next heartbeat: with nothing being sent, nothing else would tell it.
#[test]
fn a_sense_hears_of_a_pause_or_resume_it_missed_at_its_next_heartbeat() {
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Text(ANSWER.into())), |c| {
        c.limits.heartbeat_interval_ms = 250;
    });
    let (client, sense) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    let told = || sense.paused.lock().unwrap().clone();
    ouro_arc::save_pause_beside_db(rig.dir.path(), true, 100).unwrap();
    wait_for("told of the pause", || told() == [true]);
    ouro_arc::save_pause_beside_db(rig.dir.path(), false, 200).unwrap();
    wait_for("told of the resume", || told() == [true, false]);

    let send = || rig.host.send_proactive("chat", "conv-42", "ping", "pro-1");
    send().unwrap();
    assert_eq!(sense.texts(), ["ping"]);
    assert_eq!(told(), [true, false], "told once each");
    client.shutdown();
}

/// A reply given up on during a pause goes out after a resume that only a heartbeat notices.
#[test]
fn a_resume_noticed_at_a_heartbeat_lets_a_held_reply_go() {
    let rig = rig_with(FnRunner::new(|_, _| TurnReply::Text(ANSWER.into())), |c| {
        c.outbound_retry_ms = vec![];
        c.limits.heartbeat_interval_ms = 250;
    });
    rig.store.set_flag("paused", true, 100).unwrap();
    let sense = Arc::new(HoldsWhilePaused {
        paused: AtomicBool::new(false),
        refusing: Box::new(|_| {}),
        refused: Mutex::new(0),
        sent: Mutex::new(Vec::new()),
    });
    let client = connect_as(&rig, "chat", sense.clone());
    client.send_inbound(&dm("t1", "tell me")).unwrap();
    wait_for("the pause held it", || *sense.refused.lock().unwrap() == 1);
    assert!(rig.host.wait_idle(T));
    assert!(sense.sent.lock().unwrap().is_empty());

    ouro_arc::save_pause_beside_db(rig.dir.path(), false, 200).unwrap();
    wait_for("the reply went out", || {
        *sense.sent.lock().unwrap() == [ANSWER]
    });
    client.shutdown();
}

/// Says hello in alice's chat `conv` until the agent's turn there reads `words`, and returns that
/// turn. The note is left just after the send settles, so the first hello can come before it.
fn hears(
    rig: &Rig,
    client: &SenseClient,
    turns: &Mutex<Vec<String>>,
    conv: &str,
    words: &str,
) -> String {
    let heard = Mutex::new((0, String::new()));
    wait_for(&format!("a turn in {conv} reads {words:?}"), || {
        let (n, turn) = &mut *heard.lock().unwrap();
        *n += 1;
        let key = format!("hello-{conv}-{n}");
        let hello = inbound("chat-dm", conv, "alice-ext", &key, "hello");
        client.send_inbound(&hello).unwrap();
        assert!(rig.host.wait_idle(T));
        *turn = turns.lock().unwrap().last().unwrap().clone();
        turn.contains(words)
    });
    heard.into_inner().unwrap().1
}

type HangUp = Arc<dyn Fn() + Send + Sync>;

/// A chat sense whose connection drops in the middle of the first message it is given.
fn cut_off_once(rig: &Rig) -> (SenseClient, Arc<Scripted>) {
    let hang_up: Arc<Mutex<Vec<HangUp>>> = Arc::default();
    let (dialed, host) = (hang_up.clone(), rig.host.clone());
    let sense = Scripted::new(move |p, n| {
        if p.kind == OutboundKind::Message && n == 1 {
            let first = dialed.lock().unwrap()[0].clone();
            first();
            // An answer before the host notices would still reach it.
            wait_for("the connection to end", || {
                !host.is_connected("chat") || dialed.lock().unwrap().len() > 1
            });
        }
        Ok(())
    });
    let host = rig.host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        hang_up.lock().unwrap().push(host_end.closer.clone());
        let host = host.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let client = SenseClient::start(
        ClientConfig::new("chat", "tok-chat", Capabilities::default()),
        Arc::new(connector),
        sense.clone(),
        Arc::new(ouro_core::telemetry::MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    wait_for("the host to have the sense", || {
        rig.host.is_connected("chat")
    });
    (client, sense)
}

fn message_keys(sense: &Scripted) -> Vec<String> {
    let seen = sense.seen.lock().unwrap();
    let messages = seen.iter().filter(|p| p.kind == OutboundKind::Message);
    messages.map(|p| p.idempotency_key.clone()).collect()
}

#[test]
fn a_send_cut_off_by_its_sense_is_finished_and_the_agent_hears_how_it_ended() {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let rig = rig_with(streaming_runner(turns.clone()), |c| {
        c.senses[0].remembers_sends = true;
    });
    let (client, sense) = cut_off_once(&rig);
    let key = "tool:send_message:chat-dm:home:1:d";
    let told = rig.host.send_proactive("chat", "c1", ANSWER, key);
    let told = told.unwrap_err();
    assert!(told.contains("Don't send it again"), "{told}");

    wait_for("the sense was asked again", || {
        let sent = rig.store.get_side_effect(key).unwrap().unwrap();
        sent.status == SideEffectStatus::Receipt
    });
    assert_eq!(message_keys(&sense), [key, key]);
    let there = hears(&rig, &client, &turns, "c1", "All of it arrived");
    assert!(there.contains("you sent here"), "{there}");
    let from = hears(&rig, &client, &turns, "home", "All of it arrived");
    assert!(from.contains("you sent to chat-dm:c1"), "{from}");
    client.shutdown();
}

/// Such as an email: once its sense has restarted, asking again would send it twice.
#[test]
fn a_send_cut_off_by_a_sense_that_forgets_what_it_sent_is_not_asked_for_again() {
    let (rig, _) = rig_and_turns();
    let (client, sense) = cut_off_once(&rig);
    let key = "tool:send_message:chat-dm:home:1:d";
    let told = rig.host.send_proactive("chat", "c1", ANSWER, key);
    let told = told.unwrap_err();
    assert!(told.contains("delivery unconfirmed"), "{told}");
    let sent = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Unknown);
    assert_eq!(message_keys(&sense), [key]);
    client.shutdown();
}

/// Answers every message with one receipt.
struct Answers(DeliveryReceipt);

impl SenseHandler for Answers {
    fn outbound(&self, _: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Ok(self.0.clone())
    }
}

#[test]
fn a_send_finished_after_a_restart_is_not_called_arrived_beyond_what_its_receipt_says() {
    for (id, delivered_at, says) in [
        ("a2a-text-only:1", 1, "its files were not sent"),
        ("m1", DELIVERY_UNCONFIRMED, "nobody has said it arrived"),
    ] {
        let (rig, turns) = rig_and_turns();
        let key = "tool:send_message:chat-dm:c1:1:d";
        stuck_on(&rig, "chat-dm", key, now_ms());
        let receipt = DeliveryReceipt {
            external_message_id: id.into(),
            delivered_at,
            other_message_ids: vec![],
        };
        let client = connect_as(&rig, "chat", Arc::new(Answers(receipt)));
        let read = hears(&rig, &client, &turns, "c1", says);
        assert!(!read.contains("All of it arrived"), "{read}");
        client.shutdown();
    }
}

/// The host restarts in the middle of one, and the sense knows how far it got.
#[test]
fn a_send_cut_off_by_a_host_restart_tells_the_agent_what_did_not_arrive() {
    let (rig, turns) = rig_and_turns();
    // Sent from a thread, whose turns read the notes of the chat it is in.
    let key = "tool:send_message:chat-dm:home#t9:1:d";
    stuck_on(&rig, "chat-dm", key, now_ms());
    let sense = Scripted::new(|p, _| {
        if p.kind != OutboundKind::Message {
            return Ok(());
        }
        let mut e = RpcError::new(code::TERMINAL, "notes.pdf arrived; map.png did not.");
        e.data = Some(serde_json::json!({"partial": true}));
        Err(e)
    });
    let client = connect_scripted(&rig, sense);
    for conv in ["c1", "home"] {
        let read = hears(
            &rig,
            &client,
            &turns,
            conv,
            "notes.pdf arrived; map.png did not",
        );
        assert!(read.contains("send only what didn't arrive"), "{read}");
    }
    let sent = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Unknown);
    client.shutdown();
}

#[test]
fn a_cut_off_send_waits_while_its_sense_alone_is_paused() {
    let (rig, turns) = rig_and_turns();
    rig.store.set_flag("paused:chat", true, 1).unwrap();
    let key = "tool:send_message:chat-dm:home:1:d";
    stuck_on(&rig, "chat-dm", key, now_ms() - 300_000);
    let sense = Scripted::new(|_, _| Ok(()));
    let client = connect_scripted(&rig, sense.clone());
    assert!(rig.host.wait_idle(T));
    rig.host.sweep_stuck_outbound();
    assert!(message_keys(&sense).is_empty());

    rig.store.set_flag("paused:chat", false, 2).unwrap();
    wait_for("it to go out", || {
        rig.host.sweep_stuck_outbound();
        message_keys(&sense) == [key]
    });
    hears(&rig, &client, &turns, "home", "All of it arrived");
    client.shutdown();
}

#[test]
fn a_cut_off_send_whose_sense_never_comes_back_is_told_of_where_it_was_sent_from() {
    let (rig, turns) = rig_and_turns();
    let key = "tool:send_message:chat-dm:home:1:d";
    stuck_on(&rig, "gone", key, now_ms() - 3_600_000);
    let client = connect_scripted(&rig, Scripted::new(|_, _| Ok(())));
    assert!(rig.host.wait_idle(T));
    rig.host.sweep_stuck_outbound();
    let read = hears(&rig, &client, &turns, "home", "may not have fully arrived");
    assert!(read.contains("you sent to gone:c1"), "{read}");
    let sent = rig.store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(sent.status, SideEffectStatus::Unknown);
    client.shutdown();
}

#[test]
fn a_send_still_going_is_left_alone_when_another_sense_connects() {
    let turns = Arc::new(Mutex::new(Vec::new()));
    let rig = Arc::new(rig_with(streaming_runner(turns.clone()), |c| {
        c.senses[0].idempotent_outbound = false;
    }));
    let other: Arc<Mutex<Option<SenseClient>>> = Arc::default();
    let (within, connected) = (Arc::downgrade(&rig), other.clone());
    let sense = Scripted::new(move |p, n| {
        if p.kind == OutboundKind::Message && n == 1 {
            let rig = within.upgrade().unwrap();
            let voice = connect_as(&rig, "voice", Scripted::new(|_, _| Ok(())));
            assert!(rig.host.wait_idle(T));
            *connected.lock().unwrap() = Some(voice);
        }
        Ok(())
    });
    let client = connect_scripted(&rig, sense);
    let key = "tool:send_message:chat-dm:home:1:d";
    assert_eq!(
        rig.host.send_proactive("chat", "c1", ANSWER, key),
        Ok("ext-1".into())
    );
    client.send_inbound(&dm("t1", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    let heard = turns.lock().unwrap().join("\n");
    assert!(!heard.contains("may not have fully arrived"), "{heard}");
    client.shutdown();
    other.lock().unwrap().take().unwrap().shutdown();
}

/// iMessage is the only sense that comes back, and nothing else has the host look again.
#[test]
fn a_cut_off_send_is_given_up_when_only_imessage_comes_back() {
    use ouro_core::exec::Trust;
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    let rig = rig_with(streaming_runner(Arc::default()), |c| {
        c.outage_replay.tick = Some(std::time::Duration::from_millis(20));
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Friend,
        }];
        let imessage = SenseBinding::new("imessage", "tok-imessage", transports, true);
        c.senses.push(imessage);
    });
    let key = "tool:send_message:chat-dm:home:1:d";
    stuck_on(&rig, "chat-dm", key, now_ms() - 3_600_000);
    let client = connect_as(&rig, "imessage", Scripted::new(|_, _| Ok(())));
    wait_for("it to be given up", || {
        let sent = rig.store.get_side_effect(key).unwrap().unwrap();
        sent.status == SideEffectStatus::Unknown
    });
    client.shutdown();
}
