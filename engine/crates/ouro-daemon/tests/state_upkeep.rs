//! `state/` stays bounded with no archive: week-old shell overflow logs are deleted, and a log
//! file past 5 MB is cut to its newest whole lines, in place.

use ouro_arc::KIND_OBLIGATIONS;
use ouro_core::{Clock, ManualClock};
use ouro_daemon::heart::upkeep::{LOG_KEEP_BYTES, LOG_MAX_BYTES, OVERFLOW_MAX_AGE, Swept, sweep};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn aged(path: &std::path::Path, age: Duration, now: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(now - age)
        .unwrap();
}

#[test]
fn week_old_overflow_logs_go_and_newer_ones_stay() {
    let dir = tempfile::tempdir().unwrap();
    let overflow = dir.path().join("state/overflow");
    fs::create_dir_all(&overflow).unwrap();
    let now = SystemTime::now();
    let (old, fresh, other) = (
        overflow.join("run-1-1.log"),
        overflow.join("run-2-1.log"),
        overflow.join("notes.txt"),
    );
    for p in [&old, &fresh, &other] {
        fs::write(p, "out").unwrap();
    }
    aged(&old, OVERFLOW_MAX_AGE + Duration::from_secs(60), now);
    aged(&other, OVERFLOW_MAX_AGE * 2, now);
    aged(&fresh, OVERFLOW_MAX_AGE - Duration::from_secs(60), now);

    let swept = sweep(dir.path(), now);

    assert_eq!(swept.overflow_removed, 1);
    assert_eq!(swept.bytes_freed, 3);
    assert!(!old.exists());
    assert!(fresh.exists());
    assert!(other.exists(), "only the shell's own logs are swept");
}

#[test]
fn a_log_past_its_limit_keeps_its_newest_whole_lines_and_its_writer() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("state/daemon/logs");
    fs::create_dir_all(&logs).unwrap();
    let path = logs.join("voice-tunnel-stderr.log");
    let small = logs.join("voice-tunnel-stdout.log");
    fs::write(&small, "fine\n").unwrap();
    // A writer that holds the file open for append, as launchd does for a job's stderr.
    let mut writer = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let line = "2026-12-19T00:45:48Z INF Registered tunnel connection connIndex=1\n";
    let mut n = 0;
    while (n * line.len()) as u64 <= LOG_MAX_BYTES {
        writer.write_all(line.as_bytes()).unwrap();
        n += 1;
    }
    writer.write_all(b"newest line\n").unwrap();
    let before = fs::metadata(&path).unwrap().len();

    let swept = sweep(dir.path(), SystemTime::now());

    let after = fs::metadata(&path).unwrap().len();
    assert_eq!(swept.logs_cut, 1);
    assert!(after <= LOG_KEEP_BYTES && after > LOG_KEEP_BYTES - line.len() as u64 * 2);
    assert_eq!(swept.bytes_freed, before - after);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("2026-12-19"), "starts at a whole line");
    assert!(text.ends_with("newest line\n"));
    assert_eq!(fs::read_to_string(&small).unwrap(), "fine\n");

    writer.write_all(b"after the cut\n").unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.ends_with("newest line\nafter the cut\n"),
        "the writer carries on at the end"
    );
    assert_eq!(fs::metadata(&path).unwrap().len(), after + 14);
}

#[test]
fn a_bundle_with_nothing_to_sweep_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(sweep(dir.path(), SystemTime::now()), Swept::default());
}

fn synthetic(dir: &std::path::Path) -> std::path::PathBuf {
    let root = dir.join("synthetic.ouro");
    fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "synthetic", "humanFacing": lane, "agentFacing": lane});
    fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    root
}

/// The export reads every record, and a turn that ran it kept its session busy meanwhile
/// (ouroboros#3530). A command that runs one turn itself has no loop to leave it to.
#[test]
fn a_turn_leaves_the_export_to_the_daemons_loop() {
    for served in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = synthetic(dir.path());
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let daemon = Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>);
        if served {
            daemon.interrupted_turns().unwrap();
        }
        let body = json!({"id": "tidy", "status": "active"});
        daemon
            .arc_store()
            .unwrap()
            .put_record(KIND_OBLIGATIONS, "tidy", &body)
            .unwrap();
        daemon.mark_snapshots_dirty();
        clock.advance(60_000);
        let file = root.join("arc/obligations/tidy.json");

        daemon
            .run_turn(&TurnRequest::new("s1", "hello"), &SyntheticModel)
            .unwrap();
        assert_eq!(file.exists(), !served, "served: {served}");

        daemon.flush_snapshots_if_due().unwrap();
        assert!(file.exists(), "served: {served}");
    }
}

/// Nothing remembers that a daemon was killed before it wrote its last changes out, so the next
/// one writes everything out.
#[test]
fn the_next_daemon_writes_out_what_a_killed_one_had_not() {
    let dir = tempfile::tempdir().unwrap();
    let root = synthetic(dir.path());
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let open = || {
        let clock = Arc::clone(&clock) as Arc<dyn Clock>;
        let daemon = Daemon::open(&root).unwrap().with_clock(clock);
        daemon.interrupted_turns().unwrap();
        daemon
    };
    let killed = open();
    let store = killed.arc_store().unwrap();
    let body = json!({"id": "tidy", "status": "active"});
    store.put_record(KIND_OBLIGATIONS, "tidy", &body).unwrap();
    let turn = TurnRequest::new("s1", "hello");
    killed.run_turn(&turn, &SyntheticModel).unwrap();
    drop((killed, store));
    let file = root.join("arc/obligations/tidy.json");
    assert!(!file.exists());

    let next = open();
    clock.advance(60_000);
    next.flush_snapshots_if_due().unwrap();
    assert!(file.exists());
}
