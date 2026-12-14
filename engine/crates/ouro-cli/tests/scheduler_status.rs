#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 status` shows the owner's quiet hours and idle reflection: what `agent.json` sets
//! while no daemon runs, and what the running daemon's scheduler started with while one does.

use ouro_cli::{EXIT_DONE, Output, run};
use ouro_core::{Clock, ManualClock};
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const HOUR_MS: u64 = 3_600_000;

/// A synthetic-model bundle whose `agent.json` sets `scheduler` to `block`, or leaves the key out
/// when `block` is `None`.
fn bundle(dir: &Path, block: Option<Value>) -> PathBuf {
    let root = dir.join("evening.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    write_agent_json(&root, block);
    std::fs::write(root.join("psyche/SOUL.md"), "Let the owner sleep.").unwrap();
    root
}

fn write_agent_json(root: &Path, block: Option<Value>) {
    let mut cfg = json!({
        "name": "evening",
        "outward": {"provider": "synthetic", "model": "synthetic-outward"},
        "inner": {"provider": "synthetic", "model": "synthetic-inner"},
        "senses": {"cli": {"enabled": true}},
    });
    if let Some(block) = block {
        cfg["scheduler"] = block;
    }
    std::fs::write(root.join("agent.json"), cfg.to_string()).unwrap();
}

fn call(args: &[&str]) -> Output {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run(&args, &mut Cursor::new(Vec::new()))
}

/// `status --json` for the bundle at `root`: its `data`.
fn status_json(root: &Path) -> Value {
    let out = call(&["status", "--bundle", root.to_str().unwrap(), "--json"]);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    v["data"].clone()
}

/// The `scheduler:` line of `status` for the bundle at `root`, if it has one.
fn status_line(root: &Path) -> Option<String> {
    let out = call(&["status", "--bundle", root.to_str().unwrap()]);
    assert_eq!(out.exit, EXIT_DONE, "{}", out.stderr);
    out.stdout
        .lines()
        .find(|line| line.starts_with("  scheduler:"))
        .map(str::to_string)
}

fn wall_now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[test]
fn without_a_daemon_status_shows_what_agent_json_sets_for_the_next_up() {
    // Quiet hours around this hour, in UTC: from the hour before until two hours after it starts.
    let now = wall_now_ms();
    let hour = now / HOUR_MS % 24;
    let (start, end) = ((hour + 23) % 24, (hour + 2) % 24);
    let ends_at_ms = (now / HOUR_MS + 2) * HOUR_MS;
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        Some(json!({
            "quiet_hours": {"start_hour": start, "end_hour": end, "utc_offset_minutes": 0},
            "auto_reflect_idle_minutes": 15,
        })),
    );
    let data = status_json(&root);
    assert_eq!(data["daemon_running"], false);
    assert_eq!(
        data["scheduler"],
        json!({
            "quiet_hours": {
                "start_hour": start,
                "end_hour": end,
                "utc_offset_minutes": 0,
                "active": true,
                "ends_at_ms": ends_at_ms,
            },
            "auto_reflect_idle_ms": 900_000,
        })
    );
    assert_eq!(
        status_line(&root).unwrap(),
        format!(
            "  scheduler: quiet hours {start:02}:00 to {end:02}:00 (UTC), quiet now; idle \
             reflection after 15 min"
        )
    );

    // Quiet hours later today, and no idle reflection.
    let (start, end) = ((hour + 3) % 24, (hour + 5) % 24);
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        Some(json!({"quietHours": {"startHour": start, "endHour": end, "utcOffsetMinutes": 0}})),
    );
    let data = status_json(&root);
    assert_eq!(data["scheduler"]["quiet_hours"]["active"], false);
    assert_eq!(data["scheduler"]["quiet_hours"]["ends_at_ms"], Value::Null);
    assert_eq!(data["scheduler"]["auto_reflect_idle_ms"], Value::Null);
    assert_eq!(
        status_line(&root).unwrap(),
        format!("  scheduler: quiet hours {start:02}:00 to {end:02}:00 (UTC)")
    );

    // Without the block, or with one that can't be used, both are off and there is no line.
    for block in [None, Some(json!({"quietHours": {"startHour": 22}}))] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path(), block.clone());
        assert_eq!(
            status_json(&root)["scheduler"],
            json!({"quiet_hours": null, "auto_reflect_idle_ms": null}),
            "{block:?}"
        );
        assert_eq!(status_line(&root), None, "{block:?}");
    }
}

#[test]
fn beside_a_running_daemon_status_shows_what_its_scheduler_started_with() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        Some(json!({
            "quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480},
            "autoReflectIdleMinutes": 15,
        })),
    );
    // 23:00 on the 10th at UTC-8, on the daemon's clock: quiet until 07:00 there, 15:00 UTC.
    let night = ouro_arc::parse_iso8601_utc_ms("2026-12-11T07:00:00Z").unwrap();
    let morning = ouro_arc::parse_iso8601_utc_ms("2026-12-11T15:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(night));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(clock as Arc<dyn Clock>),
    );
    let server = ControlServer::start(
        daemon,
        Arc::new(SyntheticModel),
        None,
        ControlConfig {
            write_descriptor: true,
            ..ControlConfig::default()
        },
    )
    .unwrap();

    let running = json!({
        "quiet_hours": {
            "start_hour": 22,
            "end_hour": 7,
            "utc_offset_minutes": -480,
            "active": true,
            "ends_at_ms": morning,
        },
        "auto_reflect_idle_ms": 900_000,
    });
    let data = status_json(&root);
    assert_eq!(data["daemon_running"], true, "{data}");
    assert_eq!(data["scheduler"], running);
    let line = "  scheduler: quiet hours 22:00 to 07:00 (UTC-08:00), quiet now; idle reflection \
                after 15 min";
    assert_eq!(status_line(&root).as_deref(), Some(line));

    // The scheduler keeps what it started with: an edit to agent.json waits for the next `up`,
    // and status says what the scheduler is doing, not what the file now says.
    write_agent_json(&root, None);
    assert_eq!(status_json(&root)["scheduler"], running);
    assert_eq!(status_line(&root).as_deref(), Some(line));

    // Once the daemon stops, status shows the file again.
    drop(server);
    let data = status_json(&root);
    assert_eq!(data["daemon_running"], false);
    assert_eq!(
        data["scheduler"],
        json!({"quiet_hours": null, "auto_reflect_idle_ms": null})
    );
    assert_eq!(status_line(&root), None);
}
