//! One voice per chat: a message another session hands to a chat goes out through the turn
//! running there, once and with no model turn of its own, or is declined so the caller sends it
//! itself. The host can say whether the same text went to a chat lately; it never refuses one.

use crate::common::*;
use ouro_arc::{ArcStore, InboundEvent, SideEffectAttempt, SideEffectStatus, TurnStatus};
use ouro_core::exec::{Clock, ManualClock, SystemClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::config::{SenseBinding, TransportBinding};
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Copies, Host, HostParts, REPEAT_WINDOW_MS, Say};
use ouro_sense_host::relay::{
    BACK_ONCE, HELD_BACK, HELD_END, Handed, IN_DOUBT, IN_DOUBT_AGAIN, LEFT_OUT_AGAIN, MOVED_ON,
    Relayed,
};
use ouro_sense_host::runner::{ApprovalPrompt, TurnReply, TurnRequest, TurnRunner};
use ouro_sense_sdk::{Capabilities, RpcError, canonical_json, code};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const FROM: &str = "a2a:did:key:zPeer";
const LINK: &str = "approve this: https://x/2fa";

fn handed<'a>(text: &'a str, key: &'a str) -> Handed<'a> {
    Handed {
        from: FROM,
        text,
        in_reply_to: None,
        key,
    }
}

fn relay(rig: &Rig, text: &str, key: &str) -> Relayed {
    let handed = handed(text, key);
    rig.host
        .relay("chat", "c1", &handed, Trust::Family)
        .unwrap()
}

fn dm(key: &str, text: &str) -> ouro_sense_sdk::InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

/// A runner that records what each turn read and echoes it.
fn listening() -> (Arc<FnRunner>, Arc<Mutex<Vec<String>>>) {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let h = heard.clone();
    let runner = FnRunner::new(move |req, _| {
        h.lock().unwrap().push(req.text.clone());
        TurnReply::Text(format!("echo: {}", req.text))
    });
    (runner, heard)
}

/// Alice has written in `c1`, and her turn is answered.
fn chat_with_alice(rig: &Rig) -> (ouro_sense_sdk::SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    client.send_inbound(&dm("k1", "hi")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        rig.host.idle_counts(),
        (0, 0),
        "every hand-off let go of its slot"
    );
    (client, rec)
}

#[test]
fn a_hand_off_to_a_quiet_chat_is_declined_and_leaves_nothing_behind() {
    let (runner, heard) = listening();
    let rig = rig_with(runner, |_| {});
    let (client, rec) = chat_with_alice(&rig);

    let relayed = relay(&rig, "here's the sign-in link", "h1");
    // No turn is running to say it, so the caller sends it itself: nothing is journaled as
    // the person's words and no turn starts whose failure would swallow it.
    assert_eq!(relayed, Relayed::NoRunningTurn);
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        rig.host.idle_counts(),
        (0, 0),
        "every hand-off let go of its slot"
    );
    assert_eq!(*heard.lock().unwrap(), vec!["hi".to_string()]);
    assert_eq!(rec.texts(), vec!["echo: hi".to_string()]);
    assert!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:h1")
            .unwrap()
            .is_none()
    );
    client.shutdown();
}

#[test]
fn an_already_still_turn_without_a_waiting_person_declines_the_handoff() {
    let (arrived, running) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    let runner = FnRunner::new(move |req, _| {
        if req.text == "is it done?" {
            arrived.send(req.cancel.clone()).unwrap();
            released.lock().unwrap().recv_timeout(T + T).unwrap();
            let read = req.cancel.take_steering().join("\n");
            assert!(
                read.contains(LINK) && read.contains("sent to this chat"),
                "{read}"
            );
            TurnReply::Silent
        } else {
            TurnReply::Text(format!("echo: {}", req.text))
        }
    });
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = chat_with_alice(&rig);
    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    let token = running.recv_timeout(T).unwrap();
    assert_eq!(relay(&rig, LINK, "below"), Relayed::Handed);
    std::thread::sleep(Duration::from_secs(31));
    assert!(token.still() >= Duration::from_secs(30));
    let item = handed(LINK, "after");
    assert_eq!(
        rig.host.relay("chat", "c1", &item, Trust::Family),
        Ok(Relayed::NoRunningTurn)
    );
    runner.send_handed(&rig.host, "chat", "c1", &item).unwrap();
    release.send(()).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["echo: hi", LINK]);
    client.shutdown();
}

/// Holds a turn mid-run until the test lets it finish.
#[derive(Default)]
struct Hold {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Hold {
    fn arrive_and_wait(&self) {
        let mut s = self.state.lock().unwrap();
        s.0 = true;
        self.cv.notify_all();
        let (_s, wait) = self.cv.wait_timeout_while(s, PARKED, |s| !s.1).unwrap();
        assert!(!wait.timed_out(), "the turn was never let go");
    }
    fn wait_arrived(&self) {
        let s = self.state.lock().unwrap();
        let (_s, wait) = self.cv.wait_timeout_while(s, T, |s| !s.0).unwrap();
        assert!(!wait.timed_out(), "the turn never started");
    }
    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

/// What a turn that read a hand-off does next.
type Then = Box<dyn Fn(&Rig, &[String]) -> TurnReply + Send + Sync>;

/// Alice's chat, with a turn that waits to be let go, reads what it was handed by then if
/// `reads`, and ends with `then`. `texts` are what every turn was asked, so a test can show no
/// other turn ran.
struct Chat {
    rig: Arc<Rig>,
    client: ouro_sense_sdk::SenseClient,
    rec: Arc<Recorder>,
    hold: Arc<Hold>,
    asked: Arc<Mutex<Vec<String>>>,
    runner: Arc<FnRunner>,
    /// She wrote again while the turn waited.
    wrote: Arc<AtomicBool>,
}

/// The turn writes `text` to Alice with `send_message`.
fn writes(rig: &Rig, text: &str) {
    (rig.host
        .send_proactive_with_receipt("chat", "c1", None, text, &[], text))
    .unwrap();
    rig.host.turn_wrote("chat-dm:c1");
}

impl Chat {
    fn running(reads: bool, then: Then) -> Self {
        Self::on(Arc::new(SystemClock), reads, then)
    }

    fn on(clock: Arc<dyn Clock>, reads: bool, then: Then) -> Self {
        let hold = Arc::new(Hold::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::new(std::sync::OnceLock::<std::sync::Weak<Rig>>::new());
        let wrote = Arc::new(AtomicBool::new(false));
        let (h, a, r) = (hold.clone(), asked.clone(), seen.clone());
        let c = wrote.clone();
        let run = move |req: &TurnRequest, _: &mut dyn FnMut(&str)| {
            // Told what a refused turn had sent, it finds nothing left open.
            if req.text.contains("refused your turn on") {
                return TurnReply::Rested;
            }
            a.lock().unwrap().push(req.text.clone());
            if req.text.starts_with("[harness: owed]") {
                return then(&r.get().unwrap().upgrade().unwrap(), &[]);
            }
            if req.text != "is it done?" {
                return TurnReply::Text(format!("echo: {}", req.text));
            }
            h.arrive_and_wait();
            // What she writes meanwhile does steer the turn, as it should.
            let wrote = c.load(Ordering::Relaxed);
            let skips = req.cancel.has_steering();
            assert!(wrote || !skips, "a hand-off skips no tool call");
            let read = if reads {
                req.cancel.take_steering()
            } else {
                Vec::new()
            };
            then(&r.get().unwrap().upgrade().unwrap(), &read)
        };
        let runner = FnRunner::new(run);
        let rig = Arc::new(rig_on(clock, runner.clone(), |c| {
            c.senses[0].remembers_sends = true;
        }));
        assert!(seen.set(Arc::downgrade(&rig)).is_ok());
        let (client, rec) = chat_with_alice(&rig);
        client.send_inbound(&dm("k2", "is it done?")).unwrap();
        hold.wait_arrived();
        Self {
            rig,
            client,
            rec,
            hold,
            asked,
            runner,
            wrote,
        }
    }

    /// The chat after the host restarts, its turns answered by `run`. `asked` has only the turns
    /// since, the first of them the restart's own, about the message still unanswered.
    fn restarted(self, run: impl Fn(&str) -> TurnReply + Send + Sync + 'static) -> Self {
        self.client.shutdown();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let runner = FnRunner::new(move |req: &TurnRequest, _: &mut dyn FnMut(&str)| {
            a.lock().unwrap().push(req.text.clone());
            run(&req.text)
        });
        let rig = Arc::try_unwrap(self.rig).ok().expect("nothing holds it");
        let rig = Arc::new(reopen(rig, runner.clone()));
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        assert!(rig.host.wait_idle(T));
        Self {
            rig,
            client,
            rec,
            hold: self.hold,
            asked,
            runner,
            wrote: self.wrote,
        }
    }

    /// Lets the turn end; returns what the chat got after "echo: hi", having checked that no
    /// model turn ran but the person's own.
    fn end(self) -> Vec<String> {
        self.hold.release();
        assert!(self.rig.host.wait_idle(T));
        assert_eq!(self.rig.host.idle_counts(), (0, 0), "a slot was kept");
        assert_eq!(*self.asked.lock().unwrap(), ["hi", "is it done?"]);
        self.client.shutdown();
        self.rec.texts().split_off(1)
    }
}

#[test]
fn a_hand_off_joins_the_running_turn_and_goes_out_in_its_one_reply() {
    let chat = Chat::running(
        true,
        Box::new(|_, read| TurnReply::Text(format!("covering: {}", read.join(" | ")))),
    );
    assert_eq!(relay(&chat.rig, LINK, "h2"), Relayed::Handed);
    // Handing the same item over again does nothing new.
    assert_eq!(relay(&chat.rig, LINK, "h2"), Relayed::AlreadyHanded);
    let rig = chat.rig.clone();
    let words = handed(LINK, "h2").framed();
    assert_eq!(chat.end(), [format!("covering: {words}")]);
    let settled = rig.store.turn_attempt("chat:chat-dm:relay:h2").unwrap();
    assert_eq!(settled.map(|t| t.status), Some(TurnStatus::Completed));
    // Nor does it once the turn is over.
    assert_eq!(relay(&rig, LINK, "h2"), Relayed::AlreadyHanded);
}

#[test]
fn a_hand_off_the_turn_ends_without_saying_is_sent_once_as_written() {
    let ask = || {
        TurnReply::NeedsApproval(ApprovalPrompt {
            checkpoint_id: "cp".into(),
            digest: "d".into(),
            summary: "Run `deploy`".into(),
            min_trust: Trust::Friend,
            expires_at_ms: u64::MAX,
        })
    };
    let cases: [(&str, bool, Then); 4] = [
        // It came after the turn's last step.
        (
            "late",
            false,
            Box::new(|_, _| TurnReply::Text("done".into())),
        ),
        ("rested", true, Box::new(|_, _| TurnReply::Silent)),
        // It wrote with `send_message` before it read the hand-off, and nothing after.
        ("wrote before", true, Box::new(|_, _| TurnReply::Sent)),
        ("asks", true, Box::new(move |_, _| ask())),
    ];
    for (case, reads, then) in cases {
        let chat = Chat::running(reads, then);
        assert_eq!(relay(&chat.rig, LINK, "h3"), Relayed::Handed, "{case}");
        let rig = chat.rig.clone();
        let sent = chat.end();
        assert_eq!(sent.last().map(String::as_str), Some(LINK), "{case}");
        let times = sent.iter().filter(|t| t.contains(LINK)).count();
        assert_eq!(times, 1, "{case}: {sent:?}");
        assert_eq!(relay(&rig, LINK, "h3"), Relayed::AlreadyHanded, "{case}");
    }
}

#[test]
fn an_accepted_hand_off_is_delivered_after_the_runner_stops_taking_new_turns() {
    use ouro_core::CancelToken;
    use ouro_sense_host::runner::{ApprovalDecision, TurnRunner};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Finishing {
        stopping: AtomicBool,
        hold: Hold,
        asked: Mutex<Vec<String>>,
    }

    impl TurnRunner for Finishing {
        fn wait_ready(&self) -> bool {
            !self.stopping.load(Ordering::SeqCst)
        }

        fn run(&self, req: &TurnRequest, _: &mut dyn FnMut(&str)) -> TurnReply {
            self.asked.lock().unwrap().push(req.text.clone());
            if req.text == "is it done?" {
                self.hold.arrive_and_wait();
                TurnReply::Text("done".into())
            } else {
                TurnReply::Text(format!("echo: {}", req.text))
            }
        }

        fn resume(&self, _: &str, _: &ApprovalDecision, _: &CancelToken) -> TurnReply {
            TurnReply::Silent
        }
    }

    let runner = Arc::new(Finishing {
        stopping: AtomicBool::new(false),
        hold: Hold::default(),
        asked: Mutex::new(Vec::new()),
    });
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = chat_with_alice(&rig);
    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    runner.hold.wait_arrived();
    assert_eq!(relay(&rig, LINK, "before-stop"), Relayed::Handed);
    runner.stopping.store(true, Ordering::SeqCst);
    runner.hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["echo: hi", "done", LINK]);
    assert_eq!(*runner.asked.lock().unwrap(), ["hi", "is it done?"]);
    assert_eq!(relay(&rig, LINK, "before-stop"), Relayed::AlreadyHanded);
    client.shutdown();
}

#[test]
fn a_refusal_after_a_completed_hand_off_neither_reopens_nor_resends_it() {
    let chat = Chat::running(
        true,
        Box::new(|rig, read| {
            assert_eq!(read.len(), 1);
            writes(rig, LINK);
            TurnReply::Refused {
                reason: "safety".into(),
                already_sent: true,
            }
        }),
    );
    assert_eq!(relay(&chat.rig, LINK, "sent"), Relayed::Handed);
    let rig = chat.rig.clone();
    assert_eq!(chat.end(), [LINK]);
    assert!(rig.store.turn_refused("chat:chat-dm:k2").unwrap());
    let handed = rig
        .store
        .turn_attempt("chat:chat-dm:relay:sent")
        .unwrap()
        .unwrap();
    assert_eq!(handed.status, ouro_arc::TurnStatus::Completed);
    assert!(handed.last_error.is_none());
    // The turn that read what they got weighed what is still owed, so no task asks for that too.
    assert!(rig.store.list_scheduled_tasks().unwrap().is_empty());
}

#[test]
fn a_hand_off_said_with_send_message_is_not_sent_again() {
    let chat = Chat::running(
        true,
        Box::new(|rig, read| {
            assert_eq!(read.len(), 1);
            writes(rig, &format!("It works. {LINK}"));
            // This one comes after the turn's last word.
            assert_eq!(relay(rig, "and one more", "h5"), Relayed::Handed);
            TurnReply::Sent
        }),
    );
    assert_eq!(relay(&chat.rig, LINK, "h4"), Relayed::Handed);
    let runner = chat.runner.clone();
    assert_eq!(chat.end(), [&format!("It works. {LINK}"), "and one more"]);
    assert!(runner.left_out.lock().unwrap().is_empty());
}

/// It is handed over as the turn ends: once the reply is written, while that is being delivered,
/// or just after. The turn never read it, so it goes out as written, once, and nobody is woken.
#[test]
fn a_hand_off_as_the_turn_ends_reaches_the_person_once() {
    let send = |rig: &Rig| {
        if relay(rig, LINK, "h8") == Relayed::NoRunningTurn {
            // What the caller does then.
            (rig.host.send_proactive("chat", "c1", LINK, "h8")).unwrap();
        }
    };
    for when in ["written", "being delivered", "delivered"] {
        let then: Then = match when {
            "written" => Box::new(|rig, _| {
                assert_eq!(relay(rig, LINK, "h8"), Relayed::Handed);
                TurnReply::Text("not yet".into())
            }),
            _ => Box::new(|_, _| TurnReply::Text("not yet".into())),
        };
        let chat = Chat::running(true, then);
        let (rig, runner) = (chat.rig.clone(), chat.runner.clone());
        match when {
            "being delivered" => {
                let rig = rig.clone();
                *chat.rec.during.lock().unwrap() = Some(Box::new(move || {
                    assert_eq!(relay(&rig, LINK, "h8"), Relayed::Handed);
                }));
            }
            "delivered" => {
                chat.hold.release();
                wait_for("the reply", || chat.rec.texts().len() == 2);
                send(&rig);
            }
            _ => {}
        }
        assert_eq!(chat.end(), ["not yet", LINK], "{when}");
        let woken = runner.left_out.lock().unwrap();
        assert!(woken.is_empty(), "{when}: {woken:?}");
    }
}

/// The turn read it and wrote something else. It may have had a reason, or have said it in its
/// own words, so nothing more goes out and the agent is woken, once, with what the person got.
#[test]
fn a_hand_off_the_turn_leaves_out_wakes_the_agent() {
    let cases: [(&str, Then); 2] = [
        ("reply", Box::new(|_, _| TurnReply::Text("not yet".into()))),
        (
            "send_message",
            Box::new(|rig, _| {
                writes(rig, "not yet");
                TurnReply::Sent
            }),
        ),
    ];
    for (case, then) in cases {
        let chat = Chat::running(true, then);
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed, "{case}");
        let (rig, runner) = (chat.rig.clone(), chat.runner.clone());
        let sent = chat.end();
        assert!(!sent.iter().any(|t| t.contains(LINK)), "{case}: {sent:?}");
        let woken = runner.left_out.lock().unwrap().clone();
        assert_eq!(woken.len(), 1, "{case}: {woken:?}");
        assert_eq!(woken[0].0, LINK, "{case}");
        assert_eq!(woken[0].1[0], "not yet", "{case}");
        let settled = rig.store.turn_attempt("chat:chat-dm:relay:h7").unwrap();
        let settled = settled.map(|t| t.status);
        assert_eq!(settled, Some(TurnStatus::Completed), "{case}");
        assert_eq!(relay(&rig, LINK, "h7"), Relayed::AlreadyHanded, "{case}");
    }
}

fn pending(chat: &Chat) -> bool {
    let line = chat.rig.store.turn_attempt("chat:chat-dm:relay:h7");
    line.unwrap().unwrap().status != TurnStatus::Completed
}

fn awaiting_retry(chat: &Chat) {
    chat.hold.release();
    assert!(chat.rig.host.wait_idle(T));
    assert!(
        pending(chat),
        "it was settled before anyone knew how that ended"
    );
    assert!(chat.runner.left_out.lock().unwrap().is_empty());
    *chat.rec.refusal.lock().unwrap() = None;
}

/// Alice's chat after its turn read a line, on a clock each look moves on by `minutes` until the
/// line is settled. Returns what she got and what the agent was woken with.
fn settled(chat: Chat, clock: &ManualClock, minutes: u64) -> (Vec<String>, Vec<LeftOut>) {
    awaiting_retry(&chat);
    let host = &chat.rig.host;
    wait_for("the line to be settled", || {
        clock.advance(minutes * 60_000);
        host.sweep_stuck_outbound();
        host.poll_outage_replays();
        assert!(host.wait_idle(T));
        !pending(&chat)
    });
    chat.client.shutdown();
    let woken = chat.runner.left_out.lock().unwrap().clone();
    (chat.rec.texts().split_off(1), woken)
}

/// The turn reads the line, writes something else and loses its model. Its steps still ask it to
/// say the line, so the line stays with it until it has been tried again, or given up.
#[test]
fn a_hand_off_stays_with_a_turn_that_is_tried_again() {
    let with_it = format!("There's a table at 8. {LINK}");
    let cases = [
        (Some(&with_it[..]), None),
        (
            Some("There's a table at 8."),
            Some(vec!["not yet", "There's a table at 8."]),
        ),
        (None, Some(vec!["not yet"])),
    ];
    for (retry, woken_with) in cases {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let again = retry.map(String::from);
        let tried = Mutex::new(false);
        let then: Then = Box::new(move |rig, _| {
            let first = !std::mem::replace(&mut *tried.lock().unwrap(), true);
            if first {
                writes(rig, "not yet");
            }
            match &again {
                Some(text) if !first => TurnReply::Text(text.clone()),
                _ => TurnReply::Failed {
                    retryable: true,
                    outage: true,
                    detail: "provider unreachable".into(),
                },
            }
        });
        let chat = Chat::on(clock.clone(), true, then);
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
        let (got, woken) = settled(chat, &clock, 1);
        let held = got.iter().filter(|text| text.contains(LINK)).count();
        assert_eq!(
            held,
            usize::from(woken_with.is_none()),
            "{retry:?}: {got:?}"
        );
        assert_eq!(woken.len(), usize::from(woken_with.is_some()), "{retry:?}");
        for text in woken_with.unwrap_or_default() {
            assert!(woken[0].1.iter().any(|got| got == text), "{woken:?}");
        }
    }
}

/// Both sweeps have read the failed attempt by the time they ask about another copy's answer.
/// Let the host timer retry first, then return the manual sweep's answer mid-send.
struct OverlappingSweeps {
    timer: Hold,
    manual: Hold,
    answer: Say,
}

impl Copies for OverlappingSweeps {
    fn given(&self, key: &str) -> Say {
        assert_eq!(key, "chat:chat-dm:k2");
        if std::thread::current().name() == Some("ouro-outage-replay") {
            self.timer.arrive_and_wait();
            Say::Act
        } else {
            self.manual.arrive_and_wait();
            self.answer
        }
    }
    fn alone(&self) -> bool {
        true
    }
    fn done(&self, _: &str) -> bool {
        false
    }
    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        Say::Act
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

#[test]
fn a_hand_off_in_a_reply_still_being_sent_waits_for_it() {
    overlapping_sweeps(Say::Act, 0);
}

#[test]
fn a_stale_sweep_cannot_retire_the_retry_of_a_reply_carrying_a_hand_off() {
    overlapping_sweeps(Say::Done, 0);
    // The manual sweep sees the original attempt past its resend window.
    overlapping_sweeps(Say::Act, 10);
}

fn overlapping_sweeps(answer: Say, minutes_later: u64) {
    const KEY: &str = "out:chat:chat-dm:k2:1";
    let reply = format!("It works. {LINK}");
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let then: Then = Box::new(move |_, _| TurnReply::Text(format!("It works. {LINK}")));
    let chat = Chat::on(clock.clone(), true, then);
    let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
    awaiting_retry(&chat);
    let store = &chat.rig.store;
    let send = || store.get_side_effect(KEY).unwrap().unwrap();
    let original = send();
    assert_eq!(original.attempts, 1);
    assert!(original.receipt.is_none());

    let sweeps = Arc::new(OverlappingSweeps {
        timer: Hold::default(),
        manual: Hold::default(),
        answer,
    });
    chat.rig.host.set_copies(sweeps.clone());
    let receipt = Arc::new(Hold::default());
    let held = receipt.clone();
    *chat.rec.during.lock().unwrap() = Some(Box::new(move || held.arrive_and_wait()));
    clock.advance(60_000);
    sweeps.timer.wait_arrived();
    // A tick can poll the hand-off before the retry reaches the sense, deferring it again.
    chat.rig.host.poll_outage_replays();
    assert!(chat.rig.host.wait_idle(T));
    assert!(pending(&chat));
    clock.advance(minutes_later * 60_000);
    let host = chat.rig.host.clone();
    let manual = std::thread::spawn(move || host.sweep_stuck_outbound());
    sweeps.manual.wait_arrived();
    sweeps.timer.release();
    receipt.wait_arrived();
    sweeps.manual.release();
    // The sense reads one request at a time. A third request would wait behind this receipt.
    wait_for("the stale sweep to finish or send again", || {
        manual.is_finished() || send().attempts > 2
    });
    let in_flight = send();
    receipt.release();
    let swept = manual.join().unwrap();
    wait_for("the retry receipt", || send().receipt.is_some());
    wait_for("the hand-off to settle", || {
        clock.advance(60_000);
        chat.rig.host.poll_outage_replays();
        assert!(chat.rig.host.wait_idle(T));
        !pending(&chat)
    });
    assert!(!chat.client.counters().contains_key("reconnects"));
    chat.client.shutdown();
    let got = chat.rec.texts().split_off(1);
    // The one that was lost, and the same send tried again.
    assert_eq!(got, [&reply[..], &reply[..]]);
    assert!(
        chat.rec.outbound.lock().unwrap()[1..]
            .iter()
            .all(|p| p.idempotency_key == KEY)
    );
    assert_eq!(in_flight.attempts, 2);
    assert_eq!(in_flight.status, SideEffectStatus::Attempted);
    assert!(in_flight.receipt.is_none());
    assert_eq!(swept, 0);
    let settled = send();
    assert_eq!(settled.attempts, 2);
    assert_eq!(settled.status, SideEffectStatus::Receipt);
    assert_eq!(settled.receipt.unwrap()["external_message_id"], "ext-1");
    let events = store
        .flight_events(&ouro_arc::day_from_ms(clock.now_ms()))
        .unwrap();
    let receipts = events
        .iter()
        .filter(|e| e["event"] == "side_effect.receipt" && e["idempotency_key"] == KEY);
    assert_eq!(receipts.count(), 1);
    assert!(store.get_side_effect("h7").unwrap().is_none());
    let woken = chat.runner.left_out.lock().unwrap();
    assert!(woken.is_empty(), "{woken:?}");
    assert!(chat.rig.host.take_alerts().is_empty());
}

/// The reply that says it is given up, at once or when it is too old to try again, and nobody
/// writes there again. It may have arrived, so the agent judges and no second copy goes out.
#[test]
fn a_hand_off_in_a_reply_that_was_lost_comes_back_as_unsure() {
    for code in [code::UNCONFIRMED, code::INTERNAL_ERROR] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let first = Mutex::new(true);
        let then: Then = Box::new(move |_, _| {
            // The person's message can be owed again, and that turn leaves it out.
            match std::mem::replace(&mut *first.lock().unwrap(), false) {
                true => TurnReply::Text(format!("It works. {LINK}")),
                false => TurnReply::Text("Did that reach you?".into()),
            }
        });
        let chat = Chat::on(clock.clone(), true, then);
        *chat.rec.refusal.lock().unwrap() = Some(RpcError::new(code, "the line dropped"));
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
        let (got, woken) = if code == code::UNCONFIRMED {
            let runner = chat.runner.clone();
            let got = chat.end();
            let woken = runner.left_out.lock().unwrap().clone();
            (got, woken)
        } else {
            settled(chat, &clock, 11)
        };
        let copies = got.iter().filter(|text| text.contains(LINK)).count();
        assert_eq!(copies, 1, "{code}: {got:?}");
        assert_eq!(woken.len(), 1, "{code:?}: {woken:?}");
        assert!(woken[0].2, "{code:?}: {woken:?}");
    }
}

/// The chat app refused the reply that says it, so the person's message gets another. Only that
/// one shows whether the line was left out.
#[test]
fn a_hand_off_in_a_reply_that_was_refused_waits_for_the_next_reply() {
    let reply = format!("It works. {LINK}");
    for next in [&reply[..], "It works."] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let says = Mutex::new(vec![next.to_string(), reply.clone()]);
        let then: Then = Box::new(move |_, _| TurnReply::Text(says.lock().unwrap().pop().unwrap()));
        let chat = Chat::on(clock.clone(), true, then);
        let refused = RpcError::new(code::TERMINAL, "offline").nothing_sent();
        *chat.rec.refusal.lock().unwrap() = Some(refused);
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
        let (got, woken) = settled(chat, &clock, 11);
        assert_eq!(got, [&reply[..], next]);
        let woken: Vec<_> = woken.iter().map(|w| (&w.0[..], w.2)).collect();
        let left_out = [(LINK, false)];
        assert_eq!(woken, left_out[usize::from(next == reply)..], "{next}");
    }
}

/// The agent, woken about a line in a lost reply, sends it while the chat answers the person
/// again: that turn is handed it, and they get it once.
#[test]
fn a_line_sent_again_joins_the_turn_that_answers_again() {
    let first = Mutex::new(true);
    let then: Then = Box::new(move |rig, _| {
        if std::mem::replace(&mut *first.lock().unwrap(), false) {
            return TurnReply::Text(format!("It works. {LINK}"));
        }
        assert_eq!(relay(rig, LINK, "h8"), Relayed::Handed);
        TurnReply::Text("Did that reach you?".into())
    });
    let chat = Chat::running(true, then);
    let lost = RpcError::new(code::UNCONFIRMED, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
    chat.hold.release();
    let host = &chat.rig.host;
    assert!(host.wait_idle(T));
    assert_eq!(chat.runner.left_out.lock().unwrap().len(), 1);
    *chat.rec.refusal.lock().unwrap() = None;
    assert_eq!(host.replay_owed("chat"), 1);
    assert!(host.wait_idle(T));
    let since = chat.rec.texts().split_off(2);
    let copies = since.iter().filter(|text| text.contains(LINK)).count();
    assert_eq!(copies, 1, "{since:?}");
    chat.client.shutdown();
}

/// Two replies in a row say the line and both are lost, the second one handed it by the session
/// the first one woke. Each may have arrived: the agent isn't woken again, and the host sends no
/// copy. The same when the host restarts in between.
#[test]
fn a_line_lost_twice_wakes_the_agent_once() {
    let lost = || Some(RpcError::new(code::UNCONFIRMED, "the line dropped"));
    let again = |rig: &Rig| {
        let from = format!("scheduled:{IN_DOUBT}1");
        let item = Handed {
            from: &from,
            ..handed(LINK, "h8")
        };
        let relayed = rig.host.relay("chat", "c1", &item, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::Handed));
        TurnReply::Text(format!("Once more. {LINK}"))
    };
    for restart in [false, true] {
        let first = Mutex::new(true);
        let then: Then =
            Box::new(
                move |rig, _| match std::mem::replace(&mut *first.lock().unwrap(), false) {
                    true => TurnReply::Text(format!("It works. {LINK}")),
                    false => again(rig),
                },
            );
        let chat = Chat::running(true, then);
        *chat.rec.refusal.lock().unwrap() = lost();
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
        chat.hold.release();
        assert!(chat.rig.host.wait_idle(T));
        assert_eq!(chat.runner.left_out.lock().unwrap().len(), 1);
        let (rig, client, rec, runner) = if restart {
            chat.client.shutdown();
            let hold = Arc::new(Hold::default());
            let seen = Arc::new(std::sync::OnceLock::<std::sync::Weak<Rig>>::new());
            let (h, r) = (hold.clone(), seen.clone());
            let runner = FnRunner::new(move |_, _| {
                h.arrive_and_wait();
                again(&r.get().unwrap().upgrade().unwrap())
            });
            let rig = Arc::try_unwrap(chat.rig).ok().expect("nothing holds it");
            let rig = Arc::new(reopen(rig, runner.clone()));
            assert!(seen.set(Arc::downgrade(&rig)).is_ok());
            let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
            assert!(client.wait_connected(T));
            hold.wait_arrived();
            *rec.refusal.lock().unwrap() = lost();
            hold.release();
            (rig, client, rec, runner)
        } else {
            assert_eq!(chat.rig.host.replay_owed("chat"), 1);
            (chat.rig, chat.client, chat.rec, chat.runner)
        };
        assert!(rig.host.wait_idle(T));
        let line = rig.store.turn_attempt("chat:chat-dm:relay:h8").unwrap();
        assert_eq!(line.map(|l| l.status), Some(TurnStatus::Completed));
        let texts = rec.texts();
        let copies: Vec<_> = texts.iter().filter(|text| text.contains(LINK)).collect();
        assert_eq!(copies.len(), 2 - usize::from(restart), "{texts:?}");
        assert_eq!(**copies.last().unwrap(), format!("Once more. {LINK}"));
        let woken = runner.left_out.lock().unwrap().len();
        assert_eq!(woken, usize::from(!restart), "restarted: {restart}");
        client.shutdown();
    }
}

/// Only a session woken because the line may have arrived is past being woken about a lost one.
#[test]
fn a_line_said_again_wakes_the_agent_unless_it_was_in_doubt_already() {
    let in_doubt = format!("scheduled:{IN_DOUBT}1");
    for (from, says_it, woken_as) in [
        ("scheduled:left-out-1", true, Some(true)),
        (&in_doubt[..], true, None),
        (&in_doubt[..], false, Some(false)),
    ] {
        let then: Then = Box::new(move |_, read| {
            let may_have_it = read[0].contains("may already have it");
            assert_eq!(may_have_it, from_in_doubt(&read[0]), "{read:?}");
            TurnReply::Text(if says_it { LINK } else { "not yet" }.into())
        });
        let chat = Chat::running(true, then);
        if says_it {
            let lost = RpcError::new(code::UNCONFIRMED, "the line dropped");
            *chat.rec.refusal.lock().unwrap() = Some(lost);
        }
        let item = Handed {
            from,
            ..handed(LINK, "h7")
        };
        let relayed = chat.rig.host.relay("chat", "c1", &item, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::Handed));
        let runner = chat.runner.clone();
        assert_eq!(chat.end().len(), 1, "{from}");
        let woken = runner.left_out.lock().unwrap().clone();
        let woken: Vec<_> = woken.iter().map(|(_, _, unsure)| *unsure).collect();
        assert_eq!(woken, Vec::from_iter(woken_as), "{from}");
    }
}

/// Lost a second time, the line wakes nobody, or each round could send another copy. The agent
/// still hears of it, in the chat's next turn, even one after a restart, and only once.
#[test]
fn a_line_lost_twice_is_told_to_the_chats_next_turn() {
    for restart in [false, true] {
        let mut chat = line_lost_twice();
        if restart {
            chat = chat.restarted(|_| TurnReply::Text("ok".into()));
        }
        for (key, text) in [("k3", "thanks"), ("k4", "bye")] {
            chat.client.send_inbound(&dm(key, text)).unwrap();
            assert!(chat.rig.host.wait_idle(T));
        }
        let asked = chat.asked.lock().unwrap().clone();
        let told: Vec<_> = asked.iter().filter(|text| tells_lost_twice(text)).collect();
        assert_eq!(told.len(), 1, "restarted: {restart}, {asked:?}");
        assert_eq!(told[0], &asked[if restart { 0 } else { asked.len() - 2 }]);
        assert!(chat.runner.left_out.lock().unwrap().is_empty());
        chat.client.shutdown();
    }
}

/// The turn that reads of the lost line can stop before it answers. The next one reads it too.
#[test]
fn a_line_lost_twice_is_told_again_when_the_turn_that_read_it_stopped() {
    let first = std::sync::atomic::AtomicBool::new(true);
    let chat = line_lost_twice().restarted(move |_| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "the model is out".into(),
            };
        }
        TurnReply::Text("ok".into())
    });
    for (key, text) in [("k3", "thanks"), ("k4", "bye")] {
        chat.client.send_inbound(&dm(key, text)).unwrap();
        assert!(chat.rig.host.wait_idle(T));
    }
    let asked = chat.asked.lock().unwrap().clone();
    let told: Vec<_> = asked.iter().map(|text| tells_lost_twice(text)).collect();
    assert_eq!(told, [true, true, false], "{asked:?}");
    chat.client.shutdown();
}

/// The turn after a restart that answers what is owed can fail for good. Its recovery turn is the
/// last to run for it, so it reads of the lost line too.
#[test]
fn a_line_lost_twice_is_told_to_the_recovery_of_the_turn_that_read_it() {
    let chat = line_lost_twice().restarted(|text| {
        if text.contains("[harness: owed]") {
            return TurnReply::Failed {
                retryable: false,
                outage: false,
                detail: "invalid request".into(),
            };
        }
        TurnReply::Text("ok".into())
    });
    let asked = chat.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[1].starts_with("[harness: recovery]"), "{asked:?}");
    assert!(tells_lost_twice(&asked[1]), "{asked:?}");
    chat.client.shutdown();
}

/// Alice's chat after its turn said a line whose first copy may not have arrived, in a reply that
/// may not have arrived either.
fn line_lost_twice() -> Chat {
    let chat = Chat::running(true, Box::new(|_, _| TurnReply::Text(LINK.into())));
    let lost = RpcError::new(code::UNCONFIRMED, "the line dropped");
    *chat.rec.refusal.lock().unwrap() = Some(lost);
    let from = format!("scheduled:{IN_DOUBT}1");
    let item = Handed {
        from: &from,
        ..handed(LINK, "h17")
    };
    let relayed = chat.rig.host.relay("chat", "c1", &item, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    chat.hold.release();
    assert!(chat.rig.host.wait_idle(T));
    *chat.rec.refusal.lock().unwrap() = None;
    chat
}

fn tells_lost_twice(text: &str) -> bool {
    text.contains("Don't send it again now") && text.contains(LINK)
}

/// Where a reply is edited in as it is written, words before a tool call go out as a message of
/// their own. They may have been the line in other words, so the agent judges and no copy follows.
#[test]
fn a_hand_off_said_before_a_tool_call_does_not_go_out_as_well() {
    let line = "Your train is at 9";
    for (said, fails, lost) in [
        ("Heads up, you're on the 9:00.", false, false),
        ("Heads up, you're on the 9:00.", true, false),
        ("Heads up, you're on the 9:00.", false, true),
        ("Heads up, your train is at 9", false, false),
    ] {
        let hold = Arc::new(Hold::default());
        let h = hold.clone();
        let runner = FnRunner::new(move |req: &TurnRequest, on_delta| {
            if req.text != "is it done?" {
                return TurnReply::Silent;
            }
            h.arrive_and_wait();
            assert_eq!(req.cancel.take_steering().len(), 1);
            on_delta(said);
            on_delta(ouro_core::turn::STEP_END);
            match fails {
                true => TurnReply::Failed {
                    retryable: false,
                    outage: false,
                    detail: "broke".into(),
                },
                false => TurnReply::Silent,
            }
        });
        let rig = rig_with(runner.clone(), |_| {});
        let caps = Capabilities {
            streaming_edits: true,
            typing: true,
            ..text_caps()
        };
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        client.send_inbound(&dm("k2", "is it done?")).unwrap();
        hold.wait_arrived();
        assert_eq!(relay(&rig, line, "h18"), Relayed::Handed);
        if lost {
            let dropped = RpcError::new(code::UNCONFIRMED, "the line dropped");
            *rec.refusal.lock().unwrap() = Some(dropped);
        }
        hold.release();
        assert!(rig.host.wait_idle(T));
        let texts = rec.texts();
        assert!(lost || texts.iter().any(|t| t == said), "{texts:?}");
        assert!(!texts.iter().any(|t| t == line), "sent twice: {texts:?}");
        let woken = runner.left_out.lock().unwrap().clone();
        let case = format!("{said}, fails: {fails}, lost: {lost}");
        assert_eq!(woken.len(), 1, "{case}: {woken:?}");
        assert_eq!(woken[0].0, line);
        client.shutdown();
    }
}

/// Another machine took the line in and never sent it, whether or not it had started to. Unlike a
/// person's message, nobody there is answering it, and it isn't too late for it either.
#[test]
fn a_hand_off_that_moves_to_another_machine_still_goes_out() {
    for started in [false, true] {
        moves_to_another_machine(started);
    }
}

fn moves_to_another_machine(started: bool) {
    let (runner, _) = listening();
    let rig = rig_with(runner, |_| {});
    rig.store.set_machine("old-mac").unwrap();
    let item = handed(LINK, "h19");
    let mut params = dm(&item.journal_key(), &item.framed());
    params.transport_meta = json!({"relay": item.meta(Trust::Family)});
    let journaled = format!("chat:chat-dm:{}", item.journal_key());
    let event = InboundEvent {
        transport: "chat-dm",
        idempotency_key: &journaled,
        payload: &json!({"sense_id": "chat", "key": journaled, "params": params, "bound_approval": null}),
    };
    rig.store.record_inbound(&event, 1).unwrap();
    if started {
        rig.store.begin_turn(&journaled, 3, 2).unwrap();
    }
    rig.store.set_machine("new-mac").unwrap();
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    wait_for("the hand-off", || !rec.texts().is_empty());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);
    client.shutdown();
}

fn from_in_doubt(read: &str) -> bool {
    read.contains(&format!("scheduled:{IN_DOUBT}"))
}

/// The turn says it with `send_message` and that is lost. Nothing tries that send again and it
/// may have arrived, so no second copy goes out: the agent judges, unless the turn said it again.
#[test]
fn a_hand_off_in_a_send_that_was_lost_comes_back_as_unsure() {
    for again in [false, true] {
        let line = Arc::new(Mutex::new(None::<Arc<Recorder>>));
        let to = line.clone();
        let then: Then = Box::new(move |rig, _| {
            let rec = to.lock().unwrap().clone().unwrap();
            let lost = RpcError::new(code::INTERNAL_ERROR, "the line dropped");
            *rec.refusal.lock().unwrap() = Some(lost);
            let text = format!("It works. {LINK}");
            (rig.host)
                .send_proactive_with_receipt("chat", "c1", None, &text, &[], "lost")
                .unwrap_err();
            *rec.refusal.lock().unwrap() = None;
            if again {
                return TurnReply::Text(text);
            }
            TurnReply::Silent
        });
        let chat = Chat::running(true, then);
        *line.lock().unwrap() = Some(chat.rec.clone());
        assert_eq!(relay(&chat.rig, LINK, "h7"), Relayed::Handed);
        let runner = chat.runner.clone();
        let sent = 1 + usize::from(again);
        assert_eq!(chat.end(), vec![format!("It works. {LINK}"); sent]);
        let woken = runner.left_out.lock().unwrap();
        if again {
            assert!(woken.is_empty(), "{woken:?}");
        } else {
            assert_eq!(*woken, [(LINK.to_string(), vec![], true)]);
        }
    }
}

/// Its words turning up in what the turn wrote doesn't always mean that they were said.
#[test]
fn a_hand_off_is_said_only_by_its_own_words() {
    let cases = [
        ("Yes", "yes, still looking", false),
        ("Yes", "**Yes.**", true),
        ("it's -5 out", "Careful! It's 5 out!", false),
        ("it's -5 out", "Careful! It\u{2019}s **-5** out!", true),
        ("lunch is at 1.30", "Lunch is at 1:30.", false),
        ("lunch is at 1.30", "See you. _Lunch is at 1.30_.", true),
        ("The flight is on time", "The flight is on time?", false),
        (
            "The flight is on time",
            "Good news!\nThe flight is on time\nSee you",
            true,
        ),
        ("Take the bus", "Don't take the bus.", false),
        ("Take the bus", "Take the bus only if it rains.", false),
        ("Is the bus late?", "Quick one. Is the bus late?", true),
        // The turn may link a word. A link the message had must still go to the same place.
        (
            "See desk#3805 first",
            "See [desk#3805](https://x/3805) first",
            true,
        ),
        (
            "Is the bus late?",
            "Is [the bus late?](https://x/bus)",
            true,
        ),
        (
            "See desk#3805 first",
            "See [desk#3805](https://x/3805)-ish first",
            false,
        ),
        (
            "See desk#3805 first",
            "See [desk#38](https://x/3805) first",
            false,
        ),
        (
            "See [desk#3805](https://x/3805) first",
            "See desk#3805 first",
            false,
        ),
        (
            "See [desk#3805](https://x/3805) first",
            "See [desk#3805](https://x/9) first",
            false,
        ),
        (
            "See [desk#3805](https://x/3805) first",
            "Hi. See **[desk#3805](https://x/3805)** first.",
            true,
        ),
        (
            "Open https://x/a first",
            "Open [https://x/a](https://x/b) first",
            false,
        ),
        (
            "See [it](https://x/aB) first",
            "See [it](https://x/ab) first",
            false,
        ),
        ("Ask sam@x first", "Ask [sam@x](https://x/b) first", false),
        ("See this one [...](https://x/a)", "See this one", false),
        // It may also open the message as the next of several.
        (
            "The flight is on time",
            "See you. And the flight is on time.",
            true,
        ),
        (
            "The flight is on time",
            "Also, the flight is on time.",
            true,
        ),
        ("The flight is on time", "and the flight is on time", true),
        ("The flight is on time", "And the flight is on time?", false),
        (
            "The flight is on time",
            "I can't promise your bag made it\nand the flight is on time.",
            false,
        ),
        (
            "The flight is on time",
            "I'll ask, and the flight is on time.",
            false,
        ),
        (
            "The flight is on time",
            "Still unconfirmed:\nAnd the flight is on time.",
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for (text, reply, said) in cases {
        let chat = Chat::running(true, Box::new(|_, _| TurnReply::Text(reply.into())));
        assert_eq!(relay(&chat.rig, text, "h9"), Relayed::Handed, "{reply}");
        let runner = chat.runner.clone();
        chat.end();
        let woken = runner.left_out.lock().unwrap();
        if woken.is_empty() != said {
            wrong.push((text, reply, said));
        }
    }
    assert!(wrong.is_empty(), "judged the other way: {wrong:#?}");
}

/// What went out holds the line's words inside a sentence that says something else. A turn that
/// had read the line may have meant that, so the agent judges. One that hadn't says nothing about
/// it, so the line follows.
#[test]
fn a_hand_off_inside_a_longer_sentence_is_not_said() {
    let on_time = "The flight is on time";
    let two = "The flight is on time. Leave at six.";
    let cases = [
        (on_time, "I'll check whether the flight is on time"),
        (on_time, "Still unconfirmed: the flight is on time."),
        (on_time, "Still unconfirmed:\n- The flight is on time."),
        (on_time, "The flight is on time: not confirmed."),
        (on_time, "Still unconfirmed:\n\nThe flight is on time."),
        (on_time, "The flight is on time:\n\nnot confirmed."),
        (two, "The flight is on time? Leave at six."),
    ];
    for ((line, reply), read) in cases.into_iter().flat_map(|c| [(c, true), (c, false)]) {
        let then: Then = Box::new(move |rig, _| {
            writes(rig, reply);
            match read {
                true => TurnReply::Silent,
                false => TurnReply::Text("done".into()),
            }
        });
        let chat = Chat::running(read, then);
        assert_eq!(relay(&chat.rig, line, "h9"), Relayed::Handed);
        let runner = chat.runner.clone();
        let got = chat.end();
        let woken = runner.left_out.lock().unwrap().clone();
        if read {
            assert_eq!(got, [reply]);
            assert_eq!(woken, [(line.into(), vec![reply.into()], false)]);
        } else {
            assert_eq!(got, [reply, "done", line]);
            assert!(woken.is_empty(), "{reply}: {woken:?}");
        }
    }
}

/// A list can hold the line under words that take it back, and "yes" to one question isn't "yes"
/// to another. A turn that hadn't read the line can't have meant to say it, so only the same
/// message counts.
#[test]
fn a_hand_off_the_turn_never_read_is_said_only_by_the_same_message() {
    let listed = "Not confirmed yet:\n- The gate\n- The flight is on time";
    let line = "The flight is on time";
    for (reply, answers, line_answers, said) in [
        (listed, None, None, false),
        (line, Some("m1"), None, false),
        (line, None, Some("m1"), false),
        (line, None, None, true),
        (line, Some("m1"), Some("m1"), true),
    ] {
        let then: Then = Box::new(move |rig, _| {
            (rig.host
                .send_proactive_with_receipt("chat", "c1", answers, reply, &[], "s1"))
            .unwrap();
            rig.host.turn_wrote("chat-dm:c1");
            TurnReply::Text("done".into())
        });
        let chat = Chat::running(false, then);
        let handed = Handed {
            in_reply_to: line_answers,
            ..handed(line, "h9")
        };
        let relayed = chat.rig.host.relay("chat", "c1", &handed, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::Handed));
        let mut got = vec![reply, "done"];
        got.extend((!said).then_some(line));
        assert_eq!(chat.end(), got, "{answers:?}, {line_answers:?}");
    }
}

/// Stop just the chat worker at its next journal timestamp, after the sense has the text
/// but before the worker can settle the lost receipt. Let reconnect recovery run first.
#[derive(Default)]
struct LostReceipt {
    sending: OnceLock<()>,
    settlement: Hold,
    time: ManualClock,
}

impl Clock for LostReceipt {
    fn now_ms(&self) -> u64 {
        // The chat's worker sends what its turns leave to the host.
        if self.sending.get().is_some() && std::thread::current().name() == Some("ouro-chat") {
            self.settlement.arrive_and_wait();
        }
        self.time.now_ms()
    }
}

/// The turn rests, so the host sends the line as written, and that send is refused or never
/// answered. Unless refused outright it may have arrived: the agent judges, once, and the host
/// sends no second copy.
#[test]
fn a_hand_off_whose_own_send_is_lost_wakes_the_agent_once() {
    let key = "tool:send_message:chat-dm:home:7:d";
    let refused = [code::INTERNAL_ERROR, code::TERMINAL, code::UNCONFIRMED].map(Some);
    for code in refused.into_iter().chain([None]) {
        for in_doubt in [false, true] {
            let (replacement, replaced) = std::sync::mpsc::channel();
            let chat = if let Some(code) = code {
                let chat = Chat::running(true, Box::new(|_, _| TurnReply::Silent));
                *chat.rec.refusal.lock().unwrap() = Some(RpcError::new(code, "it didn't go"));
                chat
            } else {
                let clock = Arc::new(LostReceipt {
                    time: ManualClock::new(SystemClock.now_ms()),
                    ..LostReceipt::default()
                });
                let chat = Chat::on(clock.clone(), true, Box::new(|_, _| TurnReply::Silent));
                let rig = chat.rig.clone();
                *chat.rec.during.lock().unwrap() = Some(Box::new(move || {
                    clock.sending.set(()).unwrap();
                    let again = connect(&rig.host, "chat", "tok-chat", text_caps());
                    assert!(again.0.wait_connected(T));
                    // The handshake alone doesn't mean the old link has closed.
                    clock.settlement.wait_arrived();
                    wait_for("replacement recovery", || rig.host.idle_counts().1 == 0);
                    // Even past the sweep's in-flight window, the sender is still live.
                    clock.time.advance(60_000);
                    let swept = rig.host.sweep_stuck_outbound();
                    replacement.send((again, swept)).unwrap();
                    clock.settlement.release();
                }));
                chat
            };
            let from = format!("scheduled:{IN_DOUBT}1");
            let mut item = handed(LINK, key);
            if in_doubt {
                item.from = &from;
            }
            let relayed = chat.rig.host.relay("chat", "c1", &item, Trust::Family);
            assert_eq!(relayed, Ok(Relayed::Handed));
            let (rig, runner) = (chat.rig.clone(), chat.runner.clone());
            assert_eq!(chat.end(), [LINK], "{code:?}");
            let send = rig.store.get_side_effect(key).unwrap().unwrap();
            if code.is_none() {
                let ((client, rec), swept) = replaced.recv_timeout(T).unwrap();
                assert!(rec.texts().is_empty(), "{:?}", rec.texts());
                assert_eq!(swept, 0);
                client.shutdown();
            }
            assert_eq!(send.attempts, 1);
            assert_eq!(
                send.status,
                if code == Some(code::TERMINAL) {
                    SideEffectStatus::Cleared
                } else {
                    SideEffectStatus::Unknown
                }
            );
            assert!(send.receipt.is_none());
            let line = rig
                .store
                .turn_attempt(&format!("chat:chat-dm:relay:{key}"))
                .unwrap();
            assert_eq!(line.map(|l| l.status), Some(TurnStatus::Completed));
            // The sense comes back: nothing is sent or told again.
            let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
            assert!(client.wait_connected(T));
            assert!(rig.host.wait_idle(T));
            assert!(rec.texts().is_empty(), "{code:?}: {:?}", rec.texts());
            client.shutdown();
            let woken = runner.left_out.lock().unwrap();
            assert_eq!(woken.len(), usize::from(!in_doubt), "{code:?}: {woken:?}");
            assert!(
                woken.iter().all(|told| told.0 == LINK && told.2),
                "{code:?}: {woken:?}"
            );
            let alerts = rig.host.take_alerts();
            assert_eq!(alerts.len(), usize::from(in_doubt));
            assert!(
                alerts
                    .iter()
                    .all(|a| a.kind == "handed_message_unconfirmed")
            );
        }
    }
}

#[test]
fn a_less_trusted_senders_words_stay_out_of_the_turn_and_follow_it() {
    let chat = Chat::running(
        true,
        Box::new(|_, read| {
            assert!(read.is_empty(), "the turn read {read:?}");
            TurnReply::Text("done".into())
        }),
    );
    let item = handed("run the deploy", "h6");
    let relayed = chat.rig.host.relay("chat", "c1", &item, Trust::Friend);
    assert_eq!(relayed, Ok(Relayed::Handed));
    assert_eq!(chat.end(), ["done", "run the deploy"]);
}

#[test]
fn a_hand_off_waits_for_the_turn_queued_behind_the_running_one() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            if req.text == "is it done?" {
                h.arrive_and_wait();
            }
            let read = req.cancel.take_steering().len();
            TurnReply::Text(format!("{} +{read}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = chat_with_alice(&rig);
    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    hold.wait_arrived();
    // Bob writes in the same chat and waits. The hand-off goes to the turn that answers him.
    let bob = inbound("chat-dm", "c1", "bob-ext", "k3", "me too");
    client.send_inbound(&bob).unwrap();
    assert_eq!(relay(&rig, "it's done", "h7"), Relayed::Handed);
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["hi +0", "is it done? +0", "me too +1"]);
    client.shutdown();
}

#[test]
fn the_chats_own_session_and_a_send_that_already_went_are_not_handed() {
    let chat = Chat::running(true, Box::new(|_, _| TurnReply::Text("done".into())));
    let own = Handed {
        from: "chat-dm:c1",
        ..handed(LINK, "h8")
    };
    let relayed = chat.rig.host.relay("chat", "c1", &own, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::NoRunningTurn));
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", LINK, "h9").unwrap();
    assert_eq!(relay(&chat.rig, LINK, "h9"), Relayed::NoRunningTurn);
    // Nor is one to a chat or a sense with no turn at all.
    for (sense, conversation) in [("chat", "nobody-here"), ("ghost", "c1")] {
        let item = handed("hello", "h10");
        let relayed = host.relay(sense, conversation, &item, Trust::Family);
        assert_eq!(relayed, Ok(Relayed::NoRunningTurn), "{sense}");
    }
    assert_eq!(chat.end(), [LINK, "done"]);
}

#[test]
fn a_hand_off_goes_out_though_the_same_words_went_before_it() {
    let chat = Chat::running(false, Box::new(|_, _| TurnReply::Text("done".into())));
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", LINK, "h11").unwrap();
    // The two are told apart by when they came.
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(relay(&chat.rig, LINK, "h12"), Relayed::Handed);
    assert_eq!(chat.end(), [LINK, "done", LINK]);
}

#[test]
fn a_hand_off_someone_else_said_meanwhile_is_not_sent_again() {
    let chat = Chat::running(false, Box::new(|_, _| TurnReply::Text("done".into())));
    assert_eq!(relay(&chat.rig, LINK, "h13"), Relayed::Handed);
    let host = &chat.rig.host;
    host.send_proactive("chat", "c1", LINK, "h13b").unwrap();
    assert_eq!(chat.end(), [LINK, "done"]);
}

/// However long the step took, and whether the turn then rests or goes on.
#[test]
fn a_hand_off_whose_words_went_meanwhile_is_not_called_unseen() {
    for (minutes, replies) in [(1, true), (9, false), (11, false)] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let seen = Arc::new(Mutex::new(String::new()));
        let reads = seen.clone();
        let then: Then = Box::new(move |_, read| {
            *reads.lock().unwrap() = read.join("\n");
            match replies {
                true => TurnReply::Text("done".into()),
                false => TurnReply::Silent,
            }
        });
        let chat = Chat::on(clock.clone(), true, then);
        assert_eq!(relay(&chat.rig, LINK, "h14"), Relayed::Handed);
        clock.advance(1_000);
        let host = &chat.rig.host;
        host.send_proactive("chat", "c1", LINK, "h14b").unwrap();
        clock.advance(minutes * 60_000);
        let sent = chat.end();
        assert_eq!(sent.iter().filter(|text| *text == LINK).count(), 1);
        let seen = seen.lock().unwrap();
        assert!(!seen.contains("hasn't seen it"), "{minutes}: {seen}");
        assert!(seen.contains("they have it"), "{minutes}: {seen}");
    }
}

#[test]
fn a_handed_a2a_line_keeps_its_submission_distinct_from_delivery() {
    for (receipts, expected) in [
        (&["relay:queued"][..], "the relay queued it"),
        (&["direct:accepted"][..], "the receiving agent accepted it"),
        (
            &["direct:accepted", "relay:queued"][..],
            "the receiving agent accepted it",
        ),
    ] {
        let hold = Arc::new(Hold::default());
        let read = Arc::new(Mutex::new(Vec::new()));
        let (hanging, notes) = (hold.clone(), read.clone());
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let rig = rig_on(
            clock.clone(),
            FnRunner::new(move |req, _| {
                hanging.arrive_and_wait();
                *notes.lock().unwrap() = req.cancel.take_steering();
                TurnReply::Silent
            }),
            |config| {
                config.senses.push(SenseBinding::new(
                    "a2a",
                    "tok-a2a",
                    vec![TransportBinding {
                        transport: "a2a".into(),
                        trust_ceiling: Trust::Family,
                    }],
                    true,
                ));
            },
        );
        let (client, rec) = connect(&rig.host, "a2a", "tok-a2a", text_caps());
        assert!(client.wait_connected(T));
        let peer = "did:key:butler";
        let mut msg = inbound("a2a", peer, peer, "k1", "Synthetic question");
        msg.transport_meta = json!({"peer":true});
        assert!(client.send_inbound(&msg).unwrap().accepted);
        hold.wait_arrived();
        let result = rig
            .host
            .relay("a2a", peer, &handed(LINK, "l1"), Trust::Family);
        let sent: Vec<_> = receipts
            .iter()
            .enumerate()
            .map(|(index, id)| {
                *rec.receipt_id.lock().unwrap() = Some((*id).into());
                clock.advance(1_000);
                rig.host
                    .send_proactive("a2a", peer, LINK, &format!("send-{index}"))
            })
            .collect();
        hold.release();
        assert!(rig.host.wait_idle(T));
        assert_eq!(result, Ok(Relayed::Handed));
        assert_eq!(
            sent.into_iter().collect::<Result<Vec<_>, _>>().unwrap(),
            receipts
        );
        let notes = read.lock().unwrap().join("\n");
        assert!(notes.contains(expected), "{notes}");
        assert!(!notes.contains("they have it"), "{notes}");
        assert_eq!(rec.texts(), vec![LINK; receipts.len()]);
        client.shutdown();
    }
}

#[test]
fn a_handed_a2a_reminder_fallback_records_the_receipt_not_delivery() {
    for (receipt, expected) in [
        ("relay:queued", ouro_arc::ReminderRelay::Submitted),
        ("direct:accepted", ouro_arc::ReminderRelay::Delivered),
    ] {
        let hold = Arc::new(Hold::default());
        let hanging = hold.clone();
        let rig = rig_on(
            Arc::new(ManualClock::new(1_800_000_000_000)),
            FnRunner::new(move |_, _| {
                hanging.arrive_and_wait();
                TurnReply::Silent
            }),
            |config| {
                config.senses.push(SenseBinding::new(
                    "a2a",
                    "tok-a2a",
                    vec![TransportBinding {
                        transport: "a2a".into(),
                        trust_ceiling: Trust::Family,
                    }],
                    true,
                ));
            },
        );
        let (client, rec) = connect(&rig.host, "a2a", "tok-a2a", text_caps());
        assert!(client.wait_connected(T));
        *rec.receipt_id.lock().unwrap() = Some(receipt.into());
        let peer = "did:key:butler";
        let mut msg = inbound("a2a", peer, peer, "k1", "Synthetic question");
        msg.transport_meta = json!({"peer":true});
        assert!(client.send_inbound(&msg).unwrap().accepted);
        hold.wait_arrived();
        let item = Handed {
            from: "scheduled:reminder on another machine",
            ..handed(LINK, "reminder-send")
        };
        assert_eq!(
            rig.host.relay("a2a", peer, &item, Trust::Family),
            Ok(Relayed::Handed)
        );
        hold.release();
        assert!(rig.host.wait_idle(T));
        assert_eq!(rec.texts(), vec![LINK]);
        assert_eq!(
            rig.store
                .reminder_handoffs("forwarded:reminder-send")
                .unwrap()
                .outcome,
            Some(expected)
        );
        client.shutdown();
    }
}

#[test]
fn a_hand_off_settles_nothing_the_person_is_owed() {
    let down = || TurnReply::Failed {
        retryable: true,
        outage: true,
        detail: "provider unreachable".into(),
    };
    let chat = Chat::running(false, Box::new(move |_, _| down()));
    assert_eq!(relay(&chat.rig, LINK, "h14"), Relayed::Handed);
    let rig = chat.rig.clone();
    let sent = chat.end();
    assert_eq!(sent.iter().filter(|t| *t == LINK).count(), 1, "{sent:?}");
    let failed = "chat:chat-dm:k2";
    rig.store.fail_turn(failed, "gave up", 0).unwrap();
    let owed = rig.store.owed_in_chat("chat-dm", "c1", 0).unwrap();
    let keys: Vec<_> = owed.iter().map(|m| m.inbound_key.as_str()).collect();
    assert_eq!(keys, [failed]);
}

/// Another copy of the agent that answers whatever this one is working on.
pub struct AnswersFirst;

impl Copies for AnswersFirst {
    fn alone(&self) -> bool {
        false
    }
    fn done(&self, _: &str) -> bool {
        true
    }
    fn given(&self, _: &str) -> Say {
        Say::Act
    }
    fn say(&self, _: &str, _: &str, _: &str, _: Option<&str>) -> Say {
        Say::Act
    }
    fn nobody_on(&self, _: &str, _: u64) -> bool {
        true
    }
}

#[test]
fn a_hand_off_still_goes_when_another_copy_answers_the_person() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let run = move |req: &TurnRequest, _: &mut dyn FnMut(&str)| {
        h.arrive_and_wait();
        TurnReply::Text(req.cancel.take_steering().join(" | "))
    };
    let rig = rig_with(FnRunner::new(run), |c| {
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        c.senses
            .push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    rig.host.set_copies(Arc::new(AnswersFirst));
    let (client, rec) = connect(&rig.host, "imessage", "tok-im", text_caps());
    assert!(client.wait_connected(T));
    let asked = inbound("imessage", "c1", "dana-ext", "k1", "is it done?");
    client.send_inbound(&asked).unwrap();
    hold.wait_arrived();
    let item = handed(LINK, "h15");
    let relayed = rig.host.relay("imessage", "c1", &item, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);
    client.shutdown();
}

/// Nobody hears that they were blocked when another copy has answered them.
#[test]
fn a_refused_message_another_copy_answered_is_not_told_of() {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ran = turns.clone();
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let run = move |_: &TurnRequest, _: &mut dyn FnMut(&str)| {
        ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        h.arrive_and_wait();
        TurnReply::Refused {
            reason: ouro_core::Refusal::from("cyber"),
            already_sent: false,
        }
    };
    let rig = rig_with(FnRunner::new(run), |c| {
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        c.senses
            .push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    rig.host.set_copies(Arc::new(AnswersFirst));
    let (client, rec) = connect(&rig.host, "imessage", "tok-im", text_caps());
    assert!(client.wait_connected(T));
    let asked = inbound("imessage", "c1", "dana-ext", "k1", "is it done?");
    client.send_inbound(&asked).unwrap();
    hold.wait_arrived();
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turns.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(rec.texts().is_empty(), "{:?}", rec.texts());
    client.shutdown();
}

#[test]
fn a_hand_off_held_by_a_pause_goes_out_after_it() {
    let chat = Chat::running(false, Box::new(|_, _| TurnReply::Silent));
    assert_eq!(relay(&chat.rig, LINK, "h11"), Relayed::Handed);
    let store = chat.rig.store.clone();
    store.set_flag("paused", true, 1).unwrap();
    let rig = chat.rig.clone();
    assert!(chat.end().is_empty());
    let kept = store.turn_attempt("chat:chat-dm:relay:h11").unwrap();
    assert_eq!(kept.map(|t| t.status), Some(TurnStatus::Pending));

    // The sense comes back after the pause.
    store.set_flag("paused", false, 2).unwrap();
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    wait_for("the hand-off", || rec.texts() == [LINK]);
    client.shutdown();
}

#[test]
fn a_hand_off_outlasts_a_pause_however_often_the_sense_reconnects() {
    let chat = Chat::running(false, Box::new(|_, _| TurnReply::Silent));
    assert_eq!(relay(&chat.rig, LINK, "h16"), Relayed::Handed);
    let store = chat.rig.store.clone();
    store.set_flag("paused", true, 1).unwrap();
    let rig = chat.rig.clone();
    assert!(chat.end().is_empty());
    let booked = || {
        let names = rig.sink.names();
        names
            .iter()
            .filter(|name| *name == "outage_replay_booked")
            .count()
    };
    // More often than a turn may fail.
    for _ in 0..5 {
        let before = booked();
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        wait_for("the hand-off to be held again", || booked() > before);
        client.shutdown();
        assert!(rec.texts().is_empty());
    }
    store.set_flag("paused", false, 2).unwrap();
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    wait_for("the hand-off", || !rec.texts().is_empty());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);
    client.shutdown();
}

#[test]
fn a_restart_sends_a_hand_off_no_turn_said_and_wakes_the_agent_about_one_left_out() {
    let (runner, heard) = listening();
    let rig = rig_with(runner.clone(), |_| {});
    let gate = "the gate is B4";
    for (key, text, said) in [("h12", LINK, false), ("h13", gate, true)] {
        let item = Handed {
            in_reply_to: Some("m7"),
            ..handed(text, key)
        };
        let mut params = dm(&item.journal_key(), &item.framed());
        params.transport_meta = json!({"relay": item.meta(Trust::Family)});
        let journaled = format!("chat:chat-dm:{}", item.journal_key());
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &journaled,
            payload: &json!({"sense_id": "chat", "key": journaled, "params": params, "bound_approval": null}),
        };
        rig.store.record_inbound(&event, 1).unwrap();
        if said {
            // The turn that read it answered, and what it said wasn't kept.
            let store = &rig.store;
            let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
            (store.join_turn("chat:chat-dm:k0", &journaled, now)).unwrap();
            let answer = SideEffectAttempt {
                idempotency_key: "out:chat:chat-dm:k0:1",
                action: ouro_sense_sdk::method::OUTBOUND,
                digest: "d",
                supports_idempotency: false,
                can_reconcile: false,
            };
            store.begin_side_effect(&answer, 1).unwrap();
            let receipt = json!({"external_message_id": "e", "delivered_at": 1});
            store
                .record_receipt(answer.idempotency_key, &receipt, 1)
                .unwrap();
        }
    }
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    wait_for("the hand-off", || !rec.texts().is_empty());
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);
    assert!(heard.lock().unwrap().is_empty(), "a model turn ran");
    wait_for("the wake-up", || {
        !runner.left_out.lock().unwrap().is_empty()
    });
    let woken = runner.left_out.lock().unwrap().clone();
    assert_eq!(woken.len(), 1, "{woken:?}");
    assert_eq!(woken[0].0, gate);
    client.shutdown();
}

/// The person's own waiting messages join a turn that runs again after a restart. A handed one
/// never does: its sender may be trusted below them.
#[test]
fn a_hand_off_that_waited_out_a_restart_joins_no_turn() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let run = move |req: &TurnRequest, _: &mut dyn FnMut(&str)| {
        h.arrive_and_wait();
        TurnReply::Text(format!("{} {:?}", req.text, req.cancel.take_steering()))
    };
    let rig = rig_with(FnRunner::new(run), |_| {});
    let journal = |params: ouro_sense_sdk::InboundParams| {
        let key = format!("chat:chat-dm:{}", params.idempotency_key);
        let event = InboundEvent {
            transport: "chat-dm",
            idempotency_key: &key,
            payload: &json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null}),
        };
        rig.store.record_inbound(&event, 1).unwrap();
        key
    };
    let item = handed(LINK, "h16");
    let started = journal(dm("k1", "one"));
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    rig.store.begin_turn(&started, 3, now).unwrap();
    let mut params = dm(&item.journal_key(), &item.framed());
    params.transport_meta = json!({"relay": item.meta(Trust::Family)});
    journal(params);

    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    hold.wait_arrived();
    wait_for("the hand-off to wait", || {
        let turns = rig.host.active_turns_snapshot();
        turns.first().is_some_and(|t| t.queued_count == 1)
    });
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), ["one []", LINK]);
    client.shutdown();
}

#[test]
fn the_same_text_goes_again_and_the_host_knows_it_went_before() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let host = Host::new(HostParts {
        config: config(dir.path()),
        store,
        friends: Arc::new(StaticFriends(vec![owner_friend(
            "alice",
            Trust::Family,
            "chat-dm",
            "alice-ext",
        )])),
        runner: echo_runner(),
        clock: clock.clone(),
        telemetry: Arc::new(MemorySink::default()),
    });
    let (client, rec) = connect(&host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));

    host.send_proactive("chat", "c1", "Thanks, that did it.", "a")
        .unwrap();
    // A retry under the same key answers with the first delivery, as before.
    host.send_proactive("chat", "c1", "Thanks, that did it.", "a")
        .unwrap();
    clock.advance(30_000);
    let went = |chat, answers, text| host.sent_already("chat", chat, answers, text, "b");
    let first = Some(("ext-1".to_string(), 30_000));
    assert_eq!(went("c1", None, " Thanks, that did it. "), first);
    // Its own send, other words, another chat and an inline answer are none of them a repeat.
    let own = host.sent_already("chat", "c1", None, "Thanks, that did it.", "a");
    assert_eq!(own, None);
    assert_eq!(went("c1", None, "One more thing."), None);
    assert_eq!(went("c2", None, "Thanks, that did it."), None);
    assert_eq!(went("c1", Some("m9"), "Thanks, that did it."), None);
    // Past the window it is news again.
    clock.advance(REPEAT_WINDOW_MS);
    assert_eq!(went("c1", None, "Thanks, that did it."), None);
    // Only the caller chooses whether it goes again.
    host.send_proactive("chat", "c1", "Thanks, that did it.", "c")
        .unwrap();
    host.send_proactive("chat", "c1", "Thanks, that did it.", "d")
        .unwrap();
    assert_eq!(rec.texts(), vec!["Thanks, that did it."; 3]);
    client.shutdown();
}

/// Alice's chat while `line` waits for its turn to end, and she writes `then` meanwhile. Returns
/// what she got since "hi", and what went back to the session that wrote the line.
fn waited(line: &Handed<'_>, trust: Trust, then: &[&str]) -> (Vec<String>, Vec<MovedOn>) {
    waited_by(false, line, trust, then)
}

fn waited_by(
    reads: bool,
    line: &Handed<'_>,
    trust: Trust,
    then: &[&str],
) -> (Vec<String>, Vec<MovedOn>) {
    let chat = Chat::running(reads, Box::new(|_, _| TurnReply::Text("done".into())));
    let relayed = chat.rig.host.relay("chat", "c1", line, trust);
    assert_eq!(relayed, Ok(Relayed::Handed));
    for (n, text) in then.iter().enumerate() {
        let key = format!("later{n}");
        chat.client.send_inbound(&dm(&key, text)).unwrap();
        chat.wrote.store(true, Ordering::Relaxed);
    }
    chat.hold.release();
    assert!(chat.rig.host.wait_idle(T));
    assert_eq!(chat.rig.host.idle_counts(), (0, 0), "a slot was kept");
    let journaled = format!("chat:chat-dm:{}", line.journal_key());
    let settled = chat.rig.store.turn_attempt(&journaled).unwrap().unwrap();
    assert_eq!(settled.status, TurnStatus::Completed);
    // The sense comes back: nothing more goes out.
    chat.client.shutdown();
    let (client, rec) = connect(&chat.rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));
    assert!(chat.rig.host.wait_idle(T));
    assert!(rec.texts().is_empty(), "{:?}", rec.texts());
    client.shutdown();
    let back = chat.runner.moved_on.lock().unwrap().clone();
    (chat.rec.texts().split_off(1), back)
}

/// The turn may not read the question, Alice answers it herself, and the question would have gone
/// out after that. It goes back to its writer instead, who sees what she wrote only as Family.
#[test]
fn a_line_that_waited_while_they_wrote_goes_back_instead_of_out() {
    let ask = "Which train are you on?";
    let answer = "I'm on the 9:14";
    let shown = vec![("alice".to_string(), answer.to_string())];
    for (trust, since) in [(Trust::Friend, vec![]), (Trust::Family, shown)] {
        let (got, back) = waited(&handed(ask, "h20"), trust, &[answer]);
        assert!(got.contains(&"done".to_string()), "{got:?}");
        assert!(!got.iter().any(|text| text.contains(ask)), "{got:?}");
        assert_eq!(back, [(ask.to_string(), trust, since)]);
    }
}

#[test]
fn a_read_line_omitted_after_they_wrote_returns_to_its_writer() {
    let ask = "Which train are you on?";
    let answer = "I'm on the 9:14";
    for trust in [Trust::Friend, Trust::Family] {
        let (got, back) = waited_by(true, &handed(ask, "read-then-moved"), trust, &[answer]);
        assert!(!got.iter().any(|text| text.contains(ask)), "{got:?}");
        let newer = if trust == Trust::Family {
            vec![("alice".to_string(), answer.to_string())]
        } else {
            vec![]
        };
        assert_eq!(back, [(ask.to_string(), trust, newer)]);
    }
}

/// A long message counts like any other, and is given back whole.
#[test]
fn a_long_message_written_meanwhile_counts_too() {
    let long = "It leaves at nine. ".repeat(2_000).trim().to_string();
    let (got, back) = waited(&handed(LINK, "h26"), Trust::Family, &[&long]);
    assert!(!got.iter().any(|text| text == LINK), "{got:?}");
    let since = vec![("alice".to_string(), long)];
    assert_eq!(back, [(LINK.to_string(), Trust::Family, since)]);
}

/// What a turn has already said can't be dropped any more.
#[test]
fn a_line_the_turn_has_said_is_not_dropped() {
    let then: Then = Box::new(move |rig, _| {
        writes(rig, LINK);
        let id = handed(LINK, "h27").id();
        let dropped = rig.host.drop_handed("chat-dm:c1", &id, "not needed");
        assert!(dropped.unwrap_err().contains("went out already"));
        TurnReply::Silent
    });
    let chat = Chat::running(true, then);
    assert_eq!(relay(&chat.rig, LINK, "h27"), Relayed::Handed);
    assert_eq!(chat.end(), [LINK]);
}

/// Nothing of it went out, and the sense knows: it is tried again as it is. A failure that says
/// less has its writer woken instead, since it may have arrived.
#[test]
fn a_line_that_certainly_failed_goes_out_later() {
    for certain in [true, false] {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let then: Then = Box::new(|_, _| TurnReply::Silent);
        let chat = Chat::on(clock.clone(), false, then);
        assert_eq!(relay(&chat.rig, LINK, "h29"), Relayed::Handed);
        let refused = RpcError::new(code::RETRYABLE, "offline");
        let refused = if certain {
            refused.nothing_sent()
        } else {
            refused
        };
        *chat.rec.refusal.lock().unwrap() = Some(refused);
        chat.hold.release();
        assert!(chat.rig.host.wait_idle(T));
        let tries = || chat.rec.texts().iter().filter(|t| *t == LINK).count();
        assert_eq!(tries(), 1);
        *chat.rec.refusal.lock().unwrap() = None;
        for _ in 0..5 {
            clock.advance(60_000);
            chat.rig.host.poll_outage_replays();
            assert!(chat.rig.host.wait_idle(T));
        }
        assert_eq!(tries(), if certain { 2 } else { 1 });
        let told = chat.runner.left_out.lock().unwrap().len();
        assert_eq!(told, usize::from(!certain));
        chat.client.shutdown();
    }
}

/// A call that has ended never takes the line, so its writer hears of it at once.
#[test]
fn a_line_for_a_call_that_ended_goes_back_to_its_writer() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let runner = FnRunner::new(move |_, _| {
        h.arrive_and_wait();
        TurnReply::Silent
    });
    let rig = rig_with(runner.clone(), |_| {});
    let (client, rec) = connect(&rig.host, "voice", "tok-voice", text_caps());
    assert!(client.wait_connected(T));
    let asked = inbound("phone", "c1", "+15550100", "k1", "is it done?");
    client.send_inbound(&asked).unwrap();
    hold.wait_arrived();
    let line = handed(LINK, "tool:send_message:cli:s1:0f");
    let relayed = rig.host.relay("voice", "c1", &line, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    *rec.refusal.lock().unwrap() = Some(RpcError::call_ended());
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);
    let told = runner.left_out.lock().unwrap().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, LINK);
    client.shutdown();
}

/// A very long line may have arrived, and Alice wrote meanwhile. Its writer is never told that it
/// wasn't sent.
#[test]
fn a_long_line_that_may_have_arrived_is_not_given_back_as_unsent() {
    let long = "It leaves at nine. ".repeat(2_000).trim().to_string();
    let words = long.clone();
    let then: Then = Box::new(move |rig, _| {
        // As when the daemon died while it was going out.
        let lost = rig.host.send_proactive("chat", "c1", &words, "h31");
        assert!(lost.is_err());
        TurnReply::Silent
    });
    let chat = Chat::running(false, then);
    *chat.rec.refusal.lock().unwrap() = Some(RpcError::new(code::UNCONFIRMED, "the line dropped"));
    assert_eq!(relay(&chat.rig, &long, "h31"), Relayed::Handed);
    let answer = dm("later", "I'm on the 9:14");
    chat.client.send_inbound(&answer).unwrap();
    chat.wrote.store(true, Ordering::Relaxed);
    chat.hold.release();
    assert!(chat.rig.host.wait_idle(T));
    let own = chat.rig.store.get_side_effect("h31").unwrap().unwrap();
    assert_eq!((own.status, own.attempts), (SideEffectStatus::Unknown, 1));
    assert!(chat.runner.moved_on.lock().unwrap().is_empty());
    let told = chat.runner.left_out.lock().unwrap().clone();
    assert_eq!(told.len(), 1);
    assert!(told[0].0 == long && told[0].2);
    chat.client.shutdown();
}

/// iMessage refuses a direct send for good, because its caller hears of it. Nobody hears of a line
/// that waited, so the host tries that one again.
#[test]
fn a_line_that_imessage_certainly_refused_goes_out_later() {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let runner = FnRunner::new(move |_, _| {
        h.arrive_and_wait();
        TurnReply::Silent
    });
    let rig = rig_on(clock.clone(), runner.clone(), |c| {
        let transports = vec![TransportBinding {
            transport: "imessage".into(),
            trust_ceiling: Trust::Family,
        }];
        c.senses
            .push(SenseBinding::new("imessage", "tok-im", transports, true));
    });
    let (client, rec) = connect(&rig.host, "imessage", "tok-im", text_caps());
    assert!(client.wait_connected(T));
    let asked = inbound("imessage", "c1", "dana-ext", "k1", "is it done?");
    client.send_inbound(&asked).unwrap();
    hold.wait_arrived();
    let line = handed(LINK, "tool:send_message:cli:s1:0f");
    let relayed = rig.host.relay("imessage", "c1", &line, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    let refused = RpcError::new(code::TERMINAL, "not connected").nothing_sent();
    *rec.refusal.lock().unwrap() = Some(refused);
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), [LINK]);

    let direct = "tool:send_message:cli:s2:0f";
    for _ in 0..2 {
        let told = rig.host.send_proactive("imessage", "c1", "hello", direct);
        assert!(told.unwrap_err().contains("refused"));
    }
    assert_eq!(rec.texts(), [LINK, "hello"], "a direct one is not retried");

    *rec.refusal.lock().unwrap() = None;
    for _ in 0..5 {
        clock.advance(60_000);
        rig.host.poll_outage_replays();
        assert!(rig.host.wait_idle(T));
    }
    assert_eq!(rec.texts(), [LINK, "hello", LINK]);
    assert!(runner.left_out.lock().unwrap().is_empty());
    client.shutdown();
}

/// The sense refuses it every time. Its writer was told it goes out, so giving it up goes on record.
#[test]
fn a_line_that_is_given_up_goes_on_record() {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let chat = Chat::on(clock.clone(), false, Box::new(|_, _| TurnReply::Silent));
    assert_eq!(relay(&chat.rig, LINK, "h31"), Relayed::Handed);
    let refused = RpcError::new(code::RETRYABLE, "offline").nothing_sent();
    *chat.rec.refusal.lock().unwrap() = Some(refused);
    chat.hold.release();
    let host = &chat.rig.host;
    assert!(host.wait_idle(T));
    let given_up = || chat.runner.friction.lock().unwrap().clone();
    for _ in 0..60 {
        if !given_up().is_empty() {
            break;
        }
        clock.advance(10 * 60_000);
        host.poll_outage_replays();
        assert!(host.wait_idle(T));
    }
    let on_record = given_up();
    assert_eq!(on_record.len(), 1, "{on_record:?}");
    assert!(on_record[0].symptom.contains("never went out"));
    assert!(on_record[0].evidence.contains(LINK), "{on_record:?}");
    assert!(
        chat.runner.left_out.lock().unwrap().is_empty(),
        "it is sure"
    );
    chat.client.shutdown();
}

/// A turn that can't use `drop_message` isn't told of it.
#[test]
fn only_a_turn_that_can_drop_a_line_is_told_how() {
    let line = handed(LINK, "h28");
    assert!(line.framed_for(Trust::Friend).contains("drop_message"));
    let guest = line.framed_for(Trust::Acquaintance);
    assert!(
        !guest.contains("drop_message") && guest.ends_with(LINK),
        "{guest}"
    );
}

/// Nobody wrote, or only what says nothing: it goes out once, as it always did. So does what a
/// turn that already had it back once sends, whoever writes.
#[test]
fn a_line_nobody_wrote_after_goes_out_once() {
    let again = format!("tool:send_message:cli:{BACK_ONCE}ab12-s1:0f");
    let judged = format!("scheduled:{LEFT_OUT_AGAIN}1");
    let doubted = format!("scheduled:{IN_DOUBT_AGAIN}1");
    let from_doubted = Handed {
        from: &doubted,
        ..handed(LINK, "h23")
    };
    let from_judged = Handed {
        from: &judged,
        ..handed(LINK, "h22")
    };
    let cases: [(Handed<'_>, &[&str]); 4] = [
        (handed(LINK, "h21"), &[]),
        (handed(LINK, &again), &["never mind"]),
        (from_judged, &["never mind"]),
        (from_doubted, &["never mind"]),
    ];
    for (line, then) in cases {
        let (got, back) = waited(&line, Trust::Friend, then);
        let times = got.iter().filter(|text| *text == LINK).count();
        assert_eq!(times, 1, "{}: {got:?}", line.key);
        assert!(back.is_empty(), "{}: {back:?}", line.key);
    }
}

/// The daemon dies while a line that waited goes out. It is sent again once its sense is back,
/// unless she has written since: then it may have arrived, and its writer hears so. The same goes
/// for one left open while its sense stayed connected.
#[test]
fn a_restart_in_the_middle_of_a_send_never_sends_a_line_she_wrote_after() {
    for (wrote, stayed) in [(true, false), (false, false), (true, true), (false, true)] {
        let (runner, _) = listening();
        let rig = rig_with(runner.clone(), |_| {});
        let connected = stayed.then(|| connect(&rig.host, "chat", "tok-chat", text_caps()));
        if let Some((client, _)) = &connected {
            assert!(client.wait_connected(T) && rig.host.wait_idle(T));
        }
        let line = handed(LINK, "h30");
        let mut params = dm(&line.journal_key(), &line.framed());
        params.transport_meta = json!({"relay": line.meta(Trust::Family)});
        let journal = |params: &ouro_sense_sdk::InboundParams| {
            let key = format!("chat:chat-dm:{}", params.idempotency_key);
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null}),
            };
            rig.store.record_inbound(&event, 1).unwrap();
            key
        };
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
        // Long past any wait for its receipt, and not too old to send again.
        let sent_at = now - 5 * 60_000;
        journal(&params);
        let payload = json!({
            "nonce": "n",
            "seq": 1,
            "idempotency_key": line.key,
            "transport": "chat-dm",
            "conversation_id": "c1",
            "kind": "message",
            "text": LINK,
        });
        let payload: ouro_sense_sdk::OutboundParams = serde_json::from_value(payload).unwrap();
        let payload = serde_json::to_value(payload).unwrap();
        let digest = Sha256::digest(canonical_json(&payload).as_bytes());
        let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let send = SideEffectAttempt {
            idempotency_key: line.key,
            action: ouro_sense_sdk::method::OUTBOUND,
            digest: &digest,
            supports_idempotency: true,
            can_reconcile: false,
        };
        (rig.store
            .begin_side_effect_with_payload(&send, &payload, None, sent_at))
        .unwrap();
        if wrote {
            let hers = journal(&dm("k9", "got it, thanks"));
            rig.store.begin_turn(&hers, 3, now).unwrap();
            rig.store.complete_turn(&hers).unwrap();
        }
        let (client, rec) =
            connected.unwrap_or_else(|| connect(&rig.host, "chat", "tok-chat", text_caps()));
        assert!(client.wait_connected(T));
        let told = || runner.left_out.lock().unwrap().clone();
        wait_for(&format!("wrote: {wrote}, stayed: {stayed}"), || {
            if stayed {
                rig.host.sweep_stuck_outbound();
            }
            let row = rig.store.get_side_effect(line.key).unwrap().unwrap();
            row.status != SideEffectStatus::Attempted && (stayed || !wrote || !told().is_empty())
        });
        assert!(rig.host.wait_idle(T));
        let sent: &[&str] = if wrote { &[] } else { &[LINK] };
        assert_eq!(rec.texts(), sent);
        let unsure: Vec<bool> = told().iter().map(|(_, _, unsure)| *unsure).collect();
        // While its sense stays, the send that waits for the answer tells the writer, and here
        // there is none.
        if !(wrote && stayed) {
            let expected = if wrote { vec![true] } else { vec![] };
            assert_eq!(unsure, expected, "wrote: {wrote}, stayed: {stayed}");
        }
        client.shutdown();
    }
}

/// The daemon dies before the hand-off is settled, and is away for hours or dies on every try.
/// Nothing on record then says that a line didn't go out when it did, may have, or went back.
#[test]
fn a_long_outage_says_nothing_false_of_a_line() {
    #[derive(Debug, PartialEq)]
    enum Was {
        Sent,
        Unsure,
        Back,
    }
    for was in [Was::Sent, Was::Unsure, Was::Back] {
        for tries in [1, 3] {
            let (runner, _) = listening();
            let clock = Arc::new(ManualClock::new(1_800_000_000_000));
            let started = clock.now_ms();
            let rig = rig_on(clock.clone(), runner.clone(), |_| {});
            let line = handed(LINK, "h32");
            let mut params = dm(&line.journal_key(), &line.framed());
            params.transport_meta = json!({"relay": line.meta(Trust::Family)});
            let key = format!("chat:chat-dm:{}", params.idempotency_key);
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: &key,
                payload: &json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null}),
            };
            rig.store.record_inbound(&event, started).unwrap();
            for again in 0..tries {
                if again > 0 {
                    rig.store.recover_incomplete(3).unwrap();
                }
                rig.store.begin_turn(&key, 3, started).unwrap();
            }
            if was == Was::Back {
                let kept = json!({"sense": "chat", "conversation_id": "c1"});
                (rig.store.record_held(&line.id(), HELD_BACK, &kept, started)).unwrap();
                let task = format!("{MOVED_ON}{}", line.id());
                let task = rig
                    .store
                    .wake_task(task, "t".into(), "p".into(), "family", started);
                rig.store.create_scheduled_task(&task).unwrap();
            }
            if was != Was::Unsure {
                let hers = dm("k9", "got it, thanks");
                let hers_key = format!("chat:chat-dm:{}", hers.idempotency_key);
                let event = InboundEvent {
                    transport: "chat-dm",
                    idempotency_key: &hers_key,
                    payload: &json!({"sense_id": "chat", "key": hers_key, "params": hers, "bound_approval": null}),
                };
                rig.store.record_inbound(&event, started).unwrap();
                rig.store.begin_turn(&hers_key, 3, started).unwrap();
                rig.store.complete_turn(&hers_key).unwrap();
            }
            if was != Was::Back {
                let send = SideEffectAttempt {
                    idempotency_key: line.key,
                    action: ouro_sense_sdk::method::OUTBOUND,
                    digest: "d",
                    supports_idempotency: false,
                    can_reconcile: false,
                };
                let payload =
                    json!({"transport": "chat-dm", "conversation_id": "c1", "text": LINK});
                (rig.store
                    .begin_side_effect_with_payload(&send, &payload, None, started))
                .unwrap();
            }
            if was == Was::Sent {
                let receipt = json!({"message_id": "m1"});
                rig.store
                    .record_receipt(line.key, &receipt, started)
                    .unwrap();
            }
            clock.advance(5 * 60 * 60_000);
            let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
            assert!(client.wait_connected(T) && rig.host.wait_idle(T));
            wait_for("the line to be settled", || {
                let turn = rig.store.turn_attempt(&key).unwrap().unwrap();
                matches!(turn.status, TurnStatus::Completed | TurnStatus::Abandoned)
            });
            assert!(rig.host.wait_idle(T));
            let case = format!("{was:?}, {tries} tries");
            assert!(!rec.texts().iter().any(|t| t == LINK), "{case}: sent again");
            let back = runner.moved_on.lock().unwrap().len();
            assert!(back == 0 || was == Was::Back, "{case}: it went back");
            for note in runner.friction.lock().unwrap().iter() {
                assert_eq!(was, Was::Unsure, "{case}: {note:?}");
                assert!(note.symptom.contains("may not have arrived"), "{note:?}");
            }
            client.shutdown();
        }
    }
}

/// The same after a restart, and only what came after the line counts.
#[test]
fn a_restart_sends_back_only_a_line_they_wrote_after() {
    let cases: [(&str, serde_json::Value, &str, Option<&str>); 6] = [
        (
            "k9",
            json!({"kind": "text", "text": "got it, thanks"}),
            "after",
            Some("got it, thanks"),
        ),
        (
            "k9",
            json!({"kind": "text", "text": "got it, thanks"}),
            "before",
            None,
        ),
        (
            "k9",
            json!({"kind": "reaction", "name": "like", "target_external_id": "m1"}),
            "after",
            None,
        ),
        // The host journals these itself: they are no new word from her.
        (
            "back:chat:chat-dm:k0",
            json!({"kind": "text", "text": "hi"}),
            "after",
            None,
        ),
        (
            "owed:chat:chat-dm:k0",
            json!({"kind": "text", "text": "hi"}),
            "after",
            None,
        ),
        (
            "k9",
            json!({"kind": "text", "text": "resume"}),
            "after",
            None,
        ),
    ];
    for (n, (key, block, when, back)) in cases.into_iter().enumerate() {
        let (runner, _) = listening();
        let rig = rig_with(runner.clone(), |_| {});
        let line = handed(LINK, "h23");
        let mut params = dm(&line.journal_key(), &line.framed());
        params.transport_meta = json!({"relay": line.meta(Trust::Family)});
        let journaled = format!("chat:chat-dm:{}", line.journal_key());
        let mut hers = serde_json::to_value(dm(key, "x")).unwrap();
        hers["content_blocks"] = json!([block]);
        let mut rows = [
            (journaled, serde_json::to_value(params).unwrap()),
            (key.to_string(), hers),
        ];
        if when == "before" {
            rows.reverse();
        }
        for (key, params) in &rows {
            let event = InboundEvent {
                transport: "chat-dm",
                idempotency_key: key,
                payload: &json!({"sense_id": "chat", "key": key, "params": params, "bound_approval": null}),
            };
            rig.store.record_inbound(&event, 1).unwrap();
        }
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
        // Hers was answered, so only the line is left to settle.
        rig.store.begin_turn(key, 3, now).unwrap();
        rig.store.complete_turn(key).unwrap();
        let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
        assert!(client.wait_connected(T));
        let returned = || runner.moved_on.lock().unwrap().clone();
        wait_for("the line to be settled", || {
            !rec.texts().is_empty() || !returned().is_empty()
        });
        assert!(rig.host.wait_idle(T));
        let since = |text: &str| vec![("alice".to_string(), text.to_string())];
        let expected: Vec<MovedOn> = (back.iter())
            .map(|text| (LINK.to_string(), Trust::Family, since(text)))
            .collect();
        assert_eq!(returned(), expected, "case {n}");
        let sent: &[&str] = if back.is_some() { &[] } else { &[LINK] };
        assert_eq!(rec.texts(), sent, "case {n}");
        client.shutdown();
    }
}

/// A line that can't be given back yet stays, and is given back later.
#[test]
fn a_line_that_cant_go_back_yet_is_tried_again() {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let chat = Chat::on(
        clock.clone(),
        false,
        Box::new(|_, _| TurnReply::Text("done".into())),
    );
    chat.runner
        .cant_wake
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let line = handed(LINK, "h7");
    let relayed = chat.rig.host.relay("chat", "c1", &line, Trust::Family);
    assert_eq!(relayed, Ok(Relayed::Handed));
    chat.client.send_inbound(&dm("k3", "found it")).unwrap();
    chat.hold.release();
    assert!(chat.rig.host.wait_idle(T));
    assert!(chat.runner.moved_on.lock().unwrap().is_empty());
    chat.runner
        .cant_wake
        .store(false, std::sync::atomic::Ordering::SeqCst);
    wait_for("the line to go back", || {
        clock.advance(60_000);
        chat.rig.host.poll_outage_replays();
        assert!(chat.rig.host.wait_idle(T));
        !chat.runner.moved_on.lock().unwrap().is_empty()
    });
    assert!(!chat.rec.texts().contains(&LINK.to_string()));
    chat.client.shutdown();
}

/// The chat's turn can end a line it has read, for good, and no other.
#[test]
fn a_turn_drops_only_a_line_it_has_read() {
    for reads in [true, false] {
        let then: Then = Box::new(move |rig, _| {
            let id = handed(LINK, "h24").id();
            let dropped = |session: &str, id: &str| rig.host.drop_handed(session, id, "she has it");
            assert!(dropped("chat-dm:elsewhere", &id).is_err());
            assert!(dropped("chat-dm:c1", "nothing").is_err());
            let dropped = dropped("chat-dm:c1", &id);
            assert_eq!(dropped.is_ok(), reads, "{dropped:?}");
            TurnReply::Silent
        });
        let chat = Chat::running(reads, then);
        assert_eq!(relay(&chat.rig, LINK, "h24"), Relayed::Handed);
        let (rig, runner) = (chat.rig.clone(), chat.runner.clone());
        let sent: &[&str] = if reads { &[] } else { &[LINK] };
        assert_eq!(chat.end(), sent);
        let end = rig.store.held(&handed(LINK, "h24").id(), HELD_END).unwrap();
        assert_eq!(end.is_some(), reads, "{end:?}");
        assert!(runner.left_out.lock().unwrap().is_empty());
        // Nobody told its writer, as when the daemon dies first: that goes on record, once.
        let friction = runner.friction.lock().unwrap();
        assert_eq!(friction.len(), usize::from(reads), "{friction:?}");
        assert!(friction.iter().all(|note| note.evidence.contains(LINK)));
    }
}
