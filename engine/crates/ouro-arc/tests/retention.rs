use ouro_arc::{
    ArcStore, HabitReceipt, InboundEvent, ScheduledTask, bundle_db_path, scheduled_history,
};
use ouro_core::{Clock, ContentBlock, Message, SystemClock};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

const AGE: u64 = 14 * 86_400_000;
const ID: &str = "task-1000-01234567";
const SESSION: &str = "scheduled:task-1000-01234567";

fn mirror(root: &Path) -> PathBuf {
    root.join("state/sessions").join(format!(
        "{}.history.json",
        ouro_arc::session_file_stem(SESSION)
    ))
}

fn fixture(root: &Path) -> (ArcStore, String) {
    run(root, None)
}

fn run(root: &Path, watch: Option<&str>) -> (ArcStore, String) {
    let store = ArcStore::open_bundle(root).unwrap();
    store.set_machine("here").unwrap();
    let history = seed(&store, root, watch, ID, "r");
    (store, history)
}

fn seed(store: &ArcStore, root: &Path, watch: Option<&str>, id: &str, receipt: &str) -> String {
    seed_with_outcome(store, root, watch, id, receipt, "completed")
}

fn seed_with_outcome(
    store: &ArcStore,
    root: &Path,
    watch: Option<&str>,
    id: &str,
    receipt: &str,
    outcome: &str,
) -> String {
    let session = format!("scheduled:{id}");
    let key = format!("{session}:2000");
    let mut task: ScheduledTask = serde_json::from_value(json!({
        "id": id, "title":"watch", "prompt":"check", "schedule":"1970-01-01T00:00:02Z",
        "enabled":true, "status":"active", "one_shot":true, "next_run_ms":2000,
        "machine_id":"here", "created_at_ms":1000
    }))
    .unwrap();
    if let Some(kind) = watch {
        task.status = "watching".into();
        task.schedule = "when a fixture fires".into();
        task.next_run_ms = None;
        store
            .transaction(|tx| {
                tx.put_local_task(&task, None)?;
                let job = if kind=="event" {""} else {"job"};
                tx.put_record("job_monitors", id, &json!({
                    "job_id":job, "wake_on":kind, "pattern":"event",
                    "command":"", "cwd":"", "max_wakes":2, "wakes":1, "expires_at_ms":9000,"done":false
                }))?;
                Ok(())
            })
            .unwrap();
        task.status = "active".into();
        task.next_run_ms = Some(2000);
        store
            .cas_update(
                "scheduled_tasks",
                id,
                1,
                &serde_json::to_value(&task).unwrap(),
            )
            .unwrap();
    } else {
        store.create_local_task(&task, None).unwrap();
    }
    let claimed = store
        .claim_due_scheduled_task(2000, "claim", false, &[])
        .unwrap()
        .unwrap();
    let payload =
        json!({"session":session,"inbound_key":key,"transport":"scheduler","message":"check"});
    store
        .record_inbound(
            &InboundEvent {
                transport: "scheduler",
                idempotency_key: &key,
                payload: &payload,
            },
            2000,
        )
        .unwrap();
    store.begin_turn(&key, 3, 2000).unwrap();
    let history = serde_json::to_string(&[
        Message::user_text("check").with_id(format!("turn:{key}")),
        Message::assistant(vec![
            ContentBlock::tool_use("a", "read_file", json!({"path":"fixture"})),
            ContentBlock::tool_use("c", "grep", json!({"pattern":"fixture"})),
            ContentBlock::tool_use("old", "recall_memory", json!({"query":"garden"})),
            ContentBlock::tool_use("new", "look_up", json!({"query":"garden"})),
            ContentBlock::tool_use(
                "e",
                "shell",
                json!({"command":"post --key 1 hello","repeatable":true}),
            ),
            ContentBlock::tool_use("d", "post__reply", json!({"text":"hello"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("a", "\u{e9}".repeat(32768), false),
            ContentBlock::tool_result("c", "broken ".repeat(4096), true),
            ContentBlock::tool_result("old", "old notes ".repeat(1024), false),
            ContentBlock::tool_result("new", "new notes ".repeat(1024), false),
            ContentBlock::tool_result("d", "sent as 7 ".repeat(64), false),
            ContentBlock::tool_result("e", "sent as 8 ".repeat(64), false),
        ]),
        Message::user_text("keep this instruction"),
        Message::assistant(vec![
            ContentBlock::tool_use("b", "send_message", json!({"sense":"a2a","conversation_id":"peer","text":"sent"})),
            ContentBlock::tool_use("f", "send_message", json!({"sense":" a2a ","conversation_id":"peer","text":"queued"})),
        ]),
        Message::user(vec![
            ContentBlock::tool_result("b", r#"{"sense":"a2a","submission":"receiver_accepted","message_id":"direct:accepted"}"#, false),
            ContentBlock::tool_result("f", r#"{"sense":" a2a ","submission":"relay_queued","message_id":"relay:queued"}"#, false),
        ]),
        Message::assistant_text("complete reply"),
    ])
    .unwrap();
    store
        .put_session_history_blob_cas(&session, &history, 0)
        .unwrap();
    store.complete_turn(&key).unwrap();
    let mut receipt = HabitReceipt::new(
        receipt,
        id,
        "scheduled_task",
        3000,
        outcome,
        3,
        "done",
        true,
    );
    if outcome == "submitted" {
        receipt.outcome = "handed".into();
        store
            .record_scheduled_receipt(&key, &receipt, true, None)
            .unwrap();
        receipt.outcome = "submitted".into();
        assert!(
            store
                .finish_handed_reminder(&claimed.claim_token, &receipt)
                .unwrap()
        );
    } else {
        store
            .record_scheduled_receipt(&key, &receipt, true, None)
            .unwrap();
        store.complete_scheduled_task(id, "claim", outcome).unwrap();
    }
    let stem = ouro_arc::session_file_stem(&session);
    let path = root
        .join("state/sessions")
        .join(format!("{stem}.history.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, &history).unwrap();
    let ids = root.join("state/session-ids");
    fs::create_dir_all(&ids).unwrap();
    fs::write(
        ids.join(format!("{stem}.json")),
        json!({"session_id":session}).to_string(),
    )
    .unwrap();
    history
}

#[test]
fn compact_keeps_the_receipt_of_a_submitted_reminder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = ArcStore::open_bundle(root).unwrap();
    store.set_machine("here").unwrap();
    let original = seed_with_outcome(&store, root, None, ID, "r", "submitted");
    drop(store);
    let now = SystemClock.now_ms() + AGE;
    let preview = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(preview.eligible, 1);
    scheduled_history(root, Some("here"), now, preview.confirmation.as_deref()).unwrap();
    let compacted = fs::read_to_string(mirror(root)).unwrap();
    assert!(compacted.len() < original.len());
    assert!(compacted.contains("relay:queued"));
}

#[test]
fn compact_requires_a_fresh_preview_and_the_last_writer_to_leave() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let before = SystemClock.now_ms();
    let (store, original) = fixture(root);
    store
        .append_flight_event("2000-01-01", &json!({"keep":true}))
        .unwrap();
    let now = SystemClock.now_ms() + AGE;
    let receipt = store.get_record("habit_receipts", "r").unwrap();
    let task = store.get_scheduled_task(ID).unwrap();
    drop(store);
    let preview = |at| scheduled_history(root, Some("here"), at, None).unwrap();
    assert_eq!(preview(before + AGE - 1).eligible, 0);
    assert_eq!(
        scheduled_history(root, Some("there"), now, None)
            .unwrap()
            .eligible,
        0
    );
    let plan = preview(now);
    assert_eq!(plan.eligible, 1);
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
    let token = plan.confirmation.as_deref().unwrap();
    let apply = |value| scheduled_history(root, Some("here"), now, Some(value));
    // An idle old SQLite connection may be about to publish a mirror after its commit.
    let store = ArcStore::open_bundle(root).unwrap();
    assert!(apply(token).is_err());
    drop(store);
    assert!(apply("wrong").is_err());
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
    let applied = apply(token).unwrap();
    assert!(applied.vacuumed);
    assert!(applied.reclamation_error.is_none(), "{applied:?}");
    assert!(applied.allocated_database_change.is_some());
    assert!(applied.allocated_mirror_change.is_some());
    let after = fs::read_to_string(mirror(root)).unwrap();
    let saved = (original.len() - after.len()) as u64;
    assert!(saved > 0);
    assert_eq!(
        (applied.payload_bytes, applied.mirror_bytes),
        (saved, saved)
    );
    let store = ArcStore::open_bundle(root).unwrap();
    assert_eq!(
        store.flight_events("2000-01-01").unwrap(),
        [json!({"keep":true})]
    );
    let row = store
        .session_history_blob_with_generation(SESSION)
        .unwrap()
        .unwrap();
    assert!(row.authoritative);
    assert_eq!((row.generation, row.body), (2, after.clone()));
    let old: Vec<Message> = serde_json::from_str(&original).unwrap();
    let new: Vec<Message> = serde_json::from_str(&after).unwrap();
    assert_eq!(&old[3..], &new[3..]);
    assert_eq!(old[..2], new[..2]);
    let result = |i: usize| match &new[2].content[i] {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => (content.len() < 100, *is_error),
        other => panic!("{other:?}"),
    };
    assert_eq!((result(0), result(1)), ((true, false), (true, true)));
    assert_eq!((result(2), result(3)), ((true, false), (true, false)));
    // An outside tool's answer, or a command's, may be the receipt of something it sent.
    assert_eq!(old[2].content[4..], new[2].content[4..]);
    assert_eq!(store.get_record("habit_receipts", "r").unwrap(), receipt);
    assert_eq!(store.get_scheduled_task(ID).unwrap(), task);
    drop(store);
    assert_eq!(preview(now).eligible, 0);
}

#[test]
fn a_same_machine_backup_and_new_activity_cannot_use_the_old_preview() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    let backup = root.join("fixture-copy.db");
    store.backup_to(&backup).unwrap();
    seed(&store, root, None, "task-1000-11111111", "later");
    let now = SystemClock.now_ms() + AGE;
    drop(store);
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 2);
    // Replacing the contents can leave the same path and file identity.
    fs::copy(backup, bundle_db_path(root)).unwrap();
    assert_eq!(
        scheduled_history(root, Some("here"), now, None)
            .unwrap()
            .eligible,
        0
    );
    assert!(scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).is_err());
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);

    let other = tempfile::tempdir().unwrap();
    let (writer, previous) = fixture(other.path());
    let now = SystemClock.now_ms() + AGE;
    drop(writer);
    let plan = scheduled_history(other.path(), Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 1);
    let writer = ArcStore::open_bundle(other.path()).unwrap();
    writer
        .record_inbound(
            &InboundEvent {
                transport: "cli",
                idempotency_key: "new",
                payload: &json!({"session":SESSION}),
            },
            4000,
        )
        .unwrap();
    drop(writer);
    assert!(
        scheduled_history(
            other.path(),
            Some("here"),
            now,
            plan.confirmation.as_deref()
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(mirror(other.path())).unwrap(), previous);
}

#[test]
fn a_completed_watch_requires_its_final_transition_and_its_own_job_to_end() {
    for kind in ["event", "exit", "late"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (store, original) = run(root, Some(if kind == "late" { "exit" } else { kind }));
        drop(store);
        let preview =
            || scheduled_history(root, Some("here"), SystemClock.now_ms() + AGE, None).unwrap();
        assert_eq!(preview().eligible, 0);
        let store = ArcStore::open_bundle(root).unwrap();
        let job = ouro_arc::NewJob {
            job_id: "job".into(),
            pid: 1,
            pgid: None,
            start_time_ns: 1,
            start_unix_us: None,
            command: "fixture".into(),
            sandbox_profile: "default".into(),
            log_path: "fixture".into(),
            source: ouro_arc::Source::default(),
        };
        let finish_job = || {
            store.register_job(&job).unwrap();
            store
                .set_job_status("job", 1, ouro_arc::JobStatus::Exited, Some(0))
                .unwrap();
        };
        if kind == "exit" {
            finish_job();
        }
        let mut monitor = store.get_record("job_monitors", ID).unwrap().unwrap().body;
        monitor["done"] = json!(true);
        store
            .transaction(|tx| {
                tx.cas_update("job_monitors", ID, 1, &monitor)?;
                tx.note_scheduled_end(ID)
            })
            .unwrap();
        if kind == "late" {
            finish_job();
        }
        drop(store);
        let plan = preview();
        if kind == "late" {
            assert_eq!(plan.eligible, 0);
            continue;
        }
        assert_eq!(plan.eligible, 1);
        let actual = scheduled_history(
            root,
            Some("here"),
            SystemClock.now_ms() + AGE,
            plan.confirmation.as_deref(),
        )
        .unwrap();
        assert_eq!(actual.payload_bytes, actual.mirror_bytes);
        assert!(fs::read_to_string(mirror(root)).unwrap().len() < original.len());
    }
}

#[test]
fn approval_or_reactivation_after_preview_blocks_the_whole_change() {
    for sql in [
        "INSERT INTO approvals VALUES('held','scheduled:task-1000-01234567',1,'{}',1)",
        "UPDATE scheduled_tasks SET body=json_set(body,'$.enabled',json('true'),'$.status','active'),generation=generation+1",
        "UPDATE turn_attempts SET status='pending',generation=generation+1",
        "UPDATE turn_attempts SET status='running',generation=generation+1",
        "UPDATE turn_attempts SET machine_id='elsewhere'",
        "UPDATE habit_receipts SET body=json_set(body,'$.scheduled_key','scheduled:task-1000-01234567:999')",
        "UPDATE habit_receipts SET body=json_remove(body,'$.scheduled_key')",
        "UPDATE runtime_blobs SET generation=generation+1 WHERE key GLOB 'session_history:*'",
        "INSERT INTO side_effect_journal VALUES('tool:send_message:scheduled:task-1000-01234567:a:b','send','digest',1,0,'unknown',1,NULL,2000,NULL,1)",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (store, original) = fixture(root);
        let now = SystemClock.now_ms() + AGE;
        drop(store);
        let plan = scheduled_history(root, Some("here"), now, None).unwrap();
        assert_eq!(plan.eligible, 1);
        let store = ArcStore::open_bundle(root).unwrap();
        rusqlite::Connection::open(store.path())
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        drop(store);
        assert!(
            scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).is_err(),
            "{sql}"
        );
        assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
        let store = ArcStore::open_bundle(root).unwrap();
        assert_eq!(store.session_history_blob(SESSION).unwrap(), Some(original));
    }
}

#[test]
fn failure_after_staging_but_before_commit_leaves_both_copies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    let now = SystemClock.now_ms() + AGE;
    rusqlite::Connection::open(store.path()).unwrap().execute_batch(
        "CREATE TRIGGER stop_record BEFORE UPDATE ON runtime_blobs WHEN OLD.key GLOB 'scheduled_origin:*'
         BEGIN SELECT RAISE(ABORT,'injected failure'); END;"
    ).unwrap();
    drop(store);
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 1);
    let error =
        scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).unwrap_err();
    assert!(error.to_string().contains("injected failure"), "{error}");
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
    let store = ArcStore::open_bundle(root).unwrap();
    assert_eq!(store.session_history_blob(SESSION).unwrap(), Some(original));
}

#[test]
fn an_interrupted_publication_repairs_only_the_exact_previous_mirror() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    let now = SystemClock.now_ms() + AGE;
    drop(store);
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    let pending = root.join("state/paused-mirror");
    let path = mirror(root);
    // Keep the original file for the crash point between SQLite commit and rename.
    let old = fs::File::open(&path).unwrap();
    let mut prior = serde_json::from_str::<Vec<Message>>(&original).unwrap();
    prior[2] = Message::user(vec![ContentBlock::tool_result("a", "short", false)]);
    let compact = serde_json::to_string(&prior).unwrap();
    let ident = |s: &str| {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(s.as_bytes()))
    };
    use std::os::unix::fs::MetadataExt;
    let meta = old.metadata().unwrap();
    let birth = meta
        .created()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let file = ident(&format!(
        "{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        birth.as_nanos(),
        path.canonicalize().unwrap().display()
    ));
    let store = ArcStore::open_bundle(root).unwrap();
    let db = rusqlite::Connection::open(bundle_db_path(root)).unwrap();
    db.execute("UPDATE runtime_blobs SET body=?1,generation=generation+1 WHERE key GLOB 'session_history:*'",[&compact]).unwrap();
    db.execute("UPDATE runtime_blobs SET body=json_set(body,'$.previous',?1,'$.published',?2,'$.mirror',?3) WHERE key GLOB 'scheduled_origin:*'",
        rusqlite::params![ident(&original),ident(&compact),file]).unwrap();
    drop(db);
    drop(store);
    let retry = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_ne!(plan.confirmation, retry.confirmation);
    assert_eq!(retry.payload_bytes, 0);
    assert_eq!(retry.mirror_bytes, (original.len() - compact.len()) as u64);
    fs::rename(&path, &pending).unwrap();
    let missing = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(missing.pending_mirrors, 1);
    assert!(missing.confirmation.is_some());
    assert_ne!(retry.confirmation, missing.confirmation);
    fs::write(&path, &original).unwrap();
    assert!(scheduled_history(root, Some("here"), now, retry.confirmation.as_deref()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    fs::rename(&pending, &path).unwrap();
    let repaired =
        scheduled_history(root, Some("here"), now, retry.confirmation.as_deref()).unwrap();
    assert_eq!(repaired.payload_bytes, 0);
    assert_eq!(repaired.mirror_bytes, retry.mirror_bytes);
    assert_eq!(fs::read_to_string(path).unwrap(), compact);
    assert_eq!(
        scheduled_history(root, Some("here"), now, None)
            .unwrap()
            .eligible,
        0
    );
}

#[test]
fn legacy_writer_between_sqlite_commit_and_mirror_rename_keeps_exclusive_apply_out() {
    use ouro_core::policy::{ApprovalDisposition, ApprovalStage, ApprovalStore};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    let now = SystemClock.now_ms() + AGE;
    drop(store);
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 1);
    let store = ArcStore::open_bundle(root).unwrap();
    let mut cp = super::runtime::checkpoint(1000);
    cp.stage = ApprovalStage::executed(
        true,
        vec![],
        false,
        Some(ApprovalDisposition::Executed),
        101,
        "host",
        "claim",
        99_999,
    );
    store.put(&cp).unwrap();
    store
        .commit_history_if_owned("sess-1", "[]", 0, &[(&cp.id, "claim")], |_| {
            let err = scheduled_history(root, Some("here"), now, plan.confirmation.as_deref())
                .unwrap_err();
            assert!(
                err.is_busy() || err.to_string().contains("exclusive access"),
                "{err}"
            );
            assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_reader_pinning_the_wal_is_not_a_successful_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    store
        .append_flight_event("2000-01-01", &json!({"data":"x".repeat(65536)}))
        .unwrap();
    let reader = rusqlite::Connection::open(store.path()).unwrap();
    reader
        .execute_batch("BEGIN; SELECT * FROM flight_events;")
        .unwrap();
    let report = store.compact_flight_events(30, None).unwrap();
    assert_eq!(report.deleted_total, 1);
    assert!(report.vacuumed && report.checkpoint_busy);
    assert!(report.reusable_bytes_before_vacuum > 0);
    reader.execute_batch("ROLLBACK").unwrap();
    assert!(
        !store
            .compact_flight_events(30, None)
            .unwrap()
            .checkpoint_busy
    );
}

#[test]
fn a_copy_put_back_is_not_local_however_it_was_put_back() {
    for how in ["in place", "as a new file", "with its record", "elsewhere"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (store, original) = fixture(root);
        drop(store);
        let state = root.join("state");
        let files = ["ouro.db", "history-custody.json"].map(|f| state.join(f));
        let copy = files.each_ref().map(|f| fs::read(f).unwrap());
        // Work goes on after the copy was taken.
        let store = ArcStore::open_bundle(root).unwrap();
        seed(&store, root, None, "task-1000-11111111", "later");
        drop(store);
        let preview = |at: &Path| {
            scheduled_history(at, Some("here"), SystemClock.now_ms() + AGE, None).unwrap()
        };
        let plan = preview(root);
        assert_eq!(plan.eligible, 2, "{how}");
        let other = tempfile::tempdir().unwrap();
        let at = match how {
            "in place" => {
                fs::write(&files[0], &copy[0]).unwrap();
                root
            }
            "as a new file" => {
                // Even the newest copy is another file.
                let new = state.join("new.db");
                fs::copy(&files[0], &new).unwrap();
                fs::rename(new, &files[0]).unwrap();
                root
            }
            "with its record" => {
                fs::write(&files[0], &copy[0]).unwrap();
                fs::write(&files[1], &copy[1]).unwrap();
                root
            }
            _ => {
                fs::create_dir(other.path().join("state")).unwrap();
                for file in &files {
                    let to = other.path().join("state").join(file.file_name().unwrap());
                    fs::copy(file, to).unwrap();
                }
                other.path()
            }
        };
        let found = preview(at);
        assert_eq!(
            (found.eligible, found.custody_unverified),
            (0, true),
            "{how}"
        );
        // Opening it, and working in it again, doesn't make what it brought local.
        let store = ArcStore::open_bundle(at).unwrap();
        seed(&store, at, None, "task-1000-22222222", "after");
        drop(store);
        assert_eq!(preview(at).eligible, 1, "{how}");
        assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
    }
}

#[test]
fn a_copy_put_back_in_place_is_not_local_though_no_task_came_or_went_since() {
    for how in ["a later save", "a backup"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (store, original) = fixture(root);
        let copy = root.join("copy.db");
        if how == "a backup" {
            store.backup_to(&copy).unwrap();
            drop(store);
        } else {
            drop(store);
            fs::copy(bundle_db_path(root), &copy).unwrap();
            let store = ArcStore::open_bundle(root).unwrap();
            store
                .put_session_history_blob_cas(SESSION, &original, 1)
                .unwrap()
                .unwrap();
        }
        let preview =
            || scheduled_history(root, Some("here"), SystemClock.now_ms() + AGE, None).unwrap();
        assert!(!preview().custody_unverified, "{how}");
        fs::copy(&copy, bundle_db_path(root)).unwrap();
        let found = preview();
        assert_eq!(
            (found.eligible, found.custody_unverified),
            (0, true),
            "{how}"
        );
    }
}

#[test]
fn a_session_file_set_aside_by_a_run_cut_off_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, _) = fixture(root);
    drop(store);
    let aside = root.join("state/sessions/.retaining-x");
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("original"), "old").unwrap();
    let now = SystemClock.now_ms() + AGE;
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!((plan.eligible, &plan.leftovers), (1, &vec![aside.clone()]));
    let done = scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).unwrap();
    assert_eq!(done.leftovers, [aside]);
    assert!(done.mirror_errors.is_empty(), "{done:?}");
}

#[test]
fn a_restart_or_a_crash_keeps_earlier_histories_local() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, _) = fixture(root);
    // Nothing is closed, as when the process is killed.
    std::mem::forget(store);
    let kept = root.join("state/history-custody.json");
    let before = fs::read(&kept).unwrap();
    let store = ArcStore::open_bundle(root).unwrap();
    seed(&store, root, None, "task-1000-11111111", "later");
    let preview =
        || scheduled_history(root, Some("here"), SystemClock.now_ms() + AGE, None).unwrap();
    // The daemon has it open all along.
    assert_eq!(preview().eligible, 2);
    // The next commit landed and the file beside it didn't.
    let file = serde_json::from_slice::<serde_json::Value>(&fs::read(&kept).unwrap()).unwrap();
    let mut behind = serde_json::from_slice::<serde_json::Value>(&before).unwrap();
    behind["file"] = file["file"].clone();
    fs::write(&kept, behind.to_string()).unwrap();
    assert_eq!(preview().eligible, 2);
}

#[test]
fn a_publisher_without_a_database_connection_excludes_apply() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    drop(store);
    let now = SystemClock.now_ms() + AGE;
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 1);
    let _writer = ouro_arc::history_writer(&root.join("state")).unwrap();
    assert!(scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).is_err());
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
}

#[test]
fn an_older_open_wal_handle_needs_no_knowledge_of_the_directory_lock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    drop(store);
    let now = SystemClock.now_ms() + AGE;
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(plan.eligible, 1);
    let old = rusqlite::Connection::open(bundle_db_path(root)).unwrap();
    old.execute_batch("BEGIN IMMEDIATE; SELECT body FROM runtime_blobs; COMMIT;")
        .unwrap();
    assert!(scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).is_err());
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), original);
    drop(old);
    let applied = scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).unwrap();
    assert!(applied.payload_bytes > 0);
}

#[test]
fn a_divergent_mirror_protects_only_its_own_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    let other = seed(&store, root, None, "task-1000-11111111", "other");
    drop(store);
    fs::write(mirror(root), "[]").unwrap();
    let now = SystemClock.now_ms() + AGE;
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!((plan.conflicts, plan.eligible), (1, 1));
    let report = scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).unwrap();
    assert_eq!((report.conflicts, report.eligible), (1, 1));
    let store = ArcStore::open_bundle(root).unwrap();
    assert_eq!(store.session_history_blob(SESSION).unwrap(), Some(original));
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), "[]");
    assert!(
        store
            .session_history_blob("scheduled:task-1000-11111111")
            .unwrap()
            .unwrap()
            .len()
            < other.len()
    );
}

#[test]
fn post_commit_failure_keeps_counts_and_retries_acknowledgment_without_a_second_shrink() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (store, original) = fixture(root);
    rusqlite::Connection::open(store.path())
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER stop_ack BEFORE UPDATE ON runtime_blobs
         WHEN OLD.key GLOB 'scheduled_origin:*' AND json_type(OLD.body,'$.mirror')='text'
         BEGIN SELECT RAISE(ABORT,'ack blocked'); END;",
        )
        .unwrap();
    drop(store);
    let now = SystemClock.now_ms() + AGE;
    let plan = scheduled_history(root, Some("here"), now, None).unwrap();
    let report = scheduled_history(root, Some("here"), now, plan.confirmation.as_deref()).unwrap();
    let new = fs::read_to_string(mirror(root)).unwrap();
    let saved = (original.len() - new.len()) as u64;
    assert!(saved > 0);
    assert_eq!(
        (
            report.payload_bytes,
            report.mirror_bytes,
            report.pending_mirrors
        ),
        (saved, saved, 1)
    );
    assert!(
        report
            .mirror_errors
            .iter()
            .any(|m| m.contains("ack blocked"))
    );
    let store = ArcStore::open_bundle(root).unwrap();
    rusqlite::Connection::open(store.path())
        .unwrap()
        .execute_batch("DROP TRIGGER stop_ack")
        .unwrap();
    drop(store);
    let retry = scheduled_history(root, Some("here"), now, None).unwrap();
    assert_eq!(retry.eligible, 1);
    let result = scheduled_history(root, Some("here"), now, retry.confirmation.as_deref()).unwrap();
    assert_eq!(
        (
            result.payload_bytes,
            result.mirror_bytes,
            result.pending_mirrors
        ),
        (0, 0, 0)
    );
    assert_eq!(fs::read_to_string(mirror(root)).unwrap(), new);
}
