//! A Teams message that reaches two machines of the agent, when the other machine answered it
//! first. What is told here is told with a stand-in for the other machine's notes; `copies::repeats`
//! in `ouro-daemon` has two whole agents. Each case runs without the other machine's answer first:
//! if that fails, the test is at fault and not the host.

use crate::common::*;
use ouro_core::exec::{CancelToken, Clock, ManualClock, SystemClock, Trust};
use ouro_sense_host::host::{Copies, Say};
use ouro_sense_host::runner::{
    ApprovalDecision, ApprovalPrompt, TurnReply, TurnRequest, TurnRunner,
};
use ouro_sense_sdk::{
    Capabilities, ContentBlock, Decision, InboundParams, RpcError, SenseClient, code,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Alice's Teams message, with where her chat is reached.
fn teams(key: &str, text: &str) -> InboundParams {
    let mut message = inbound("chat-dm", "c1", "alice-ext", key, text);
    message.transport_meta = json!({"route": {}});
    message
}

/// The agent on another machine, whose notes say that it answered once `answers` is set.
#[derive(Default)]
struct Other {
    answers: AtomicBool,
    /// The only message it answered. `None` when it answered each.
    only: Option<&'static str>,
}

impl Copies for Other {
    fn alone(&self) -> bool {
        false
    }
    fn done(&self, key: &str) -> bool {
        self.answers.load(Ordering::SeqCst) && self.only.is_none_or(|only| key.ends_with(only))
    }
    fn given(&self, key: &str) -> Say {
        if self.done(key) { Say::Done } else { Say::Act }
    }
    fn say(&self, key: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        self.given(key)
    }
    fn still_mine(&self, key: &str, _: bool) -> Say {
        self.given(key)
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

/// Asks to run `build`, then `deploy`, then says it did.
#[derive(Default)]
struct AsksTwice {
    /// The model can't be reached once a card is answered.
    down: AtomicBool,
}

fn card(id: &str) -> TurnReply {
    TurnReply::NeedsApproval(ApprovalPrompt {
        checkpoint_id: id.into(),
        digest: format!("digest-{id}"),
        summary: format!("Run `{id}`"),
        min_trust: Trust::Friend,
        expires_at_ms: u64::MAX,
    })
}

impl TurnRunner for AsksTwice {
    fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
        if !req.cancel.may_ask() {
            return TurnReply::Silent;
        }
        if req.text.contains("[harness: owed]") || req.text.contains("[approved earlier: ") {
            return TurnReply::Text("It was built.".into());
        }
        card("build")
    }
    fn resume(&self, _: &str, decision: &ApprovalDecision, _: &CancelToken) -> TurnReply {
        if self.down.load(Ordering::SeqCst) {
            return TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "provider unavailable: connection refused".into(),
            };
        }
        match decision.checkpoint_id.as_str() {
            "build" => card("deploy"),
            _ => TurnReply::Text("Deployed.".into()),
        }
    }
}

struct Chat {
    rig: Rig,
    runner: Arc<AsksTwice>,
    other: Arc<Other>,
    client: SenseClient,
    rec: Arc<Recorder>,
}

/// A Teams chat with the first card open.
fn first_card(clock: Arc<dyn Clock>, tries: u32) -> Chat {
    let runner = Arc::new(AsksTwice::default());
    let rig = rig_on(clock, runner.clone(), |c| {
        c.senses[0].sense_id = "teams".into();
        c.max_turn_attempts = tries;
        c.outage_replay.tick = None;
    });
    let other = Arc::new(Other::default());
    rig.host.set_copies(other.clone());
    let (client, rec) = connect(&rig.host, "teams", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client.send_inbound(&teams("k1", "deploy it")).unwrap();
    wait_for("setup: the first card", || rec.texts().len() == 1);
    assert!(rig.host.wait_idle(T));
    Chat {
        rig,
        runner,
        other,
        client,
        rec,
    }
}

/// What came of the first card: the next one, or that it was built.
fn told(rec: &Recorder) -> bool {
    let texts = rec.texts();
    texts
        .iter()
        .any(|text| text == "It was built." || text.contains("deploy"))
}

fn case(answered: bool) -> &'static str {
    match answered {
        false => "setup, with no answer from the other machine",
        true => "once the other machine answered",
    }
}

#[test]
fn a_card_answer_and_a_pause_are_acted_on_though_another_machine_answered_them() {
    for answered in [false, true] {
        let chat = first_card(Arc::new(SystemClock), 3);
        let (rig, rec, case) = (&chat.rig, &chat.rec, case(answered));
        chat.other.answers.store(answered, Ordering::SeqCst);
        chat.client.send_inbound(&teams("k2", "1")).unwrap();
        wait_for(&format!("{case}: the next card"), || rec.texts().len() == 2);
        assert!(rec.texts()[1].contains("deploy"), "{:?}", rec.texts());
        assert!(rig.host.wait_idle(T));
        let mut press = teams("k3", "");
        press.content_blocks = vec![ContentBlock::ApprovalAnswer {
            request_id: "deploy".into(),
            digest: "digest-deploy".into(),
            decision: Decision::Granted,
        }];
        chat.client.send_inbound(&press).unwrap();
        wait_for(&format!("{case}: what came of it"), || {
            rec.texts().len() == 3
        });
        assert_eq!(rec.texts()[2], "Deployed.", "{case}");
        assert!(rig.host.wait_idle(T));
        chat.client.send_inbound(&teams("k4", "/pause")).unwrap();
        wait_for(&format!("{case}: the pause"), || {
            rig.store.flag("paused").unwrap()
        });
        assert!(rig.host.wait_idle(T));
        chat.client.shutdown();
    }
}

#[test]
fn a_next_card_lost_on_the_way_is_sent_again_though_another_machine_answered() {
    for answered in [false, true] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let chat = first_card(clock.clone(), 3);
        let (rig, rec, case) = (&chat.rig, &chat.rec, case(answered));
        chat.other.answers.store(answered, Ordering::SeqCst);
        let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
        *rec.refusal.lock().unwrap() = Some(lost);
        chat.client.send_inbound(&teams("k2", "1")).unwrap();
        wait_for(&format!("{case}: the card that is lost"), || told(rec));
        assert!(rig.host.wait_idle(T));
        *rec.refusal.lock().unwrap() = None;
        let before = rec.texts().len();
        wait_for(&format!("{case}: the card again"), || {
            clock.advance(60_000);
            rig.host.sweep_stuck_outbound();
            rec.texts().len() > before
        });
        let texts = rec.texts();
        assert!(texts[before].contains("deploy"), "{case}: {texts:?}");
        chat.client.shutdown();
    }
}

/// Approves the first card while the model can't be reached.
fn approve_while_down(chat: &Chat) {
    chat.runner.down.store(true, Ordering::SeqCst);
    chat.client.send_inbound(&teams("k2", "1")).unwrap();
    wait_for("setup: the approved turn failed", || {
        let turn = chat.rig.store.turn_attempt("teams:chat-dm:k2").unwrap();
        turn.is_some_and(|turn| turn.last_error.is_some())
    });
    assert!(chat.rig.host.wait_idle(T));
    assert!(!told(&chat.rec), "setup: {:?}", chat.rec.texts());
    chat.runner.down.store(false, Ordering::SeqCst);
}

#[test]
fn an_approved_turn_is_tried_again_though_another_machine_answered_since() {
    for answered in [false, true] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let chat = first_card(clock.clone(), 3);
        approve_while_down(&chat);
        chat.other.answers.store(answered, Ordering::SeqCst);
        clock.advance(60_000);
        chat.rig.host.poll_outage_replays();
        wait_for(&format!("{}: what came of it", case(answered)), || {
            told(&chat.rec)
        });
        assert!(chat.rig.host.wait_idle(T));
        chat.client.shutdown();
    }
}

#[test]
fn what_came_of_an_approval_stays_owed_though_another_machine_answered() {
    for answered in [false, true] {
        let chat = first_card(Arc::new(SystemClock), 1);
        approve_while_down(&chat);
        chat.other.answers.store(answered, Ordering::SeqCst);
        chat.rig.host.replay_owed("teams");
        wait_for(&format!("{}: what came of it", case(answered)), || {
            told(&chat.rec)
        });
        assert!(chat.rig.host.wait_idle(T));
        chat.client.shutdown();
    }
}

/// What Alice gets for three messages in a row, the second of which the other machine answered.
fn three_in_a_row(answered: bool) -> Vec<String> {
    let rig = rig_with(echo_runner(), |c| {
        c.senses[0].sense_id = "teams".into();
        c.settle_ms = 3_000;
    });
    rig.host.set_copies(Arc::new(Other {
        answers: AtomicBool::new(answered),
        only: Some(":b2"),
    }));
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    let (client, rec) = connect(&rig.host, "teams", "tok-chat", caps);
    assert!(client.wait_connected(T));
    client
        .send_inbound(&teams("b1", "When is the van?"))
        .unwrap();
    client.send_inbound(&teams("b2", "And the boxes?")).unwrap();
    client.send_inbound(&teams("b3", "And the keys?")).unwrap();
    assert!(rig.host.wait_idle(T));
    client.shutdown();
    rec.texts()
}

#[test]
fn a_message_another_machine_answered_joins_no_turn_here() {
    let has = |texts: &[String], what: &str| texts.iter().any(|text| text.contains(what));
    let texts = three_in_a_row(false);
    assert!(
        ["van", "boxes", "keys"]
            .iter()
            .all(|what| has(&texts, what)),
        "{}: {texts:?}",
        case(false)
    );
    let texts = three_in_a_row(true);
    assert!(has(&texts, "van") && has(&texts, "keys"), "{texts:?}");
    assert!(!has(&texts, "boxes"), "answered a second time: {texts:?}");
}
