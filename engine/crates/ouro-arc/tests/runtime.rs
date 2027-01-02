use crate::common::{bundle, store_in};
use crate::patience::PATIENCE;
use ouro_arc::*;
use ouro_core::exec::{Clock, ManualClock, SeqRng, ToolCall, Trust};
use ouro_core::policy::{
    ApprovalAnswer, ApprovalCheckpoint, ApprovalError, ApprovalStore, verify_answer,
};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn inbound<'a>(key: &'a str, payload: &'a serde_json::Value) -> InboundEvent<'a> {
    InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload,
    }
}

#[test]
fn a_send_binding_survives_restart_without_rebinding_to_a_changed_file() {
    let b = bundle();
    let first = store_in(b.path());
    first.bind_send("step-and-call", "file-a").unwrap();
    drop(first);
    let back = store_in(b.path());
    back.bind_send("step-and-call", "file-a").unwrap();
    assert!(back.bind_send("step-and-call", "file-b").is_err());
    assert_eq!(
        back.bound_send("step-and-call").unwrap().as_deref(),
        Some("file-a")
    );
    assert!(back.bound_send("other-step").unwrap().is_none());
}

#[test]
fn a_chat_note_waits_until_a_turn_that_read_it_has_completed() {
    let b = bundle();
    let first = store_in(b.path());
    let payload = json!({"text": "hi"});
    for turn in ["t1", "t2", "t3", "t4"] {
        first.record_inbound(&inbound(turn, &payload), 1).unwrap();
        first.begin_turn(turn, 3, 1).unwrap();
    }
    first.leave_chat_note("chat-a", "m2", "two").unwrap();
    first.leave_chat_note("chat-a", "m1", "one").unwrap();
    first.leave_chat_note("chat-b", "m3", "other").unwrap();
    drop(first);
    let back = store_in(b.path());
    let take = |chat: &str, turn: &str, again: bool| -> Vec<String> {
        let read = back.take_chat_notes(chat, turn, again).unwrap();
        read.into_iter().map(|n| n.note).collect()
    };
    assert_eq!(take("chat-a", "t1", false), ["two", "one"]);
    // Run again, it reads the same notes and leaves a newer one alone.
    back.leave_chat_note("chat-a", "m4", "newer").unwrap();
    assert_eq!(take("chat-a", "t1", true), ["two", "one"]);
    // It never finished, so the next turn reads them all.
    assert_eq!(take("chat-a", "t2", false), ["two", "one", "newer"]);
    // Put back before a step, t2 may be completed by a turn that never saw them.
    back.defer_waiting_turn("t2", 1).unwrap();
    back.complete_turn("t2").unwrap();
    assert_eq!(take("chat-a", "t3", false), ["two", "one", "newer"]);
    // One replaced since it was read is new.
    back.leave_chat_note("chat-a", "m1", "one again").unwrap();
    back.complete_turn("t3").unwrap();
    assert_eq!(take("chat-a", "t4", false), ["one again"]);
    assert_eq!(take("chat-b", "t4", false), ["other"]);
}

#[test]
fn failed_messages_are_settled_with_their_reader_after_a_restart() {
    let b = bundle();
    let first = store_in(b.path());
    for key in ["old", "other", "retrying", "unseen", "reader"] {
        first.record_inbound(&inbound(key, &json!({})), 1).unwrap();
        first.begin_turn(key, 3, 1).unwrap();
        if key != "reader" {
            first.fail_turn(key, "provider unavailable", 3).unwrap();
        }
    }
    first
        .note_failed_turns("reader", &["unseen".into()])
        .unwrap();
    first
        .note_failed_turns("reader", &["old".into(), "other".into(), "retrying".into()])
        .unwrap();
    first
        .record_inbound(&inbound("resend", &json!({})), 2)
        .unwrap();
    first.join_resent("reader", 2).unwrap();
    assert_eq!(
        first.joined_turn("resend").unwrap().as_deref(),
        Some("reader")
    );
    first.fail_turn("reader", "interrupted", 3).unwrap();
    assert_eq!(
        first.turn_attempt("old").unwrap().unwrap().status,
        TurnStatus::Pending
    );
    drop(first);

    let back = store_in(b.path());
    back.begin_turn("retrying", 3, 2).unwrap();
    back.complete_turn("reader").unwrap();
    for key in ["old", "other"] {
        assert_eq!(
            back.turn_attempt(key).unwrap().unwrap().status,
            TurnStatus::Abandoned
        );
    }
    assert_eq!(
        back.turn_attempt("retrying").unwrap().unwrap().status,
        TurnStatus::Running
    );
    assert_eq!(
        back.turn_attempt("unseen").unwrap().unwrap().status,
        TurnStatus::Pending
    );
    assert!(matches!(
        back.note_failed_turns("missing", &["old".into()]),
        Err(ArcError::NotFound { .. })
    ));
    assert!(matches!(
        back.note_failed_turns("reader", &["old".into()]),
        Err(ArcError::Invalid { .. })
    ));
}

#[test]
fn unsettled_turns_with_lists_only_that_chats_open_turns_that_saved_one() {
    let b = bundle();
    let s = store_in(b.path());
    let said = |chat: &str| json!({"params": {"conversation_id": chat}});
    for (key, chat) in [("a", "c1"), ("b", "c1"), ("c", "c1"), ("d", "c2")] {
        s.record_inbound(&inbound(key, &said(chat)), 1).unwrap();
        s.begin_turn(key, 3, 2).unwrap();
        if key != "c" {
            let fact = format!("decisions:turn:{key}");
            s.save_side_effect_payload(&fact, &json!({"of": key}))
                .unwrap();
        }
    }
    let open = |chat| {
        s.unsettled_turns_with("test", chat, "decisions:turn:")
            .unwrap()
    };
    let one = |key: &str| (key.to_string(), json!({"of": key}));
    assert_eq!(open("c1"), [one("a"), one("b")]);
    assert_eq!(open("c2"), [one("d")]);
    // One waiting to run again isn't settled; one that is done is.
    s.fail_turn("a", "cut off", 3).unwrap();
    s.complete_turn("b").unwrap();
    assert_eq!(open("c1"), [one("a")]);
}

#[test]
fn side_effect_payloads_with_lists_only_those_under_the_prefix_that_hold_the_value() {
    let b = bundle();
    let s = store_in(b.path());
    for (key, chat) in [
        ("ask:2", "c1"),
        ("ask:1", "c1"),
        ("ask:3", "c2"),
        ("ask_answer:1", "c1"),
        ("as", "c1"),
    ] {
        s.save_side_effect_payload(key, &json!({"of": key, "chat": chat}))
            .unwrap();
    }
    let found = s.side_effect_payloads_with("ask:", "$.chat", "c1").unwrap();
    let found: Vec<_> = found.iter().map(|p| p["of"].as_str().unwrap()).collect();
    assert_eq!(found, ["ask:1", "ask:2"]);
}

#[test]
fn unsettled_turns_noting_lists_only_that_chats_open_turns_that_noted_text() {
    let b = bundle();
    let s = store_in(b.path());
    for (key, chat, ask) in [
        ("a", "c1", json!({"answers": ["cp-a", {"approved": true}]})),
        ("b", "c1", json!({"answers": null})),
        ("c", "c1", json!(null)),
        ("d", "c2", json!({"answers": ["cp-d", {"approved": true}]})),
    ] {
        let said = json!({"params": {"conversation_id": chat}, "ask": ask});
        s.record_inbound(&inbound(key, &said), 1).unwrap();
    }
    let open = |chat| {
        s.unsettled_turns_noting("test", chat, "$.ask.answers[0]")
            .unwrap()
    };
    assert_eq!(open("c1"), [("a".to_string(), "cp-a".to_string())]);
    assert_eq!(open("c2"), [("d".to_string(), "cp-d".to_string())]);
    s.begin_turn("a", 3, 2).unwrap();
    assert_eq!(open("c1").len(), 1);
    s.complete_turn("a").unwrap();
    assert!(open("c1").is_empty());
}

#[test]
fn duplicate_inbound_burst_yields_exactly_one_fresh() {
    let b = bundle();
    let s = store_in(b.path());
    let payload = json!({"text": "hi"});
    let outcomes: Vec<_> = (0..10)
        .map(|i| s.record_inbound(&inbound("test:m1", &payload), i).unwrap())
        .collect();
    let fresh = outcomes
        .iter()
        .filter(|o| matches!(o, InboundOutcome::Fresh { .. }))
        .count();
    assert_eq!(fresh, 1);
    assert!(matches!(outcomes[0], InboundOutcome::Fresh { seq: 1 }));
    assert!(outcomes[1..].iter().all(|o| *o
        == InboundOutcome::Duplicate {
            turn_status: TurnStatus::Pending
        }));
}

#[test]
fn duplicate_burst_across_threads_yields_one_fresh() {
    let b = bundle();
    let s = store_in(b.path());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let s = s.clone();
            std::thread::spawn(move || {
                s.record_inbound(&inbound("test:burst", &json!({})), 1)
                    .unwrap()
            })
        })
        .collect();
    let fresh = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(|o| matches!(o, InboundOutcome::Fresh { .. }))
        .count();
    assert_eq!(fresh, 1);
}

#[test]
fn last_error_is_why_the_latest_attempt_failed() {
    let b = bundle();
    let s = store_in(b.path());
    let p = json!({});
    let error = |s: &ArcStore, k: &str| s.turn_attempt(k).unwrap().unwrap().last_error;

    // A failure no retry fixes keeps its reason through the completion that settles it.
    s.record_inbound(&inbound("k1", &p), 1).unwrap();
    s.begin_turn("k1", 3, 2).unwrap();
    s.note_turn_error("k1", "HTTP 400: model not supported")
        .unwrap();
    let t = s.turn_attempt("k1").unwrap().unwrap();
    assert_eq!((t.status, t.attempts), (TurnStatus::Running, 1));
    s.complete_turn("k1").unwrap();
    let t = s.turn_attempt("k1").unwrap().unwrap();
    assert_eq!(t.status, TurnStatus::Completed);
    assert_eq!(
        t.last_error.as_deref(),
        Some("HTTP 400: model not supported")
    );

    // A retried turn that then succeeds no longer reads as failed.
    s.record_inbound(&inbound("k2", &p), 3).unwrap();
    s.begin_turn("k2", 3, 3).unwrap();
    s.fail_turn("k2", "provider unavailable", 3).unwrap();
    assert_eq!(error(&s, "k2").as_deref(), Some("provider unavailable"));
    s.begin_turn("k2", 3, 4).unwrap();
    assert_eq!(error(&s, "k2"), None);
    s.complete_turn("k2").unwrap();
    assert_eq!(error(&s, "k2"), None);

    assert!(matches!(
        s.note_turn_error("missing", "x"),
        Err(ArcError::NotFound { .. })
    ));
}

#[test]
fn turn_attempts_are_bounded_and_completed_turns_never_rerun() {
    let b = bundle();
    let s = store_in(b.path());
    let p = json!({});
    s.record_inbound(&inbound("k1", &p), 1).unwrap();
    assert_eq!(
        s.begin_turn("k1", 2, 2).unwrap(),
        TurnStart::Started { attempt: 1 }
    );
    assert_eq!(s.begin_turn("k1", 2, 2).unwrap(), TurnStart::AlreadyRunning);
    assert_eq!(s.fail_turn("k1", "boom", 2).unwrap(), TurnStatus::Pending);
    assert_eq!(
        s.begin_turn("k1", 2, 3).unwrap(),
        TurnStart::Started { attempt: 2 }
    );
    assert_eq!(
        s.fail_turn("k1", "boom again", 2).unwrap(),
        TurnStatus::Abandoned
    );
    assert_eq!(
        s.begin_turn("k1", 2, 4).unwrap(),
        TurnStart::Exhausted { attempts: 2 }
    );
    assert_eq!(
        s.turn_attempt("k1").unwrap().unwrap().last_error.as_deref(),
        Some("boom again")
    );

    s.record_inbound(&inbound("k2", &p), 5).unwrap();
    s.begin_turn("k2", 2, 5).unwrap();
    s.complete_turn("k2").unwrap();
    assert_eq!(
        s.begin_turn("k2", 2, 6).unwrap(),
        TurnStart::AlreadyCompleted
    );
    assert!(s.complete_turn("k2").is_err());
    assert_eq!(
        s.record_inbound(&inbound("k2", &p), 7).unwrap(),
        InboundOutcome::Duplicate {
            turn_status: TurnStatus::Completed
        }
    );
}

#[test]
fn recover_incomplete_replays_under_bound_and_abandons_at_bound() {
    let b = bundle();
    let s = store_in(b.path());
    for (i, k) in ["never-started", "crashed-once", "crashed-twice", "done"]
        .iter()
        .enumerate()
    {
        s.record_inbound(&inbound(k, &json!({"k": k})), i as u64)
            .unwrap();
    }
    s.begin_turn("crashed-once", 2, 10).unwrap();
    s.begin_turn("crashed-twice", 2, 10).unwrap();
    s.fail_turn("crashed-twice", "x", 2).unwrap();
    s.begin_turn("crashed-twice", 2, 11).unwrap();
    s.begin_turn("done", 2, 12).unwrap();
    s.complete_turn("done").unwrap();
    // Crash: two turns were left `running`.
    let rec = s.recover_incomplete(2).unwrap();
    let keys: Vec<_> = rec
        .replay
        .iter()
        .map(|r| (r.inbound_key.as_str(), r.attempts))
        .collect();
    assert_eq!(keys, vec![("never-started", 0), ("crashed-once", 1)]);
    // Recovery says when each turn last started, so a caller can spot a stale one.
    assert_eq!(rec.replay[0].last_started_ms, None);
    assert_eq!(rec.replay[1].last_started_ms, Some(10));
    assert_eq!(rec.replay[0].payload, json!({"k": "never-started"}));
    assert_eq!(rec.abandoned, vec!["crashed-twice".to_string()]);
    assert_eq!(
        s.turn_attempt("crashed-twice").unwrap().unwrap().status,
        TurnStatus::Abandoned
    );
    assert_eq!(
        s.turn_attempt("crashed-once").unwrap().unwrap().status,
        TurnStatus::Pending
    );
    // Recovery is stable: nothing new is abandoned, replays stay replays.
    let again = s.recover_incomplete(2).unwrap();
    assert_eq!(again.replay.len(), 2);
    assert!(again.abandoned.is_empty());
}

#[test]
fn a_turn_knows_the_version_it_last_acted_on() {
    let b = bundle();
    let s = store_in(b.path());
    s.record_inbound(&inbound("k", &json!({"k": "k"})), 1)
        .unwrap();
    let ran_on = || s.turn_ran_on("k").unwrap();
    let ran = |version: &str| Some(version.to_string());
    let next = || {
        s.recover_incomplete(9).unwrap();
        s.begin_turn("k", 9, 10).unwrap();
    };
    assert_eq!(ran_on(), None);
    next();
    s.note_turn_runs("k", "v2-0.0.1").unwrap();
    assert_eq!(ran_on(), ran("v2-0.0.1"), "before its first step ends");
    // It goes on in another version, and is cut off or waits there before it does anything.
    next();
    assert_eq!(ran_on(), ran("v2-0.0.1"));
    s.note_turn_waits("k").unwrap();
    next();
    assert_eq!(ran_on(), ran("v2-0.0.1"), "a wait is no step");
    s.note_turn_step("k", "v2-0.0.2").unwrap();
    assert_eq!(ran_on(), ran("v2-0.0.2"));
    // A version from before this was noted finishes a step, and says only that.
    next();
    let old = "UPDATE inbound_journal SET payload = json_set(payload, '$.stepped', 4)";
    rusqlite::Connection::open(bundle_db_path(b.path()))
        .unwrap()
        .execute(old, [])
        .unwrap();
    assert_eq!(ran_on(), None);
    // Nor does a wait after that bring back what was noted before it.
    next();
    s.note_turn_waits("k").unwrap();
    assert_eq!(ran_on(), None);
    s.note_turn_runs("k", "v2-0.0.2").unwrap();
    assert_eq!(ran_on(), ran("v2-0.0.2"));
}

#[test]
fn a_kept_call_result_lasts_until_its_step_is_saved() {
    let b = bundle();
    let s = store_in(b.path());
    s.record_inbound(&inbound("k", &json!({"k": "k"})), 1)
        .unwrap();
    s.begin_turn("k", 2, 10).unwrap();
    assert!(s.kept_call_results("k").unwrap().is_empty());
    let (first, second) = (json!({"id": "a"}), json!({"id": "b"}));
    s.keep_call_result("k", 1, &first).unwrap();
    s.keep_call_result("k", 1, &second).unwrap();
    let kept = s.kept_call_results("k").unwrap();
    assert_eq!(kept, [first.clone(), second]);
    assert!(s.kept_call_results("other").unwrap().is_empty());
    s.note_turn_step("k", "v2-0.0.1").unwrap();
    assert!(s.kept_call_results("k").unwrap().is_empty());
    // One that no later step is saved for goes with the turn, and none comes after its end.
    s.keep_call_result("k", 1, &first).unwrap();
    s.complete_turn("k").unwrap();
    assert!(s.kept_call_results("k").unwrap().is_empty());
    s.keep_call_result("k", 1, &first).unwrap();
    assert!(s.kept_call_results("k").unwrap().is_empty());
}

#[test]
fn kept_call_results_block_no_turn_and_outlive_none() {
    let b = bundle();
    let s = store_in(b.path());
    for key in ["running", "over"] {
        s.record_inbound(&inbound(key, &json!({})), 1).unwrap();
        s.begin_turn(key, 9, 10).unwrap();
        s.keep_call_result(key, 1, &json!({"id": "a"})).unwrap();
    }
    let db = rusqlite::Connection::open(bundle_db_path(b.path())).unwrap();
    // As an older version ends a turn: it doesn't know of the kept results.
    db.execute(
        "UPDATE turn_attempts SET status = 'completed' WHERE inbound_key = 'over'",
        [],
    )
    .unwrap();
    s.recover_incomplete(9).unwrap();
    assert_eq!(s.kept_call_results("running").unwrap().len(), 1);
    assert!(s.kept_call_results("over").unwrap().is_empty());

    // A given-up turn can be taken up again. What its dead attempt still says isn't kept then.
    s.note_outage("running", true, 20).unwrap();
    s.fail_turn("running", "offline", 0).unwrap();
    s.recover_incomplete(9).unwrap();
    s.reopen_after_outage("running", 30).unwrap();
    s.begin_turn("running", 9, 40).unwrap();
    s.keep_call_result("running", 1, &json!({"id": "late"}))
        .unwrap();
    let kept = s.kept_call_results("running").unwrap();
    assert_eq!(kept, [json!({"id": "a"})]);

    db.execute(
        "UPDATE runtime_blobs SET body = '{}' WHERE key = 'call_results:running'",
        [],
    )
    .unwrap();
    // Nobody can say which calls these were of, only that there were some.
    assert_eq!(s.kept_call_results("running").unwrap(), [json!(null)]);
}

#[test]
fn only_starts_since_the_last_finished_step_count_toward_the_bound() {
    let b = bundle();
    let s = store_in(b.path());
    s.record_inbound(&inbound("k", &json!({"k": "k"})), 1)
        .unwrap();
    for start in 1..=5 {
        let started = TurnStart::Started { attempt: start };
        assert_eq!(s.begin_turn("k", 2, 10).unwrap(), started);
        s.note_turn_step("k", "v2-0.0.1").unwrap();
        assert_eq!(s.recover_incomplete(2).unwrap().replay.len(), 1);
    }
    for start in 6..=7 {
        let started = TurnStart::Started { attempt: start };
        assert_eq!(s.begin_turn("k", 2, 10).unwrap(), started);
        let turn = s.turn_attempt("k").unwrap().unwrap();
        assert_eq!((turn.attempts, turn.fruitless), (start, start - 5));
        let status = s.fail_turn("k", "down", 2).unwrap();
        let last = start == 7;
        assert_eq!(status == TurnStatus::Abandoned, last, "{status:?}");
    }
}

/// Releases can come out every few minutes, and one model call or command can outlast several.
#[test]
fn a_turn_that_only_updates_cut_off_is_never_given_up() {
    let b = bundle();
    let s = store_in(b.path());
    for key in ["cut", "done"] {
        s.record_inbound(&inbound(key, &json!({"k": key})), 1)
            .unwrap();
    }
    s.begin_turn("done", 2, 10).unwrap();
    s.complete_turn("done").unwrap();
    for start in 1..=5 {
        let started = TurnStart::Started { attempt: start };
        assert_eq!(s.begin_turn("cut", 2, 10).unwrap(), started);
        s.note_update_cuts_turns().unwrap();
        assert_eq!(s.recover_incomplete(2).unwrap().replay.len(), 1);
    }
    // One that stops the daemon itself still is, whatever cuts it off in between.
    for start in [6, 8] {
        let started = TurnStart::Started { attempt: start };
        assert_eq!(s.begin_turn("cut", 2, 10).unwrap(), started);
        let over = s.recover_incomplete(2).unwrap().abandoned;
        assert_eq!(over.is_empty(), start == 6, "{over:?}");
        if start == 6 {
            assert_eq!(
                s.begin_turn("cut", 2, 10).unwrap(),
                TurnStart::Started { attempt: 7 }
            );
            // Noted twice, as when a restart is asked for again, it still spares one start.
            s.note_update_cuts_turns().unwrap();
            s.note_update_cuts_turns().unwrap();
            assert_eq!(s.turn_attempt("cut").unwrap().unwrap().fruitless, 1);
            assert_eq!(s.recover_incomplete(2).unwrap().replay.len(), 1);
        }
    }
    assert_eq!(s.turn_attempt("done").unwrap().unwrap().fruitless, 1);
}

/// launchd starts a release that crashes again and again, before anything can put it back.
#[test]
fn starts_on_a_build_that_is_on_trial_do_not_count() {
    let b = bundle();
    let trial = Arc::new(AtomicBool::new(true));
    let asked = Arc::clone(&trial);
    let s = store_in(b.path()).with_trial(Arc::new(move || asked.load(Ordering::SeqCst)));
    let start = |key: &str| s.begin_turn(key, 2, 10).unwrap();
    let fruitless = |key: &str| s.turn_attempt(key).unwrap().unwrap().fruitless;
    for key in ["cut", "fails", "breaks"] {
        s.record_inbound(&inbound(key, &json!({"k": key})), 1)
            .unwrap();
    }
    for attempt in 1..=5 {
        assert_eq!(start("cut"), TurnStart::Started { attempt });
        // An update that also cuts it off doesn't take a second start away.
        if attempt % 2 == 0 {
            s.note_update_cuts_turns().unwrap();
        }
        assert_eq!(start_again(&s, "cut"), 0);
        // Every turn fails on it, though the daemon lives.
        assert_eq!(start("fails"), TurnStart::Started { attempt });
        assert_eq!(fruitless("fails"), 0);
        let status = s.fail_turn("fails", "down", 2).unwrap();
        assert_ne!(status, TurnStatus::Abandoned);
    }
    // One start on trial, and then it stops a good build itself.
    assert_eq!(start("breaks"), TurnStart::Started { attempt: 1 });
    assert_eq!(start_again(&s, "breaks"), 0);
    trial.store(false, Ordering::SeqCst);
    for (key, before) in [("cut", 5), ("breaks", 1)] {
        for more in 1..=2 {
            let attempt = before + more;
            assert_eq!(start(key), TurnStart::Started { attempt });
            assert_eq!(fruitless(key), more, "{key}");
            let over = s.recover_incomplete(2).unwrap().abandoned;
            assert_eq!(over.iter().any(|t| t == key), more == 2);
        }
    }
    let error = "a turn that asks for no further try gets none, on trial or not";
    trial.store(true, Ordering::SeqCst);
    s.record_inbound(&inbound("last", &json!({})), 1).unwrap();
    start("last");
    let status = s.fail_turn("last", error, 0).unwrap();
    assert_eq!(status, TurnStatus::Abandoned);
}

/// An update that cuts a turn off moves `stepped` without a step.
#[test]
fn a_turn_cut_off_by_several_updates_still_knows_the_version_it_last_acted_on() {
    let b = bundle();
    let s = store_in(b.path());
    s.record_inbound(&inbound("k", &json!({})), 1).unwrap();
    s.begin_turn("k", 9, 10).unwrap();
    s.note_turn_step("k", "v2-0.0.1").unwrap();
    for _ in 0..3 {
        s.note_update_cuts_turns().unwrap();
        s.recover_incomplete(9).unwrap();
        s.begin_turn("k", 9, 10).unwrap();
        assert_eq!(s.turn_ran_on("k").unwrap().as_deref(), Some("v2-0.0.1"));
    }
    // A version from before this was noted finishes a step, and the next update cuts it off.
    rusqlite::Connection::open(bundle_db_path(b.path()))
        .unwrap()
        .execute(
            "UPDATE inbound_journal SET payload = json_set(payload, '$.stepped', 4)",
            [],
        )
        .unwrap();
    s.recover_incomplete(9).unwrap();
    s.begin_turn("k", 9, 10).unwrap();
    s.note_update_cuts_turns().unwrap();
    assert_eq!(s.turn_ran_on("k").unwrap(), None);
}

/// The next start gets its number, and may be on a version that doesn't note what it is.
#[test]
fn a_start_that_is_put_back_leaves_no_version_to_the_next_one() {
    let b = bundle();
    let s = store_in(b.path());
    s.record_inbound(&inbound("k", &json!({})), 1).unwrap();
    s.begin_turn("k", 9, 10).unwrap();
    s.note_turn_runs("k", "v2-0.0.2").unwrap();
    s.defer_waiting_turn("k", 1).unwrap();
    assert_eq!(s.turn_ran_on("k").unwrap().as_deref(), Some("v2-0.0.2"));
    s.begin_turn("k", 9, 10).unwrap();
    rusqlite::Connection::open(bundle_db_path(b.path()))
        .unwrap()
        .execute(
            "UPDATE inbound_journal SET payload = json_set(payload, '$.stepped', 1)",
            [],
        )
        .unwrap();
    assert_eq!(s.turn_ran_on("k").unwrap(), None);
}

/// The next start gets the number of one that was put back.
#[test]
fn a_spared_start_that_is_put_back_spares_no_other() {
    let b = bundle();
    let trial = Arc::new(AtomicBool::new(false));
    let asked = Arc::clone(&trial);
    let s = store_in(b.path()).with_trial(Arc::new(move || asked.load(Ordering::SeqCst)));
    let start = |attempt: u32, on_trial: bool| {
        trial.store(on_trial, Ordering::SeqCst);
        let started = s.begin_turn("k", 3, 10).unwrap();
        assert_eq!(started, TurnStart::Started { attempt });
    };
    let counted = || {
        let turn = s.turn_attempt("k").unwrap().unwrap();
        (turn.attempts, turn.fruitless)
    };
    s.record_inbound(&inbound("k", &json!({})), 1).unwrap();
    start(1, true);
    s.defer_waiting_turn("k", 1).unwrap();
    assert_eq!(counted(), (0, 0));
    start(1, false);
    assert_eq!(counted(), (1, 1));
    s.recover_incomplete(3).unwrap();
    for on_trial in [true, false] {
        start(2, on_trial);
        s.note_update_cuts_turns().unwrap();
        assert_eq!(counted(), (2, 1));
        s.defer_waiting_turn("k", 2).unwrap();
        assert_eq!(counted(), (1, 1));
    }
    let has_stepped = || {
        let replay = s.recover_incomplete(3).unwrap().replay;
        let (turn, found) = (s.turn_attempt("k").unwrap().unwrap(), &replay[0]);
        assert_eq!(turn.has_stepped, found.has_stepped());
        turn.has_stepped
    };
    // One start let off and another put back: free starts are no steps.
    start(2, true);
    assert!(!has_stepped());
    start(3, true);
    s.defer_waiting_turn("k", 3).unwrap();
    assert_eq!((counted(), has_stepped()), ((2, 1), false));
    start(3, false);
    s.note_turn_step("k", "v2-0.0.1").unwrap();
    assert!(has_stepped());
    start(4, true);
    assert_eq!((counted(), has_stepped()), ((4, 0), true));
}

/// A start that finished a step stays counted as a start, on trial or not.
#[test]
fn a_start_that_finished_a_step_is_not_put_back() {
    let b = bundle();
    let s = store_in(b.path()).with_trial(Arc::new(|| true));
    s.record_inbound(&inbound("k", &json!({})), 1).unwrap();
    s.begin_turn("k", 3, 10).unwrap();
    s.note_turn_step("k", "v2-0.0.1").unwrap();
    s.note_update_cuts_turns().unwrap();
    s.defer_waiting_turn("k", 1).unwrap();
    let turn = s.turn_attempt("k").unwrap().unwrap();
    assert_eq!((turn.attempts, turn.fruitless), (1, 0));
}

/// The counted starts of `key` once a new daemon has taken its running turn up.
fn start_again(s: &ArcStore, key: &str) -> u32 {
    let found = s.recover_incomplete(2).unwrap();
    let turn = found.replay.iter().find(|t| t.inbound_key == key).unwrap();
    turn.fruitless()
}

#[test]
fn recovery_says_which_turns_failed_and_which_process_ran_them() {
    let b = bundle();
    let s = store_in(b.path());
    let payload = json!({"session": "desk", "owner": {"boot": "first"}});
    for k in ["cut-off", "failed"] {
        s.record_inbound(&inbound(k, &payload), 1).unwrap();
        s.begin_turn(k, 3, 10).unwrap();
    }
    s.set_turn_owner("cut-off", &json!({"boot": "second"}))
        .unwrap();
    s.fail_turn("failed", "provider down", 3).unwrap();

    let found = s.recover_incomplete_where(3, |t| t.last_error.is_none());
    let replay = found.unwrap().replay;
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].inbound_key, "cut-off");
    assert_eq!(
        replay[0].payload,
        json!({"session": "desk", "owner": {"boot": "second"}})
    );
}

#[test]
fn scoped_recovery_leaves_declined_turns_exactly_as_they_were() {
    let b = bundle();
    let s = store_in(b.path());
    for (i, (k, owner)) in [
        ("mine-crashed", "a"),
        ("mine-live", "a"),
        ("mine-last-try-live", "a"),
        ("theirs-live", "b"),
    ]
    .iter()
    .enumerate()
    {
        s.record_inbound(&inbound(k, &json!({"owner": owner})), i as u64)
            .unwrap();
    }
    for k in ["mine-crashed", "mine-live", "theirs-live"] {
        s.begin_turn(k, 2, 10).unwrap();
    }
    s.begin_turn("mine-last-try-live", 2, 10).unwrap();
    s.fail_turn("mine-last-try-live", "x", 2).unwrap();
    s.begin_turn("mine-last-try-live", 2, 11).unwrap();
    let live = ["mine-live", "mine-last-try-live"];
    let rec = s
        .recover_incomplete_where(2, |t| {
            t.payload["owner"] == "a" && !live.contains(&t.inbound_key.as_str())
        })
        .unwrap();
    let keys: Vec<_> = rec.replay.iter().map(|r| r.inbound_key.as_str()).collect();
    assert_eq!(keys, vec!["mine-crashed"]);
    assert!(
        rec.abandoned.is_empty(),
        "a live last attempt is not abandoned"
    );
    for k in ["mine-live", "mine-last-try-live", "theirs-live"] {
        assert_eq!(
            s.turn_attempt(k).unwrap().unwrap().status,
            TurnStatus::Running,
            "{k} keeps running under its worker"
        );
        s.complete_turn(k).unwrap();
    }
}

#[test]
fn an_already_answered_pending_turn_can_be_settled_without_running() {
    let b = bundle();
    let s = store_in(b.path());
    for k in ["answered", "abandoned"] {
        s.record_inbound(&inbound(k, &json!({})), 1).unwrap();
    }
    s.begin_turn("answered", 3, 10).unwrap();
    s.recover_incomplete(3).unwrap();
    assert_eq!(
        s.turn_attempt("answered").unwrap().unwrap().status,
        TurnStatus::Pending
    );
    s.complete_turn("answered").unwrap();
    let done = s.turn_attempt("answered").unwrap().unwrap();
    assert_eq!((done.status, done.attempts), (TurnStatus::Completed, 1));
    assert_eq!(
        s.begin_turn("answered", 3, 11).unwrap(),
        TurnStart::AlreadyCompleted
    );
    // Terminal turns stay terminal.
    assert!(s.complete_turn("answered").is_err());
    s.begin_turn("abandoned", 1, 10).unwrap();
    s.recover_incomplete(1).unwrap();
    assert!(s.complete_turn("abandoned").is_err());
    assert_eq!(
        s.turn_attempt("abandoned").unwrap().unwrap().status,
        TurnStatus::Abandoned
    );
}

fn attempt<'a>(key: &'a str, idem: bool, reconcile: bool) -> SideEffectAttempt<'a> {
    SideEffectAttempt {
        idempotency_key: key,
        action: "send_message",
        digest: "digest-1",
        supports_idempotency: idem,
        can_reconcile: reconcile,
    }
}

#[test]
fn a_new_attempt_does_not_inherit_a_previous_send_warning() {
    let b = bundle();
    let store = store_in(b.path());
    let mut send = attempt("restart", false, false);
    send.action = "sense.outbound";
    let payload = json!({"transport":"imessage","conversation_id":"room","text":"hello"});
    let begin = |at| {
        store
            .begin_side_effect_with_payload(&send, &payload, None, at)
            .unwrap()
    };
    begin(1);
    store
        .unconfirmed_send("restart", "first timeout", true, 2)
        .unwrap();
    store.clear_side_effect("restart", 3).unwrap();
    begin(4);
    store.withdraw_side_effect("restart", 5).unwrap();
    let prior = store.checked_sends("imessage:room").unwrap();
    assert_eq!(prior.len(), 1);
    assert_eq!(prior[0].kind, ouro_arc::MomentKind::Unconfirmed);
    assert!(prior[0].text.contains("first timeout"));
    begin(6);
    store
        .unconfirmed_send("restart", "connection closed", false, 7)
        .unwrap();
    let (_, warnings) = store.failures_since(1).unwrap();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].reason.as_deref(), Some("connection closed"));
}

#[test]
fn a_refusal_before_handoff_cannot_clear_a_newer_attempt_or_a_lost_answer() {
    let b = bundle();
    let store = store_in(b.path());
    let key = "tool:send_message:test";
    let mut send = attempt(key, true, false);
    send.action = "sense.outbound";
    assert!(store.send_never_left(key).unwrap());
    store.begin_side_effect(&send, 1).unwrap();
    assert!(!store.send_never_left(key).unwrap());
    let newer = store.retry_with_same_key(key, 2).unwrap();
    for attempt in [Some(1), Some(newer), None] {
        assert!(!store.record_failed_send(key, attempt, "closed", 3).unwrap());
    }
    assert!(store.expire_attempt(key, newer, 4).unwrap());
    assert!(!store.record_failed_send(key, Some(1), "closed", 5).unwrap());
    assert_eq!(
        store.get_side_effect(key).unwrap().unwrap().status,
        SideEffectStatus::Unknown
    );
    assert!(!store.flag(&format!("refused:{key}")).unwrap());
    assert!(!store.send_never_left(key).unwrap());
    send.idempotency_key = "cleared";
    store.begin_side_effect(&send, 6).unwrap();
    store.clear_side_effect("cleared", 7).unwrap();
    assert!(!store.send_never_left("cleared").unwrap());
}

#[test]
fn an_expired_or_replaced_recovery_cannot_publish_a_late_receipt() {
    let b = bundle();
    let store = store_in(b.path());
    let other = store_in(b.path());
    let key = "tool:send_message:test";
    store
        .begin_side_effect(&attempt(key, true, false), 1)
        .unwrap();
    let generation = store.retry_with_same_key(key, 2).unwrap();
    let late = json!({"external_message_id":"late"});
    other.retry_with_same_key(key, 3).unwrap();
    assert!(store.retry_planned_attempt(key, generation, 4).is_err());
    assert!(!store.expire_attempt(key, generation, 4).unwrap());
    assert!(store.record_attempt_refusal(key, generation, 4).is_err());
    assert!(
        store
            .record_attempt_receipt(key, generation, &late, 4)
            .is_err()
    );
    assert_eq!(
        store.get_side_effect(key).unwrap().unwrap().status,
        SideEffectStatus::Attempted
    );
    assert!(other.expire_attempt(key, generation + 1, 5).unwrap());
    assert!(
        store
            .record_attempt_refusal(key, generation + 1, 6)
            .is_err()
    );
    assert!(
        store
            .record_attempt_receipt(key, generation + 1, &late, 6)
            .is_err()
    );
    let row = store.get_side_effect(key).unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Unknown);
    assert!(row.receipt.is_none());
}

/// One part of an answer landed and a later one may not have: the message is still owed, and so
/// is one that joined its turn, until the lost part turns out to have arrived.
#[test]
fn a_message_is_owed_while_any_part_of_its_answer_is_unconfirmed() {
    let b = bundle();
    let s = store_in(b.path());
    let payload = json!({"params": {"conversation_id": "c", "content_blocks": [{"kind":"text","text":"Hi"}]}});
    for key in ["a:1", "a:2"] {
        s.record_inbound(&inbound(key, &payload), 98).unwrap();
    }
    s.begin_turn("a:1", 1, 99).unwrap();
    s.join_turn("a:1", "a:2", 99).unwrap();
    assert_eq!(s.joined_turn("a:2").unwrap().as_deref(), Some("a:1"));
    assert_eq!(s.joined_turn("a:1").unwrap(), None);
    for part in ["out:a:1:1", "out:a:1:2"] {
        s.begin_side_effect(&attempt(part, false, false), 100)
            .unwrap();
    }
    s.record_receipt("out:a:1:1", &json!({}), 101).unwrap();
    s.complete_turn("a:1").unwrap();
    s.complete_turn("a:2").unwrap();
    assert!(s.owed_inbound(0).unwrap().is_empty(), "still being sent");

    s.quarantine_side_effect("out:a:1:2", 102).unwrap();
    let owed = s.owed_inbound(0).unwrap();
    let keys: Vec<_> = (owed[0].messages.iter())
        .map(|m| (m.inbound_key.as_str(), m.last_error.as_deref()))
        .collect();
    let lost = Some(ouro_arc::REPLY_UNCONFIRMED);
    assert_eq!(keys, [("a:1", lost), ("a:2", lost)]);

    s.record_receipt("out:a:1:2", &json!({}), 103).unwrap();
    assert!(s.owed_inbound(0).unwrap().is_empty());
}

#[test]
fn a_refusal_settles_a_reply_on_any_attempt() {
    let b = bundle();
    let s = store_in(b.path());
    let payload = json!({"params": {"conversation_id": "ended", "content_blocks": [{"kind":"text","text":"Hi"}]}});
    s.record_inbound(&inbound("call", &payload), 98).unwrap();
    s.begin_turn("call", 1, 99).unwrap();
    s.begin_side_effect(&attempt("reply", true, false), 100)
        .unwrap();
    // Recovery reaches the model's attempt limit before the outbound retry runs.
    assert_eq!(s.recover_incomplete(1).unwrap().abandoned, ["call"]);
    assert_eq!(s.owed_inbound(0).unwrap().len(), 1);
    s.retry_with_same_key("reply", 101).unwrap();
    s.record_refusal("reply", Some("call"), 102).unwrap();
    assert_eq!(
        s.get_side_effect("reply").unwrap().unwrap().status,
        SideEffectStatus::Cleared
    );
    assert!(s.owed_inbound(0).unwrap().is_empty());
    assert!(s.recover_side_effects(103).unwrap().is_empty());
    assert!(s.record_refusal("reply", None, 104).is_err());
}

#[test]
fn attempted_without_receipt_is_never_blindly_retried() {
    let b = bundle();
    let s = store_in(b.path());
    assert_eq!(
        s.begin_side_effect(&attempt("idem", true, false), 100)
            .unwrap(),
        AttemptOutcome::Started { attempt: 1 }
    );
    s.begin_side_effect(&attempt("readable", false, true), 101)
        .unwrap();
    s.begin_side_effect(&attempt("blind", false, false), 102)
        .unwrap();
    s.begin_side_effect(&attempt("done", false, false), 103)
        .unwrap();
    s.record_receipt("done", &json!({"message_id": "m-9"}), 104)
        .unwrap();

    // A second begin for the same key does not authorise another write.
    match s
        .begin_side_effect(&attempt("blind", false, false), 105)
        .unwrap()
    {
        AttemptOutcome::Existing(r) => assert_eq!(r.status, SideEffectStatus::Attempted),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        s.begin_side_effect(
            &SideEffectAttempt {
                digest: "other",
                ..attempt("blind", false, false)
            },
            105
        )
        .unwrap_err(),
        ArcError::DigestMismatch { .. }
    ));

    // Crash, then recovery.
    let rec = s.recover_side_effects(200).unwrap();
    let decisions: Vec<_> = rec
        .iter()
        .map(|r| (r.idempotency_key.as_str(), r.decision))
        .collect();
    assert_eq!(
        decisions,
        vec![
            ("idem", RecoveryDecision::RetrySameKey),
            ("readable", RecoveryDecision::NeedsReconcile),
            ("blind", RecoveryDecision::Unknown),
        ]
    );
    assert_eq!(
        s.get_side_effect("blind").unwrap().unwrap().status,
        SideEffectStatus::Unknown
    );
    assert_eq!(
        s.get_side_effect("done").unwrap().unwrap().receipt,
        Some(json!({"message_id": "m-9"}))
    );
    // `unknown` is parked: a second recovery does not hand it out again.
    assert_eq!(s.recover_side_effects(201).unwrap().len(), 2);

    // Same-key retry only for idempotent targets.
    assert_eq!(s.retry_with_same_key("idem", 202).unwrap(), 2);
    assert!(s.retry_with_same_key("readable", 202).is_err());
    assert!(s.retry_with_same_key("blind", 202).is_err());

    // Reconcile paths.
    assert_eq!(
        s.reconcile("readable", ReconcileResult::NotFound, 203)
            .unwrap(),
        SideEffectStatus::Cleared
    );
    assert_eq!(
        s.begin_side_effect(&attempt("readable", false, true), 204)
            .unwrap(),
        AttemptOutcome::Started { attempt: 2 }
    );
    assert_eq!(
        s.reconcile("readable", ReconcileResult::Found(json!({"id": 1})), 205)
            .unwrap(),
        SideEffectStatus::Receipt
    );
    assert!(
        s.reconcile("blind", ReconcileResult::NotFound, 206)
            .is_err()
    );

    // An unknown send counts only while fresh.
    assert_eq!(s.failing_counts(100).unwrap().1, 1);
    assert_eq!(s.failing_counts(207).unwrap().1, 0);
    s.record_receipt("idem", &json!({"ok": true}), 209).unwrap();
    s.record_receipt("idem", &json!({"ok": true}), 210).unwrap();
    assert!(
        s.list_side_effects(Some(SideEffectStatus::Attempted))
            .unwrap()
            .is_empty()
    );

    // Visible in the flight recorder.
    let events = s.flight_events(&day_from_ms(100)).unwrap();
    let names: Vec<_> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"side_effect.attempted".to_string()));
    assert!(names.contains(&"side_effect.unknown".to_string()));
    assert!(names.contains(&"side_effect.receipt".to_string()));
    assert!(names.contains(&"side_effect.cleared".to_string()));
}

#[test]
fn a_send_an_older_build_gave_up_on_is_unknown_again_and_any_other_stays_cleared() {
    let b = bundle();
    let s = store_in(b.path());
    let gave_up_at = 90_000_000;
    for key in ["given up", "refused", "cleared", "tried again"] {
        s.begin_side_effect(&attempt(key, false, false), 100)
            .unwrap();
    }
    s.record_refusal("refused", None, gave_up_at).unwrap();
    s.clear_side_effect("cleared", gave_up_at).unwrap();
    let conn = rusqlite::Connection::open(s.path()).unwrap();
    for key in ["given up", "tried again"] {
        conn.execute(
            "UPDATE side_effect_journal SET status = 'cleared', resolved_at_ms = ?1 \
             WHERE idempotency_key = ?2",
            rusqlite::params![gave_up_at as i64, key],
        )
        .unwrap();
        s.append_flight_event(
            &day_from_ms(gave_up_at),
            &json!({"event": "side_effect.given_up", "idempotency_key": key, "at_ms": gave_up_at}),
        )
        .unwrap();
    }
    // Made again since, and the target said that one never happened.
    s.begin_side_effect(&attempt("tried again", false, false), gave_up_at + 1)
        .unwrap();
    s.clear_side_effect("tried again", gave_up_at + 2).unwrap();

    assert_eq!(s.restore_given_up().unwrap(), 1);
    assert_eq!(s.restore_given_up().unwrap(), 0);
    let row = s.get_side_effect("given up").unwrap().unwrap();
    assert_eq!(row.status, SideEffectStatus::Unknown);
    assert_eq!(s.failing_counts(101).unwrap().1, 0, "not news again");
    for key in ["refused", "cleared", "tried again"] {
        let row = s.get_side_effect(key).unwrap().unwrap();
        assert_eq!(row.status, SideEffectStatus::Cleared, "{key}");
    }
}

#[test]
fn side_effect_attempt_survives_crash_before_receipt() {
    let b = bundle();
    let s = store_in(b.path());
    s.begin_side_effect(&attempt("k", false, false), 1).unwrap();
    std::mem::forget(s);
    let s = store_in(b.path());
    let rec = s.recover_side_effects(2).unwrap();
    assert_eq!(rec[0].decision, RecoveryDecision::Unknown);
}

pub(super) fn checkpoint(now: u64) -> ApprovalCheckpoint {
    let call = ToolCall {
        id: "call-1".into(),
        name: "send".into(),
        input: json!({"to": "x"}),
    };
    ApprovalCheckpoint::new(
        &SeqRng::default(),
        "bundle",
        "sess-1",
        &call,
        now,
        1000,
        0,
        vec![],
    )
}

#[test]
fn approval_store_round_trip_and_single_use_via_core_trait() {
    let b = bundle();
    let s = store_in(b.path());
    let store: &dyn ApprovalStore = &s;
    let cp = checkpoint(0);
    store.put(&cp).unwrap();
    assert_eq!(store.get(&cp.id).unwrap().unwrap(), cp);
    assert_eq!(store.get("missing").unwrap(), None);
    assert_eq!(s.list_approvals(None).unwrap().len(), 1);
    assert_eq!(s.list_approvals(Some(500)).unwrap().len(), 1);
    assert_eq!(s.list_approvals(Some(1_000)).unwrap().len(), 0);

    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let bad = ApprovalAnswer {
        digest: "0".repeat(64),
        ..answer.clone()
    };
    assert_eq!(
        verify_answer(store, &bad, 10).unwrap_err(),
        ApprovalError::DigestMismatch
    );
    assert!(
        store.get(&cp.id).unwrap().is_some(),
        "a bad answer must not burn the approval"
    );
    assert_eq!(verify_answer(store, &answer, 10).unwrap(), cp);
    assert!(
        store.get(&cp.id).unwrap().is_none(),
        "remove makes it single use"
    );
    assert!(matches!(
        verify_answer(store, &answer, 11).unwrap_err(),
        ApprovalError::Unknown(_)
    ));

    // The ledger is durable across a reopen.
    let cp2 = checkpoint(5);
    store.put(&cp2).unwrap();
    drop(s);
    assert_eq!(store_in(b.path()).get(&cp2.id).unwrap().unwrap(), cp2);
}

#[test]
fn expired_approvals_are_purged() {
    let b = bundle();
    let s = store_in(b.path());
    s.put(&checkpoint(0)).unwrap();
    assert_eq!(s.purge_expired_approvals(999).unwrap(), 0);
    assert_eq!(s.purge_expired_approvals(1000).unwrap(), 1);
}

fn job(id: &str, pid: u32) -> NewJob {
    NewJob {
        job_id: id.into(),
        pid,
        pgid: Some(pid),
        start_time_ns: 1_000 + u64::from(pid),
        start_unix_us: Some(1_798_500_000_000_000 + u64::from(pid)),
        command: "sleep 1".into(),
        sandbox_profile: "default".into(),
        log_path: format!("state/jobs/{id}.log"),
        source: ouro_arc::Source::default(),
    }
}

#[test]
fn a_background_job_keeps_its_place_on_this_machine_only() {
    let b = bundle();
    let s = store_in(b.path());
    let source = ouro_arc::Source::session("teams:room#one", Some(41));
    let mut started = job("local", 17);
    started.source = source.clone();
    s.register_job(&started).unwrap();
    s.set_job_status("local", 1, JobStatus::Exited, Some(0))
        .unwrap();
    drop(s);
    let s = store_in(b.path());
    assert_eq!(s.job_source("local").unwrap(), source);
    let unknown = ouro_arc::Source::default();
    assert_eq!(s.job_source("from-before").unwrap(), unknown);
    let ask = |sql: &str| s.query_readonly(sql, Default::default()).unwrap().rows;
    let keys = "WHERE key GLOB 'job_source:*'";
    for table in ["runtime_blobs", "main.runtime_blobs"] {
        assert!(ask(&format!("SELECT key, body FROM {table} {keys}")).is_empty());
    }
    for table in [
        r#""MAIN"."runtime_blobs""#,
        "main . Runtime_Blobs",
        "[main].[runtime_blobs]",
        "`main`.'runtime_blobs'",
        "\u{feff}main.\u{feff}runtime_blobs",
        "'é' AS n, * FROM main/* it's */.-- \"\n runtime_blobs",
    ] {
        let from = match table.contains(" FROM ") {
            true => format!("SELECT {table}"),
            false => format!("SELECT * FROM {table}"),
        };
        assert!(ask(&format!("{from} {keys}")).is_empty(), "{table}");
        let named = format!("WITH found AS ({from} {keys}) SELECT * FROM found");
        assert!(ask(&named).is_empty(), "{table}");
    }
    // It reads the table and not itself, and nothing that SQLite refuses is made to work.
    let own = "WITH runtime_blobs AS (SELECT * FROM\"main\".runtime_blobs) \
               SELECT * FROM runtime_blobs WHERE key GLOB 'job_source:*'";
    assert!(ask(own).is_empty());
    let twice = "SELECT * FROM main.main.runtime_blobs";
    assert!(s.query_readonly(twice, Default::default()).is_err());
    let quoted = "SELECT 'main.runtime_blobs' AS said FROM runtime_blobs LIMIT 1";
    assert!(ask(quoted).is_empty());
    s.set_machine("mini").unwrap();
    assert_eq!(ask("SELECT rowid, key FROM runtime_blobs").len(), 1);
    assert_eq!(ask(quoted), [json!({"said": "main.runtime_blobs"})]);
    ouro_arc::export_snapshots(&s, b.path()).unwrap();
    let mut folders = vec![b.path().join("arc")];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(!text.contains("teams:room"), "{}", path.display());
            }
        }
    }
}

#[test]
fn shell_session_ids_agree_across_connections_but_not_independent_stores() {
    let a = bundle();
    let b = bundle();
    let session = "chat:123456789";
    let start = std::sync::Barrier::new(2);
    let first_use = |store: ArcStore| {
        start.wait();
        store.shell_session_id(session).unwrap()
    };
    let id = std::thread::scope(|scope| {
        let first = store_in(a.path());
        let second = store_in(a.path());
        let worker = scope.spawn(|| first_use(first));
        let id = first_use(second);
        assert_eq!(worker.join().unwrap(), id);
        id
    });
    assert_eq!(store_in(a.path()).shell_session_id(session).unwrap(), id);
    assert_ne!(store_in(b.path()).shell_session_id(session).unwrap(), id);
}

#[test]
fn a_damaged_shell_session_salt_is_reported_instead_of_changing_ids() {
    let b = bundle();
    let store = store_in(b.path());
    store.shell_session_id("cli").unwrap();
    let db = rusqlite::Connection::open(store.path()).unwrap();
    for bad in [String::new(), "z".repeat(64)] {
        db.execute(
            "UPDATE runtime_blobs SET body = json_quote(?1) WHERE key = 'shell_session_salt'",
            [bad],
        )
        .unwrap();
        assert!(matches!(
            store.shell_session_id("cli"),
            Err(ArcError::CorruptRow { .. })
        ));
    }
}

#[test]
fn restart_marks_orphaned_jobs_dead() {
    let b = bundle();
    let s = store_in(b.path());
    s.register_job(&job("job-alive", 10)).unwrap();
    s.register_job(&job("job-gone", 11)).unwrap();
    s.register_job(&job("job-reused-pid", 12)).unwrap();
    s.register_job(&job("job-finished", 13)).unwrap();
    s.set_job_status("job-finished", 1, JobStatus::Exited, Some(0))
        .unwrap();
    assert!(matches!(
        s.set_job_status("job-finished", 1, JobStatus::Killed, None)
            .unwrap_err(),
        ArcError::Conflict {
            expected: 1,
            actual: 2,
            ..
        }
    ));

    // Liveness oracle: pid 10 is the same process; pid 12 was reused (start time differs).
    let dead = s.mark_orphans_dead(&|j| j.pid == 10).unwrap();
    assert_eq!(
        dead,
        vec!["job-gone".to_string(), "job-reused-pid".to_string()]
    );
    assert_eq!(
        s.get_job("job-alive").unwrap().unwrap().status,
        JobStatus::Running
    );
    assert_eq!(
        s.get_job("job-gone").unwrap().unwrap().status,
        JobStatus::Dead
    );
    assert_eq!(
        s.get_job("job-finished").unwrap().unwrap().exit_code,
        Some(0)
    );
    assert_eq!(s.list_jobs(Some(JobStatus::Running)).unwrap().len(), 1);
    assert!(s.mark_orphans_dead(&|_| false).unwrap() == vec!["job-alive".to_string()]);
    let rec = s.get_job("job-alive").unwrap().unwrap();
    assert_eq!(rec.start_unix_us, Some(1_798_500_000_000_010));
    assert_eq!(
        (rec.pgid, rec.start_time_ns, rec.sandbox_profile.as_str()),
        (Some(10), 1010, "default")
    );
}

#[test]
fn process_identity_legacy_jobs_are_read_only_until_writable_migration() {
    let b = bundle();
    let s = store_in(b.path());
    s.register_job(&job("job-legacy", 10)).unwrap();
    let path = s.path().to_path_buf();
    drop(s);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("ALTER TABLE jobs DROP COLUMN start_unix_us")
        .unwrap();
    let reader = ArcStore::open_for_status(&path).unwrap().unwrap();
    assert_eq!(
        reader.get_job("job-legacy").unwrap().unwrap().start_unix_us,
        None
    );
    assert_eq!(reader.list_jobs(None).unwrap().len(), 1);
    let native: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name='start_unix_us')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!native, "status must not migrate");
    drop(reader);
    let migrated = store_in(b.path());
    assert_eq!(
        migrated
            .get_job("job-legacy")
            .unwrap()
            .unwrap()
            .start_unix_us,
        None
    );
    migrated.register_job(&job("job-native", 11)).unwrap();
    drop(migrated);
    assert_eq!(
        store_in(b.path())
            .get_job("job-native")
            .unwrap()
            .unwrap()
            .start_unix_us,
        Some(1_798_500_000_000_011),
    );
}

#[test]
fn notices_dedup_and_rate_limit_with_manual_clock() {
    let b = bundle();
    let s = store_in(b.path());
    let clock = ManualClock::new(1_000_000);
    let policy = NoticePolicy {
        dedup_window_ms: 60_000,
        rate_window_ms: 10_000,
        rate_limit: 2,
    };
    let admit = |ch: &str, key: &str| s.admit_notice(ch, key, clock.now_ms(), &policy).unwrap();

    assert_eq!(admit("teams", "quota"), NoticeDecision::Send);
    assert_eq!(admit("teams", "quota"), NoticeDecision::Duplicate);
    assert_eq!(admit("teams", "quota"), NoticeDecision::Duplicate);
    assert_eq!(s.suppressed_count("teams", "quota").unwrap(), 2);
    assert_eq!(admit("other-channel", "quota"), NoticeDecision::Send);
    assert_eq!(admit("teams", "digest"), NoticeDecision::Send);
    // Duplicates did not consume rate budget; the third distinct notice is limited.
    assert_eq!(admit("teams", "error-1"), NoticeDecision::RateLimited);
    assert_eq!(admit("teams", "error-1"), NoticeDecision::RateLimited);

    clock.advance(10_000);
    assert_eq!(
        admit("teams", "error-1"),
        NoticeDecision::Send,
        "new window, and the limited notice was never marked sent"
    );
    assert_eq!(
        admit("teams", "quota"),
        NoticeDecision::Duplicate,
        "dedup window still open"
    );
    clock.advance(60_000);
    assert_eq!(
        admit("teams", "quota"),
        NoticeDecision::Send,
        "dedup window expired"
    );
    assert_eq!(s.prune_notice_dedup(clock.now_ms() + 1).unwrap(), 4);
}

#[test]
fn backoff_ladder_widens_summarizes_and_survives_reopen() {
    const MIN: u64 = 60_000;
    let b = bundle();
    let s = store_in(b.path());
    let p = BackoffPolicy::default();
    let at = |t: u64| {
        s.admit_backoff_notice("teams", "provider-429", t * MIN, &p)
            .unwrap()
    };

    assert_eq!(at(0), BackoffDecision::Send { summarized: 0 });
    assert_eq!(
        at(1),
        BackoffDecision::Suppressed {
            next_allowed_ms: 5 * MIN
        }
    );
    assert_eq!(
        at(4),
        BackoffDecision::Suppressed {
            next_allowed_ms: 5 * MIN
        }
    );
    // Step 2 (15 min), carrying the two held back, count cleared.
    assert_eq!(at(5), BackoffDecision::Send { summarized: 2 });
    assert_eq!(
        at(19),
        BackoffDecision::Suppressed {
            next_allowed_ms: 20 * MIN
        }
    );
    drop(s);
    let s = store_in(b.path());
    let at = |t: u64| {
        s.admit_backoff_notice("teams", "provider-429", t * MIN, &p)
            .unwrap()
    };
    assert_eq!(at(20), BackoffDecision::Send { summarized: 1 });
    assert_eq!(at(80), BackoffDecision::Send { summarized: 0 });
    // 6h cap repeats.
    assert_eq!(at(440), BackoffDecision::Send { summarized: 0 });
    assert_eq!(
        at(441),
        BackoffDecision::Suppressed {
            next_allowed_ms: 800 * MIN
        }
    );
    assert!(s.clear_backoff("teams", "provider-429").unwrap());
    assert_eq!(at(442), BackoffDecision::Send { summarized: 0 });
    assert!(!s.clear_backoff("teams", "other").unwrap());
}

#[test]
fn backoff_is_scoped_per_channel_and_key() {
    let b = bundle();
    let s = store_in(b.path());
    let p = BackoffPolicy::default();
    assert!(matches!(
        s.admit_backoff_notice("a", "k", 0, &p).unwrap(),
        BackoffDecision::Send { .. }
    ));
    assert!(matches!(
        s.admit_backoff_notice("b", "k", 1, &p).unwrap(),
        BackoffDecision::Send { .. }
    ));
    assert!(matches!(
        s.admit_backoff_notice("a", "j", 1, &p).unwrap(),
        BackoffDecision::Send { .. }
    ));
    assert!(matches!(
        s.admit_backoff_notice("a", "k", 2, &p).unwrap(),
        BackoffDecision::Suppressed { .. }
    ));
}

#[test]
fn control_flags_persist() {
    let b = bundle();
    let s = store_in(b.path());
    assert!(!s.flag("paused").unwrap());
    s.set_flag("paused", true, 5).unwrap();
    drop(s);
    let s = store_in(b.path());
    assert!(s.flag("paused").unwrap());
    s.set_flag("paused", false, 6).unwrap();
    assert!(!s.flag("paused").unwrap());
}

#[test]
fn a_pause_beside_the_database_stands_until_a_later_choice() {
    let b = bundle();
    let s = store_in(b.path());
    s.set_flag("paused", false, 10).unwrap();
    ouro_arc::save_pause_beside_db(b.path(), true, 20).unwrap();
    assert!(s.flag("paused").unwrap());
    assert!(!s.flag("paused:mail").unwrap(), "it is about nothing else");
    // A resume asked for before the pause lands after it.
    assert!(!s.set_flag_if_newer("paused", false, 15).unwrap());
    s.set_flag("paused", false, 15).unwrap();
    assert!(s.flag("paused").unwrap());
    // An older choice doesn't replace the one beside the database either.
    ouro_arc::save_pause_beside_db(b.path(), false, 19).unwrap();
    assert!(s.flag("paused").unwrap());

    let copy = b.path().join("elsewhere/ouro.db");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    s.backup_to(&copy).unwrap();
    assert!(ArcStore::open(&copy).unwrap().flag("paused").unwrap());

    assert!(s.set_flag_if_newer("paused", false, 21).unwrap());
    assert!(!s.flag("paused").unwrap());
}

#[test]
fn delayed_flags_keep_request_order_across_connections() {
    let b = bundle();
    let daemon = store_in(b.path());
    let cli = store_in(b.path());
    assert!(daemon.set_flag_if_newer("paused", true, 10).unwrap());
    cli.set_flag("paused", false, 20).unwrap();
    assert!(!daemon.set_flag_if_newer("paused", true, 15).unwrap());
    assert!(!daemon.set_flag_if_newer("paused", true, 20).unwrap());
    assert!(!cli.flag("paused").unwrap());
    assert!(daemon.set_flag_if_newer("paused", true, 21).unwrap());
    assert!(cli.flag("paused").unwrap());
}

#[test]
fn side_effect_payload_is_kept_once_per_key() {
    let b = bundle();
    let s = store_in(b.path());
    assert_eq!(s.side_effect_payload("k").unwrap(), None);
    s.save_side_effect_payload("k", &json!({"text": "first"}))
        .unwrap();
    s.save_side_effect_payload("k", &json!({"text": "second"}))
        .unwrap();
    assert_eq!(
        s.side_effect_payload("k").unwrap(),
        Some(json!({"text": "first"}))
    );
}

#[test]
fn concurrent_sqlite_connections_cas_pending_to_executing_allows_exactly_one_winner() {
    use ouro_core::policy::ApprovalStage;
    use std::sync::{Arc, Barrier};

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());

    for round in 0..10u64 {
        let mut cp = checkpoint(round * 10);
        cp.id = format!("appr-cas-round-{round}");
        store_a.put(&cp).unwrap();

        let seen_a = store_a
            .get_approval_with_generation(&cp.id)
            .unwrap()
            .unwrap();
        let seen_b = store_b
            .get_approval_with_generation(&cp.id)
            .unwrap()
            .unwrap();
        assert_eq!(seen_a.generation, 1);
        assert_eq!(seen_b.generation, 1);
        assert!(seen_a.checkpoint.stage.is_pending());
        assert!(seen_b.checkpoint.stage.is_pending());

        let mut executing = cp.clone();
        executing.stage = ApprovalStage::executing_unowned(true);

        let barrier = Arc::new(Barrier::new(2));
        let sa = store_a.clone();
        let sb = store_b.clone();
        let ba = Arc::clone(&barrier);
        let bb = Arc::clone(&barrier);
        let ea = executing.clone();
        let eb = executing.clone();

        let t1 = std::thread::spawn(move || {
            ba.wait();
            sa.compare_and_swap_approval(seen_a.generation, &ea)
                .unwrap()
        });
        let t2 = std::thread::spawn(move || {
            bb.wait();
            sb.compare_and_swap_approval(seen_b.generation, &eb)
                .unwrap()
        });

        let w1 = t1.join().unwrap();
        let w2 = t2.join().unwrap();
        assert_eq!(
            usize::from(w1) + usize::from(w2),
            1,
            "round {round}: strictly one SQLite connection must win Pending -> Executing CAS"
        );
        let after = store_a
            .get_approval_with_generation(&cp.id)
            .unwrap()
            .unwrap();
        assert_eq!(after.generation, 2);
        assert_eq!(
            after.checkpoint.stage,
            ApprovalStage::executing_unowned(true)
        );
    }
}

#[test]
fn concurrent_sqlite_resume_turn_executes_consequential_tool_at_most_once() {
    use ouro_core::exec::{
        CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, StopReason,
        ToolContext, ToolExecutor, ToolOutcome,
    };
    use ouro_core::hooks::Hooks;
    use ouro_core::message::{ContentBlock, Effect, Message, ToolDescriptor};
    use ouro_core::policy::{PolicyEngine, StoredApproval};
    use ouro_core::redact::SecretRedactor;
    use ouro_core::telemetry::NullSink;
    use ouro_core::turn::{
        TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, resume_turn_durable, run_turn,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    struct BarrierApprovalStore {
        inner: ArcStore,
        barrier: Arc<Barrier>,
    }

    impl ApprovalStore for BarrierApprovalStore {
        fn put(&self, c: &ApprovalCheckpoint) -> std::result::Result<(), ApprovalError> {
            self.inner.put(c)
        }

        fn get(&self, id: &str) -> std::result::Result<Option<ApprovalCheckpoint>, ApprovalError> {
            self.inner.get(id)
        }

        fn get_with_generation(
            &self,
            id: &str,
        ) -> std::result::Result<Option<StoredApproval>, ApprovalError> {
            let res = self.inner.get_with_generation(id)?;
            if res
                .as_ref()
                .is_some_and(|s| s.checkpoint.stage.is_pending())
            {
                // Synchronize both racing claimants after reading Pending at generation 1.
                self.barrier.wait();
            }
            Ok(res)
        }

        fn compare_and_swap(
            &self,
            expected_generation: u64,
            updated: &ApprovalCheckpoint,
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner.compare_and_swap(expected_generation, updated)
        }

        fn compare_and_swap_many(
            &self,
            updates: &[(u64, &ApprovalCheckpoint)],
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner.compare_and_swap_many(updates)
        }

        fn remove_if_generation(
            &self,
            id: &str,
            expected_generation: u64,
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner.remove_if_generation(id, expected_generation)
        }

        fn list_session(
            &self,
            session_id: &str,
        ) -> std::result::Result<Vec<ApprovalCheckpoint>, ApprovalError> {
            self.inner.list_session(session_id)
        }

        fn remove(&self, id: &str) -> std::result::Result<(), ApprovalError> {
            self.inner.remove(id)
        }

        fn record_disposition(
            &self,
            checkpoint_id: &str,
            disposition: ouro_core::policy::ApprovalDisposition,
        ) -> std::result::Result<(), ApprovalError> {
            self.inner.record_disposition(checkpoint_id, disposition)
        }

        fn disposition(
            &self,
            checkpoint_id: &str,
        ) -> std::result::Result<Option<ouro_core::policy::ApprovalDisposition>, ApprovalError>
        {
            self.inner.disposition(checkpoint_id)
        }

        fn retire_with_disposition(
            &self,
            id: &str,
            disposition: ouro_core::policy::ApprovalDisposition,
        ) -> std::result::Result<(), ApprovalError> {
            self.inner.retire_with_disposition(id, disposition)
        }

        fn retire_if_generation_with_disposition(
            &self,
            id: &str,
            expected_generation: u64,
            disposition: ouro_core::policy::ApprovalDisposition,
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner
                .retire_if_generation_with_disposition(id, expected_generation, disposition)
        }

        fn retire_many_with_dispositions(
            &self,
            entries: &[(&str, u64, ouro_core::policy::ApprovalDisposition)],
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner.retire_many_with_dispositions(entries)
        }

        fn retire_and_update_atomic(
            &self,
            retirements: &[(&str, u64, ouro_core::policy::ApprovalDisposition)],
            updates: &[(u64, &ApprovalCheckpoint)],
        ) -> std::result::Result<bool, ApprovalError> {
            self.inner.retire_and_update_atomic(retirements, updates)
        }
    }

    struct DeployModel;
    impl ModelExecutor for DeployModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            let has_result = req.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            });
            let events = if has_result {
                vec![
                    Ok(ModelEvent::TextDelta("deployed".into())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
            } else {
                vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "call-1",
                        "deploy",
                        json!({"release": "v1"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ]
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    struct CountingDeploy(Arc<AtomicUsize>);
    impl ToolExecutor for CountingDeploy {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("deploy", "Deploy", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
            ]
        }

        fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            if !ctx.approved {
                return ToolOutcome::error("not approved");
            }
            let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            ToolOutcome::ok(format!("run-{n}"))
        }
    }

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());
    let runs = Arc::new(AtomicUsize::new(0));
    let clock = ManualClock::new(100);
    let rng = SeqRng::default();
    let cancel = CancelToken::new();
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let redactor = SecretRedactor::new();
    let tool = CountingDeploy(Arc::clone(&runs));
    let model = DeployModel;

    let mut cfg = TurnConfig::new("bundle", "sess-race", "outward", "test-model");
    cfg.trust = Trust::Family;
    let deps = TurnDeps {
        model: &model,
        tools: &tool,
        hooks: &hooks,
        policy: &policy,
        approvals: &store_a,
        telemetry: &NullSink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };

    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) =
        run_turn(&deps, &cfg, &mut history, Message::user_text("ship")).unwrap()
    else {
        panic!("expected awaiting approval");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };

    let barrier = Arc::new(Barrier::new(2));
    let spawn_claimant = |store: ArcStore| {
        let barrier = Arc::clone(&barrier);
        let runs = Arc::clone(&runs);
        let mut h = history.clone();
        let ans = answer.clone();
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            let wrapped = BarrierApprovalStore {
                inner: store,
                barrier,
            };
            let clock = ManualClock::new(100);
            let rng = SeqRng::default();
            let cancel = CancelToken::new();
            let hooks = Hooks::empty();
            let policy = PolicyEngine::default();
            let redactor = SecretRedactor::new();
            let tool = CountingDeploy(runs);
            let model = DeployModel;
            let deps = TurnDeps {
                model: &model,
                tools: &tool,
                hooks: &hooks,
                policy: &policy,
                approvals: &wrapped,
                telemetry: &NullSink,
                redactor: &redactor,
                clock: &clock,
                rng: &rng,
                cancel: &cancel,
            };
            resume_turn_durable(&deps, &cfg, &mut h, &ans, TurnObserver::default(), None)
        })
    };

    let t1 = spawn_claimant(store_a);
    let t2 = spawn_claimant(store_b);
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    let mut winners = 0usize;
    let mut conflicts = 0usize;
    for report in [r1, r2] {
        match report.result {
            Ok(TurnOutcome::Completed { ref text, .. }) => {
                assert_eq!(text, "deployed");
                assert!(report.checkpoint_retired);
                winners += 1;
            }
            Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_))) => {
                assert!(!report.checkpoint_retired);
                conflicts += 1;
            }
            other => panic!("unexpected concurrent resume result: {other:?}"),
        }
    }
    assert_eq!(winners, 1, "strictly one claimant must win");
    assert_eq!(
        conflicts, 1,
        "the losing claimant must fail closed with AlreadyClaimed"
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "consequential tool must execute at most once across concurrent SQLite connections"
    );
}

#[test]
fn live_executing_owner_blocks_competing_sqlite_recovery_and_preserves_real_result() {
    use ouro_core::exec::{
        CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, StopReason,
        ToolContext, ToolExecutor, ToolOutcome,
    };
    use ouro_core::hooks::Hooks;
    use ouro_core::message::{ContentBlock, Effect, Message, ToolDescriptor};
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage, PolicyEngine};
    use ouro_core::redact::SecretRedactor;
    use ouro_core::telemetry::NullSink;
    use ouro_core::turn::{
        TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, resume_turn_durable,
        resume_turn_durable_with_liveness, run_turn,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    struct ResultModel;
    impl ModelExecutor for ResultModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            let result = req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                    _ => None,
                });
            let events = match result {
                Some(r) => vec![
                    Ok(ModelEvent::TextDelta(format!("result:{r}"))),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ],
                None => vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "call-live",
                        "deploy",
                        json!({"release": "v2"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ],
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    struct HoldingDeploy {
        runs: Arc<AtomicUsize>,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl ToolExecutor for HoldingDeploy {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("deploy", "Deploy", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
            ]
        }

        fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            if !ctx.approved {
                return ToolOutcome::error("not approved");
            }
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(PATIENCE);
            }
            let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
            ToolOutcome::ok(format!("real-run-{n}"))
        }
    }

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());
    let runs = Arc::new(AtomicUsize::new(0));
    let clock = ManualClock::new(10_000);
    let rng = SeqRng::default();
    let cancel = CancelToken::new();
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let redactor = SecretRedactor::new();
    let setup_tool = HoldingDeploy {
        runs: Arc::clone(&runs),
        entered: Mutex::new(None),
        release: Mutex::new(None),
    };
    let model = ResultModel;
    let mut cfg = TurnConfig::new("bundle", "sess-live-owner", "outward", "test-model");
    cfg.trust = Trust::Family;
    let deps = TurnDeps {
        model: &model,
        tools: &setup_tool,
        hooks: &hooks,
        policy: &policy,
        approvals: &store_a,
        telemetry: &NullSink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };

    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) =
        run_turn(&deps, &cfg, &mut history, Message::user_text("ship")).unwrap()
    else {
        panic!("expected awaiting approval");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };

    // Process 1 claims Pending -> Executing and pauses mid-flight inside the tool.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let p1_store = store_a.clone();
    let p1_runs = Arc::clone(&runs);
    let mut p1_history = history.clone();
    let p1_answer = answer.clone();
    let p1_cfg = cfg.clone();
    let p1 = std::thread::spawn(move || {
        let clock = ManualClock::new(10_000);
        let rng = SeqRng::default();
        let cancel = CancelToken::new();
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let tool = HoldingDeploy {
            runs: p1_runs,
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        };
        let model = ResultModel;
        let deps = TurnDeps {
            model: &model,
            tools: &tool,
            hooks: &hooks,
            policy: &policy,
            approvals: &p1_store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: &clock,
            rng: &rng,
            cancel: &cancel,
        };
        resume_turn_durable(
            &deps,
            &p1_cfg,
            &mut p1_history,
            &p1_answer,
            TurnObserver::default(),
            None,
        )
    });

    entered_rx
        .recv_timeout(PATIENCE)
        .expect("Process 1 entered tool execution");

    let mid_flight = store_b
        .get_approval_with_generation(&cp.id)
        .unwrap()
        .expect("checkpoint still in SQLite during live execution");
    assert!(matches!(
        mid_flight.checkpoint.stage,
        ApprovalStage::Executing {
            approved: true,
            owner_pid,
            lease_expires_at_ms,
            ..
        } if owner_pid == std::process::id() && lease_expires_at_ms > 10_000
    ));

    // Process 2 reads Executing on a second SQLite connection while Process 1 is alive:
    // MUST refuse recovery with AlreadyClaimed without mutating or retiring the checkpoint.
    let mut p2_history = history.clone();
    let p2_deps = TurnDeps {
        approvals: &store_b,
        ..deps
    };
    let p2_report = resume_turn_durable_with_liveness(
        &p2_deps,
        &cfg,
        &mut p2_history,
        &answer,
        TurnObserver::default(),
        None,
        &|_| true,
    );
    assert!(matches!(
        p2_report.result,
        Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
    ));
    assert!(!p2_report.checkpoint_retired);
    assert!(p2_report.disposition.is_none());
    let still_executing = store_b
        .get_approval_with_generation(&cp.id)
        .unwrap()
        .expect("Process 2 must NOT retire live Executing checkpoint");
    assert_eq!(still_executing.generation, mid_flight.generation);
    assert!(matches!(
        still_executing.checkpoint.stage,
        ApprovalStage::Executing { approved: true, .. }
    ));
    assert_eq!(store_b.approval_disposition(&cp.id).unwrap(), None);

    // Release Process 1: it finishes execution, wins Executing -> Executed CAS, preserves its
    // real tool result, records Executed in shared ArcStore, and retires the checkpoint cleanly.
    let _ = release_tx.send(());
    let p1_report = p1.join().unwrap();
    assert!(
        matches!(
            p1_report.result,
            Ok(TurnOutcome::Completed { ref text, .. }) if text == "result:real-run-1"
        ),
        "{p1_report:?}"
    );
    assert!(p1_report.checkpoint_retired);
    assert_eq!(p1_report.disposition, Some(ApprovalDisposition::Executed));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(store_a.get(&cp.id).unwrap().is_none());
    assert_eq!(
        store_a.approval_disposition(&cp.id).unwrap(),
        Some(ApprovalDisposition::Executed)
    );
}

#[test]
fn expired_lease_with_active_in_process_claim_blocks_sqlite_recovery_and_preserves_real_result() {
    use ouro_core::exec::{
        CancelToken, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream, StopReason,
        ToolContext, ToolExecutor, ToolOutcome,
    };
    use ouro_core::hooks::Hooks;
    use ouro_core::message::{ContentBlock, Effect, Message, ToolDescriptor};
    use ouro_core::policy::{
        ApprovalDisposition, ApprovalStage, DEFAULT_EXECUTION_LEASE_MS, PolicyEngine,
    };
    use ouro_core::redact::SecretRedactor;
    use ouro_core::telemetry::NullSink;
    use ouro_core::turn::{
        TurnConfig, TurnDeps, TurnError, TurnObserver, TurnOutcome, resume_turn_durable,
        resume_turn_durable_with_liveness, run_turn,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    struct ResultModel;
    impl ModelExecutor for ResultModel {
        fn complete(
            &self,
            req: &ModelRequest,
            _cancel: &CancelToken,
        ) -> std::result::Result<ModelStream, ModelError> {
            let result = req
                .messages
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                    _ => None,
                });
            let events = match result {
                Some(r) => vec![
                    Ok(ModelEvent::TextDelta(format!("result:{r}"))),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ],
                None => vec![
                    Ok(ModelEvent::Block(ContentBlock::tool_use(
                        "call-exp-live",
                        "deploy",
                        json!({"release": "v3"}),
                    ))),
                    Ok(ModelEvent::Stop(StopReason::ToolUse)),
                ],
            };
            Ok(Box::new(events.into_iter()))
        }
    }

    struct HoldingDeploy {
        runs: Arc<AtomicUsize>,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl ToolExecutor for HoldingDeploy {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("deploy", "Deploy", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
            ]
        }

        fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
            if !ctx.approved {
                return ToolOutcome::error("not approved");
            }
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(PATIENCE);
            }
            let n = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
            ToolOutcome::ok(format!("real-expired-lease-run-{n}"))
        }
    }

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());
    let runs = Arc::new(AtomicUsize::new(0));
    let clock = ManualClock::new(10_000);
    let rng = SeqRng::default();
    let cancel = CancelToken::new();
    let hooks = Hooks::empty();
    let policy = PolicyEngine::default();
    let redactor = SecretRedactor::new();
    let setup_tool = HoldingDeploy {
        runs: Arc::clone(&runs),
        entered: Mutex::new(None),
        release: Mutex::new(None),
    };
    let model = ResultModel;
    let mut cfg = TurnConfig::new("bundle", "sess-expired-live-claim", "outward", "test-model");
    cfg.trust = Trust::Family;
    let deps = TurnDeps {
        model: &model,
        tools: &setup_tool,
        hooks: &hooks,
        policy: &policy,
        approvals: &store_a,
        telemetry: &NullSink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };

    let mut history = Vec::new();
    let TurnOutcome::AwaitingApproval(cp) =
        run_turn(&deps, &cfg, &mut history, Message::user_text("ship")).unwrap()
    else {
        panic!("expected awaiting approval");
    };
    let answer = ApprovalAnswer {
        checkpoint_id: cp.id.clone(),
        digest: cp.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let p1_store = store_a.clone();
    let p1_runs = Arc::clone(&runs);
    let mut p1_history = history.clone();
    let p1_answer = answer.clone();
    let p1_cfg = cfg.clone();
    let p1 = std::thread::spawn(move || {
        let clock = ManualClock::new(10_000);
        let rng = SeqRng::default();
        let cancel = CancelToken::new();
        let hooks = Hooks::empty();
        let policy = PolicyEngine::default();
        let redactor = SecretRedactor::new();
        let tool = HoldingDeploy {
            runs: p1_runs,
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        };
        let model = ResultModel;
        let deps = TurnDeps {
            model: &model,
            tools: &tool,
            hooks: &hooks,
            policy: &policy,
            approvals: &p1_store,
            telemetry: &NullSink,
            redactor: &redactor,
            clock: &clock,
            rng: &rng,
            cancel: &cancel,
        };
        resume_turn_durable(
            &deps,
            &p1_cfg,
            &mut p1_history,
            &p1_answer,
            TurnObserver::default(),
            None,
        )
    });

    entered_rx
        .recv_timeout(PATIENCE)
        .expect("Process 1 entered tool execution");

    let mid_flight = store_b
        .get_approval_with_generation(&cp.id)
        .unwrap()
        .expect("checkpoint still in SQLite during live execution");

    // Process 2 runs with a clock well PAST lease expiry: the active in-process claim guard
    // MUST still protect Process 1 and return AlreadyClaimed without entering crash recovery.
    let expired_clock = ManualClock::new(10_000 + DEFAULT_EXECUTION_LEASE_MS + 60_000);
    let mut p2_history = history;
    let p2_deps = TurnDeps {
        approvals: &store_b,
        clock: &expired_clock,
        ..deps
    };
    let p2_report = resume_turn_durable_with_liveness(
        &p2_deps,
        &cfg,
        &mut p2_history,
        &answer,
        TurnObserver::default(),
        None,
        &|_| false,
    );
    assert!(matches!(
        p2_report.result,
        Err(TurnError::Approval(ApprovalError::AlreadyClaimed(_)))
    ));
    assert!(!p2_report.checkpoint_retired);
    assert!(p2_report.disposition.is_none());
    let still_executing = store_b
        .get_approval_with_generation(&cp.id)
        .unwrap()
        .expect("expired lease must NOT let Process 2 retire active in-process claim");
    assert_eq!(still_executing.generation, mid_flight.generation);
    assert!(matches!(
        still_executing.checkpoint.stage,
        ApprovalStage::Executing { approved: true, .. }
    ));
    assert_eq!(store_b.approval_disposition(&cp.id).unwrap(), None);

    // Release Process 1: wins completion CAS and preserves real result.
    let _ = release_tx.send(());
    let p1_report = p1.join().unwrap();
    assert!(
        matches!(
            p1_report.result,
            Ok(TurnOutcome::Completed { ref text, .. }) if text == "result:real-expired-lease-run-1"
        ),
        "{p1_report:?}"
    );
    assert!(p1_report.checkpoint_retired);
    assert_eq!(p1_report.disposition, Some(ApprovalDisposition::Executed));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(store_a.get(&cp.id).unwrap().is_none());
    assert_eq!(
        store_a.approval_disposition(&cp.id).unwrap(),
        Some(ApprovalDisposition::Executed)
    );
}

#[test]
fn side_effect_payload_approval_identity_is_atomic_write_once_and_upgrades_v3() {
    use rusqlite::Connection;

    // 1. Existing legacy/unidentified row (`LegacyUnknown`) MUST remain immutable:
    //    a later write with an approval identity cannot overwrite payload OR attach identity.
    let b = bundle();
    let s = store_in(b.path());
    s.save_side_effect_payload("legacy-key", &json!({"text": "card A"}))
        .unwrap();
    let initial = s
        .side_effect_payload_with_approval("legacy-key")
        .unwrap()
        .expect("legacy payload stored");
    assert_eq!(initial.payload, json!({"text": "card A"}));
    assert_eq!(initial.kind, SideEffectPayloadKind::LegacyUnknown);
    assert_eq!(initial.approval(), None);

    let attached = s
        .save_side_effect_payload_with_approval(
            "legacy-key",
            &json!({"text": "card B"}),
            Some(("cp-b", "dig-b")),
        )
        .unwrap();
    assert!(
        !attached,
        "must not insert or attach identity onto an already-existing payload row"
    );
    let after_attempt = s
        .side_effect_payload_with_approval("legacy-key")
        .unwrap()
        .expect("legacy payload preserved");
    assert_eq!(after_attempt.payload, json!({"text": "card A"}));
    assert_eq!(after_attempt.kind, SideEffectPayloadKind::LegacyUnknown);
    assert_eq!(
        after_attempt.approval(),
        None,
        "legacy row's NULL approval identity must stay immutable"
    );

    // 1b. Conclusive non-approval row preserves NonApproval write-once and rejects attaching
    //     an approval identity later.
    assert!(
        s.save_side_effect_payload_with_approval("plain-key", &json!({"text": "hello"}), None)
            .unwrap()
    );
    assert!(
        !s.save_side_effect_payload_with_approval(
            "plain-key",
            &json!({"text": "card B"}),
            Some(("cp-b", "dig-b")),
        )
        .unwrap()
    );
    let plain = s
        .side_effect_payload_with_approval("plain-key")
        .unwrap()
        .unwrap();
    assert_eq!(plain.payload, json!({"text": "hello"}));
    assert_eq!(plain.kind, SideEffectPayloadKind::NonApproval);
    assert_eq!(plain.approval(), None);

    // 2. Atomic write-once approval row preserves BOTH payload AND (checkpoint_id, digest).
    let inserted = s
        .save_side_effect_payload_with_approval(
            "card-a-key",
            &json!({"text": "card A"}),
            Some(("cp-a", "dig-a")),
        )
        .unwrap();
    assert!(inserted);
    let overwritten = s
        .save_side_effect_payload_with_approval(
            "card-a-key",
            &json!({"text": "card B"}),
            Some(("cp-b", "dig-b")),
        )
        .unwrap();
    assert!(!overwritten);
    s.save_side_effect_payload("card-a-key", &json!({"text": "card C"}))
        .unwrap();
    let stored_a = s
        .side_effect_payload_with_approval("card-a-key")
        .unwrap()
        .expect("card A stored");
    assert_eq!(stored_a.payload, json!({"text": "card A"}));
    assert_eq!(
        stored_a.approval(),
        Some(&SideEffectApprovalIdentity {
            checkpoint_id: "cp-a".into(),
            digest: "dig-a".into(),
        })
    );

    // 3. Upgrading a pre-v4 database preserves legacy `side_effect_payloads` rows with
    //    `LegacyUnknown` and still refuses attaching a replacement approval identity.
    let v3_bundle = bundle();
    let db_path = bundle_db_path(v3_bundle.path());
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE side_effect_payloads (
                 idempotency_key TEXT PRIMARY KEY,
                 payload TEXT NOT NULL CHECK (json_valid(payload))
             );
             INSERT INTO side_effect_payloads (idempotency_key, payload)
             VALUES ('out:legacy:1', '{\"text\":\"legacy text-only card A\"}');
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
             PRAGMA user_version = 3;",
        )
        .unwrap();
    }
    let upgraded = ArcStore::open(&db_path).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), SCHEMA_VERSION);
    let legacy = upgraded
        .side_effect_payload_with_approval("out:legacy:1")
        .unwrap()
        .expect("v3 row survives upgrade");
    assert_eq!(legacy.payload, json!({"text": "legacy text-only card A"}));
    assert_eq!(legacy.kind, SideEffectPayloadKind::LegacyUnknown);
    assert_eq!(legacy.approval(), None);
    assert!(
        !upgraded
            .save_side_effect_payload_with_approval(
                "out:legacy:1",
                &json!({"text": "replacement card B"}),
                Some(("cp-b", "dig-b")),
            )
            .unwrap()
    );
    let still_legacy = upgraded
        .side_effect_payload_with_approval("out:legacy:1")
        .unwrap()
        .unwrap();
    assert_eq!(
        still_legacy.payload,
        json!({"text": "legacy text-only card A"})
    );
    assert_eq!(still_legacy.kind, SideEffectPayloadKind::LegacyUnknown);
    assert_eq!(still_legacy.approval(), None);
}

#[test]
fn concurrent_sqlite_snapshot_read_never_observes_torn_checkpoint_and_disposition() {
    use ouro_core::policy::ApprovalDisposition;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    let b = bundle();
    let store_writer = store_in(b.path());
    let store_reader = store_in(b.path());

    // Unknown IDs cleanly return (None, None).
    assert_eq!(
        store_reader
            .get_approval_checkpoint_and_disposition("appr-never-existed")
            .unwrap(),
        (None, None)
    );

    for round in 0..60u64 {
        let expected_disp = if round.is_multiple_of(2) {
            ApprovalDisposition::Failed
        } else {
            ApprovalDisposition::InterruptedUnknown
        };
        let mut cp = checkpoint(round * 10);
        cp.id = format!("appr-snap-round-{round}");
        store_writer.put(&cp).unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let writer_done = Arc::new(AtomicBool::new(false));

        let sw = store_writer.clone();
        let bw = Arc::clone(&barrier);
        let wd = Arc::clone(&writer_done);
        let wid = cp.id.clone();
        let writer = std::thread::spawn(move || {
            bw.wait();
            sw.retire_approval_with_disposition(&wid, expected_disp)
                .unwrap();
            wd.store(true, Ordering::SeqCst);
        });

        let sr = store_reader.clone();
        let br = Arc::clone(&barrier);
        let rd = Arc::clone(&writer_done);
        let rid = cp.id.clone();
        let reader = std::thread::spawn(move || {
            br.wait();
            loop {
                let (cp_opt, disp_opt) = sr.get_approval_checkpoint_and_disposition(&rid).unwrap();
                match (cp_opt, disp_opt) {
                    (Some(observed_cp), None) => {
                        assert_eq!(observed_cp.id, rid);
                    }
                    (None, Some(observed_disp)) => {
                        assert_eq!(observed_disp, expected_disp);
                        break;
                    }
                    (None, None) => {
                        panic!(
                            "round {round}: single-transaction snapshot read observed torn (None, None) during atomic retirement"
                        );
                    }
                    (Some(_), Some(_)) => {
                        panic!(
                            "round {round}: single-transaction snapshot read observed both checkpoint and disposition simultaneously"
                        );
                    }
                }
                if rd.load(Ordering::SeqCst) {
                    let final_snap = sr.get_approval_checkpoint_and_disposition(&rid).unwrap();
                    assert_eq!(final_snap, (None, Some(expected_disp)));
                    break;
                }
            }
        });

        writer.join().unwrap();
        reader.join().unwrap();
    }
}

#[test]
fn begin_side_effect_with_payload_is_atomic_rejects_conflicts_and_rolls_back_on_error() {
    use rusqlite::Connection;

    let b = bundle();
    let s = store_in(b.path());
    let db_path = bundle_db_path(b.path());

    // 1. Fresh approval key commits BOTH side_effect_payloads and side_effect_journal atomically.
    let payload_a = json!({"text": "approve A"});
    let start_a = s
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:t1:1",
                action: "sense.outbound",
                digest: "dig-payload-a",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &payload_a,
            Some(("cp-a", "dig-a")),
            1_000,
        )
        .unwrap();
    assert!(matches!(
        start_a,
        SideEffectWithPayloadOutcome::Started {
            attempt: 1,
            payload_inserted: true,
            ref stored,
        } if stored.payload == payload_a
            && stored.approval()
                == Some(&SideEffectApprovalIdentity {
                    checkpoint_id: "cp-a".into(),
                    digest: "dig-a".into(),
                })
    ));
    let (rec_a, stored_a) = s.get_side_effect_and_payload("out:t1:1").unwrap();
    assert!(rec_a.is_some());
    assert!(stored_a.is_some());

    // 2. Same approval key + digest returns Existing with authoritative stored payload.
    let again_a = s
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:t1:1",
                action: "sense.outbound",
                digest: "dig-payload-a",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &payload_a,
            Some(("cp-a", "dig-a")),
            1_001,
        )
        .unwrap();
    assert!(matches!(
        again_a,
        SideEffectWithPayloadOutcome::Existing {
            stored: Some(_),
            ..
        }
    ));

    // 3. Universal conflict rejection: NonApproval or replacement Approval B under A's key
    //    MUST return PayloadConflict without mutating either table.
    let text_conflict = s
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:t1:1",
                action: "sense.outbound",
                digest: "dig-text",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "ordinary text"}),
            None,
            1_002,
        )
        .unwrap();
    assert!(matches!(
        text_conflict,
        SideEffectWithPayloadOutcome::PayloadConflict {
            existing_record: Some(_),
            ..
        }
    ));
    let b_conflict = s
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:t1:1",
                action: "sense.outbound",
                digest: "dig-b-payload",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "approve B"}),
            Some(("cp-b", "dig-b")),
            1_003,
        )
        .unwrap();
    assert!(matches!(
        b_conflict,
        SideEffectWithPayloadOutcome::PayloadConflict { .. }
    ));

    // 4. Pre-existing orphan Approval payload (NO journal row) + incoming NonApproval MUST
    //    return PayloadConflict and NEVER create a side_effect_journal row!
    assert!(
        s.save_side_effect_payload_with_approval(
            "out:orphan-a:1",
            &json!({"text": "orphan card A"}),
            Some(("cp-orphan", "dig-orphan")),
        )
        .unwrap()
    );
    let orphan_conflict = s
        .begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:orphan-a:1",
                action: "sense.outbound",
                digest: "dig-ordinary",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "ordinary text"}),
            None,
            1_004,
        )
        .unwrap();
    assert!(matches!(
        orphan_conflict,
        SideEffectWithPayloadOutcome::PayloadConflict {
            existing_record: None,
            ..
        }
    ));
    assert!(
        s.get_side_effect("out:orphan-a:1").unwrap().is_none(),
        "conflict against orphan approval payload must NEVER insert a side_effect_journal row"
    );

    // 5. Orphan LegacyUnknown payload + incoming NonApproval -> PayloadConflict, no journal row.
    s.save_side_effect_payload("out:orphan-legacy:1", &json!({"text": "legacy card"}))
        .unwrap();
    assert!(matches!(
        s.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:orphan-legacy:1",
                action: "sense.outbound",
                digest: "dig-ordinary",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "ordinary text"}),
            None,
            1_005,
        )
        .unwrap(),
        SideEffectWithPayloadOutcome::PayloadConflict {
            existing_record: None,
            ..
        }
    ));
    assert!(s.get_side_effect("out:orphan-legacy:1").unwrap().is_none());

    // 6. Existing NonApproval payload + incoming Approval -> PayloadConflict.
    assert!(matches!(
        s.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:plain:1",
                action: "sense.outbound",
                digest: "dig-plain",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "plain reply"}),
            None,
            1_006,
        )
        .unwrap(),
        SideEffectWithPayloadOutcome::Started { .. }
    ));
    assert!(matches!(
        s.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:plain:1",
                action: "sense.outbound",
                digest: "dig-card",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "card"}),
            Some(("cp-x", "dig-x")),
            1_007,
        )
        .unwrap(),
        SideEffectWithPayloadOutcome::PayloadConflict { .. }
    ));

    // 7. Transaction rollback proof: if inserting side_effect_journal fails mid-transaction,
    //    the side_effect_payloads insert MUST ALSO roll back (zero orphan payload!).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_se_journal_insert
             BEFORE INSERT ON side_effect_journal
             WHEN NEW.idempotency_key = 'out:rollback:1'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated journal write failure');
             END;",
        )
        .unwrap();
    }
    let failed = s.begin_side_effect_with_payload(
        &SideEffectAttempt {
            idempotency_key: "out:rollback:1",
            action: "sense.outbound",
            digest: "dig-rollback",
            supports_idempotency: true,
            can_reconcile: false,
        },
        &json!({"text": "approval that failed"}),
        Some(("cp-rb", "dig-rb")),
        1_008,
    );
    assert!(failed.is_err(), "trigger must abort transaction");
    assert_eq!(
        s.get_side_effect_and_payload("out:rollback:1").unwrap(),
        (None, None),
        "failed transaction must roll back BOTH side_effect_payloads and side_effect_journal"
    );

    // After removing the fault trigger, the retry commits both rows cleanly.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TRIGGER fail_se_journal_insert;")
            .unwrap();
    }
    assert!(matches!(
        s.begin_side_effect_with_payload(
            &SideEffectAttempt {
                idempotency_key: "out:rollback:1",
                action: "sense.outbound",
                digest: "dig-rollback",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"text": "approval that succeeded"}),
            Some(("cp-rb", "dig-rb")),
            1_009,
        )
        .unwrap(),
        SideEffectWithPayloadOutcome::Started {
            attempt: 1,
            payload_inserted: true,
            ..
        }
    ));
    let (rec_rb, stored_rb) = s.get_side_effect_and_payload("out:rollback:1").unwrap();
    assert!(rec_rb.is_some());
    assert!(stored_rb.is_some());
}

#[test]
fn retire_approval_checkpoints_atomic_commits_all_or_rolls_back_all() {
    use ouro_core::policy::ApprovalDisposition;
    use rusqlite::Connection;

    let b = bundle();
    let s = store_in(b.path());
    let db_path = bundle_db_path(b.path());

    let mut cp_a = checkpoint(1_000);
    cp_a.id = "appr-atomic-a".into();
    let mut cp_b = checkpoint(2_000);
    cp_b.id = "appr-atomic-b".into();
    cp_b.predecessor_id = Some(cp_a.id.clone());
    cp_b.predecessor_disposition = Some(ApprovalDisposition::Executed);
    s.put(&cp_a).unwrap();
    s.put(&cp_b).unwrap();

    // 1. Abort on the SECOND checkpoint deletion (A) AFTER B's disposition and deletion ran
    //    inside the same transaction: SQLite MUST roll back ALL changes so B is never deleted
    //    while A remains (preserving B.predecessor_disposition!).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_retire_a
             BEFORE DELETE ON approvals
             WHEN OLD.id = 'appr-atomic-a'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated crash retiring predecessor A');
             END;",
        )
        .unwrap();
    }
    let gen_a = s
        .get_approval_with_generation(&cp_a.id)
        .unwrap()
        .unwrap()
        .generation;
    let gen_b = s
        .get_approval_with_generation(&cp_b.id)
        .unwrap()
        .unwrap()
        .generation;
    let failed = s.retire_approval_checkpoints_atomic(&[
        (cp_b.id.as_str(), gen_b, ApprovalDisposition::Expired),
        (cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed),
    ]);
    assert!(failed.is_err(), "trigger must abort atomic multi-retire");
    let (b_after_fail, b_disp_after_fail) =
        s.get_approval_checkpoint_and_disposition(&cp_b.id).unwrap();
    let (a_after_fail, a_disp_after_fail) =
        s.get_approval_checkpoint_and_disposition(&cp_a.id).unwrap();
    assert_eq!(
        b_after_fail
            .as_ref()
            .and_then(|c| c.predecessor_disposition),
        Some(ApprovalDisposition::Executed),
        "successor B and its predecessor_disposition must survive rolled-back multi-retire"
    );
    assert!(a_after_fail.is_some(), "predecessor A must remain");
    assert_eq!(b_disp_after_fail, None, "B disposition must roll back");
    assert_eq!(a_disp_after_fail, None, "A disposition must roll back");

    // 2. Without the fault, BOTH dispositions commit and BOTH checkpoints delete atomically.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TRIGGER fail_retire_a;").unwrap();
    }
    assert!(
        s.retire_approval_checkpoints_atomic(&[
            (cp_b.id.as_str(), gen_b, ApprovalDisposition::Expired),
            (cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed),
        ])
        .unwrap()
    );
    assert_eq!(
        s.get_approval_checkpoint_and_disposition(&cp_b.id).unwrap(),
        (None, Some(ApprovalDisposition::Expired))
    );
    assert_eq!(
        s.get_approval_checkpoint_and_disposition(&cp_a.id).unwrap(),
        (None, Some(ApprovalDisposition::Executed))
    );
}

#[test]
fn retire_approval_checkpoints_atomic_rolls_back_on_concurrent_generation_mismatch() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage};

    let b = bundle();
    let store_p1 = store_in(b.path());
    let store_p2 = store_in(b.path());

    let mut cp_a = checkpoint(1_000);
    cp_a.id = "appr-gen-a".into();
    cp_a.stage = ApprovalStage::executing_unowned(true);
    let mut cp_b = checkpoint(2_000);
    cp_b.id = "appr-gen-b".into();
    cp_b.predecessor_id = Some(cp_a.id.clone());
    cp_b.predecessor_disposition = Some(ApprovalDisposition::Executed);
    store_p1.put(&cp_a).unwrap();
    store_p1.put(&cp_b).unwrap();

    // Process 1 reads (A, gen_A) and (B, gen_B) on connection 1.
    let seen_a = store_p1
        .get_approval_with_generation(&cp_a.id)
        .unwrap()
        .unwrap();
    let seen_b = store_p1
        .get_approval_with_generation(&cp_b.id)
        .unwrap()
        .unwrap();
    assert_eq!(seen_a.generation, 1);
    assert_eq!(seen_b.generation, 1);

    // Process 2 advances B's generation (Pending -> Executing) on connection 2 before Process 1
    // runs atomic dual retirement.
    let mut live_b = seen_b.checkpoint.clone();
    live_b.stage = ApprovalStage::executing(true, std::process::id(), "host-2", "claim-p2", 99_999);
    assert!(
        store_p2
            .compare_and_swap_approval(seen_b.generation, &live_b)
            .unwrap()
    );

    // Process 1 attempts generation-checked dual retirement (A listed FIRST so A's delete +
    // disposition write run inside the tx before B fails `generation = ?2` -> full rollback!).
    let retired_a_first = store_p1
        .retire_approval_checkpoints_atomic(&[
            (
                cp_a.id.as_str(),
                seen_a.generation,
                ApprovalDisposition::Executed,
            ),
            (
                cp_b.id.as_str(),
                seen_b.generation,
                ApprovalDisposition::Expired,
            ),
        ])
        .unwrap();
    assert!(
        !retired_a_first,
        "stale B generation must return Ok(false) and roll back entire IMMEDIATE transaction"
    );

    // Verify reverse order also fails cleanly without partial mutations.
    let retired_b_first = store_p1
        .retire_approval_checkpoints_atomic(&[
            (
                cp_b.id.as_str(),
                seen_b.generation,
                ApprovalDisposition::Expired,
            ),
            (
                cp_a.id.as_str(),
                seen_a.generation,
                ApprovalDisposition::Executed,
            ),
        ])
        .unwrap();
    assert!(!retired_b_first);

    // NEITHER A nor B deleted, ZERO dispositions written, and B stays live Executing at gen 2.
    let a_after = store_p2
        .get_approval_with_generation(&cp_a.id)
        .unwrap()
        .expect("predecessor A must remain intact after rolled-back multi-retire");
    let b_after = store_p2
        .get_approval_with_generation(&cp_b.id)
        .unwrap()
        .expect("Process 2's live Executing B must NOT be deleted by Process 1");
    assert_eq!(a_after.generation, 1);
    assert_eq!(b_after.generation, 2);
    assert!(matches!(
        b_after.checkpoint.stage,
        ApprovalStage::Executing {
            approved: true,
            ref claim_id,
            ..
        } if claim_id == "claim-p2"
    ));
    assert_eq!(store_p2.approval_disposition(&cp_a.id).unwrap(), None);
    assert_eq!(store_p2.approval_disposition(&cp_b.id).unwrap(), None);

    // Process 2's completion CAS (Executing -> Executed at generation 2) STILL succeeds!
    let mut executed_b = b_after.checkpoint.clone();
    executed_b.stage =
        ApprovalStage::executed_unowned(true, vec![], false, Some(ApprovalDisposition::Executed));
    assert!(
        store_p2
            .compare_and_swap_approval(b_after.generation, &executed_b)
            .unwrap(),
        "Process 2's Executing -> Executed completion CAS must still succeed"
    );
    assert!(
        store_p2
            .retire_approval_if_generation_with_disposition(
                &cp_b.id,
                b_after.generation + 1,
                ApprovalDisposition::Executed,
            )
            .unwrap()
    );
    assert_eq!(
        store_p2
            .get_approval_checkpoint_and_disposition(&cp_b.id)
            .unwrap(),
        (None, Some(ApprovalDisposition::Executed))
    );
}

#[test]
fn compare_and_swap_approvals_atomic_races_two_connections_and_rolls_back_partial_mismatch() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage};
    use std::sync::{Arc, Barrier};

    let b = bundle();
    let store_p1 = store_in(b.path());
    let store_p2 = store_in(b.path());

    let mut cp_a = checkpoint(1_000);
    cp_a.id = "appr-cas-many-a".into();
    cp_a.stage = ApprovalStage::executing_unowned(true);
    let mut cp_b = checkpoint(2_000);
    cp_b.id = "appr-cas-many-b".into();
    cp_b.predecessor_id = Some(cp_a.id.clone());
    cp_b.predecessor_disposition = Some(ApprovalDisposition::Executed);
    store_p1.put(&cp_a).unwrap();
    store_p1.put(&cp_b).unwrap();

    // 1. Two independent SQLite connections read (A@1, B@1) and race `compare_and_swap_many`:
    //    strictly ONE succeeds (`Ok(true)`, both rows reach gen 2) and ONE rolls back (`Ok(false)`).
    let barrier = Arc::new(Barrier::new(2));
    let p1_store = store_p1.clone();
    let p2_store = store_p2.clone();
    let p1_barrier = Arc::clone(&barrier);
    let p2_barrier = Arc::clone(&barrier);
    let a_id = cp_a.id.clone();
    let b_id = cp_b.id.clone();

    let t1 = std::thread::spawn(move || {
        let seen_a = p1_store.get_with_generation(&a_id).unwrap().unwrap();
        let seen_b = p1_store.get_with_generation(&b_id).unwrap().unwrap();
        assert_eq!(seen_a.generation, 1);
        assert_eq!(seen_b.generation, 1);
        let mut next_a = seen_a.checkpoint;
        next_a.stage = ApprovalStage::expiring_predecessor(
            101,
            "host-1",
            "claim-p1",
            99_001,
            Some(ApprovalDisposition::Executed),
            vec![],
        );
        let mut next_b = seen_b.checkpoint;
        next_b.stage = ApprovalStage::expiring(101, "host-1", "claim-p1", 99_001);
        p1_barrier.wait();
        p1_store
            .compare_and_swap_many(&[(seen_a.generation, &next_a), (seen_b.generation, &next_b)])
            .unwrap()
    });

    let a_id2 = cp_a.id.clone();
    let b_id2 = cp_b.id.clone();
    let t2 = std::thread::spawn(move || {
        let seen_a = p2_store.get_with_generation(&a_id2).unwrap().unwrap();
        let seen_b = p2_store.get_with_generation(&b_id2).unwrap().unwrap();
        assert_eq!(seen_a.generation, 1);
        assert_eq!(seen_b.generation, 1);
        let mut next_a = seen_a.checkpoint;
        next_a.stage = ApprovalStage::executing(true, 202, "host-2", "claim-p2", 99_002);
        let next_b = seen_b.checkpoint;
        p2_barrier.wait();
        p2_store
            .compare_and_swap_many(&[(seen_a.generation, &next_a), (seen_b.generation, &next_b)])
            .unwrap()
    });

    let won1 = t1.join().unwrap();
    let won2 = t2.join().unwrap();
    assert_ne!(
        won1, won2,
        "strictly one racing SQLite connection must win compare_and_swap_many"
    );

    let a_after = store_p1.get_with_generation(&cp_a.id).unwrap().unwrap();
    let b_after = store_p1.get_with_generation(&cp_b.id).unwrap().unwrap();
    assert_eq!(a_after.generation, 2);
    assert_eq!(b_after.generation, 2);
    if won1 {
        assert!(matches!(
            a_after.checkpoint.stage,
            ApprovalStage::Expiring { ref claim_id, .. } if claim_id == "claim-p1"
        ));
        assert!(matches!(
            b_after.checkpoint.stage,
            ApprovalStage::Expiring { ref claim_id, .. } if claim_id == "claim-p1"
        ));
    } else {
        assert!(matches!(
            a_after.checkpoint.stage,
            ApprovalStage::Executing { ref claim_id, .. } if claim_id == "claim-p2"
        ));
        assert!(b_after.checkpoint.stage.is_pending());
    }

    // 2. Partial mismatch (A matches gen 2, B stale gen 1) MUST roll back A completely!
    let mut mutated_a = a_after.checkpoint.clone();
    mutated_a.stage = ApprovalStage::executing(true, 303, "host-3", "claim-partial", 99_003);
    let mut mutated_b = b_after.checkpoint.clone();
    mutated_b.stage = ApprovalStage::expiring(303, "host-3", "claim-partial", 99_003);
    assert!(
        !store_p1
            .compare_and_swap_many(&[(a_after.generation, &mutated_a), (1, &mutated_b)])
            .unwrap(),
        "partial mismatch (A matches first, B stale second) must return Ok(false) and roll back A"
    );
    let a_after_partial = store_p2.get_with_generation(&cp_a.id).unwrap().unwrap();
    let b_after_partial = store_p2.get_with_generation(&cp_b.id).unwrap().unwrap();
    assert_eq!(a_after_partial, a_after, "A must be completely rolled back");
    assert_eq!(b_after_partial, b_after, "B must remain untouched");

    // 3. Duplicate checkpoint IDs in one batch MUST be rejected cleanly with zero mutations.
    assert!(
        !store_p1
            .compare_and_swap_many(&[
                (a_after.generation, &mutated_a),
                (a_after.generation + 1, &mutated_a),
            ])
            .unwrap(),
        "duplicate checkpoint IDs must fail closed with zero mutations"
    );
    assert_eq!(
        store_p2.get_with_generation(&cp_a.id).unwrap().unwrap(),
        a_after
    );
}

#[test]
fn an_answer_commits_with_its_owned_history_and_survives_a_rejected_writer() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage};
    let b = bundle();
    let store = store_in(b.path());
    let other = store_in(b.path());
    let mut cp = checkpoint(1_000);
    cp.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        101,
        "owner",
        "claim",
        99_999,
    );
    store.put(&cp).unwrap();
    let given = || {
        let moments = other.timeline(&Default::default()).unwrap();
        moments.into_iter().map(|m| m.text).collect::<Vec<_>>()
    };
    let write = |generation, claim, words: &str| {
        store.commit_history_with_answer(
            "s-fenced",
            "[]",
            generation,
            &[(cp.id.as_str(), claim)],
            Some(("original", words, 2_000)),
            |_| {
                assert_eq!(given(), [words]);
                assert_eq!(
                    other.session_history_generation("s-fenced").unwrap(),
                    generation + 1
                );
                Ok(())
            },
        )
    };
    assert_eq!(
        write(0, "claim", "Saved.").unwrap(),
        FencedHistoryCommit::Committed { generation: 1 }
    );
    assert_eq!(
        write(1, "stale-claim", "Wrong owner.").unwrap(),
        FencedHistoryCommit::OwnershipLost
    );
    assert_eq!(
        write(0, "claim", "Wrong generation.").unwrap(),
        FencedHistoryCommit::StaleGeneration
    );
    assert_eq!(given(), ["Saved."]);
    let conn = rusqlite::Connection::open(store.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_answer BEFORE UPDATE ON runtime_blobs
         WHEN NEW.key = 'answer:original'
         BEGIN SELECT RAISE(ABORT, 'answer write failed'); END;",
    )
    .unwrap();
    assert!(
        write(1, "claim", "Unsaved.")
            .unwrap_err()
            .contains("answer write failed")
    );
    assert_eq!(other.session_history_generation("s-fenced").unwrap(), 1);
    assert_eq!(given(), ["Saved."]);
    conn.execute_batch("DROP TRIGGER fail_answer").unwrap();
    assert_eq!(
        write(1, "claim", "Saved. More.").unwrap(),
        FencedHistoryCommit::Committed { generation: 2 }
    );
}

#[test]
fn commit_history_if_owned_commits_sqlite_before_mirror_and_serializes_with_takeover() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage, ExecutionOwner};
    use rusqlite::Connection;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let b = bundle();
    let store_p1 = store_in(b.path());
    let store_p2 = store_in(b.path());
    let db_path = bundle_db_path(b.path());
    let disk_path = b
        .path()
        .join("state")
        .join("sessions")
        .join("s-fenced.json");
    std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();

    // Seed checkpoint A owned by Process 1 (`claim-p1`) and live successor B with `pending_hold`
    // also owned by `claim-p1`.
    let mut cp_a = checkpoint(1_000);
    cp_a.id = "appr-hist-a".into();
    cp_a.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        101,
        "host-1",
        "claim-p1",
        99_999,
    );
    let mut cp_b = checkpoint(2_000);
    cp_b.id = "appr-hist-b".into();
    cp_b.predecessor_id = Some(cp_a.id.clone());
    cp_b.pending_hold = Some(ExecutionOwner {
        owner_pid: 101,
        owner_host: "host-1".into(),
        claim_id: "claim-p1".into(),
        lease_expires_at_ms: 99_999,
        predecessor_id: Some(cp_a.id.clone()),
    });
    store_p1.put(&cp_a).unwrap();
    store_p1.put(&cp_b).unwrap();

    // 1. Both entries match `claim-p1` -> SQLite commits FIRST BEFORE `write_mirror` runs!
    //    Prove inside the `write_mirror` callback itself that a second SQLite connection ALREADY
    //    observes the committed history and generation 1 before any disk mirror write occurs.
    let initial_json = r#"[{"role":"user","content":[{"type":"text","text":"initial"}]}]"#;
    let committed = store_p1
        .commit_history_if_owned(
            "s-fenced",
            initial_json,
            0,
            &[
                (cp_a.id.as_str(), "claim-p1"),
                (cp_b.id.as_str(), "claim-p1"),
            ],
            |raw| {
                assert_eq!(
                    store_p2
                        .session_history_blob_with_generation("s-fenced")
                        .unwrap(),
                    Some(StoredSessionHistory {
                        body: initial_json.to_string(),
                        generation: 1,
                        authoritative: true,
                    }),
                    "SQLite MUST already be committed before write_mirror runs"
                );
                std::fs::write(&disk_path, raw).map_err(|e| e.to_string())
            },
        )
        .unwrap();
    assert_eq!(committed, FencedHistoryCommit::Committed { generation: 1 });
    assert_eq!(
        store_p2
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: initial_json.to_string(),
            generation: 1,
            authoritative: true,
        })
    );
    assert_eq!(std::fs::read_to_string(&disk_path).unwrap(), initial_json);

    // 2. If SQLite fails/rolls back (trigger abort OR invalid JSON), `write_mirror` runs ZERO
    //    times and neither SQLite nor disk is mutated!
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_runtime_blob_update
             BEFORE UPDATE ON runtime_blobs
             WHEN NEW.key = 'session_history:s-fenced'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated sqlite commit abort');
             END;",
        )
        .unwrap();
    }
    let mirror_calls = AtomicUsize::new(0);
    let aborted_json = r#"[{"role":"user","content":[{"type":"text","text":"sqlite-aborted"}]}]"#;
    let sqlite_err = store_p1.commit_history_if_owned(
        "s-fenced",
        aborted_json,
        1,
        &[(cp_a.id.as_str(), "claim-p1")],
        |raw| {
            mirror_calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(&disk_path, raw).map_err(|e| e.to_string())
        },
    );
    assert!(sqlite_err.is_err(), "SQLite trigger must abort transaction");
    assert_eq!(
        mirror_calls.load(Ordering::SeqCst),
        0,
        "write_mirror MUST run ZERO times when SQLite fails or rolls back"
    );
    assert_eq!(
        store_p2
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: initial_json.to_string(),
            generation: 1,
            authoritative: true,
        })
    );
    assert_eq!(std::fs::read_to_string(&disk_path).unwrap(), initial_json);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TRIGGER fail_runtime_blob_update;")
            .unwrap();
    }
    let invalid_json_err = store_p1.commit_history_if_owned(
        "s-fenced",
        "{not valid json",
        1,
        &[(cp_a.id.as_str(), "claim-p1")],
        |_raw| {
            mirror_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(invalid_json_err.is_err());
    assert_eq!(mirror_calls.load(Ordering::SeqCst), 0);

    // 3. If `write_mirror` fails/crashes AFTER SQLite commit, authoritative `session_history_blob`
    //    ALREADY holds the committed history with incremented generation 2!
    let post_commit_json =
        r#"[{"role":"user","content":[{"type":"text","text":"committed-before-mirror-fail"}]}]"#;
    let mirror_err = store_p1.commit_history_if_owned(
        "s-fenced",
        post_commit_json,
        1,
        &[(cp_a.id.as_str(), "claim-p1")],
        |_raw| Err("simulated mirror crash after SQLite commit".into()),
    );
    assert!(mirror_err.is_err());
    assert_eq!(
        store_p2
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: post_commit_json.to_string(),
            generation: 2,
            authoritative: true,
        }),
        "SQLite runtime_blobs MUST already hold the committed history even when post-commit mirror fails"
    );
    assert_eq!(
        std::fs::read_to_string(&disk_path).unwrap(),
        initial_json,
        "stale disk mirror remains behind authoritative SQLite after mirror crash"
    );

    // 4. Process 2 takes over A on a second SQLite connection (`claim-p2`) and publishes newer
    //    history via `commit_history_if_owned` (advancing generation to 3).
    let seen_a = store_p2.get_with_generation(&cp_a.id).unwrap().unwrap();
    let mut cp_a_p2 = seen_a.checkpoint;
    cp_a_p2.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        202,
        "host-2",
        "claim-p2",
        199_999,
    );
    assert!(
        store_p2
            .compare_and_swap(seen_a.generation, &cp_a_p2)
            .unwrap()
    );
    let p2_json = r#"[{"role":"user","content":[{"type":"text","text":"winner-p2"}]}]"#;
    assert_eq!(
        store_p2
            .commit_history_if_owned(
                "s-fenced",
                p2_json,
                2,
                &[(cp_a.id.as_str(), "claim-p2")],
                |raw| std::fs::write(&disk_path, raw).map_err(|e| e.to_string()),
            )
            .unwrap(),
        FencedHistoryCommit::Committed { generation: 3 }
    );
    assert_eq!(
        store_p2
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: p2_json.to_string(),
            generation: 3,
            authoritative: true,
        })
    );

    // 5. Stalled Process 1 wakes up and attempts `commit_history_if_owned` with stale `claim-p1`:
    //    MUST return `OwnershipLost`, NEVER invoke `write_mirror`, and leave BOTH SQLite and disk
    //    containing Process 2's exact newer history untouched!
    let stale_disk_writes = AtomicUsize::new(0);
    let stale_json = r#"[{"role":"user","content":[{"type":"text","text":"stale-p1"}]}]"#;
    let p1_outcome = store_p1
        .commit_history_if_owned(
            "s-fenced",
            stale_json,
            2,
            &[(cp_a.id.as_str(), "claim-p1")],
            |raw| {
                stale_disk_writes.fetch_add(1, Ordering::SeqCst);
                std::fs::write(&disk_path, raw).map_err(|e| e.to_string())
            },
        )
        .unwrap();
    assert_eq!(
        p1_outcome,
        FencedHistoryCommit::OwnershipLost,
        "stale claim_id must fail closed inside SQLite IMMEDIATE transaction"
    );
    assert_eq!(
        stale_disk_writes.load(Ordering::SeqCst),
        0,
        "write_mirror must NEVER be invoked after ownership loss"
    );
    assert_eq!(
        store_p2
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: p2_json.to_string(),
            generation: 3,
            authoritative: true,
        }),
        "SQLite must retain Process 2's newer history untouched"
    );
    assert_eq!(
        std::fs::read_to_string(&disk_path).unwrap(),
        p2_json,
        "on-disk mirror must retain Process 2's newer history untouched"
    );

    // 6. Fence fails closed if ANY secondary entry (`B`'s `pending_hold`) was cleared or taken over.
    let seen_b = store_p2.get_with_generation(&cp_b.id).unwrap().unwrap();
    let mut unheld_b = seen_b.checkpoint;
    unheld_b.pending_hold = None;
    assert!(
        store_p2
            .compare_and_swap(seen_b.generation, &unheld_b)
            .unwrap()
    );
    assert_eq!(
        store_p2
            .commit_history_if_owned(
                "s-fenced",
                stale_json,
                3,
                &[
                    (cp_a.id.as_str(), "claim-p2"),
                    (cp_b.id.as_str(), "claim-p1")
                ],
                |_| {
                    stale_disk_writes.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap(),
        FencedHistoryCommit::OwnershipLost,
        "mismatch on secondary fence entry must roll back with zero mirror writes"
    );
    assert_eq!(stale_disk_writes.load(Ordering::SeqCst), 0);

    // 7. Ordinary `put_session_history_blob_cas` advances generation monotonically under strict
    //    expected-generation CAS, rejects stale expectations, and `delete_session_history_blob`
    //    removes the row cleanly.
    let ordinary_json = r#"[{"role":"user","content":[{"type":"text","text":"ordinary"}]}]"#;
    let gen4 = store_p2
        .put_session_history_blob_cas("s-fenced", ordinary_json, 3)
        .unwrap();
    assert_eq!(gen4, Some(4));
    assert_eq!(
        store_p1
            .put_session_history_blob_cas("s-fenced", stale_json, 3)
            .unwrap(),
        None,
        "stale expected_generation must be rejected without modifying SQLite"
    );
    assert_eq!(
        store_p1
            .session_history_blob_with_generation("s-fenced")
            .unwrap(),
        Some(StoredSessionHistory {
            body: ordinary_json.to_string(),
            generation: 4,
            authoritative: true,
        })
    );
    store_p2.delete_session_history_blob("s-fenced").unwrap();
    assert_eq!(store_p1.session_history_blob("s-fenced").unwrap(), None);

    // 8. Upgrading a real v5 database whose `runtime_blobs` table lacks `generation` and
    //    `authoritative` marks pre-existing `session_history:*` rows `authoritative = 0` (NOT
    //    blindly promoted!), refuses ordinary/fenced writes until reconciled, and promotes cleanly
    //    via `reconcile_legacy_session_history_cas`.
    let v5_bundle = bundle();
    let v5_db = bundle_db_path(v5_bundle.path());
    std::fs::create_dir_all(v5_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&v5_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE runtime_blobs (
                 key TEXT PRIMARY KEY,
                 body TEXT NOT NULL CHECK (json_valid(body))
             );
             INSERT INTO runtime_blobs (key, body)
             VALUES ('session_history:v5-sess', '[]'),
                    ('other_blob:keep-auth', '{\"ok\":true}');
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
             PRAGMA user_version = 5;",
        )
        .unwrap();
    }
    let upgraded = ArcStore::open(&v5_db).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        upgraded
            .session_history_blob_with_generation("v5-sess")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[]".to_string(),
            generation: 1,
            authoritative: false,
        }),
        "v5 -> v7 migration MUST mark pre-existing session_history rows authoritative = false"
    );
    assert_eq!(
        upgraded.session_history_blob("v5-sess").unwrap(),
        None,
        "unreconciled legacy session history must NOT be returned as authoritative"
    );
    assert!(
        upgraded
            .put_session_history_blob_cas("v5-sess", ordinary_json, 0)
            .is_err(),
        "ordinary CAS write with expected_generation=0 must NOT bypass legacy reconciliation"
    );
    assert!(
        upgraded
            .put_session_history_blob_cas("v5-sess", ordinary_json, 1)
            .is_err(),
        "ordinary CAS write with expected_generation=1 must NOT bypass legacy reconciliation"
    );
    assert_eq!(
        upgraded
            .reconcile_legacy_session_history_cas("v5-sess", ordinary_json, 1)
            .unwrap(),
        Some(2)
    );
    assert_eq!(
        upgraded
            .reconcile_legacy_session_history_cas("v5-sess", stale_json, 1)
            .unwrap(),
        None,
        "second concurrent reconciliation against an already-promoted row must return None"
    );
    assert_eq!(
        upgraded
            .session_history_blob_with_generation("v5-sess")
            .unwrap(),
        Some(StoredSessionHistory {
            body: ordinary_json.to_string(),
            generation: 2,
            authoritative: true,
        })
    );
    {
        let conn = Connection::open(&v5_db).unwrap();
        let non_history_auth: i64 = conn
            .query_row(
                "SELECT authoritative FROM runtime_blobs WHERE key = 'other_blob:keep-auth'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            non_history_auth, 1,
            "non-session_history runtime_blobs rows retain authoritative = 1"
        );
    }

    // 9. Upgrading a v6 database (which may carry an unreconciled v5 row at generation = 1)
    //    likewise marks existing `session_history:*` rows `authoritative = false` for one-time
    //    reconciliation.
    let v6_bundle = bundle();
    let v6_db = bundle_db_path(v6_bundle.path());
    std::fs::create_dir_all(v6_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&v6_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE runtime_blobs (
                 key TEXT PRIMARY KEY,
                 body TEXT NOT NULL CHECK (json_valid(body)),
                 generation INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO runtime_blobs (key, body, generation)
             VALUES ('session_history:v6-sess', '[]', 1);
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }
    let upgraded_v6 = ArcStore::open(&v6_db).unwrap();
    assert_eq!(upgraded_v6.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        upgraded_v6
            .session_history_blob_with_generation("v6-sess")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[]".to_string(),
            generation: 1,
            authoritative: false,
        })
    );
}

#[test]
fn ordinary_and_fenced_history_cas_reject_stale_generation_across_sqlite_connections() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());
    let disk_path = b
        .path()
        .join("state")
        .join("sessions")
        .join("s-cas-race.json");
    std::fs::create_dir_all(disk_path.parent().unwrap()).unwrap();

    // Gen 1: Pending approval committed; Writer A holds expected_gen = 1.
    let pending_json = r#"[{"role":"user","content":[{"type":"text","text":"ship"}]},{"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"deploy","input":{}}]}]"#;
    assert_eq!(
        store_a
            .put_session_history_blob_cas("s-cas-race", pending_json, 0)
            .unwrap(),
        Some(1)
    );
    // Concurrent insert with expected_gen = 0 loses CAS without overwriting.
    assert_eq!(
        store_b
            .put_session_history_blob_cas("s-cas-race", "[]", 0)
            .unwrap(),
        None
    );
    std::fs::write(&disk_path, pending_json).unwrap();

    // Seed approval checkpoint owned by Writer B (`claim-b`).
    let mut cp = checkpoint(1_000);
    cp.id = "appr-cas-race".into();
    cp.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        202,
        "host-b",
        "claim-b",
        99_999,
    );
    store_b.put(&cp).unwrap();

    // Gen 2: Writer B commits executed tool result under fence + expected_gen = 1 -> 2.
    let tool_result_json = r#"[{"role":"user","content":[{"type":"text","text":"ship"}]},{"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"deploy","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"deployed","is_error":false}]}]"#;
    assert_eq!(
        store_b
            .commit_history_if_owned(
                "s-cas-race",
                tool_result_json,
                1,
                &[(cp.id.as_str(), "claim-b")],
                |raw| std::fs::write(&disk_path, raw).map_err(|e| e.to_string()),
            )
            .unwrap(),
        FencedHistoryCommit::Committed { generation: 2 }
    );

    // Gen 3: Writer B commits completed reply under fence + expected_gen = 2 -> 3 and retires checkpoint.
    let completed_json = r#"[{"role":"user","content":[{"type":"text","text":"ship"}]},{"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"deploy","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"deployed","is_error":false}]},{"role":"assistant","content":[{"type":"text","text":"done"}]}]"#;
    assert_eq!(
        store_b
            .commit_history_if_owned(
                "s-cas-race",
                completed_json,
                2,
                &[(cp.id.as_str(), "claim-b")],
                |raw| std::fs::write(&disk_path, raw).map_err(|e| e.to_string()),
            )
            .unwrap(),
        FencedHistoryCommit::Committed { generation: 3 }
    );
    store_b
        .retire_approval_with_disposition(&cp.id, ApprovalDisposition::Executed)
        .unwrap();

    // Delayed Writer A attempts ordinary save of stale pending-approval history with expected_gen = 1:
    // MUST be rejected (Ok(None)), leaving SQLite at Gen 3 and disk mirror untouched!
    assert_eq!(
        store_a
            .put_session_history_blob_cas("s-cas-race", pending_json, 1)
            .unwrap(),
        None,
        "stale ordinary writer holding expected_gen=1 MUST be rejected when SQLite is at Gen 3"
    );
    assert_eq!(
        store_b
            .session_history_blob_with_generation("s-cas-race")
            .unwrap(),
        Some(StoredSessionHistory {
            body: completed_json.to_string(),
            generation: 3,
            authoritative: true,
        }),
        "SQLite must remain at Gen 3 with completed reply intact"
    );
    assert_eq!(
        std::fs::read_to_string(&disk_path).unwrap(),
        completed_json,
        "disk mirror must remain untouched with completed reply intact"
    );

    // Even when a fenced checkpoint's claim IS valid, a stale expected_generation MUST still fail
    // closed with `StaleGeneration` and invoke `write_mirror` ZERO times!
    let mut cp_valid = checkpoint(2_000);
    cp_valid.id = "appr-cas-stale-gen".into();
    cp_valid.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        303,
        "host-c",
        "claim-c",
        99_999,
    );
    store_b.put(&cp_valid).unwrap();
    let mirror_writes = AtomicUsize::new(0);
    assert_eq!(
        store_a
            .commit_history_if_owned(
                "s-cas-race",
                pending_json,
                1,
                &[(cp_valid.id.as_str(), "claim-c")],
                |raw| {
                    mirror_writes.fetch_add(1, Ordering::SeqCst);
                    std::fs::write(&disk_path, raw).map_err(|e| e.to_string())
                },
            )
            .unwrap(),
        FencedHistoryCommit::StaleGeneration,
        "fenced commit with valid claim but stale expected_generation MUST fail closed"
    );
    assert_eq!(mirror_writes.load(Ordering::SeqCst), 0);
    assert_eq!(
        store_b
            .session_history_blob_with_generation("s-cas-race")
            .unwrap(),
        Some(StoredSessionHistory {
            body: completed_json.to_string(),
            generation: 3,
            authoritative: true,
        })
    );

    // Fenced commit against an unreconciled legacy `authoritative = 0` row MUST fail closed
    // without invoking `write_mirror`!
    {
        let conn = rusqlite::Connection::open(bundle_db_path(b.path())).unwrap();
        conn.execute(
            "INSERT INTO runtime_blobs (key, body, generation, authoritative) \
             VALUES ('session_history:s-legacy-fenced', ?1, 1, 0) \
             ON CONFLICT(key) DO UPDATE SET body = excluded.body, \
             generation = 1, authoritative = 0",
            rusqlite::params![pending_json],
        )
        .unwrap();
    }
    assert!(
        store_a
            .commit_history_if_owned(
                "s-legacy-fenced",
                completed_json,
                1,
                &[(cp_valid.id.as_str(), "claim-c")],
                |_raw| {
                    mirror_writes.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .is_err(),
        "fenced commit must refuse writing to an unreconciled legacy row"
    );
    assert_eq!(mirror_writes.load(Ordering::SeqCst), 0);
}

#[test]
fn retire_and_update_approvals_atomic_commits_retire_a_and_unhold_b_or_rolls_back_all() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage, ExecutionOwner};
    use rusqlite::Connection;

    let b = bundle();
    let store_p1 = store_in(b.path());
    let store_p2 = store_in(b.path());
    let db_path = bundle_db_path(b.path());

    let mut cp_a = checkpoint(1_000);
    cp_a.id = "appr-retire-unhold-a".into();
    cp_a.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        101,
        "host-1",
        "claim-p1",
        99_999,
    );
    let mut cp_b = checkpoint(2_000);
    cp_b.id = "appr-retire-unhold-b".into();
    cp_b.predecessor_id = Some(cp_a.id.clone());
    cp_b.pending_hold = Some(ExecutionOwner {
        owner_pid: 101,
        owner_host: "host-1".into(),
        claim_id: "claim-p1".into(),
        lease_expires_at_ms: 99_999,
        predecessor_id: Some(cp_a.id.clone()),
    });
    store_p1.put(&cp_a).unwrap();
    store_p1.put(&cp_b).unwrap();

    let gen_a = store_p1
        .get_approval_with_generation(&cp_a.id)
        .unwrap()
        .unwrap()
        .generation;
    let gen_b = store_p1
        .get_approval_with_generation(&cp_b.id)
        .unwrap()
        .unwrap()
        .generation;
    let mut unheld_b = cp_b.clone();
    unheld_b.pending_hold = None;

    // 1. Generation mismatch on B (after A would have deleted inside the tx) rolls back ALL changes.
    assert!(
        !store_p1
            .retire_and_update_atomic(
                &[(cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed)],
                &[(gen_b + 99, &unheld_b)],
            )
            .unwrap()
    );
    assert!(store_p2.get(&cp_a.id).unwrap().is_some());
    assert_eq!(store_p2.approval_disposition(&cp_a.id).unwrap(), None);
    assert!(
        store_p2
            .get(&cp_b.id)
            .unwrap()
            .unwrap()
            .pending_hold
            .is_some(),
        "B's pending_hold must remain intact after rollback on B generation mismatch"
    );

    // 2. Generation mismatch on A rolls back ALL changes without clearing B's pending_hold.
    assert!(
        !store_p1
            .retire_and_update_atomic(
                &[(cp_a.id.as_str(), gen_a + 99, ApprovalDisposition::Executed)],
                &[(gen_b, &unheld_b)],
            )
            .unwrap()
    );
    assert!(store_p2.get(&cp_a.id).unwrap().is_some());
    assert_eq!(store_p2.approval_disposition(&cp_a.id).unwrap(), None);
    assert!(
        store_p2
            .get(&cp_b.id)
            .unwrap()
            .unwrap()
            .pending_hold
            .is_some(),
        "B's pending_hold must remain intact after rollback on A generation mismatch"
    );

    // 3. Overlapping ID across retirements and updates is rejected cleanly with zero mutations.
    assert!(
        !store_p1
            .retire_and_update_atomic(
                &[(cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed)],
                &[(gen_a, &cp_a)],
            )
            .unwrap()
    );
    assert!(store_p2.get(&cp_a.id).unwrap().is_some());
    assert_eq!(store_p2.approval_disposition(&cp_a.id).unwrap(), None);

    // 4. SQLite abort while updating B AFTER A deleted rolls back A's delete + disposition too.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_unhold_b
             BEFORE UPDATE ON approvals
             WHEN NEW.id = 'appr-retire-unhold-b'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated crash unholding B after retiring A');
             END;",
        )
        .unwrap();
    }
    assert!(
        store_p1
            .retire_and_update_approvals_atomic(
                &[(cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed)],
                &[(gen_b, &unheld_b)],
            )
            .is_err()
    );
    assert!(store_p2.get(&cp_a.id).unwrap().is_some());
    assert_eq!(store_p2.approval_disposition(&cp_a.id).unwrap(), None);
    assert!(
        store_p2
            .get(&cp_b.id)
            .unwrap()
            .unwrap()
            .pending_hold
            .is_some()
    );

    // 5. Removing the fault commits BOTH retire-A (with disposition) AND unhold-B atomically.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TRIGGER fail_unhold_b;").unwrap();
    }
    assert!(
        store_p1
            .retire_and_update_atomic(
                &[(cp_a.id.as_str(), gen_a, ApprovalDisposition::Executed)],
                &[(gen_b, &unheld_b)],
            )
            .unwrap()
    );
    assert_eq!(
        store_p2
            .get_approval_checkpoint_and_disposition(&cp_a.id)
            .unwrap(),
        (None, Some(ApprovalDisposition::Executed))
    );
    let b_final = store_p2
        .get_approval_with_generation(&cp_b.id)
        .unwrap()
        .expect("B remains Pending after A retires");
    assert_eq!(b_final.generation, gen_b + 1);
    assert!(b_final.checkpoint.stage.is_pending());
    assert_eq!(b_final.checkpoint.pending_hold, None);
}

#[test]
fn concurrent_v6_to_v7_migration_never_clobbers_reconciled_or_fresh_v7_authoritative_rows() {
    use rusqlite::Connection;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    fn open(path: &std::path::Path, opener: &str) -> ArcStore {
        let mut context = String::new();
        ArcStore::open_with_busy_report(path, |report| context = format!(" ({report})"))
            .unwrap_or_else(|err| panic!("{opener} failed to open v6 database: {err:?}{context}"))
    }

    // Part A: Deterministic two-connection lock-held v6 -> v7 race!
    // Connection 1 holds BEGIN IMMEDIATE on a v6 DB while Connection 2 enters `ArcStore::open`.
    // Connection 2 reads `user_version == 6` before acquiring its IMMEDIATE lock; Connection 1
    // upgrades v6 -> v7, promotes the v6 session to `authoritative = 1`, AND inserts a brand-new
    // v7 `authoritative = 1` session history row before committing. When Connection 2 acquires
    // IMMEDIATE, it MUST re-check `PRAGMA user_version` inside the IMMEDIATE transaction, observe
    // v7, and leave BOTH authoritative rows strictly `authoritative = 1`!
    let b1 = bundle();
    let v6_db = bundle_db_path(b1.path());
    std::fs::create_dir_all(v6_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&v6_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE runtime_blobs (
                 key TEXT PRIMARY KEY,
                 body TEXT NOT NULL CHECK (json_valid(body)),
                 generation INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO runtime_blobs (key, body, generation)
             VALUES ('session_history:v6-sess', '[\"legacy\"]', 1);
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }

    let mut conn1 = Connection::open(&v6_db).unwrap();
    conn1.busy_timeout(Duration::from_secs(5)).unwrap();
    let tx1 = conn1
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();

    // Thread 2 runs full `ArcStore::open` while `tx1` still holds the v6 write lock.
    let db_for_t2 = v6_db.clone();
    let t2 = std::thread::spawn(move || open(&db_for_t2, "delayed opener"));

    // Give Thread 2 enough time to open SQLite, read `user_version == 6` under WAL, and block on
    // `BEGIN IMMEDIATE` waiting for `tx1`.
    std::thread::sleep(Duration::from_millis(120));

    // Connection 1 completes v6 -> v7 migration, reconciles `v6-sess` to `authoritative = 1`,
    // AND writes a brand-new v7 `authoritative = 1` session history row, then commits!
    tx1.execute_batch(
        "ALTER TABLE runtime_blobs ADD COLUMN authoritative INTEGER NOT NULL DEFAULT 1 CHECK (authoritative IN (0,1));
         UPDATE runtime_blobs SET authoritative = 0 WHERE substr(key, 1, 16) = 'session_history:';
         PRAGMA user_version = 7;
         UPDATE runtime_blobs
            SET body = '[\"reconciled\"]', generation = 2, authoritative = 1
          WHERE key = 'session_history:v6-sess';
         INSERT INTO runtime_blobs (key, body, generation, authoritative)
         VALUES ('session_history:v7-fresh', '[\"fresh-v7\"]', 1, 1);",
    )
    .unwrap();
    tx1.commit().unwrap();

    // Thread 2 unblocks and finishes `ArcStore::open`: MUST NOT re-run migration v7!
    let store2 = t2.join().unwrap();
    assert_eq!(store2.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        store2
            .session_history_blob_with_generation("v6-sess")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[\"reconciled\"]".to_string(),
            generation: 2,
            authoritative: true,
        }),
        "delayed second opener must NOT reset reconciled v6->v7 session back to authoritative = 0"
    );
    assert_eq!(
        store2
            .session_history_blob_with_generation("v7-fresh")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[\"fresh-v7\"]".to_string(),
            generation: 1,
            authoritative: true,
        }),
        "delayed second opener must NOT reset fresh v7 session back to authoritative = 0"
    );

    // Part B: Two threads concurrently running full `ArcStore::open` on the same v6 file, with
    // one thread reconciling the migrated row and inserting a fresh v7 row immediately on open.
    let b2 = bundle();
    let v6_concurrent_db = bundle_db_path(b2.path());
    std::fs::create_dir_all(v6_concurrent_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&v6_concurrent_db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE runtime_blobs (
                 key TEXT PRIMARY KEY,
                 body TEXT NOT NULL CHECK (json_valid(body)),
                 generation INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO runtime_blobs (key, body, generation)
             VALUES ('session_history:v6-race', '[]', 1);
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
             PRAGMA user_version = 6;",
        )
        .unwrap();
    }
    let barrier = Arc::new(Barrier::new(2));
    let db_a = v6_concurrent_db.clone();
    let bar_a = Arc::clone(&barrier);
    let ta = std::thread::spawn(move || {
        bar_a.wait();
        let store = open(&db_a, "reconciling opener");
        let promoted = store
            .reconcile_legacy_session_history_cas("v6-race", "[\"promoted\"]", 1)
            .unwrap();
        assert_eq!(promoted, Some(2));
        let fresh = store
            .put_session_history_blob_cas("v7-concurrent-fresh", "[\"new\"]", 0)
            .unwrap();
        assert_eq!(fresh, Some(1));
        store
    });
    let db_b = v6_concurrent_db.clone();
    let bar_b = Arc::clone(&barrier);
    let tb = std::thread::spawn(move || {
        bar_b.wait();
        open(&db_b, "second concurrent opener")
    });
    let store_a = ta.join().unwrap();
    let store_b = tb.join().unwrap();
    assert_eq!(store_a.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(store_b.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(
        store_b
            .session_history_blob_with_generation("v6-race")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[\"promoted\"]".to_string(),
            generation: 2,
            authoritative: true,
        })
    );
    assert_eq!(
        store_b
            .session_history_blob_with_generation("v7-concurrent-fresh")
            .unwrap(),
        Some(StoredSessionHistory {
            body: "[\"new\"]".to_string(),
            generation: 1,
            authoritative: true,
        })
    );
}

#[test]
fn outbound_history_cas_defers_atomically_while_any_approval_checkpoint_active() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage};

    let b = bundle();
    let store_a = store_in(b.path());
    let store_b = store_in(b.path());
    let session = "sess-outbound-defer";

    // Gen 1: Pending approval committed on `session`.
    let gen1_json = r#"[{"role":"user","content":[{"type":"text","text":"deploy"}]}]"#;
    assert_eq!(
        store_a
            .put_session_history_blob_cas(session, gen1_json, 0)
            .unwrap(),
        Some(1)
    );

    let mut cp = checkpoint(10_000);
    cp.id = "appr-outbound-defer".into();
    cp.session_id = session.into();
    store_a.put(&cp).unwrap();

    // 1. Pending checkpoint blocks proactive outbound append on `session`, while an unrelated
    //    session without active approvals commits cleanly!
    let proactive_json = r#"[{"role":"assistant","content":[{"type":"text","text":"ping"}],"proactive_outbound":true}]"#;
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(session, proactive_json, 1)
            .unwrap(),
        OutboundHistoryCommit::DeferredActiveApproval
    );
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval("sess-other", proactive_json, 0)
            .unwrap(),
        OutboundHistoryCommit::Committed { generation: 1 }
    );
    assert_eq!(
        store_a
            .session_history_blob_with_generation(session)
            .unwrap(),
        Some(StoredSessionHistory {
            body: gen1_json.to_string(),
            generation: 1,
            authoritative: true,
        })
    );

    // 2. Executing checkpoint ALSO blocks proactive outbound append on `session`.
    cp.stage = ApprovalStage::executing(true, 101, "host-a", "claim-a", 99_999);
    store_a.put(&cp).unwrap();
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(session, proactive_json, 1)
            .unwrap(),
        OutboundHistoryCommit::DeferredActiveApproval
    );

    // 3. Executed checkpoint + Gen 2 tool result committed under fence: proactive outbound append
    //    holding expected_gen = 2 MUST STILL defer atomically (never advancing Gen 2 -> Gen 3!).
    cp.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        101,
        "host-a",
        "claim-a",
        99_999,
    );
    store_a.put(&cp).unwrap();
    let gen2_json = r#"[{"role":"user","content":[{"type":"text","text":"deploy"}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"ok","is_error":false}]}]"#;
    assert_eq!(
        store_a
            .commit_history_if_owned(
                session,
                gen2_json,
                1,
                &[(cp.id.as_str(), "claim-a")],
                |_| { Ok(()) }
            )
            .unwrap(),
        FencedHistoryCommit::Committed { generation: 2 }
    );
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(session, proactive_json, 2)
            .unwrap(),
        OutboundHistoryCommit::DeferredActiveApproval
    );
    assert_eq!(
        store_a
            .session_history_blob_with_generation(session)
            .unwrap(),
        Some(StoredSessionHistory {
            body: gen2_json.to_string(),
            generation: 2,
            authoritative: true,
        })
    );

    // 4. Genuine approval reply commits cleanly as Gen 3 and retires the checkpoint.
    let gen3_json = r#"[{"role":"user","content":[{"type":"text","text":"deploy"}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"ok","is_error":false}]},{"role":"assistant","content":[{"type":"text","text":"done"}]}]"#;
    assert_eq!(
        store_a
            .commit_history_if_owned(
                session,
                gen3_json,
                2,
                &[(cp.id.as_str(), "claim-a")],
                |_| { Ok(()) }
            )
            .unwrap(),
        FencedHistoryCommit::Committed { generation: 3 }
    );
    store_a
        .retire_approval_with_disposition(&cp.id, ApprovalDisposition::Executed)
        .unwrap();

    // 5. After retirement: stale generation fails with StaleGeneration; fresh expected_gen = 3
    //    commits cleanly as Gen 4!
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(session, proactive_json, 2)
            .unwrap(),
        OutboundHistoryCommit::StaleGeneration
    );
    assert_eq!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(session, proactive_json, 3)
            .unwrap(),
        OutboundHistoryCommit::Committed { generation: 4 }
    );
    assert_eq!(
        store_a
            .session_history_blob_with_generation(session)
            .unwrap(),
        Some(StoredSessionHistory {
            body: proactive_json.to_string(),
            generation: 4,
            authoritative: true,
        })
    );

    // 6. Unreconciled legacy `authoritative = 0` row is refused with Err even with zero approvals.
    {
        let conn = rusqlite::Connection::open(bundle_db_path(b.path())).unwrap();
        conn.execute(
            "INSERT INTO runtime_blobs (key, body, generation, authoritative) \
             VALUES ('session_history:sess-legacy-outbound', '[]', 1, 0)",
            [],
        )
        .unwrap();
    }
    assert!(
        store_b
            .put_session_history_blob_cas_if_no_active_approval(
                "sess-legacy-outbound",
                proactive_json,
                1,
            )
            .is_err()
    );
}

#[test]
fn only_a_persons_message_counts_as_one() {
    let b = bundle();
    let s = store_in(b.path());
    assert_eq!(s.last_person_inbound_ms().unwrap(), None);
    let said = |transport: &str, at: u64, meta: serde_json::Value| {
        let payload = json!({"params": {"transport_meta": meta}});
        let ev = InboundEvent {
            transport,
            idempotency_key: &format!("{transport}:{at}"),
            payload: &payload,
        };
        s.record_inbound(&ev, at).unwrap();
    };
    said("teams", 100, json!(null));
    for (at, transport) in (200..).zip(["habit", "scheduler", "subagent", "a2a", "mcp", "cli"]) {
        said(transport, at, json!(null));
    }
    said("imessage", 300, json!({"relay": {"from": "mcp:desk"}}));
    assert_eq!(s.last_person_inbound_ms().unwrap(), Some(100));
    said("imessage", 400, json!({"is_group": true}));
    assert_eq!(s.last_person_inbound_ms().unwrap(), Some(400));
}

/// Another computer goes by this to tell whether a message still needs an answer.
#[test]
fn a_message_that_joined_a_turn_shares_whether_its_answer_went_out() {
    let b = bundle();
    let store = store_in(b.path());
    let payload = json!({"params": {"conversation_id": "c1"}});
    for key in ["first", "joined"] {
        let ev = InboundEvent {
            transport: "chat",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&ev, 100).unwrap();
    }
    store.join_turn("first", "joined", 100).unwrap();
    let went_out = || {
        let turns = store.recent_turns(0, 9).unwrap();
        ["first", "joined"].map(|key| turns.iter().find(|t| t.key == key).unwrap().went_out)
    };
    assert_eq!(went_out(), [None, None]);
    let answer = attempt("out:first:1", false, false);
    store.begin_side_effect(&answer, 101).unwrap();
    assert_eq!(went_out(), [Some(true); 2]);
    store.mark_unsent("out:first:1", 102).unwrap();
    assert_eq!(went_out(), [Some(false); 2]);
    store.mark_wrote("first", 103).unwrap();
    assert_eq!(went_out(), [Some(true); 2]);
}

/// Who is held is told once on each machine, so a text that moves with its channel stays held here.
#[test]
fn only_a_held_strangers_teams_message_is_told_as_unanswered() {
    let b = bundle();
    let store = store_in(b.path());
    let payload = json!({"params": {"conversation_id": "c1"}});
    let went_out = |transport: &str| {
        let key = &format!("{transport}:one");
        let ev = InboundEvent {
            transport,
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&ev, 100).unwrap();
        let why = json!({"reason": "unknown"});
        store.hold_stranger(key, key, &why, 101).unwrap();
        let turns = store.recent_turns(0, 9).unwrap();
        turns.iter().find(|t| t.key == *key).unwrap().went_out
    };
    assert_eq!(
        ["imessage", "mail", "a2a", "teams"].map(went_out),
        [None, None, None, Some(false)]
    );
}

/// Another machine leaves the same message alone only on this.
#[test]
fn an_a2a_answer_is_told_as_delivered_only_when_the_other_agent_took_all_of_it() {
    let b = bundle();
    let store = store_in(b.path());
    let payload = json!({"params": {"conversation_id": "c1"}});
    let delivered = |transport: &str, name: &str, parts: &[Option<&str>], card: bool| {
        let key = &format!("{transport}:{name}");
        let ev = InboundEvent {
            transport,
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&ev, 100).unwrap();
        for (part, id) in (1..).zip(parts) {
            let out = format!("out:{key}:{part}");
            let send = attempt(&out, false, false);
            let card = card.then_some(("checkpoint", "digest"));
            store
                .begin_side_effect_with_payload(&send, &json!({}), card, 101)
                .unwrap();
            match id {
                Some(id) => {
                    let id = format!("{id}:{out}");
                    let receipt = json!({"external_message_id": id, "delivered_at": 102});
                    store.record_receipt(&out, &receipt, 102).unwrap();
                }
                None => store.quarantine_side_effect(&out, 102).unwrap(),
            }
        }
        let turns = store.recent_turns(0, 50).unwrap();
        let turn = turns.iter().find(|t| t.key == *key).unwrap();
        // A note says nothing at all when it isn't certain.
        let said = serde_json::to_value(turn).unwrap();
        assert_eq!(said.get("delivered").is_some(), turn.delivered.is_some());
        turn.delivered
    };
    let direct = Some("direct");
    let text_only = Some("a2a-text-only:direct");
    assert_eq!(
        delivered("a2a", "whole", &[direct, text_only], false),
        Some(true)
    );
    let unsure: [(&str, &[Option<&str>]); 6] = [
        ("rest", &[]),
        ("failed", &[None]),
        ("half", &[direct, None]),
        ("relay", &[Some("relay")]),
        ("relay-text", &[Some("a2a-text-only:relay")]),
        ("no-address", &[Some("a2a-no-reply")]),
    ];
    for (name, parts) in unsure {
        assert_eq!(delivered("a2a", name, parts, false), None, "{name}");
    }
    assert_eq!(delivered("a2a", "card", &[direct], true), None);
    assert_eq!(delivered("teams", "whole", &[direct], false), None);
}

/// The times are those of a real declined turn: it was started before the engine took it up, which is
/// when a block counts from.
#[test]
fn a_block_is_matched_to_the_turn_that_started_shortly_before_it_was_taken_up() {
    let b = bundle();
    let store = store_in(b.path());
    let payload = json!({"text": "hi"});
    for (key, at) in [
        ("k1", 100_000),
        ("k2", 199_295),
        ("k3", 300_000),
        ("k4", 301_000),
    ] {
        store.record_inbound(&inbound(key, &payload), at).unwrap();
        store.begin_turn(key, 3, at).unwrap();
    }
    let keys = ["k1", "k2", "k3", "k4"];
    let block = |id: &str, began: u64, lane: &str| {
        let body = json!({
            "session_id": "chat", "answered_by": "other", "lane": lane,
            "at_ms": began + 4_000, "turn_ms": 4_000,
        });
        store.put_record(KIND_MODEL_BLOCKS, id, &body).unwrap();
    };
    let found = || {
        let mut found: Vec<_> = (store.stood_in_keys("chat", &keys).unwrap())
            .into_iter()
            .collect();
        found.sort();
        found
    };
    // Requests beside a turn are blocked on the inner lane, and say nothing about the turn.
    block("beside", 100_100, "inner");
    assert!(found().is_empty());
    block("one", 200_000, "outward");
    assert_eq!(found(), ["k2"]);
    // Two turns fit, so neither is guessed.
    block("two", 301_500, "outward");
    assert_eq!(found(), ["k2"]);
    let others = store.stood_in_keys("another chat", &keys).unwrap();
    assert!(others.is_empty());
}
