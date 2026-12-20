#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! One voice per chat: a message another session hands to a chat joins the turn running there,
//! or is declined so the caller sends it itself, and the same text never goes to a chat twice
//! in a short window.

mod common;

use common::*;
use ouro_arc::{ArcStore, TurnStatus};
use ouro_core::exec::{Clock, ManualClock, Trust};
use ouro_core::telemetry::MemorySink;
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts, REPEAT_WINDOW_MS};
use ouro_sense_host::relay::{Relayed, framed};
use ouro_sense_host::runner::TurnReply;
use std::sync::{Arc, Condvar, Mutex};

const FROM: &str = "mcp:alice:worker-1";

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

    let relayed = rig
        .host
        .relay(
            "chat",
            "c1",
            "here's the sign-in link",
            FROM,
            Trust::Family,
            "h1",
        )
        .unwrap();
    // No turn is running to say it, so the caller sends it itself: nothing is journaled as
    // the person's words and no turn starts whose failure would swallow it.
    assert_eq!(relayed, Relayed::NoRunningTurn);
    assert_eq!(relayed.status(), "no_running_turn");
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
        let (_s, wait) = self.cv.wait_timeout_while(s, T, |s| !s.1).unwrap();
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

#[test]
fn a_hand_off_joins_the_turn_running_in_the_chat_and_goes_out_in_its_one_reply() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            if req.text == "is it done?" {
                h.arrive_and_wait();
                // The turn's next step reads what was handed to it.
                let guidance = req.cancel.take_steering().join(" | ");
                return TurnReply::Text(format!("reply covering: {guidance}"));
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = chat_with_alice(&rig);

    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    hold.wait_arrived();
    let relayed = rig
        .host
        .relay(
            "chat",
            "c1",
            "approve this: https://x/2fa",
            FROM,
            Trust::Family,
            "h2",
        )
        .unwrap();
    assert_eq!(relayed, Relayed::JoinedRunningTurn);
    // Handing the same item over again does nothing new.
    let again = rig
        .host
        .relay(
            "chat",
            "c1",
            "approve this: https://x/2fa",
            FROM,
            Trust::Family,
            "h2",
        )
        .unwrap();
    assert_eq!(again, Relayed::AlreadyHanded);
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        rig.host.idle_counts(),
        (0, 0),
        "every hand-off let go of its slot"
    );

    let words = framed(FROM, "approve this: https://x/2fa");
    assert_eq!(
        rec.texts(),
        vec!["echo: hi".to_string(), format!("reply covering: {words}")],
        "one reply, in order, carrying the hand-off"
    );
    assert_eq!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:h2")
            .unwrap()
            .map(|t| t.status),
        Some(TurnStatus::Completed),
        "the hand-off settled with the turn that took it"
    );
    client.shutdown();
}

#[test]
fn a_less_trusted_sender_never_joins_the_persons_turn() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            s.lock().unwrap().push(req.text.clone());
            if req.text == "is it done?" {
                h.arrive_and_wait();
                assert!(
                    !req.cancel.has_steering(),
                    "the hand-off stayed out of this turn"
                );
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = chat_with_alice(&rig);

    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    hold.wait_arrived();
    let relayed = rig
        .host
        .relay("chat", "c1", "run the deploy", FROM, Trust::Friend, "h6")
        .unwrap();
    assert_eq!(relayed, Relayed::NoRunningTurn);
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        rig.host.idle_counts(),
        (0, 0),
        "every hand-off let go of its slot"
    );

    assert_eq!(*seen.lock().unwrap(), vec!["hi", "is it done?"]);
    assert_eq!(rec.texts(), vec!["echo: hi", "echo: is it done?"]);
    assert!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:h6")
            .unwrap()
            .is_none()
    );
    client.shutdown();
}

#[test]
fn a_hand_off_never_waits_behind_a_turn_it_cannot_join() {
    let hold = Arc::new(Hold::default());
    let h = hold.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            s.lock().unwrap().push(req.text.clone());
            if req.text == "is it done?" {
                h.arrive_and_wait();
            }
            TurnReply::Text(format!("echo: {}", req.text))
        }),
        |_| {},
    );
    let (client, rec) = chat_with_alice(&rig);

    // Alice's turn runs; Bob writes in the same chat and waits behind it. The chat's turns
    // now answer Bob, whose turn is not running, so the hand-off has no turn to join.
    client.send_inbound(&dm("k2", "is it done?")).unwrap();
    hold.wait_arrived();
    client
        .send_inbound(&inbound("chat-dm", "c1", "bob-ext", "k3", "me too"))
        .unwrap();
    let relayed = rig
        .host
        .relay("chat", "c1", "it's done", FROM, Trust::Family, "h7")
        .unwrap();
    assert_eq!(relayed, Relayed::NoRunningTurn);
    hold.release();
    assert!(rig.host.wait_idle(T));
    assert_eq!(
        rig.host.idle_counts(),
        (0, 0),
        "every hand-off let go of its slot"
    );

    assert_eq!(*seen.lock().unwrap(), vec!["hi", "is it done?", "me too"]);
    assert_eq!(rec.texts().len(), 3);
    assert!(
        rig.store
            .turn_attempt("chat:chat-dm:relay:h7")
            .unwrap()
            .is_none()
    );
    client.shutdown();
}

#[test]
fn a_hand_off_needs_someone_to_have_written_in_the_chat() {
    let (runner, heard) = listening();
    let rig = rig_with(runner, |_| {});
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));

    let err = rig
        .host
        .relay("chat", "nobody-here", "hello", FROM, Trust::Family, "h3")
        .unwrap_err();
    assert!(err.contains("no one has written in `nobody-here`"), "{err}");
    assert!(
        rig.host
            .relay("chat", "c1", " ", FROM, Trust::Family, "h3")
            .is_err()
    );
    assert!(
        rig.host
            .relay("chat", "c1", "hi", FROM, Trust::Family, " ")
            .is_err()
    );
    assert!(
        rig.host
            .relay("ghost", "c1", "hi", FROM, Trust::Family, "h3")
            .is_err()
    );
    assert!(heard.lock().unwrap().is_empty());
    assert!(rec.texts().is_empty());
    client.shutdown();
}

#[test]
fn the_same_text_to_the_same_chat_goes_once_per_window() {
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
    let err = host
        .send_proactive("chat", "c1", " Thanks, that did it. ", "b")
        .unwrap_err();
    assert_eq!(
        err,
        "not sent: this exact text went to this chat 30s ago (message ext-1), so they already \
         have it. Send something new, or nothing."
    );
    // Other words, another chat, or the same words answering a message inline still go.
    host.send_proactive("chat", "c1", "One more thing.", "c")
        .unwrap();
    host.send_proactive("chat", "c2", "Thanks, that did it.", "d")
        .unwrap();
    host.send_proactive_with_attachments(
        "chat",
        "c1",
        Some("m9"),
        "Thanks, that did it.",
        &[],
        "r",
    )
    .unwrap();
    // Past the window it is news again.
    clock.advance(REPEAT_WINDOW_MS);
    host.send_proactive("chat", "c1", "Thanks, that did it.", "e")
        .unwrap();
    assert_eq!(
        rec.texts(),
        vec![
            "Thanks, that did it.",
            "One more thing.",
            "Thanks, that did it.",
            "Thanks, that did it.",
            "Thanks, that did it.",
        ]
    );
    assert!(clock.now_ms() > 0);
    client.shutdown();
}
