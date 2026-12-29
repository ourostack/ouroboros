//! Outage replay without a reconnect: when the model is unreachable the person hears "I'll
//! pick this up when it's back", and the host keeps that promise while their sense stays
//! connected. It replays the turn once a widening wait is over, delivers the answer once,
//! tells the person once (and again only to say it gave up), and holds replays while the
//! agent or the sense is paused. Every test runs on a manual clock and polls by hand, except
//! the one that shows the host's own thread doing it.

use crate::common::*;
use ouro_arc::{SideEffectAttempt, TurnStatus};
use ouro_core::exec::{ManualClock, Trust};
use ouro_core::telemetry::{MemorySink, TelemetryEvent};
use ouro_sense_host::config::HostConfig;
use ouro_sense_host::friends::StaticFriends;
use ouro_sense_host::host::{Host, HostParts};
use ouro_sense_host::notice::Notice;
use ouro_sense_host::runner::{TurnReply, TurnRunner};
use ouro_sense_host::steer::{QUEUE_MODE, STEER_MODE};
use ouro_sense_sdk::*;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const START_MS: u64 = 1_000_000;
const KEY: &str = "chat:chat-dm:m1";
const KEY2: &str = "chat:chat-dm:m2";
const DAY_MS: u64 = 24 * 3_600_000;

/// A model the test takes down and brings back, counting the turns that reach it.
#[derive(Default)]
struct Provider {
    down: AtomicBool,
    runs: AtomicUsize,
}

impl Provider {
    fn reply(&self, text: &str) -> TurnReply {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return TurnReply::Failed {
                retryable: true,
                outage: true,
                detail: "provider unreachable".into(),
            };
        }
        TurnReply::Text(format!("answer: {text}"))
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn runner(self: &Arc<Self>) -> Arc<FnRunner> {
        let provider = Arc::clone(self);
        FnRunner::new(move |req, _| provider.reply(&req.text))
    }
}

/// Parks a turn until the test lets it go, so the test can act while it runs.
#[derive(Default)]
struct Gate {
    /// Arrivals so far, and how many the test has let go.
    state: Mutex<(usize, usize)>,
    cv: Condvar,
}

impl Gate {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        let arrival = state.0;
        self.cv.notify_all();
        let (_state, wait) = self
            .cv
            .wait_timeout_while(state, T, |s| s.1 < arrival)
            .unwrap();
        assert!(!wait.timed_out(), "the turn was never let go");
    }

    fn wait_reached(&self, n: usize) {
        let state = self.state.lock().unwrap();
        let (_state, wait) = self.cv.wait_timeout_while(state, T, |s| s.0 < n).unwrap();
        assert!(!wait.timed_out(), "the turn never reached the gate");
    }

    fn release(&self) {
        self.state.lock().unwrap().1 += 1;
        self.cv.notify_all();
    }
}

/// A host on a manual clock that replays only when the test polls, unless `tweak` gives it a
/// tick of its own.
fn rig(
    runner: Arc<dyn TurnRunner>,
    tweak: impl FnOnce(&mut HostConfig),
) -> (Rig, Arc<ManualClock>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("staging")).unwrap();
    let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let mut cfg = config(dir.path());
    cfg.outage_replay.tick = None;
    tweak(&mut cfg);
    let clock = Arc::new(ManualClock::new(START_MS));
    let sink = Arc::new(MemorySink::default());
    let host = Host::new(HostParts {
        config: cfg,
        store: store.clone(),
        friends: Arc::new(StaticFriends(vec![owner_friend(
            "alice",
            Trust::Family,
            "chat-dm",
            "alice-ext",
        )])),
        runner,
        clock: clock.clone(),
        telemetry: sink.clone(),
    });
    let rig = Rig {
        dir,
        host,
        store,
        sink,
    };
    (rig, clock)
}

fn connected(rig: &Rig, caps: Capabilities) -> (SenseClient, Arc<Recorder>) {
    let (client, rec) = connect(&rig.host, "chat", "tok-chat", caps);
    assert!(client.wait_connected(T));
    (client, rec)
}

fn dm(key: &str, text: &str) -> InboundParams {
    inbound("chat-dm", "c1", "alice-ext", key, text)
}

/// `p`, asking to steer the turn running in its conversation.
fn steering(mut p: InboundParams) -> InboundParams {
    p.transport_meta = json!({"mode": STEER_MODE});
    p
}

fn turn(rig: &Rig, key: &str) -> (TurnStatus, u32) {
    let t = rig.store.turn_attempt(key).unwrap().unwrap();
    (t.status, t.attempts)
}

/// The idempotency keys of everything sent, in order.
fn keys(rec: &Recorder) -> Vec<String> {
    rec.outbound
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.idempotency_key.clone())
        .collect()
}

fn host_events(rig: &Rig, name: &str) -> Vec<TelemetryEvent> {
    rig.sink
        .events()
        .into_iter()
        .filter(|e| e.component == "sense_host" && e.name == name)
        .collect()
}

/// Sends `m1` while the model is down and waits for its attempt to fail.
fn fail_first_attempt(rig: &Rig, client: &SenseClient, provider: &Provider) {
    provider.set_down(true);
    client.send_inbound(&dm("m1", "are you there?")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(rig, KEY), (TurnStatus::Pending, 1));
}

#[test]
fn a_sense_that_stays_connected_gets_the_answer_once_the_model_is_back() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    assert_eq!(keys(&rec), vec![format!("notice:{KEY}:1:1")]);
    assert!(rec.texts()[0].contains("I'll retry when it's back"));

    // Nothing replays before the wait is over, however often anyone polls.
    clock.advance(14_999);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    provider.set_down(false);
    clock.advance(1);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));

    assert_eq!(
        keys(&rec),
        vec![format!("notice:{KEY}:1:1"), format!("out:{KEY}:1")]
    );
    assert_eq!(rec.texts()[1], "answer: are you there?");
    assert_eq!(turn(&rig, KEY), (TurnStatus::Completed, 2));
    assert_eq!(provider.runs(), 2);

    // Answered once: nothing is left to replay.
    clock.advance(DAY_MS);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().len(), 2);
    assert_eq!(provider.runs(), 2);
    // The sense never reconnected: the host picked the turn up on its own.
    assert_eq!(host_events(&rig, "connected").len(), 1);
    assert!(rig.host.is_connected("chat"));
    let replayed = host_events(&rig, "outage_replay");
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].attrs["key"], json!(KEY));
    assert!(rig.host.take_alerts().is_empty());
    client.shutdown();
}

#[test]
fn a_replay_that_keeps_failing_waits_longer_each_time_and_gives_up_at_the_bound() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);

    // The second attempt, 15 seconds on, fails too. The person already knows: no new notice.
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 2));
    assert_eq!(rec.texts().len(), 1);

    // The next wait is a minute.
    clock.advance(59_999);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    clock.advance(1);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));

    // The third attempt is the last (`max_turn_attempts`): the turn is abandoned, an alert
    // says so, and the person hears it will not be picked up after all.
    assert_eq!(turn(&rig, KEY), (TurnStatus::Abandoned, 3));
    assert_eq!(
        keys(&rec),
        vec![format!("notice:{KEY}:1:1"), format!("notice:{KEY}:3:1")]
    );
    assert!(rec.texts()[1].contains("I've stopped trying"));
    let alerts = rig.host.take_alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, "turn_abandoned");
    assert_eq!(alerts[0].key, KEY);
    let waits: Vec<_> = host_events(&rig, "outage_replay_booked")
        .iter()
        .map(|e| e.attrs["wait_ms"].clone())
        .collect();
    assert_eq!(waits, vec![json!(15_000), json!(60_000)]);
    assert_eq!(provider.runs(), 3);

    clock.advance(DAY_MS);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(provider.runs(), 3);
    assert_eq!(rec.texts().len(), 2);
    assert_eq!(host_events(&rig, "connected").len(), 1);
    client.shutdown();
}

#[test]
fn a_replay_that_fails_again_never_repeats_the_notice_the_person_already_has() {
    let provider = Arc::new(Provider::default());
    // Waits longer than the notice ladder's first step of five minutes, so only the turn's
    // own record of what it told the person keeps the notice from going out again.
    let (rig, clock) = rig(provider.runner(), |c| {
        c.outage_replay.backoff_ms = vec![301_000]
    });
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    assert_eq!(rec.texts().len(), 1);

    clock.advance(301_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 2));
    assert_eq!(rec.texts().len(), 1, "the person already knows");

    clock.advance(301_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Abandoned, 3));
    assert_eq!(rec.texts().len(), 2);
    assert!(rec.texts()[1].contains("I've stopped trying"));
    client.shutdown();
}

#[test]
fn replays_wait_while_the_agent_or_its_sense_is_paused() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    provider.set_down(false);

    rig.host.notices().set_paused(true, START_MS).unwrap();
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    // Resumed, but this sense alone is still paused.
    rig.store.set_flag("paused:chat", true, START_MS).unwrap();
    rig.host.notices().set_paused(false, START_MS).unwrap();
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert_eq!(provider.runs(), 1);
    assert_eq!(rec.texts().len(), 1);

    rig.store.set_flag("paused:chat", false, START_MS).unwrap();
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts()[1], "answer: are you there?");
    assert_eq!(turn(&rig, KEY), (TurnStatus::Completed, 2));
    client.shutdown();
}

#[test]
fn a_pause_during_the_write_before_a_replay_holds_it_until_resume() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    provider.set_down(false);
    clock.advance(15_000);

    paused_mid_write(&rig, START_MS, || {
        assert_eq!(rig.host.poll_outage_replays(), 0);
    });
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert_eq!(provider.runs(), 1);

    rig.store.set_flag("paused", false, START_MS + 1).unwrap();
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts()[1], "answer: are you there?");
    client.shutdown();
}

#[test]
fn a_turn_whose_sense_is_away_is_replayed_by_its_reconnect_instead() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, _rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    client.shutdown();
    wait_for("the sense to go", || !rig.host.is_connected("chat"));
    provider.set_down(false);

    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert_eq!(provider.runs(), 1);

    let (client, rec) = connected(&rig, text_caps());
    wait_for("the reconnect's replay", || {
        turn(&rig, KEY).0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts(), vec!["answer: are you there?"]);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(provider.runs(), 2);
    assert!(host_events(&rig, "outage_replay").is_empty());
    client.shutdown();
}

#[test]
fn a_reconnect_that_cannot_list_turns_retries_without_another_reconnect() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |c| {
        c.outage_replay.tick = Some(Duration::from_millis(5));
    });
    let (client, _rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    client.shutdown();
    wait_for("the sense to go", || !rig.host.is_connected("chat"));
    provider.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 0);

    let db = rusqlite::Connection::open(rig.store.path()).unwrap();
    db.execute_batch(
        "ALTER TABLE turn_attempts RENAME TO turn_attempts_hidden; \
         CREATE VIEW turn_attempts AS SELECT * FROM missing_recovery_table;",
    )
    .unwrap();
    let (client, rec) = connected(&rig, text_caps());
    wait_for("the reconnect's failed recovery read", || {
        host_events(&rig, "alert")
            .iter()
            .any(|event| event.attrs["kind"] == "turn_recovery_failed")
    });
    db.execute_batch(
        "DROP VIEW turn_attempts; ALTER TABLE turn_attempts_hidden RENAME TO turn_attempts;",
    )
    .unwrap();
    clock.advance(15_000);
    wait_for("the retried recovery answer", || {
        turn(&rig, KEY).0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts().last().unwrap(), "answer: are you there?");
    assert_eq!(provider.runs(), 2);
    assert_eq!(host_events(&rig, "connected").len(), 2);
    client.shutdown();
}

#[test]
fn an_unreadable_turn_does_not_block_another_conversations_retry() {
    let provider = Arc::new(Provider::default());
    let (rig, _) = rig(provider.runner(), |_| {});
    let (client, _) = connected(&rig, text_caps());

    provider.set_down(true);
    client
        .send_inbound(&dm("m1", "this turn will be unreadable"))
        .unwrap();
    client
        .send_inbound(&inbound(
            "chat-dm",
            "c2",
            "alice-ext",
            "m2",
            "this turn should still be answered",
        ))
        .unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 1));
    assert_eq!(turn(&rig, KEY2), (TurnStatus::Pending, 1));

    client.shutdown();
    wait_for("the sense to go", || !rig.host.is_connected("chat"));
    provider.set_down(false);
    let db = rusqlite::Connection::open(rig.store.path()).unwrap();
    db.execute_batch(
        "DROP INDEX inbound_chat; DROP INDEX inbound_activity; \
         PRAGMA ignore_check_constraints = ON;",
    )
    .unwrap();
    db.execute(
        "UPDATE inbound_journal SET payload = 'not json' WHERE idempotency_key = ?1",
        [KEY],
    )
    .unwrap();

    let (retry_client, rec) = connected(&rig, text_caps());
    wait_for("the readable sense's turn to complete", || {
        turn(&rig, KEY2).0 == TurnStatus::Completed
    });
    assert!(rig.host.wait_idle(T));
    let bad_status: String = db
        .query_row(
            "SELECT status FROM turn_attempts WHERE inbound_key = ?1",
            [KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(bad_status, "abandoned");
    assert_eq!(
        rec.texts().last().unwrap(),
        "answer: this turn should still be answered"
    );
    assert_eq!(provider.runs(), 3);
    assert!(
        host_events(&rig, "alert")
            .iter()
            .any(|event| event.attrs["kind"] == "turn_recovery_unreadable")
    );
    retry_client.shutdown();
}

#[test]
fn a_store_read_failure_while_checking_for_an_approval_rebooks_the_turn() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    provider.set_down(false);

    let db = rusqlite::Connection::open(rig.store.path()).unwrap();
    db.execute_batch(
        "ALTER TABLE side_effect_payloads RENAME TO side_effect_payloads_hidden; \
         CREATE VIEW side_effect_payloads AS SELECT * FROM missing_recovery_table;",
    )
    .unwrap();
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(
        host_events(&rig, "alert")
            .iter()
            .any(|event| event.attrs["kind"] == "turn_recovery_failed")
    );
    db.execute_batch(
        "DROP VIEW side_effect_payloads; \
         ALTER TABLE side_effect_payloads_hidden RENAME TO side_effect_payloads;",
    )
    .unwrap();

    clock.advance(15_000);
    rig.host.poll_outage_replays();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Completed);
    assert_eq!(
        rec.texts()
            .iter()
            .filter(|text| text.as_str() == "answer: are you there?")
            .count(),
        1
    );
    assert_eq!(provider.runs(), 2);
    client.shutdown();
}

#[test]
fn a_failed_last_attempt_save_still_runs_its_clean_start() {
    let runs = Arc::new(AtomicUsize::new(0));
    let clean_starts = Arc::new(AtomicUsize::new(0));
    let runner = {
        let (runs, clean_starts) = (Arc::clone(&runs), Arc::clone(&clean_starts));
        FnRunner::new(move |req, _| {
            runs.fetch_add(1, Ordering::SeqCst);
            if req.clean_context {
                clean_starts.fetch_add(1, Ordering::SeqCst);
                TurnReply::Text("clean-start answer".into())
            } else {
                TurnReply::Failed {
                    retryable: true,
                    outage: false,
                    detail: "transient model failure".into(),
                }
            }
        })
    };
    let (rig, _) = rig(runner, |c| c.max_turn_attempts = 1);
    let (client, rec) = connected(&rig, text_caps());
    let db = rusqlite::Connection::open(rig.store.path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_clean_start_save BEFORE UPDATE ON turn_attempts \
         WHEN NEW.status = 'running' AND NEW.last_error IS NOT NULL \
         BEGIN SELECT RAISE(FAIL, 'injected clean-start save failure'); END;",
    )
    .unwrap();
    client.send_inbound(&dm("m1", "are you there?")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(clean_starts.load(Ordering::SeqCst), 1);
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Abandoned);
    assert_eq!(
        rec.texts()
            .iter()
            .filter(|text| text.as_str() == "clean-start answer")
            .count(),
        1
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(clean_starts.load(Ordering::SeqCst), 1);
    db.execute_batch("DROP TRIGGER fail_clean_start_save;")
        .unwrap();
    client.shutdown();
}

#[test]
fn outage_replay_does_not_answer_a_turn_past_the_replay_window() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |c| c.turn_replay_window_ms = 1_000);
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    provider.set_down(false);
    clock.advance(16_001);

    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Abandoned);
    assert!(
        !rec.texts()
            .iter()
            .any(|text| text == "answer: are you there?")
    );
    client.shutdown();
}

#[test]
fn repeated_store_failures_back_off_while_a_replay_claim_is_blocked() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |c| {
        c.turn_replay_window_ms = 2 * 3_600_000;
    });
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    let db = rusqlite::Connection::open(rig.store.path()).unwrap();
    db.execute_batch(
        "ALTER TABLE turn_attempts RENAME TO turn_attempts_hidden; \
         CREATE VIEW turn_attempts AS SELECT * FROM missing_recovery_table;",
    )
    .unwrap();
    clock.advance(15_000);
    rig.host.poll_outage_replays();

    for _ in 0..240 {
        clock.advance(15_000);
        rig.host.poll_outage_replays();
    }
    let attempts = host_events(&rig, "alert")
        .iter()
        .filter(|event| event.attrs["kind"] == "outage_replay_failed")
        .count();
    assert_eq!(attempts, 17, "retry attempts during one hour");

    db.execute_batch(
        "DROP VIEW turn_attempts; \
         ALTER TABLE turn_attempts_hidden RENAME TO turn_attempts;",
    )
    .unwrap();
    provider.set_down(false);
    clock.advance(240_000);
    rig.host.poll_outage_replays();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Completed);
    assert_eq!(
        rec.texts()
            .iter()
            .filter(|text| text.as_str() == "answer: are you there?")
            .count(),
        1
    );
    client.shutdown();
}

#[test]
fn a_turn_another_machine_took_in_before_the_database_was_copied_is_left_to_it() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    rig.store.set_machine("old-mac").unwrap();
    let (client, _rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    client.shutdown();
    wait_for("the sense to go", || !rig.host.is_connected("chat"));
    provider.set_down(false);
    rig.store.set_machine("new-mac").unwrap();

    clock.advance(15_000);
    let (client, rec) = connected(&rig, text_caps());
    wait_for("the reconnect's look", || {
        turn(&rig, KEY).0 == TurnStatus::Abandoned
    });
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(provider.runs(), 1, "it isn't answered here");
    assert!(rec.texts().is_empty());
    client.shutdown();
}

#[test]
fn a_turn_whose_answer_already_landed_is_completed_instead_of_run_again() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    // Its answer reached the person meanwhile, say through a same-key retry.
    let out = format!("out:{KEY}:1");
    rig.store
        .begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: &out,
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: true,
                can_reconcile: false,
            },
            START_MS,
        )
        .unwrap();
    rig.store
        .record_receipt(
            &out,
            &json!({"external_message_id": "ext-9", "delivered_at": 1}),
            START_MS,
        )
        .unwrap();
    provider.set_down(false);

    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Completed);
    assert_eq!(provider.runs(), 1, "the model never runs again");
    assert_eq!(rec.texts().len(), 1, "no second answer");
    assert_eq!(host_events(&rig, "turn_already_answered").len(), 1);
    client.shutdown();
}

#[test]
fn the_hosts_own_thread_replays_without_anyone_polling_and_stops_with_it() {
    let provider = Arc::new(Provider::default());
    let (rig, clock) = rig(provider.runner(), |c| {
        c.outage_replay.tick = Some(Duration::from_millis(5));
    });
    let (client, rec) = connected(&rig, text_caps());
    fail_first_attempt(&rig, &client, &provider);
    provider.set_down(false);

    clock.advance(15_000);
    wait_for("the replayed answer", || rec.texts().len() == 2);
    assert!(rig.host.wait_idle(T));
    assert_eq!(rec.texts()[1], "answer: are you there?");
    assert_eq!(turn(&rig, KEY), (TurnStatus::Completed, 2));
    client.shutdown();
    // Joins the thread; a second call finds nothing left to stop.
    rig.host.shutdown();
    rig.host.shutdown();
}

#[test]
fn closing_a_failed_stream_does_not_count_as_telling_the_person() {
    let provider = Arc::new(Provider::default());
    let p = provider.clone();
    let runner = FnRunner::new(move |req, on_delta| {
        on_delta("Hel");
        p.reply(&req.text)
    });
    // One wait, longer than the notice ladder's first step of five minutes.
    let (rig, clock) = rig(runner, |c| c.outage_replay.backoff_ms = vec![301_000]);
    let caps = Capabilities {
        streaming_edits: true,
        ..Capabilities::default()
    };
    let (client, rec) = connected(&rig, caps);
    // Another turn just told this conversation the model is out, so this turn's own notice
    // is held back: all its first attempt sends is the close of its stream.
    rig.host
        .notices()
        .admit_reply(
            &Notice {
                channel: "chat-dm:c1".into(),
                dedupe_key: "provider-outage".into(),
                text: "earlier notice".into(),
            },
            START_MS,
        )
        .unwrap();
    fail_first_attempt(&rig, &client, &provider);
    let first: Vec<_> = rec
        .outbound
        .lock()
        .unwrap()
        .iter()
        .map(|o| o.kind)
        .collect();
    assert_eq!(
        first,
        vec![OutboundKind::StreamStart, OutboundKind::StreamFinal]
    );

    // The replay fails too, and this time the person hears why.
    clock.advance(301_000);
    assert_eq!(rig.host.poll_outage_replays(), 1);
    assert!(rig.host.wait_idle(T));
    let last = rec.outbound.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.kind, OutboundKind::Message);
    assert_eq!(last.idempotency_key, format!("notice:{KEY}:2:2"));
    assert!(last.text.contains("couldn't reach my model"));
    client.shutdown();
}

/// A runner whose first turn parks at `gate` and then takes in what steered it, before it
/// asks `provider`.
fn parks_once(gate: &Arc<Gate>, provider: &Arc<Provider>) -> Arc<FnRunner> {
    let (g, p) = (gate.clone(), provider.clone());
    let parked = AtomicBool::new(false);
    FnRunner::new(move |req, _| {
        if !parked.swap(true, Ordering::SeqCst) {
            g.pass();
            let _ = req.cancel.take_steering();
        }
        p.reply(&req.text)
    })
}

/// Sends `m1` while the model is down, steers it with `m2` while it runs, and waits for the
/// attempt to fail.
fn steer_a_failing_turn(rig: &Rig, client: &SenseClient, gate: &Gate, provider: &Provider) {
    provider.set_down(true);
    client.send_inbound(&dm("m1", "first")).unwrap();
    gate.wait_reached(1);
    client
        .send_inbound(&steering(dm("m2", "and a second thing")))
        .unwrap();
    assert_eq!(host_events(rig, "turn_steered").len(), 1);
    gate.release();
    assert!(rig.host.wait_idle(T));
}

#[test]
fn a_follow_up_the_failed_turn_took_in_is_replayed_after_it() {
    let (gate, provider) = (Arc::new(Gate::default()), Arc::new(Provider::default()));
    let (rig, clock) = rig(parks_once(&gate, &provider), |_| {});
    let (client, rec) = connected(&rig, text_caps());
    steer_a_failing_turn(&rig, &client, &gate, &provider);
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 1));
    assert_eq!(turn(&rig, KEY2), (TurnStatus::Pending, 0));
    assert_eq!(rec.texts().len(), 1);
    // It shares no answer with the failed turn, which may answer before the replay reaches it.
    assert_eq!(rig.host.store().joined_turn(KEY2).unwrap(), None);

    provider.set_down(false);
    clock.advance(15_000);
    assert_eq!(rig.host.poll_outage_replays(), 2);
    assert!(rig.host.wait_idle(T));
    // Each runs as its own turn, in the order they arrived.
    assert_eq!(
        rec.texts()[1..],
        ["answer: first", "answer: and a second thing"]
    );
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Completed);
    assert_eq!(turn(&rig, KEY2).0, TurnStatus::Completed);
    client.shutdown();
}

#[test]
fn a_follow_up_is_given_up_with_the_turn_it_steered() {
    let (gate, provider) = (Arc::new(Gate::default()), Arc::new(Provider::default()));
    let (rig, clock) = rig(parks_once(&gate, &provider), |c| {
        c.max_turn_attempts = 1;
    });
    let (client, rec) = connected(&rig, text_caps());
    steer_a_failing_turn(&rig, &client, &gate, &provider);

    // One attempt is all the turn gets: no promise to pick it up, just that it stopped.
    assert_eq!(turn(&rig, KEY), (TurnStatus::Abandoned, 1));
    assert_eq!(turn(&rig, KEY2).0, TurnStatus::Abandoned);
    assert_eq!(rec.texts().len(), 1);
    assert!(rec.texts()[0].contains("I've stopped trying"));
    let alerts = rig.host.take_alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].key, KEY);

    provider.set_down(false);
    clock.advance(DAY_MS);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(provider.runs(), 1);
    client.shutdown();
}

fn burst_rig(provider: &Arc<Provider>, gate: &Arc<Gate>) -> (Rig, Arc<ManualClock>) {
    let (p, g) = (provider.clone(), gate.clone());
    let runner = FnRunner::new(move |req, _| {
        if req.session_id == "chat-dm:c1#hold" {
            g.pass();
            return TurnReply::Silent;
        }
        p.reply(&req.text)
    });
    rig(runner, |c| c.settle_ms = 300)
}

fn typing_chat(rig: &Rig) -> (SenseClient, Arc<Recorder>) {
    let caps = Capabilities {
        typing: true,
        ..text_caps()
    };
    connected(rig, caps)
}

// Another thread shares this conversation's worker but can't take its messages as
// steering. Hold it until both jobs are queued: the manual clock doesn't stop gather.
fn queue_pair(rig: &Rig, client: &SenseClient, gate: &Gate, n: usize, queue: impl FnOnce()) {
    let mut hold = dm(&format!("hold-{n}"), "hold");
    hold.thread_id = Some("hold".into());
    hold.transport_meta = json!({"mode": QUEUE_MODE});
    client.send_inbound(&hold).unwrap();
    gate.wait_reached(n);
    queue();
    let turns = rig.host.active_turns_snapshot();
    gate.release();
    assert!(
        matches!(turns.as_slice(), [t] if t.queued_count == 2),
        "{turns:?}"
    );
    assert!(rig.host.wait_idle(T));
}

#[test]
fn a_burst_the_model_was_down_for_is_still_one_turn_when_it_is_back() {
    let (gate, provider) = (Arc::new(Gate::default()), Arc::new(Provider::default()));
    let (rig, clock) = burst_rig(&provider, &gate);
    let (client, rec) = typing_chat(&rig);
    provider.set_down(true);
    queue_pair(&rig, &client, &gate, 1, || {
        client.send_inbound(&dm("m1", "flight is 1")).unwrap();
        client.send_inbound(&dm("m2", "**4")).unwrap();
    });
    assert_eq!(keys(&rec), [format!("notice:{KEY}:1:1")]);
    assert!(rec.texts()[0].contains("I'll retry when it's back"));
    assert_eq!(provider.runs(), 1);
    assert_eq!(rig.store.joined_turn(KEY2).unwrap().as_deref(), Some(KEY));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 1));
    assert_eq!(turn(&rig, KEY2), (TurnStatus::Pending, 0));

    provider.set_down(false);
    clock.advance(15_000);
    queue_pair(&rig, &client, &gate, 2, || {
        assert_eq!(rig.host.poll_outage_replays(), 2);
    });
    assert_eq!(rec.texts()[1..], ["answer: flight is 1\n**4"]);
    assert_eq!(turn(&rig, KEY).0, TurnStatus::Completed);
    assert_eq!(turn(&rig, KEY2).0, TurnStatus::Completed);
    clock.advance(DAY_MS);
    assert_eq!(rig.host.poll_outage_replays(), 0);
    assert!(rig.host.wait_idle(T));
    assert_eq!(provider.runs(), 2);
    assert_eq!(
        keys(&rec),
        [format!("notice:{KEY}:1:1"), format!("out:{KEY}:1")]
    );
    assert!(rec.outbound.lock().unwrap().iter().all(|o| {
        o.transport == "chat-dm" && o.conversation_id == "c1" && o.thread_id.is_none()
    }));
    client.shutdown();
}

#[test]
fn separate_bursts_during_an_outage_get_separate_answers() {
    let (gate, provider) = (Arc::new(Gate::default()), Arc::new(Provider::default()));
    let (rig, clock) = burst_rig(&provider, &gate);
    let (client, rec) = typing_chat(&rig);
    provider.set_down(true);
    client.send_inbound(&dm("m1", "first question")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY), (TurnStatus::Pending, 1));
    client.send_inbound(&dm("m2", "second question")).unwrap();
    assert!(rig.host.wait_idle(T));
    assert_eq!(turn(&rig, KEY2), (TurnStatus::Pending, 1));
    assert_eq!(rig.store.joined_turn(KEY2).unwrap(), None);
    assert_eq!(provider.runs(), 2);
    assert_eq!(keys(&rec), [format!("notice:{KEY}:1:1")]);

    provider.set_down(false);
    clock.advance(15_000);
    queue_pair(&rig, &client, &gate, 1, || {
        assert_eq!(rig.host.poll_outage_replays(), 2);
    });
    assert_eq!(
        rec.texts()[1..],
        ["answer: first question", "answer: second question"]
    );
    assert_eq!(turn(&rig, KEY), (TurnStatus::Completed, 2));
    assert_eq!(turn(&rig, KEY2), (TurnStatus::Completed, 2));
    assert_eq!(provider.runs(), 4);
    assert_eq!(
        keys(&rec),
        [
            format!("notice:{KEY}:1:1"),
            format!("out:{KEY}:1"),
            format!("out:{KEY2}:1")
        ]
    );
    client.shutdown();
}
