//! An answer the sense cannot deliver (the Bot Framework's `-32010` "connector unreachable:
//! Network Error", mid-stream or on the final) lands whole exactly once, or the agent hears of
//! it on its next turn, and no journal row stays `attempted`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use ouro_arc::{SideEffectAttempt, SideEffectStatus, TurnStatus};
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

fn connect_as(rig: &Rig, sense: &str, handler: Arc<Scripted>) -> SenseClient {
    let h = rig.host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let h = h.clone();
        std::thread::spawn(move || h.serve_connection(host_end));
        Ok(plugin_end)
    };
    let caps = Capabilities {
        streaming_edits: sense == "chat",
        ..Capabilities::default()
    };
    let mut cfg = ClientConfig::new(sense, &format!("tok-{sense}"), caps);
    cfg.request_timeout = Duration::from_secs(3);
    let client = SenseClient::start(
        cfg,
        Arc::new(connector),
        handler,
        Arc::new(ouro_core::telemetry::MemorySink::default()),
    );
    assert!(client.wait_connected(T));
    client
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
    assert!(next.contains("> tell me"), "{next}");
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
        brief.contains("(you replied, but it may not have arrived; if it still matters, say it again):\n  > is it safe?"),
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
fn stuck_answer(rig: &Rig, key: &str, at_ms: u64) {
    stuck_on(rig, "chat-dm", key, at_ms);
}

fn stuck_on(rig: &Rig, transport: &str, key: &str, at_ms: u64) {
    stuck_sending(rig, transport, key, at_ms, true);
}

fn stuck_sending(rig: &Rig, transport: &str, key: &str, at_ms: u64, supports_idempotency: bool) {
    use sha2::{Digest, Sha256};
    let payload = serde_json::to_value(OutboundParams {
        in_reply_to: None,
        meta: HostMeta {
            nonce: "n".into(),
            seq: 1,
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
    })
    .unwrap();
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
