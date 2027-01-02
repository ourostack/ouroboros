//! What the model actually hears after the running engine changes.

use ouro_core::build::identity;
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelRequest, StopReason, Trust,
};
use ouro_daemon::{Daemon, ENGINE_VERSION, TurnRequest};
use ouro_mind::{prompt::turn_context_of, testing::ScriptedModel};
use serde_json::json;
use std::fs;
use std::sync::{Condvar, Mutex};

fn bundle(previous: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("reader.ouro");
    fs::create_dir_all(root.join("psyche")).unwrap();
    fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    fs::write(
        root.join("agent.json"),
        json!({
            "name": "reader",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
        })
        .to_string(),
    )
    .unwrap();
    if let Some(previous) = previous {
        fs::write(
            root.join("bundle-meta.json"),
            json!({"runtimeVersion": previous}).to_string(),
        )
        .unwrap();
    }
    dir
}

fn turn(session: &str) -> TurnRequest {
    let mut req = TurnRequest::new(session, "What changed?");
    req.trust = Trust::Family;
    req
}

fn answer() -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta("Hello".into()),
        ModelEvent::Stop(StopReason::EndTurn),
    ]
}

fn notice(request: &ModelRequest) -> Option<&str> {
    let context = turn_context_of(request.messages.last().unwrap()).unwrap();
    let start = context.find("\nOuroboros ")? + 1;
    let text = context[start..].strip_suffix("\n</turn_context>").unwrap();
    println!("{text}");
    Some(text)
}

#[test]
fn only_the_first_eligible_turn_gets_the_change_even_across_restarts() {
    let dir = bundle(Some("v2-alpha.9"));
    let root = dir.path().join("reader.ouro");
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    let daemon = Daemon::open(&root).unwrap();
    let mut friend = turn("friend");
    friend.trust = Trust::Friend;
    daemon.run_turn(&friend, &model).unwrap();
    let mut child = turn("child");
    child.transport = Some("subagent".into());
    daemon.run_turn(&child, &model).unwrap();
    let mut private = turn("scheduled:refusal-1");
    private.transport = Some("scheduler".into());
    daemon.run_turn(&private, &model).unwrap();
    let mut look = turn("scheduled:first-look-job-1");
    look.transport = Some("scheduler".into());
    daemon.run_turn(&look, &model).unwrap();
    fs::write(
        root.join("hooks.json"),
        json!({"hooks": [{"event": "turnStart",
        "action": {"decision": "block", "reason": "not admitted"}}]})
        .to_string(),
    )
    .unwrap();
    let blocked = daemon.run_turn(&turn("blocked"), &model).unwrap();
    assert_eq!(blocked.text, "blocked by hook: not admitted");
    let sql = format!(
        "SELECT t.outcome,c.id AS call_id FROM turn_attempts t \
        LEFT JOIN model_calls c ON c.turn_id=t.inbound_key WHERE t.inbound_key='{}'",
        blocked.inbound_key
    );
    let rows = daemon
        .arc_store()
        .unwrap()
        .query_readonly(&sql, Default::default())
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["outcome"], "rested");
    assert!(rows[0]["call_id"].is_null());
    fs::write(root.join("hooks.json"), r#"{"hooks":[]}"#).unwrap();
    drop(daemon);

    let daemon = Daemon::open(&root).unwrap();
    let mut opening = turn("first");
    opening.inbound_key = Some("opening".into());
    daemon.run_turn(&opening, &model).unwrap();
    daemon.run_turn(&turn("first"), &model).unwrap();
    drop(daemon);
    Daemon::open(&root)
        .unwrap()
        .run_turn(&turn("second"), &model)
        .unwrap();
    let requests = model.requests();
    let expected = format!("Ouroboros changed from v2-alpha.9 to {}.", identity());
    assert_eq!(
        requests.iter().map(notice).collect::<Vec<_>>(),
        [None, None, None, None, Some(expected.as_str()), None, None]
    );
    assert_eq!(requests[4].system, requests[5].system);
    assert_eq!(
        requests[5]
            .messages
            .iter()
            .filter_map(turn_context_of)
            .filter(|text| text.contains(&expected))
            .count(),
        1
    );
}

#[test]
fn a_fresh_install_hears_nothing_and_any_earlier_build_is_named_once() {
    // Every source build from before the notice left the same version.
    for (previous, named) in [
        (None, None),
        (Some(ENGINE_VERSION), Some("an earlier source build")),
        (Some("v2-99.0.0"), Some("v2-99.0.0")),
    ] {
        let dir = bundle(previous);
        let daemon = Daemon::open(dir.path().join("reader.ouro")).unwrap();
        let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
        daemon.run_turn(&turn("one"), &model).unwrap();
        daemon.run_turn(&turn("two"), &model).unwrap();
        let expected =
            named.map(|named| format!("Ouroboros changed from {named} to {}.", identity()));
        let requests = model.requests();
        assert_eq!(notice(&requests[0]), expected.as_deref());
        assert_eq!(notice(&requests[1]), None);
    }
}

#[test]
fn simultaneous_sessions_do_not_wait_for_each_other_or_both_announce_the_update() {
    let dir = bundle(Some("v2-alpha.9"));
    let root = dir.path().join("reader.ouro");
    let a = Daemon::open(&root).unwrap();
    let b = Daemon::open(&root).unwrap();
    a.arc_store().unwrap();
    b.arc_store().unwrap();
    let arrived = Mutex::new(0);
    let both = Condvar::new();
    let model = ScriptedModel::new(Box::new(move |_, _| {
        let mut count = arrived.lock().unwrap();
        *count += 1;
        both.notify_all();
        let (_count, wait) = both
            .wait_timeout_while(count, crate::turn_watchdog::DEADLINE, |n| *n < 2)
            .unwrap();
        assert!(
            !wait.timed_out(),
            "the other session never reached the model"
        );
        Ok(answer())
    }));
    std::thread::scope(|scope| {
        scope.spawn(|| a.run_turn(&turn("a"), &model).unwrap());
        scope.spawn(|| b.run_turn(&turn("b"), &model).unwrap());
    });
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests.iter().filter_map(notice).count(), 1);
}

#[test]
fn an_outage_before_the_first_step_retries_but_a_saved_step_is_already_a_receipt() {
    let dir = bundle(Some("v2-alpha.9"));
    let root = dir.path().join("reader.ouro");
    let daemon = Daemon::open(&root).unwrap();
    let outage = ScriptedModel::failing(ModelError::Unavailable("offline".into()));
    assert!(daemon.run_turn(&turn("before"), &outage).is_err());
    assert!(notice(&outage.requests()[0]).is_some());
    drop(daemon);

    let daemon = Daemon::open(&root).unwrap();
    let interrupted = ScriptedModel::new(Box::new(|_, step| {
        if step == 0 {
            Ok(vec![
                ModelEvent::Block(ContentBlock::tool_use("call", "sense_status", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ])
        } else {
            Err(ModelError::Unavailable("second step cut off".into()))
        }
    }));
    assert!(daemon.run_turn(&turn("during"), &interrupted).is_err());
    assert!(notice(&interrupted.requests()[0]).is_some());
    assert_eq!(interrupted.call_count(), 2);
    drop(daemon);

    let daemon = Daemon::open(&root).unwrap();
    let saved = daemon
        .arc_store()
        .unwrap()
        .session_history_blob("during")
        .unwrap()
        .unwrap();
    assert!(saved.contains("Ouroboros changed from"));
    assert!(saved.contains("sense_status"));
    let next = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    daemon.run_turn(&turn("after"), &next).unwrap();
    assert_eq!(notice(&next.requests()[0]), None);
}

#[test]
fn interrupting_the_receipt_cannot_leave_a_saved_step_without_it() {
    let dir = bundle(Some("v2-alpha.9"));
    let root = dir.path().join("reader.ouro");
    let daemon = Daemon::open(&root).unwrap();
    let arc = daemon.arc_store().unwrap();
    // Interrupt the receipt after SQLite has written the assistant step, before commit.
    rusqlite::Connection::open(arc.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER interrupt_receipt BEFORE UPDATE ON runtime_blobs
         WHEN OLD.key = 'runtime_version_told' AND EXISTS (
            SELECT 1 FROM runtime_blobs WHERE key = 'session_history:interrupted'
         ) BEGIN SELECT RAISE(ABORT, 'receipt interrupted'); END;",
        )
        .unwrap();
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    let error = daemon.run_turn(&turn("interrupted"), &model).unwrap_err();
    assert!(error.to_string().contains("receipt interrupted"), "{error}");
    assert!(arc.session_history_blob("interrupted").unwrap().is_none());
    assert_eq!(
        arc.told_runtime_version().unwrap().as_deref(),
        Some("v2-alpha.9")
    );
    drop(arc);
    drop(daemon);
    let daemon = Daemon::open(&root).unwrap();
    daemon.run_turn(&turn("retry"), &model).unwrap();
    daemon.run_turn(&turn("later"), &model).unwrap();
    let requests = model.requests();
    assert!(notice(&requests[1]).is_some());
    assert_eq!(notice(&requests[2]), None);
}

#[test]
fn guided_retry_keeps_the_guidance_but_only_one_notice() {
    for another_session_first in [false, true] {
        let dir = bundle(Some("v2-alpha.9"));
        let root = dir.path().join("reader.ouro");
        let mut req = turn("guided");
        req.inbound_key = Some("guided-opening".into());
        let first = Daemon::open(&root).unwrap();
        let cancel = CancelToken::new();
        cancel.steer("Keep the blue folder");
        let outage = ScriptedModel::failing(ModelError::Unavailable("before output".into()));
        assert!(first.run_turn_unjournaled(&req, &outage, cancel).is_err());
        let expected = format!("Ouroboros changed from v2-alpha.9 to {}.", identity());
        let count = |r: &ModelRequest| {
            r.messages
                .iter()
                .map(|m| m.text().matches(&expected).count())
                .sum::<usize>()
        };
        assert_eq!(count(&outage.requests()[0]), 1);
        let saved = first
            .arc_store()
            .unwrap()
            .session_history_blob("guided")
            .unwrap()
            .unwrap();
        assert!(saved.contains("Keep the blue folder"));
        let opening: Vec<ouro_core::Message> = serde_json::from_str(&saved).unwrap();
        let first_request = outage.requests();
        let original = turn_context_of(&first_request[0].messages[0]).unwrap();
        let without_notice = original.split_once("\nOuroboros ").unwrap().0;
        assert_eq!(
            turn_context_of(&opening[0]).unwrap(),
            format!("{without_notice}\n</turn_context>")
        );
        drop(first);

        let retry = Daemon::open(&root).unwrap();
        let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
        if another_session_first {
            retry.run_turn(&turn("other"), &model).unwrap();
        }
        retry
            .run_turn_unjournaled(&req, &model, CancelToken::new())
            .unwrap();
        let requests = model.requests();
        let resumed = requests.last().unwrap();
        assert!(
            resumed
                .messages
                .iter()
                .any(|m| m.text().contains("Keep the blue folder"))
        );
        assert_eq!(requests.iter().map(count).sum::<usize>(), 1);
        assert_eq!(count(resumed), usize::from(!another_session_first));
        assert!(!saved.contains(&expected));
    }
}

#[test]
fn a_version_synced_from_another_machine_is_not_news() {
    let dir = bundle(Some("v2-alpha.8"));
    let root = dir.path().join("reader.ouro");
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    Daemon::open(&root)
        .unwrap()
        .run_turn(&turn("before"), &model)
        .unwrap();
    // `bundle-meta.json` travels with the bundle's Git repository.
    ouro_arc::update_bundle_runtime_version(&root, "v2-alpha.9").unwrap();
    Daemon::open(&root)
        .unwrap()
        .run_turn(&turn("after"), &model)
        .unwrap();
    let requests = model.requests();
    assert!(notice(&requests[0]).is_some());
    assert_eq!(notice(&requests[1]), None);
}

#[test]
fn a_failed_metadata_refresh_does_not_repeat_a_saved_notice() {
    let dir = bundle(Some("v2-alpha.9"));
    let root = dir.path().join("reader.ouro");
    // Refuse the metadata writer's staging file but leave state/ouro.db writable.
    fs::create_dir(root.join(".bundle-meta.json.tmp-ouro")).unwrap();
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    for session in ["first", "after-restart"] {
        let daemon = Daemon::open(&root).unwrap();
        daemon.run_turn(&turn(session), &model).unwrap();
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .told_runtime_version()
                .unwrap()
                .as_deref(),
            Some(identity().as_str())
        );
        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("bundle-meta.json")).unwrap()).unwrap();
        assert_eq!(meta["runtimeVersion"], "v2-alpha.9");
    }
    let requests = model.requests();
    assert!(notice(&requests[0]).is_some());
    assert_eq!(notice(&requests[1]), None);
}

#[test]
fn an_unreported_intermediate_build_does_not_replace_the_baseline() {
    for initial in ["v2-alpha.7", "v2-alpha.6"] {
        let dir = bundle(Some(initial));
        let root = dir.path().join("reader.ouro");
        let arc = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        arc.observe_runtime_version(&root, "v2-alpha.8", "v2-alpha.8")
            .unwrap();
        drop(arc);
        let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
        Daemon::open(&root)
            .unwrap()
            .run_turn(&turn("next"), &model)
            .unwrap();
        let expected = format!("Ouroboros changed from {initial} to {}.", identity());
        assert_eq!(notice(&model.requests()[0]), Some(expected.as_str()));
    }
}

#[test]
fn an_unreadable_version_file_costs_no_later_notice() {
    let dir = bundle(None);
    let root = dir.path().join("reader.ouro");
    fs::write(root.join("bundle-meta.json"), "<<<<<<< ours").unwrap();
    let arc = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    assert!(
        arc.observe_runtime_version(&root, "v2-alpha.8", "v2-alpha.8")
            .is_err()
    );
    drop(arc);
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    Daemon::open(&root)
        .unwrap()
        .run_turn(&turn("next"), &model)
        .unwrap();
    let expected = format!("Ouroboros changed from v2-alpha.8 to {}.", identity());
    assert_eq!(notice(&model.requests()[0]), Some(expected.as_str()));
}

#[test]
fn migrating_from_v1_is_not_a_rollback() {
    let dir = bundle(Some("0.1.0-alpha.1814"));
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    Daemon::open(dir.path().join("reader.ouro"))
        .unwrap()
        .run_turn(&turn("migrated"), &model)
        .unwrap();
    let expected = format!("Ouroboros changed from 0.1.0-alpha.1814 to {}.", identity());
    assert_eq!(notice(&model.requests()[0]), Some(expected.as_str()));
}

/// A turn left behind for dead never returns to let go of the notice it hadn't told yet.
#[test]
fn a_turn_left_behind_for_dead_leaves_the_notice_to_the_next() {
    let dir = bundle(Some("v2-alpha.9"));
    let daemon = Daemon::open(dir.path().join("reader.ouro")).unwrap();
    let (asked, hung) = std::sync::mpsc::channel();
    let (let_go, stay) = std::sync::mpsc::channel::<()>();
    let (asked, stay) = (Mutex::new(asked), Mutex::new(stay));
    let stuck = ScriptedModel::new(Box::new(move |_, _| {
        asked.lock().unwrap().send(()).unwrap();
        let _ = stay.lock().unwrap().recv();
        Ok(answer())
    }));
    let model = ScriptedModel::new(Box::new(|_, _| Ok(answer())));
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let dead =
            scope.spawn(|| daemon.run_turn_unjournaled(&turn("dead"), &stuck, cancel.clone()));
        hung.recv().unwrap();
        daemon.run_turn(&turn("beside"), &model).unwrap();
        cancel.abandon();
        daemon.run_turn(&turn("next"), &model).unwrap();
        daemon.run_turn(&turn("after"), &model).unwrap();
        drop(let_go);
        dead.join().unwrap().unwrap();
    });
    daemon.run_turn(&turn("last"), &model).unwrap();
    let heard: Vec<bool> = model
        .requests()
        .iter()
        .map(|r| notice(r).is_some())
        .collect();
    assert_eq!(heard, [false, true, false, false]);
}
