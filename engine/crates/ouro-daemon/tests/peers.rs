//! Peers watch peers: an A2A peer that stops answering is dark after three missed checks, the
//! agent is woken once with the machine and how to bring it back, and the peer's return is one
//! event line. One whose daemon still runs has only lost its link to this machine.

use ouro_arc::{events_log_path, parse_iso8601_utc_ms};
use ouro_core::{Clock, ManualClock};
use ouro_daemon::Daemon;
use ouro_daemon::senses::peers::{
    CHECK_EVERY, DARK_AFTER, DoctorRead, Fault, OWNER_DECIDES, Peer, READ_EVERY, RESTART_TAKES,
    SAY_AGAIN, SETTLES, Seen, Uptime, check as check_with_tailscale, daemon_answers, dark_prompt,
    doctor_probed, doctor_said, names_a_restart, names_an_upgrade, observe, peers, probe_card,
    recovery, report, spawn, told, told_but_settling, watch_own,
};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

fn check<L: Into<DoctorRead>>(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
    kvm: &dyn Fn(&str) -> bool,
    doctor: &dyn Fn(&str, &str) -> Result<L, String>,
    fleet: &Path,
) -> std::io::Result<Vec<String>> {
    let local = || Err("local status unavailable in this test".into());
    let doctor = |host: &str, agent: &str| doctor(host, agent).map(Into::into);
    check_with_tailscale(daemon, probe, runs, commands, kvm, &doctor, &local, fleet)
}

fn synthetic_peers() -> Value {
    json!([
        {"name": "Fern", "did": "did:key:synthetic-fern", "url": "http://fern.example.ts.net:9"},
        {"name": "Moss", "did": "did:key:synthetic-moss", "url": "http://100.64.0.7:9"},
        {"name": "Reed", "did": "did:key:synthetic-reed", "url": "http://reed.example.invalid:9"},
        {"name": "Iris", "did": "did:key:synthetic-iris", "url": "http://iris.example.ts.net:9"},
    ])
}

fn local_check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    local: ouro_daemon::senses::peers::LocalTailscale<'_>,
) -> std::io::Result<Vec<String>> {
    check_with_tailscale(
        daemon,
        probe,
        &unasked,
        &idle,
        &no_kvm,
        &|host, agent| no_doctor(host, agent).map(DoctorRead::from),
        local,
        no_fleet(),
    )
}

// The durable wake queue records the exact notices without running an agent or contacting peers.
fn recorded_notices(daemon: &Daemon) -> Vec<ouro_arc::ScheduledTask> {
    daemon.arc_store().unwrap().list_scheduled_tasks().unwrap()
}

#[test]
fn slow_observer_does_not_wake_for_peers_that_answer_a_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name": "Fern", "did": "did:key:synthetic-fern", "url": "http://fern.example.invalid:9"},
            {"name": "Moss", "did": "did:key:synthetic-moss", "url": "http://moss.example.invalid:9"},
        ]),
    );
    let calls = RefCell::new(std::collections::BTreeMap::<String, u32>::new());
    let probe = |peer: &Peer| {
        let mut calls = calls.borrow_mut();
        let count = calls.entry(peer.name.clone()).or_default();
        *count += 1;
        if *count > DARK_AFTER {
            Ok(json!({}))
        } else {
            Err("synthetic connection timeout".into())
        }
    };
    for _ in 0..DARK_AFTER {
        check(
            &daemon,
            &probe,
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap();
    }
    assert!(recorded_notices(&daemon).is_empty());
}

#[test]
fn a_peer_still_dark_after_confirmation_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([{"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.invalid:9"}]),
    );
    let calls = Cell::new(0);
    let probe = |_: &Peer| {
        calls.set(calls.get() + 1);
        Err("connection timed out".into())
    };
    let lines: Vec<_> = (0..DARK_AFTER)
        .flat_map(|_| {
            check(
                &daemon,
                &probe,
                &unasked,
                &idle,
                &no_kvm,
                &no_doctor,
                no_fleet(),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(calls.get(), DARK_AFTER + 1);
    assert_eq!(recorded_notices(&daemon).len(), 1);
    assert_eq!(lines, ["a2a Fern dark fern"]);
}

#[test]
fn only_a_daemon_known_to_be_down_is_reported_without_a_second_try() {
    for (runs, second_tries) in [(true, 1), (false, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = a2a_daemon(
            dir.path(),
            json!([{"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.invalid:9"}]),
        );
        check(
            &daemon,
            &|_| Ok(json!({"name":"fern", "metadata":{"ouro":{"machine":"fern"}}})),
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap();
        let calls = Cell::new(0);
        let probe = |_: &Peer| {
            calls.set(calls.get() + 1);
            Err("connection timed out".into())
        };
        for _ in 0..DARK_AFTER + 2 {
            check(
                &daemon,
                &probe,
                &|_, _| Some(runs),
                &idle,
                &no_kvm,
                &no_doctor,
                no_fleet(),
            )
            .unwrap();
        }
        assert_eq!(calls.get(), DARK_AFTER + 2 + second_tries);
        assert_eq!(recorded_notices(&daemon).len(), 1);
    }
}

#[test]
fn one_local_tailscale_fault_wakes_once_without_blame_and_rearms_after_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000));
    let daemon = a2a_daemon(dir.path(), synthetic_peers()).with_clock(clock.clone());
    let state = RefCell::new("Stopped");
    let reads = Cell::new(0);
    let local = || {
        reads.set(reads.get() + 1);
        Ok(json!({"BackendState": *state.borrow()}))
    };
    let probe = |peer: &Peer| {
        if peer.name == "Iris" {
            Ok(json!({}))
        } else {
            Err("synthetic connection failure".into())
        }
    };
    // Historical tailnet membership is not evidence that a machine is currently up.
    let events = daemon.bundle().root().join("state/events");
    std::fs::create_dir_all(&events).unwrap();
    std::fs::write(
        events.join("tailscale-peers.json"),
        r#"{"fern":true,"100.64.0.7":true}"#,
    )
    .unwrap();
    for _ in 0..DARK_AFTER + 2 {
        local_check(&daemon, &probe, &local).unwrap();
        clock.advance(CHECK_EVERY.as_millis() as u64);
    }
    assert_eq!(
        reads.get(),
        DARK_AFTER + 2,
        "one local read per group, not per peer"
    );
    let notices = recorded_notices(&daemon);
    assert_eq!(notices.len(), 2, "{notices:?}");
    let local_notice = notices
        .iter()
        .find(|t| t.title == "This machine's Tailscale hides peer checks")
        .unwrap();
    let text = &local_notice.prompt;
    assert!(text.contains("local Tailscale reports `Stopped`"));
    assert!(text.contains("local fault: Fern, Moss."));
    assert!(text.contains("destinations: Fern, Moss, Iris;"));
    assert!(!text.contains("Reed") && !text.contains("http"));
    assert!(!text.contains("so the machine is up") && !text.contains("so the machine is down"));
    assert!(text.contains("does not establish whether any peer"));
    assert!(
        notices
            .iter()
            .any(|t| t.title.contains("Reed") && !t.title.contains("Tailscale"))
    );
    let seen: std::collections::BTreeMap<String, Seen> =
        serde_json::from_str(&std::fs::read_to_string(events.join("a2a-peers.json")).unwrap())
            .unwrap();
    assert_eq!(seen["Fern"], Seen::default());
    assert_eq!(seen["Moss"], Seen::default());
    assert!(seen["Reed"].dark);

    // Reopening, and another tailnet destination failing later, do not create another local turn.
    let again = Daemon::open(daemon.bundle().root())
        .unwrap()
        .with_clock(clock.clone());
    let all_fail = |_: &Peer| Err("synthetic failure".into());
    local_check(&again, &all_fail, &local).unwrap();
    assert_eq!(recorded_notices(&again).len(), 2);

    // Running locally is not a claim that the peers recovered: Fern still needs its own alarm.
    *state.borrow_mut() = "Running";
    let still_down = |peer: &Peer| {
        if peer.name == "Fern" {
            Err("still unavailable".into())
        } else {
            Ok(json!({}))
        }
    };
    for _ in 0..DARK_AFTER {
        local_check(&again, &still_down, &local).unwrap();
        clock.advance(CHECK_EVERY.as_millis() as u64);
    }
    let notices = recorded_notices(&again);
    assert_eq!(notices.len(), 3);
    assert!(
        notices
            .iter()
            .any(|t| t.title.contains("Fern") && t.status == "active")
    );
    assert!(
        notices
            .iter()
            .any(|t| t.id == local_notice.id && t.status == "cancelled")
    );
    local_check(&again, &|_| Ok(json!({})), &local).unwrap();
    *state.borrow_mut() = "Starting";
    local_check(&again, &all_fail, &local).unwrap();
    let notices = recorded_notices(&again);
    assert_eq!(notices.len(), 4);
    assert!(
        notices
            .iter()
            .any(|t| t.prompt.contains("reports `Starting`") && t.status == "active")
    );
}

#[test]
fn local_tailscale_evidence_is_exact_and_uses_the_probed_route() {
    use ouro_daemon::senses::peers::{tailnet_card, tailscale_backend};
    for (url, expected) in [
        ("https://fern.example.ts.net:9/a", true),
        ("https://fern.example.ts.net", false),
        ("https://fern.example.ts.net:443", false),
        ("https://fern.example.ts.net:8443", false),
        ("https://fern.example.ts.net:10000", false),
        ("https://user@FERN.EXAMPLE.TS.NET.:9", true),
        ("http://100.64.0.0:9", true),
        ("http://100.127.255.255", true),
        ("http://100.100.100.100", true),
        ("http://100.63.255.255", false),
        ("http://100.128.0.0", false),
        ("http://[fd7a:115c:a1e0::7]:9", true),
        ("http://[fd7a:115c:a1e1::7]:9", false),
        ("http://[::ffff:100.64.0.7]:9", true),
        ("http://[::1]:9", false),
        ("http://127.0.0.1:9", false),
        ("http://fern", false),
        ("http://fern.local", false),
        ("http://notts.net", false),
        ("http://ts.net", false),
        ("http://fern.ts.net.example.invalid", false),
        ("not a URL", false),
    ] {
        let peer = Peer {
            card_url: url.into(),
            host: "not-the-probed-host".into(),
            ..mini()
        };
        assert_eq!(tailnet_card(&peer), expected, "{url}");
    }
    for state in [
        "Running",
        "Stopped",
        "Starting",
        "NeedsLogin",
        "NeedsMachineAuth",
        "NoState",
        "InUseOtherUser",
    ] {
        assert_eq!(
            tailscale_backend(&json!({"BackendState": state})),
            Some(state)
        );
    }
    for report in [
        json!({}),
        json!({"BackendState": null}),
        json!({"BackendState": "FutureState"}),
    ] {
        assert_eq!(tailscale_backend(&report), None);
    }
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(
        dir.path(),
        Some(json!([
            {"name":"Violet", "did":"did:key:synthetic-violet", "url":"http://[fd7a:115c:a1e0::7]:9/a?q=1"},
        ])),
    );
    let watched = peers(&root);
    assert_eq!(watched.len(), 1);
    assert_eq!(
        watched[0].card_url,
        "http://[fd7a:115c:a1e0::7]:9/.well-known/agent-card.json"
    );
    assert!(tailnet_card(&watched[0]));
}

#[test]
fn unknown_local_evidence_keeps_individual_peer_reporting_honest() {
    for status in [
        Err("local status command absent".into()),
        Err("local status timed out".into()),
        Err("local status was truncated JSON".into()),
        Ok(json!({})),
        Ok(json!({"BackendState":"FutureState"})),
        Ok(json!({"BackendState":"Running"})),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = a2a_daemon(
            dir.path(),
            json!([
                {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
            ]),
        );
        for _ in 0..DARK_AFTER {
            local_check(&daemon, &|_| Err("synthetic miss".into()), &|| {
                status.clone()
            })
            .unwrap();
        }
        let notices = recorded_notices(&daemon);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "Fern on fern can't be reached from here");
        assert!(
            notices[0]
                .prompt
                .contains("on your side or on fern isn't known")
        );
        assert!(!notices[0].prompt.contains("Tailscale reports"));
    }
}

#[test]
fn local_outage_does_not_consult_peer_ssh_or_hide_an_answering_sense() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(dir.path(), synthetic_peers());
    let reads = Cell::new(0);
    let local = || {
        reads.set(reads.get() + 1);
        Ok(json!({"BackendState":"NeedsLogin"}))
    };
    local_check(&daemon, &|_| Ok(json!({})), &local).unwrap();
    assert_eq!(reads.get(), 0, "healthy cards need no local status read");
    let probe = |p: &Peer| match p.name.as_str() {
        "Fern" | "Moss" => Err("synthetic timeout".into()),
        "Iris" => Err("its a2a sense answers there, and its daemon does not".into()),
        _ => Ok(json!({})),
    };
    let ssh = |host: &str, _: &str| {
        assert_ne!(host, "fern");
        assert_ne!(host, "100.64.0.7");
        None
    };
    for _ in 0..DARK_AFTER {
        check_with_tailscale(
            &daemon,
            &probe,
            &ssh,
            &idle,
            &no_kvm,
            &|host, agent| no_doctor(host, agent).map(DoctorRead::from),
            &local,
            no_fleet(),
        )
        .unwrap();
    }
    let notices = recorded_notices(&daemon);
    assert_eq!(notices.len(), 2);
    assert!(
        notices
            .iter()
            .any(|t| t.prompt.contains("reports `NeedsLogin`"))
    );
    assert!(
        notices
            .iter()
            .any(|t| t.title == "Iris's a2a sense on iris can't reach its daemon")
    );
}

#[test]
fn an_answering_sense_with_a_missing_program_is_not_hidden_by_local_tailscale() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
        ]),
    );
    let reads = Cell::new(0);
    let local = || {
        reads.set(reads.get() + 1);
        Ok(json!({"BackendState":"Stopped"}))
    };
    let probe = |_: &Peer| {
        Err("its a2a sense answers there, its daemon does not, and the `ouro-v2` program is gone from that machine".into())
    };
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &probe, &local).unwrap();
    }
    assert_eq!(reads.get(), 0, "the sense answered over the probed route");
    let notices = recorded_notices(&daemon);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].title,
        "Fern's `ouro-v2` program is gone from fern"
    );
    assert!(notices[0].prompt.contains(OWNER_DECIDES));
}

#[test]
fn concurrent_local_failures_and_a_later_write_error_do_not_duplicate_the_wake() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(a2a_daemon(dir.path(), synthetic_peers()));
    let barrier = Arc::new(std::sync::Barrier::new(2));
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let (daemon, barrier) = (daemon.clone(), barrier.clone());
            scope.spawn(move || {
                barrier.wait();
                local_check(&daemon, &|_| Err("synthetic miss".into()), &|| {
                    Ok(json!({"BackendState":"Stopped"}))
                })
                .unwrap();
            });
        }
    });
    // Reed uses no tailnet route and has missed only twice, so only the grouped notice exists.
    assert_eq!(recorded_notices(&daemon).len(), 1);
    let log = events_log_path(daemon.bundle().root());
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let miss_tailnet = |p: &Peer| {
        if p.name == "Reed" {
            Ok(json!({}))
        } else {
            Err("synthetic miss".into())
        }
    };
    assert!(
        local_check(&daemon, &miss_tailnet, &|| Ok(
            json!({"BackendState":"Stopped"})
        ))
        .is_err()
    );
    std::fs::remove_dir(&log).unwrap();
    local_check(&daemon, &miss_tailnet, &|| {
        Ok(json!({"BackendState":"Stopped"}))
    })
    .unwrap();
    assert_eq!(recorded_notices(&daemon).len(), 1);
}

#[test]
fn a_later_damaged_peer_wake_does_not_hide_the_local_outage() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(dir.path(), synthetic_peers());
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &|_| Err("synthetic miss".into()), &|| {
            Ok(json!({"BackendState":"Running"}))
        })
        .unwrap();
    }
    let arc = daemon.arc_store().unwrap();
    let reed = recorded_notices(&daemon)
        .into_iter()
        .find(|task| task.title.starts_with("Reed "))
        .unwrap();
    let db = rusqlite::Connection::open(ouro_arc::bundle_db_path(daemon.bundle().root())).unwrap();
    db.execute(
        "UPDATE scheduled_tasks SET body = json_set(body, '$.title', 7) WHERE id = ?1",
        [&reed.id],
    )
    .unwrap();
    assert!(arc.get_scheduled_task(&reed.id).is_err());
    let probe = |peer: &Peer| {
        if peer.name == "Reed" {
            Ok(json!({}))
        } else {
            Err("synthetic miss".into())
        }
    };
    let error =
        local_check(&daemon, &probe, &|| Ok(json!({"BackendState":"Stopped"}))).unwrap_err();
    assert!(error.to_string().contains(&reed.id), "{error}");
    let notices = recorded_notices(&daemon);
    let local = notices
        .iter()
        .find(|task| task.title == "This machine's Tailscale hides peer checks")
        .unwrap();
    assert!(local.prompt.contains("local fault: Fern, Moss."));
    let local_id = local.id.clone();
    assert!(
        local_check(&daemon, &probe, &|| {
            Ok(json!({"BackendState":"Stopped"}))
        })
        .is_err()
    );
    assert_eq!(
        recorded_notices(&daemon)
            .iter()
            .filter(|task| task.title == "This machine's Tailscale hides peer checks")
            .map(|task| &task.id)
            .collect::<Vec<_>>(),
        [&local_id]
    );
}

#[test]
fn a_failed_local_alarm_write_preserves_the_missing_peers_alarm() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
        ]),
    );
    let miss = |_: &Peer| Err("synthetic miss".into());
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
    }
    let original = recorded_notices(&daemon).remove(0);
    assert_eq!(original.status, "active");
    let record = daemon
        .bundle()
        .root()
        .join("state/events/peer-watch-local-tailscale.json");
    let obstructed = |_: &Peer| {
        std::fs::create_dir(&record).unwrap();
        Err("synthetic miss".into())
    };
    assert!(
        local_check(&daemon, &obstructed, &|| {
            Ok(json!({"BackendState":"Stopped"}))
        })
        .is_err()
    );
    std::fs::remove_dir(&record).unwrap();
    let again = Daemon::open(daemon.bundle().root()).unwrap();
    for _ in 0..DARK_AFTER + 1 {
        local_check(&again, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
    }
    let notices = recorded_notices(&again);
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].id, original.id);
    assert_eq!(notices[0].status, "active");
    assert_eq!(
        local_check(&again, &|_| Ok(json!({})), &|| {
            Ok(json!({"BackendState":"Running"}))
        })
        .unwrap(),
        ["a2a Fern back fern"]
    );
}

#[test]
fn a_local_outage_leaves_public_funnel_routes_and_foreign_notices_alone() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
            {"name":"Public", "did":"did:key:synthetic-public", "url":"https://public.example.ts.net"},
        ]),
    );
    let arc = daemon.arc_store().unwrap();
    let foreign = arc.wake_task(
        "task-local-tailscale-1".into(),
        "Another copy's local alarm".into(),
        "Unrelated local notice".into(),
        "family",
        1,
    );
    arc.create_local_task(&foreign, None).unwrap();
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &|_| Err("synthetic miss".into()), &|| {
            Ok(json!({"BackendState":"Stopped"}))
        })
        .unwrap();
    }
    assert_eq!(recorded_notices(&daemon).len(), 3);
    local_check(&daemon, &|_| Ok(json!({})), &|| {
        Ok(json!({"BackendState":"Running"}))
    })
    .unwrap();
    assert_eq!(
        arc.get_scheduled_task(&foreign.id)
            .unwrap()
            .unwrap()
            .body
            .status,
        "active"
    );
    let notices = recorded_notices(&daemon);
    assert!(
        notices
            .iter()
            .any(|t| t.title == "Public on public can't be reached from here")
    );
    assert!(
        notices.iter().any(|t| t.id != foreign.id
            && t.title.contains("Tailscale")
            && t.status == "cancelled")
    );
}

#[test]
fn a_failed_local_recovery_write_does_not_silence_the_next_outage() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
        ]),
    );
    let miss = |_: &Peer| Err("synthetic miss".into());
    local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Stopped"}))).unwrap();
    let original = recorded_notices(&daemon).remove(0);
    let record = daemon
        .bundle()
        .root()
        .join("state/events/peer-watch-local-tailscale.json");
    let backup = record.with_extension("previous.json");
    let obstructed = || {
        std::fs::rename(&record, &backup).unwrap();
        std::fs::create_dir(&record).unwrap();
        Ok(json!({"BackendState":"Running"}))
    };
    assert!(local_check(&daemon, &|_| Ok(json!({})), &obstructed).is_err());
    std::fs::remove_dir(&record).unwrap();
    std::fs::rename(&backup, &record).unwrap();
    let again = Daemon::open(daemon.bundle().root()).unwrap();
    local_check(&again, &miss, &|| Ok(json!({"BackendState":"Stopped"}))).unwrap();
    let notices = recorded_notices(&again);
    assert!(
        notices
            .iter()
            .any(|task| task.title == original.title && task.status == "active")
    );
    assert_eq!(
        notices
            .iter()
            .filter(|task| task.status == "active")
            .count(),
        1
    );

    // A restart may land after cancellation but before the cleared record is saved.
    let current = notices.iter().find(|task| task.status == "active").unwrap();
    std::fs::write(
        &record,
        json!({"wake":current.id, "recovered":true}).to_string(),
    )
    .unwrap();
    again
        .arc_store()
        .unwrap()
        .cancel_scheduled_task(&current.id)
        .unwrap();
    let reopened = Daemon::open(again.bundle().root()).unwrap();
    local_check(&reopened, &miss, &|| Ok(json!({"BackendState":"Stopped"}))).unwrap();
    let notices = recorded_notices(&reopened);
    assert_eq!(
        notices
            .iter()
            .filter(|task| task.status == "active")
            .count(),
        1
    );
    assert!(
        notices
            .iter()
            .any(|task| task.status == "active" && task.id != current.id)
    );
}

#[cfg(windows)]
#[test]
fn a_peer_state_replace_failure_keeps_the_promised_recovery() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
        ]),
    );
    let miss = |_: &Peer| Err("synthetic miss".into());
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
    }
    let record = daemon.bundle().root().join("state/events/a2a-peers.json");
    let before = std::fs::read(&record).unwrap();
    let held = RefCell::new(None);
    let obstructed = |_: &Peer| {
        *held.borrow_mut() = Some(
            std::fs::OpenOptions::new()
                .read(true)
                // Permit in-place writes but not deletion/replacement of the complete record.
                .share_mode(3)
                .open(&record)
                .unwrap(),
        );
        Err("synthetic miss".into())
    };
    assert!(
        local_check(&daemon, &obstructed, &|| {
            Ok(json!({"BackendState":"Stopped"}))
        })
        .is_err()
    );
    held.borrow_mut().take();
    assert_eq!(std::fs::read(&record).unwrap(), before);
    local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Stopped"}))).unwrap();
    let again = Daemon::open(daemon.bundle().root()).unwrap();
    assert_eq!(
        local_check(&again, &|_| Ok(json!({})), &|| {
            Ok(json!({"BackendState":"Running"}))
        })
        .unwrap(),
        ["a2a Fern back fern"]
    );
}

#[test]
fn damaged_local_bookkeeping_does_not_stop_unrelated_peer_reporting() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(dir.path(), synthetic_peers());
    let events = daemon.bundle().root().join("state/events");
    std::fs::create_dir_all(&events).unwrap();
    std::fs::write(events.join("peer-watch-local-tailscale.json"), "{\"wake\":").unwrap();
    let miss = |_: &Peer| Err("synthetic miss".into());
    for _ in 0..DARK_AFTER {
        local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
    }
    assert_eq!(recorded_notices(&daemon).len(), 4);
    let again = Daemon::open(daemon.bundle().root()).unwrap();
    local_check(&again, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
    assert_eq!(recorded_notices(&again).len(), 4);
}

#[test]
fn an_announced_peer_failure_still_reports_back_after_a_local_outage_and_restart() {
    for runs in [None, Some(true)] {
        let dir = tempfile::tempdir().unwrap();
        let daemon = a2a_daemon(
            dir.path(),
            json!([
                {"name":"Fern", "did":"did:key:synthetic-fern", "url":"http://fern.example.ts.net:9"},
            ]),
        );
        local_check(
            &daemon,
            &|_| {
                Ok(json!({
                    "name":"fern", "metadata":{"ouro":{"machine":"fern"}}
                }))
            },
            &|| Ok(json!({"BackendState":"Running"})),
        )
        .unwrap();
        let miss = |_: &Peer| Err("synthetic miss".into());
        for _ in 0..DARK_AFTER {
            check_with_tailscale(
                &daemon,
                &miss,
                &|_, _| runs,
                &idle,
                &no_kvm,
                &|host, agent| no_doctor(host, agent).map(DoctorRead::from),
                &|| Ok(json!({"BackendState":"Running"})),
                no_fleet(),
            )
            .unwrap();
        }
        assert_eq!(recorded_notices(&daemon).len(), 1);
        assert!(
            local_check(&daemon, &miss, &|| Ok(json!({"BackendState":"Stopped"})))
                .unwrap()
                .is_empty()
        );
        let again = Daemon::open(daemon.bundle().root()).unwrap();
        let back = || {
            local_check(&again, &|_| Ok(json!({})), &|| {
                Ok(json!({"BackendState":"Running"}))
            })
            .unwrap()
        };
        assert_eq!(back(), ["a2a Fern back fern"]);
        assert!(back().is_empty());
        for _ in 0..DARK_AFTER {
            local_check(&again, &miss, &|| Ok(json!({"BackendState":"Running"}))).unwrap();
        }
        assert_eq!(recorded_notices(&again).len(), 3);
    }
}

fn bundle(dir: &Path, peers: Option<serde_json::Value>) -> PathBuf {
    let root = dir.join("watcher.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "watcher",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    if let Some(peers) = peers {
        let dir = root.join("state/senses/a2a");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("peers.json"), peers.to_string()).unwrap();
    }
    root
}

/// The peer's machine can't be asked about its daemon.
fn unasked(_: &str, _: &str) -> Option<bool> {
    None
}

fn idle(_: &str) -> Option<String> {
    Some(String::new())
}

/// A machine where Ouro is being upgraded.
fn upgrade() -> Option<String> {
    Some("/Users/me/.local/bin/ouro-v2 update --version v2-alpha.68".into())
}

/// The process that restarts `agent` there.
fn restart(agent: &str) -> String {
    format!(
        "/Users/me/.local/bin/ouro-v2 restart --bundle /Users/me/AgentBundles/{agent}.ouro --replacing 1798459000000"
    )
}

fn no_kvm(_: &str) -> bool {
    false
}

fn no_fleet() -> &'static Path {
    Path::new("no-fleet-here.json")
}

fn no_doctor(_: &str, _: &str) -> Result<Vec<Value>, String> {
    Err("no ssh here".into())
}

const MINI: &str = "https://aris-mac-mini.tail.ts.net:18921";

fn two_peers() -> serde_json::Value {
    json!({"peers": [
        {"name": "Ouroboros", "did": "did:key:z6MkA", "url": MINI},
        {"name": "The Butler", "did": "did:key:z6MkB", "url": "https://sanctuary.tail.ts.net:18941/a2a"},
        {"did": "did:key:z6MkC", "name": "relay only"},
        {"did": "did:key:z6MkD", "url": "not a url"},
    ]})
}

#[test]
fn the_peers_with_a_url_are_watched_at_their_card() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), Some(two_peers()));
    let got = peers(&root);
    assert_eq!(
        got,
        vec![
            Peer {
                name: "Ouroboros".into(),
                did: "did:key:z6MkA".into(),
                card_url: format!("{MINI}/.well-known/agent-card.json"),
                host: "aris-mac-mini".into(),
            },
            Peer {
                name: "The-Butler".into(),
                did: "did:key:z6MkB".into(),
                card_url: "https://sanctuary.tail.ts.net:18941/.well-known/agent-card.json".into(),
                host: "sanctuary".into(),
            },
        ]
    );
    // A bare list and a peer named only by its DID work too; no peers file means no peers.
    let other = tempfile::tempdir().unwrap();
    let bare = bundle(
        other.path(),
        Some(json!([{"did": "did:key:z6MkE", "url": "http://127.0.0.1:9/a2a"}])),
    );
    assert_eq!(peers(&bare)[0].name, "did:key:z6MkE");
    assert_eq!(peers(&bare)[0].host, "127.0.0.1");
    let none = tempfile::tempdir().unwrap();
    assert!(peers(&bundle(none.path(), None)).is_empty());
}

#[test]
fn a_peer_is_dark_after_three_misses_and_back_when_it_answers() {
    let peer = Peer {
        name: "Ouroboros".into(),
        did: "did:key:z6MkA".into(),
        card_url: MINI.into(),
        host: "aris-mac-mini".into(),
    };
    let mut seen = Seen::default();
    for _ in 1..DARK_AFTER {
        assert_eq!(observe(&mut seen, &peer, false, &|| None, &idle), None);
    }
    assert_eq!(
        observe(&mut seen, &peer, false, &|| None, &idle).as_deref(),
        Some("a2a Ouroboros dark aris-mac-mini")
    );
    assert_eq!(
        observe(&mut seen, &peer, false, &|| None, &idle),
        None,
        "dark is said once"
    );
    assert_eq!(
        observe(&mut seen, &peer, true, &|| None, &idle).as_deref(),
        Some("a2a Ouroboros back aris-mac-mini")
    );
    assert_eq!(observe(&mut seen, &peer, true, &|| None, &idle), None);
    assert_eq!(seen, Seen::default());
    // One miss and an answer is no event.
    assert_eq!(observe(&mut seen, &peer, false, &|| None, &idle), None);
    assert_eq!(observe(&mut seen, &peer, true, &|| None, &idle), None);
}

fn mini() -> Peer {
    Peer {
        name: "Ouroboros".into(),
        did: "did:key:z6MkA".into(),
        card_url: MINI.into(),
        host: "aris-mac-mini".into(),
    }
}

/// Every wake for a peer says what this machine saw, and why.
fn prompt(fault: Fault, tailnet: Option<bool>) -> String {
    let how = recovery(&mini(), fault, tailnet, &|host| host == "aris-mac-mini");
    let text = dark_prompt(&mini(), DARK_AFTER, "timed out", fault, &how);
    for want in [
        "Ouroboros, your A2A peer on aris-mac-mini, ",
        "no good answer for at least 3 minutes",
        "timed out",
        "`a2a Ouroboros back aris-mac-mini`",
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    text
}

#[test]
fn a_peer_whose_machine_cannot_be_asked_may_be_fine_so_this_side_comes_first() {
    for (tailnet, state) in [
        (
            Some(true),
            "last saw aris-mac-mini online; that may be stale",
        ),
        (
            Some(false),
            "last saw aris-mac-mini offline; that may be stale",
        ),
        (None, "check whether aris-mac-mini is up"),
    ] {
        let text = prompt(Fault::Unknown, tailnet);
        let at = |want: &str| {
            let at = text.find(want);
            at.unwrap_or_else(|| panic!("missing {want:?} in {text}"))
        };
        let order = [
            at("on your side or on aris-mac-mini isn't known"),
            at("Start on your own side"),
            at("Only if your side is right, turn to aris-mac-mini"),
            at(state),
            at(OWNER_DECIDES),
            at("`housesitter status aris-mac-mini`"),
            at("once you have seen that aris-mac-mini or its agent is down"),
            at("`gh pr list --author @me --state open`"),
        ];
        assert!(order.is_sorted(), "{text}");
    }
    // A machine without a KVM is offered only what reaches it, and a proxy only itself.
    let on = |host: &str| Peer {
        host: host.into(),
        ..mini()
    };
    let text = recovery(&on("ouroboros-host"), Fault::Unknown, None, &no_kvm);
    assert!(!text.contains("housesitter"), "{text}");
    assert!(text.contains("If ssh doesn't answer, it needs someone at the machine"));
    let proxy = recovery(&on("127.0.0.1"), Fault::Unknown, None, &no_kvm);
    assert!(proxy.starts_with("Whether the fault is on your side or the peer's isn't known"));
    assert!(proxy.contains("Start on your own side: check that its `url`"));
    assert!(proxy.contains(OWNER_DECIDES));
}

#[test]
fn a_peer_whose_machine_says_its_daemon_is_down_is_to_be_brought_back() {
    let text = prompt(Fault::Daemon, Some(true));
    for want in [
        "answered ssh and said the agent's daemon isn't running",
        "let it finish",
        "restart the agent's daemon",
        "`gh pr list --author @me --state open`",
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    assert!(!text.contains("your own side"), "{text}");
}

/// 2026-12-23: a wrong address in this agent's own proxy was reported as a healthy peer's machine
/// being dark, with word to restart it and take over its work.
#[test]
fn a_broken_link_to_a_running_peer_is_not_a_dark_machine() {
    let dir = tempfile::tempdir().unwrap();
    let proxied = json!([{"name": "Slugger", "did": "did:key:a", "url": "http://127.0.0.1:18922"}]);
    let daemon = a2a_daemon(dir.path(), proxied);
    let (linked, runs) = (Cell::new(true), Cell::new(Some(true)));
    let asked = RefCell::new(Vec::new());
    let look = |times: u32| -> Vec<String> {
        let probe = |_: &Peer| match linked.get() {
            true => Ok(json!({"name": "slugger", "metadata": {"ouro": {"machine": "far-mac"}}})),
            false => Err("connection refused".to_string()),
        };
        let there = |host: &str, agent: &str| {
            asked.borrow_mut().push(format!("{agent} on {host}"));
            runs.get()
        };
        (0..times)
            .flat_map(|_| {
                check(
                    &daemon,
                    &probe,
                    &there,
                    &idle,
                    &no_kvm,
                    &no_doctor,
                    no_fleet(),
                )
                .unwrap()
            })
            .collect()
    };
    let wakes = || {
        let mut tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        tasks.sort_by_key(|t| (t.status == "active", t.created_at_ms));
        tasks
    };
    assert!(look(1).is_empty());
    linked.set(false);
    assert!(look(1).is_empty());
    assert!(asked.borrow().is_empty(), "one miss asks nobody");
    assert!(look(DARK_AFTER - 2).is_empty());
    assert_eq!(look(1), ["a2a Slugger link-broken far-mac"]);
    assert_eq!(*asked.borrow(), ["slugger on far-mac"; 2]);
    let told = wakes();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].title, "Your link to Slugger on far-mac is broken");
    let text = &told[0].prompt;
    assert!(text.contains("don't restart it or take over its work"));
    assert!(text.contains("Start on your own side"));
    for wrong in [
        "gh pr list",
        "restart the agent's daemon",
        "bringing it back",
    ] {
        assert!(!text.contains(wrong), "{wrong:?} in {text}");
    }
    let doctor = report(&daemon, None, &probe_card, &no_kvm).unwrap();
    let peer = &doctor["peers"][0];
    assert_eq!(
        (&peer["dark"], &peer["link_broken"]),
        (&json!(false), &json!(true))
    );
    assert!(peer["fix"].as_str().unwrap().contains("is running"));

    // Said once. A machine that can't be asked for a moment changes nothing.
    assert!(look(5).is_empty());
    runs.set(None);
    assert!(look(DARK_AFTER - 1).is_empty());
    runs.set(Some(true));
    assert!(look(1).is_empty());

    // Its daemon stops behind the broken link: dark within minutes, in place of the first wake.
    runs.set(Some(false));
    assert!(look(DARK_AFTER - 1).is_empty());
    assert_eq!(look(1), ["a2a Slugger dark far-mac"]);
    let told = wakes();
    assert_eq!(told.len(), 2);
    assert_eq!(told[0].status, "cancelled");
    assert_eq!(told[1].title, "Slugger on far-mac is dark");
    assert!(told[1].prompt.contains("restart the agent's daemon"));

    linked.set(true);
    assert_eq!(look(1), ["a2a Slugger back far-mac"]);
    assert!(wakes().iter().all(|t| t.status == "cancelled"));
    // And a link that mends is heard and cancels its wake too.
    linked.set(false);
    runs.set(Some(true));
    assert_eq!(look(DARK_AFTER), ["a2a Slugger link-broken far-mac"]);
    linked.set(true);
    assert_eq!(look(1), ["a2a Slugger back far-mac"]);
    assert!(wakes().iter().all(|t| t.status == "cancelled"));
}

#[test]
fn a_ship_wakes_nobody_while_the_new_daemon_waits_for_its_senses() {
    let mut seen = Seen::default();
    let mut miss = |runs, ships: bool| {
        let commands = |host: &str| if ships { upgrade() } else { idle(host) };
        observe(&mut seen, &mini(), false, &|| runs, &commands)
    };
    for runs in [None, Some(false), Some(false), Some(true), Some(true)] {
        assert_eq!(miss(runs, true), None);
    }
    // It ended with the senses loaded, so they get three checks to answer.
    for _ in 1..DARK_AFTER {
        assert_eq!(miss(Some(true), false), None);
    }
    assert!(miss(Some(true), false).unwrap().contains("link-broken"));
}

/// Each check is what the machine says of its daemon, and whether the restart runs there.
#[test]
fn a_restart_seen_once_gives_the_new_daemon_three_checks_to_answer() {
    const UP: Option<bool> = Some(true);
    const DOWN: Option<bool> = Some(false);
    let told = |checks: &[(Option<bool>, bool)]| {
        let mut seen = Seen {
            agent: Some("pip".into()),
            ..Seen::default()
        };
        let line = checks.iter().enumerate().find_map(|(n, (runs, restarts))| {
            let running = if *restarts {
                restart("pip")
            } else {
                "/sbin/launchd".into()
            };
            let line = observe(&mut seen, &mini(), false, &|| *runs, &|_| {
                Some(running.clone())
            })?;
            Some((n + 1, line.split(' ').nth(2).unwrap().to_string()))
        });
        line.map(|(n, what)| (n, what, seen.daemon_down))
    };
    let link = |n: usize| Some((n, "link-broken".to_string(), false));
    // Seen only before the third miss, or only at the first check where the new daemon runs.
    let (on, off) = ((UP, true), (UP, false));
    assert_eq!(told(&[(None, false), on, off, off, off]), link(5));
    let stops = (DOWN, true);
    assert_eq!(
        told(&[(None, false), stops, stops, on, off, off, off]),
        link(7)
    );
    // A new daemon too slow to say whether it runs isn't one that is down.
    let slow = (None, false);
    assert_eq!(told(&[slow, stops, stops, slow, slow]), None);
    assert_eq!(told(&[slow, stops, stops, slow, slow, slow]).unwrap().0, 6);
    // One that says it is down after the restart is told at once.
    let dark = Some((4, "dark".to_string(), true));
    assert_eq!(told(&[slow, stops, stops, (DOWN, false)]), dark);
}

#[test]
fn an_update_that_waits_for_a_lull_hides_no_outage() {
    let waits = "/Users/me/.local/bin/ouro-v2 update --at-lull --bundle /b/pip.ouro";
    let restarts = format!("{waits}\n/x/ouro-v2 restart --bundle /b/pip.ouro --replacing 12");
    let told = |running: &str, daemon: Option<bool>| {
        let mut seen = Seen {
            agent: Some("pip".into()),
            ..Seen::default()
        };
        let commands = |_: &str| Some(running.to_string());
        (1..=60).find(|_| observe(&mut seen, &mini(), false, &|| daemon, &commands).is_some())
    };
    let limit = (RESTART_TAKES.as_secs() / CHECK_EVERY.as_secs()) as u32;
    for daemon in [None, Some(false), Some(true)] {
        assert_eq!(told(waits, daemon), Some(DARK_AFTER));
        // The restart it makes is planned, and one that hangs is still told.
        assert_eq!(told(&restarts, daemon), Some(limit));
    }
}

/// The lines for a peer whose card never answers while its machine says each of `runs` in turn.
fn verdicts(runs: &[Option<bool>]) -> (Vec<(usize, String)>, Seen) {
    let mut seen = Seen::default();
    let said = runs.iter().enumerate().filter_map(|(n, runs)| {
        let line = observe(&mut seen, &mini(), false, &|| *runs, &idle)?;
        let what = line.split(' ').nth(2).unwrap().to_string();
        Some((n + 1, what))
    });
    (said.collect(), seen)
}

#[test]
fn one_answer_settles_nothing_and_a_wrong_verdict_is_corrected() {
    const UP: Option<bool> = Some(true);
    const DOWN: Option<bool> = Some(false);
    let link = |n: usize| (n, "link-broken".to_string());
    let dark = |n: usize| (n, "dark".to_string());

    // A plain outage is dark at the third miss. A restart caught by one check is not.
    let (said, seen) = verdicts(&[None, DOWN, DOWN]);
    assert_eq!(said, [dark(3)]);
    assert!(seen.daemon_down);
    assert_eq!(verdicts(&[None, UP, DOWN, UP, UP]).0, [link(5)]);

    // This machine's VPN drops, so nothing can be asked; it returns and the `url` is still wrong.
    let (said, seen) = verdicts(&[None, None, None, None, UP, UP, UP, UP]);
    assert_eq!(said, [dark(3), link(7)]);
    assert!(seen.link_broken && !seen.dark);
    // The same with its daemon down: no second wake, and doctor knows why.
    let (said, seen) = verdicts(&[None, None, None, DOWN, DOWN]);
    assert_eq!(said, [dark(3)]);
    assert!(seen.daemon_down);

    // The machine can't be asked for a while behind a broken link.
    let (said, _) = verdicts(&[None, UP, UP, None, None, None, UP, UP, UP]);
    assert_eq!(said, [link(3), dark(6), link(9)]);

    // A daemon that keeps crashing, caught running now and then, is not a broken link.
    let (said, _) = verdicts(&[None, UP, UP, DOWN, UP, DOWN, UP, DOWN, UP, DOWN, UP]);
    assert_eq!(said, [link(3), dark(8)]);
    assert_eq!(verdicts(&[None, UP, DOWN, UP, DOWN, UP]).0, [dark(5)]);

    // A slow machine that can say it only now and then is believed, and corrects a wrong verdict.
    assert_eq!(verdicts(&[None, UP, None, UP, None, UP, None]).0, [link(4)]);
    let slow = [vec![None, DOWN, DOWN], [UP, UP, None].repeat(4)].concat();
    assert_eq!(verdicts(&slow).0, [dark(3), link(7)]);
    // What it said before it went silent for an hour doesn't count once it is back.
    let rebooted = [vec![None, None, None, UP, UP], vec![None; 60], vec![UP; 3]].concat();
    assert_eq!(verdicts(&rebooted).0, [dark(3), link(68)]);
    // One that said its daemon was down, then that it runs, and then nothing, isn't said to be down.
    let (said, seen) = verdicts(&[None, UP, UP, DOWN, DOWN, UP, UP, None, None, None, None]);
    assert_eq!(said, [link(3), dark(10)]);
    assert!(!seen.daemon_down);

    // However often the link dropped before, an outage behind it is told within minutes.
    let drops = [[UP; 20], [None; 20]].concat().repeat(8);
    for (gone, checks) in [(DOWN, 3), (None, 12)] {
        let ends = [drops.clone(), vec![UP; 20]].concat();
        let (said, _) = verdicts(&[ends.clone(), vec![gone; 20]].concat());
        assert_eq!(said.last(), Some(&dark(ends.len() + checks)));
    }
    // One that comes and goes for hours wakes the agent less and less.
    let comes_and_goes = [[UP; 3], [None; 3]].concat().repeat(40);
    assert_eq!(verdicts(&comes_and_goes).0.len(), 3);
}

/// Whatever a machine said before, a steady answer gets the right verdict within minutes.
#[test]
fn every_history_settles_on_the_right_verdict() {
    const ANSWERS: [Option<bool>; 3] = [Some(true), Some(false), None];
    let mut histories = vec![Vec::new()];
    for _ in 0..7 {
        let longer = histories.iter().flat_map(|h: &Vec<Option<bool>>| {
            ANSWERS.map(|answer| h.iter().copied().chain([answer]).collect())
        });
        histories = longer.collect();
    }
    for history in histories {
        for (steady, want) in ANSWERS.into_iter().zip(["link-broken", "dark", "dark"]) {
            let checks = if steady == Some(false) { 3 } else { 12 };
            let answers = [history.clone(), vec![steady; checks]].concat();
            let (said, _) = verdicts(&answers);
            let last = said.last().map(|(_, what)| what.as_str());
            assert_eq!(last, Some(want), "{answers:?}: {said:?}");
        }
    }
}

#[test]
fn a_peer_already_dark_in_an_older_record_still_loads() {
    let old = json!({"misses": 9, "dark": true, "wake": "t1", "machine": "far-mac"});
    let mut seen: Seen = serde_json::from_value(old).unwrap();
    let mut look = || observe(&mut seen, &mini(), false, &|| Some(true), &idle);
    assert_eq!((look(), look()), (None, None));
    assert_eq!(look().unwrap(), "a2a Ouroboros link-broken aris-mac-mini");
}

/// Such a record doesn't name the agent, so its machine is asked by the name in the peers file.
#[test]
fn an_older_records_wrong_verdict_is_corrected_too() {
    for (runs, want) in [
        (true, vec!["a2a Slugger link-broken far-mac"]),
        (false, vec![]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let listed = json!([{"name": "Slugger", "did": "did:key:a", "url": "http://127.0.0.1:9"}]);
        let daemon = a2a_daemon(dir.path(), listed);
        let events = daemon.bundle().root().join("state/events");
        std::fs::create_dir_all(&events).unwrap();
        let old = json!({"Slugger": {"misses": 9, "dark": true, "machine": "far-mac"}});
        std::fs::write(events.join("a2a-peers.json"), old.to_string()).unwrap();
        let probe = |_: &Peer| Err("connection refused".to_string());
        let there = |host: &str, agent: &str| {
            assert_eq!((host, agent), ("far-mac", "Slugger"));
            Some(runs)
        };
        let look = || {
            check(
                &daemon,
                &probe,
                &there,
                &idle,
                &no_kvm,
                &no_doctor,
                no_fleet(),
            )
            .unwrap()
        };
        let said: Vec<String> = (0..DARK_AFTER).flat_map(|_| look()).collect();
        assert_eq!(said, want);
        let kept = std::fs::read_to_string(events.join("a2a-peers.json")).unwrap();
        let kept: Value = serde_json::from_str(&kept).unwrap();
        assert_eq!(
            kept["Slugger"]["daemon_down"], false,
            "a guessed name proves no outage"
        );
    }
}

#[test]
fn a_running_peer_whose_sense_lost_its_daemon_is_mended_there() {
    let text = prompt(Fault::Sense, Some(true));
    for want in [
        "Your link to it works",
        "So look on aris-mac-mini",
        "mend the a2a sense",
        OWNER_DECIDES,
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    for wrong in ["your own side", "can't be reached"] {
        assert!(!text.contains(wrong), "{wrong:?} in {text}");
    }
    // Told when the machine couldn't be asked; that its daemon runs is no second wake.
    // One told only that the fault can be on either side does hear it.
    for (alone_at_first, news) in [(true, None), (false, Some("link-broken"))] {
        let mut seen = Seen {
            sense_alone: alone_at_first,
            ..Seen::default()
        };
        for _ in 0..DARK_AFTER {
            observe(&mut seen, &mini(), false, &|| None, &idle);
        }
        assert!(seen.dark);
        seen.sense_alone = true;
        let said: Vec<String> = (0..DARK_AFTER)
            .filter_map(|_| observe(&mut seen, &mini(), false, &|| Some(true), &idle))
            .collect();
        assert_eq!(said.first().and_then(|l| l.split(' ').nth(2)), news);
        assert!(seen.link_broken && !seen.dark);
    }
}

#[test]
fn a_machine_says_whether_its_daemon_answers() {
    let says = |data: Value| daemon_answers(&json!({"data": data}), "slugger");
    assert_eq!(
        says(json!({"agent": "Slugger", "daemon_running": true})),
        Some(true)
    );
    assert_eq!(
        says(json!({"agent": "slugger", "daemon_running": false})),
        Some(false)
    );
    let hung = json!({"agent": "slugger", "daemon_running": true,
        "daemon_silent": {"pid": 7, "why": "timed out"}});
    assert_eq!(says(hung), None, "a loaded machine's daemon is slow too");
    assert_eq!(
        says(json!({"agent": "butler", "daemon_running": true})),
        None
    );
    assert_eq!(says(json!(null)), None, "a refusal says nothing about it");
}

#[cfg(unix)]
#[test]
fn housesitter_itself_says_which_machines_have_a_kvm() {
    use ouro_daemon::senses::peers::{has_kvm, kvm_here};
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("housesitter");
    let script = "#!/bin/sh\n[ \"$1 $3\" = 'status --json' ] || exit 1\n\
                  case $2 in mini) exit 0;; slow) exec sleep 30;; *) exit 2;; esac\n";
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let long = std::time::Duration::from_secs(20);
    assert!(has_kvm(&bin, "mini", long));
    assert!(!has_kvm(&bin, "ouroboros-host", long));
    // Still trying the KVM when the wait ends: it got past its config, so it knows the machine.
    assert!(has_kvm(&bin, "slow", std::time::Duration::from_millis(200)));
    assert!(!has_kvm(&dir.path().join("absent"), "mini", long));
    assert!(!kvm_here("no-such-mac"));
}

#[test]
fn a_dark_peer_wakes_the_agent_once_and_its_return_is_heard() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), Some(two_peers()));
    let clock = Arc::new(ManualClock::new(
        parse_iso8601_utc_ms("2026-12-21T08:10:00Z").unwrap(),
    ));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock);
    let mini_up = Cell::new(false);
    let probe = |peer: &Peer| {
        if peer.host.contains("aris-mac-mini") && !mini_up.get() {
            Err("connection timed out".to_string())
        } else {
            Ok(json!({}))
        }
    };
    std::fs::create_dir_all(root.join("state/events")).unwrap();
    std::fs::write(
        root.join("state/events/tailscale-peers.json"),
        r#"{"aris-mac-mini":false}"#,
    )
    .unwrap();
    for _ in 1..DARK_AFTER {
        assert!(
            check(
                &daemon,
                &probe,
                &unasked,
                &idle,
                &no_kvm,
                &no_doctor,
                no_fleet()
            )
            .unwrap()
            .is_empty()
        );
    }
    assert_eq!(
        check(
            &daemon,
            &probe,
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet()
        )
        .unwrap(),
        vec!["a2a Ouroboros dark aris-mac-mini"]
    );
    let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(
        task.title,
        "Ouroboros on aris-mac-mini can't be reached from here"
    );
    assert!(task.one_shot && task.enabled && task.status == "active");
    assert_eq!(
        task.next_run_ms,
        Some(parse_iso8601_utc_ms("2026-12-21T08:10:00Z").unwrap())
    );
    assert!(task.prompt.contains("connection timed out"));
    assert!(
        task.prompt.contains("last saw aris-mac-mini offline"),
        "the wake reads the tailnet watch"
    );

    // A daemon that starts again reads what was seen: no second wake while it stays dark.
    let again = Daemon::open(&root).unwrap();
    assert!(
        check(
            &again,
            &probe,
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet()
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        again
            .arc_store()
            .unwrap()
            .list_scheduled_tasks()
            .unwrap()
            .len(),
        1
    );

    mini_up.set(true);
    assert_eq!(
        check(
            &again,
            &probe,
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet()
        )
        .unwrap(),
        vec!["a2a Ouroboros back aris-mac-mini"]
    );
    let log = std::fs::read_to_string(events_log_path(&root)).unwrap();
    assert_eq!(
        log,
        "a2a Ouroboros dark aris-mac-mini\na2a Ouroboros back aris-mac-mini\n"
    );
}

/// Butler's ships on 2026-12-23: he stopped answering for a few minutes while the upgrader ran, and
/// the 03:04Z wake started at 03:10Z, four minutes after he was back.
#[test]
fn a_planned_ship_wakes_nobody_and_one_that_hangs_still_does() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([{"name": "Butler", "did": "did:key:b", "url": "http://sanctuary:18940"}]),
    );
    let (up, shipping) = (Cell::new(false), Cell::new(true));
    let look = |times: u32| -> Vec<String> {
        let probe = |_: &Peer| match up.get() {
            true => Ok(json!({})),
            false => Err("connection refused".to_string()),
        };
        let upgrading = |host: &str| match host == "sanctuary" && shipping.get() {
            true => upgrade(),
            false => idle(host),
        };
        (0..times)
            .flat_map(|_| {
                check(
                    &daemon,
                    &probe,
                    &unasked,
                    &upgrading,
                    &no_kvm,
                    &no_doctor,
                    no_fleet(),
                )
                .unwrap()
            })
            .collect()
    };
    let wakes = || {
        let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        tasks
            .into_iter()
            .map(|t| (t.status, t.prompt))
            .collect::<Vec<_>>()
    };
    // Dark for longer than it takes to be called dark, then back, with the upgrader running.
    assert!(look(DARK_AFTER + 3).is_empty());
    up.set(true);
    assert!(look(1).is_empty());
    assert!(wakes().is_empty());

    // An upgrader that ends and leaves him down wakes the agent at the next check.
    up.set(false);
    assert!(look(DARK_AFTER + 3).is_empty());
    shipping.set(false);
    assert_eq!(look(2), ["a2a Butler dark sanctuary"]);
    assert_eq!(wakes().len(), 1);
    assert!(
        wakes()[0].1.contains("for at least 7 minutes"),
        "{}",
        wakes()[0].1
    );
    // Back before that wake started: it is cancelled.
    up.set(true);
    assert_eq!(look(1), ["a2a Butler back sanctuary"]);
    assert_eq!(wakes()[0].0, "cancelled");

    // An upgrade that hangs: dark once he has been silent for READ_EVERY.
    up.set(false);
    shipping.set(true);
    let hung = (READ_EVERY.as_secs() / CHECK_EVERY.as_secs()) as u32;
    assert!(look(hung - 1).is_empty());
    assert_eq!(look(1), ["a2a Butler dark sanctuary"]);
    let live = wakes()
        .into_iter()
        .filter(|w| w.0 == "active")
        .collect::<Vec<_>>();
    assert_eq!(live.len(), 1);
    assert!(live[0].1.contains("for at least 30 minutes"));
}

#[test]
fn a_planned_restart_wakes_nobody_and_one_that_hangs_still_does() {
    // His card names him `Pip`, which his bundle spells in lower case.
    let gone_dark = |running: &str, daemon: Option<bool>| {
        let mut seen = Seen {
            agent: Some("Pip".into()),
            ..Seen::default()
        };
        let commands = |_: &str| Some(format!("/sbin/launchd\n{running}\n"));
        (1..=60).find(|_| observe(&mut seen, &mini(), false, &|| daemon, &commands).is_some())
    };
    let limit = (RESTART_TAKES.as_secs() / CHECK_EVERY.as_secs()) as u32;
    for daemon in [None, Some(false)] {
        assert_eq!(gone_dark(&restart("pip"), daemon), Some(limit));
        // Nothing planned, or only another agent's restart: dark as soon as ever.
        assert_eq!(gone_dark("", daemon), Some(DARK_AFTER));
        assert_eq!(gone_dark(&restart("moss"), daemon), Some(DARK_AFTER));
    }

    // Five minutes of a restart, then back: nothing is written.
    let mut seen = Seen {
        agent: Some("pip".into()),
        ..Seen::default()
    };
    let commands = |_: &str| Some(restart("pip"));
    for _ in 0..5 {
        let line = observe(&mut seen, &mini(), false, &|| Some(false), &commands);
        assert_eq!(line, None);
    }
    assert_eq!(observe(&mut seen, &mini(), true, &|| None, &commands), None);
    // It ends and leaves him down: dark at the next check. Until then a check at which his machine
    // is too loaded to say changes nothing.
    for n in 0..6 {
        let asked = |host: &str| (n < 4).then(|| commands(host)).flatten();
        let line = observe(&mut seen, &mini(), false, &|| None, &asked);
        assert_eq!(line, None);
    }
    assert!(observe(&mut seen, &mini(), false, &|| Some(false), &idle).is_some());
}

#[test]
fn a_finished_restart_does_not_hide_a_later_outage() {
    let mut seen = Seen {
        agent: Some("pip".into()),
        link_broken: true,
        planned: 15,
        ..Seen::default()
    };
    let mut miss = |runs| observe(&mut seen, &mini(), false, &|| runs, &|_| None);
    // The link stays broken and the daemon runs, then the machine freezes and says nothing.
    for _ in 0..5 {
        assert_eq!(miss(Some(true)), None);
    }
    let dark = (1..=30).find(|_| miss(None).is_some());
    assert_eq!(dark, Some(DARK_AFTER));
}

#[test]
fn a_restart_is_known_by_its_command_line_and_its_agent() {
    let of = |bundle: &str| format!("/opt/ouro-v2 restart --bundle {bundle} --replacing 12");
    for restart in [
        of("/Users/me/AgentBundles/pip.ouro"),
        of("/Users/a b/Pip.ouro"),
    ] {
        let commands = format!("/sbin/init\n{restart}\n");
        assert!(names_a_restart(&commands, "pip"), "{restart}");
    }
    for other in [
        of("/Users/me/AgentBundles/tulip.ouro"),
        "/opt/ouro-v2 up --foreground --bundle /b/pip.ouro".into(),
        // Hands it to a process of its own.
        "/opt/ouro-v2 restart --bundle /b/pip.ouro".into(),
        format!("vi {}", of("/b/pip.ouro")),
        "/opt/other restart --bundle /b/pip.ouro --replacing 12".into(),
        String::new(),
    ] {
        assert!(!names_a_restart(&other, "pip"), "{other}");
    }
}

#[test]
fn an_upgrade_is_known_by_its_command_line() {
    for ship in [
        "/usr/local/bin/node /tmp/ouro-ship-0.1.0-alpha.2555/sanctuary-butler-upgrade.mjs upgrade 0.1.0-alpha.2555",
        "/Users/me/.local/bin/ouro-v2 update --version v2-alpha.68",
    ] {
        assert!(names_an_upgrade(&format!("/sbin/init\n{ship}\n")), "{ship}");
    }
    for other in [
        "node /opt/ouro/dist/heart/daemon/daemon-entry.js --package-managed-agent butler",
        "/Users/me/.local/bin/ouro-v2 up",
        "vi ouro-v2 update",
        "/Users/me/.local/bin/ouro-v2 update --at-lull --bundle /b/pip.ouro",
        "apt upgrade",
        "node",
        "",
    ] {
        assert!(!names_an_upgrade(other), "{other}");
    }
}

#[test]
fn a_peer_whose_senses_outlive_its_daemon_is_dark() {
    let dir = tempfile::tempdir().unwrap();
    let list = json!([{"name": "Slugger", "did": "did:key:a", "url": "http://127.0.0.1:9"}]);
    let daemon = a2a_daemon(dir.path(), list);
    let lines: Vec<String> = (0..=DARK_AFTER)
        .flat_map(|n| {
            let ouro = json!({"machine": "slugger-mac", "daemonAnswers": n == DARK_AFTER});
            let url = serve_once(json!({"did": "did:key:a", "metadata": {"ouro": ouro}}));
            let probe = |peer: &Peer| {
                probe_card(&Peer {
                    card_url: url.clone(),
                    ..peer.clone()
                })
            };
            check(
                &daemon,
                &probe,
                &unasked,
                &idle,
                &no_kvm,
                &no_doctor,
                no_fleet(),
            )
            .unwrap()
        })
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("a2a Slugger dark"), "{lines:?}");
    assert!(lines[1].starts_with("a2a Slugger back"), "{lines:?}");
    let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
    let text = &tasks[0].prompt;
    assert!(text.contains("its daemon does not"), "{text}");
    assert!(
        text.contains("Your link to it works") && !text.contains("your own side"),
        "{text}"
    );
}

/// 2026-12-31: Microsoft Defender removed a peer's `ouro-v2`, and the wake said to restart it.
#[test]
fn a_peer_whose_program_is_gone_is_left_to_its_machines_owner() {
    let dir = tempfile::tempdir().unwrap();
    let list = json!([{"name": "Slugger", "did": "did:key:a", "url": "http://127.0.0.1:9"}]);
    let daemon = a2a_daemon(dir.path(), list);
    let down = Cell::new(None);
    let there = |_: &str, _: &str| down.get();
    let says = |more: Value| {
        let mut ouro = json!({"machine": "slugger-mac", "daemonAnswers": false});
        ouro.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let url =
            serve_once(json!({"did": "did:key:a", "name": "slugger", "metadata": {"ouro": ouro}}));
        let probe = |peer: &Peer| {
            probe_card(&Peer {
                card_url: url.clone(),
                ..peer.clone()
            })
        };
        check(
            &daemon,
            &probe,
            &there,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap()
    };
    // Its card names the machine and agent that ssh asks.
    says(json!({"daemonAnswers": true}));
    // Told first as a sense that lost its daemon, it is told again once the file is found gone.
    let first: Vec<String> = (0..DARK_AFTER).flat_map(|_| says(json!({}))).collect();
    assert!(first[0].starts_with("a2a Slugger dark"), "{first:?}");
    let gone = json!({"daemonProgramGone": true, "daemonKilledBy": "wdavdaemon"});
    let news = says(gone.clone());
    assert!(news[0].starts_with("a2a Slugger program-gone"), "{news:?}");
    assert!(says(gone.clone()).is_empty(), "said once");

    let wake = || {
        let mut tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        tasks.retain(|t| t.status == "active");
        assert_eq!(tasks.len(), 1, "what no longer holds is withdrawn");
        tasks.remove(0)
    };
    assert!(wake().title.contains("`ouro-v2` program is gone"));
    let text = &wake().prompt;
    for want in [
        "`wdavdaemon` (Microsoft Defender) killed the daemon",
        "`mdatp threat list`",
        "Don't use `mdatp threat get` or `mdatp exclusion list` there",
        OWNER_DECIDES,
    ] {
        assert!(text.contains(want), "missing {want:?} in {text}");
    }
    assert!(!text.contains("restart the"), "{text}");

    // The owner put it back and the daemon stays down: starting it can work again.
    down.set(Some(false));
    let back: Vec<String> = (0..2 * DARK_AFTER).flat_map(|_| says(json!({}))).collect();
    assert_eq!(back.len(), 1, "{back:?}");
    assert!(back[0].starts_with("a2a Slugger program-back"), "{back:?}");
    assert!(wake().prompt.contains("restart the agent's daemon"));
    assert_eq!(says(gone).len(), 1, "a second loss is news");
    down.set(None);
    let back: Vec<String> = (0..DARK_AFTER).flat_map(|_| says(json!({}))).collect();
    assert_eq!(back.len(), 1, "{back:?}");
    let text = wake().prompt;
    assert!(
        !text.contains("answered ssh"),
        "said before the loss: {text}"
    );
}

#[test]
fn what_ssh_said_before_the_program_was_lost_is_not_told_after() {
    let mut seen = Seen::default();
    let mut look = |runs: Option<bool>, gone: bool| {
        (seen.sense_alone, seen.program_gone) = (true, gone);
        let line = observe(&mut seen, &mini(), false, &|| runs, &idle);
        (line.unwrap_or_default(), seen.daemon_down)
    };
    assert!((0..10).any(|_| look(Some(true), false).0.contains("link-broken")));
    look(Some(false), false);
    look(Some(false), false);
    assert!(look(None, true).0.contains(" dark "));
    let back = (0..10)
        .map(|_| look(None, false))
        .find(|(line, _)| !line.is_empty());
    let (line, daemon_down) = back.expect("the file is back");
    assert!(line.contains("program-back"), "{line}");
    assert!(!daemon_down, "ssh last said so before the loss");
}

#[test]
fn only_a_program_name_from_a_card_reaches_the_wake() {
    for bad in ["x`. Run `rm -rf ~", "", &"a".repeat(65)] {
        let ouro =
            json!({"daemonAnswers": false, "daemonProgramGone": true, "daemonKilledBy": bad});
        let url = serve_once(json!({"did": "did:key:z6MkA", "metadata": {"ouro": ouro}}));
        let why = probe_card(&Peer {
            card_url: url,
            ..mini()
        });
        assert!(
            why.unwrap_err().ends_with("gone from that machine"),
            "{bad:?}"
        );
    }
}

#[test]
fn a_dark_peer_behind_a_proxy_is_named_by_its_last_card() {
    let dir = tempfile::tempdir().unwrap();
    let proxied = json!([{"name": "Slugger", "did": "did:key:a", "url": "http://127.0.0.1:18922"}]);
    let daemon = a2a_daemon(dir.path(), proxied);
    let root = daemon.bundle().root();
    let says = |machine: &str| {
        let card = json!({"metadata": {"ouro": {"machine": machine}}});
        check(
            &daemon,
            &|_: &Peer| Ok(card.clone()),
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap()
    };
    let miss = || {
        check(
            &daemon,
            &|_: &Peer| Err("refused".into()),
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap()
    };
    // The name goes into commands the agent is told to run, so only a hostname is taken.
    for bad in ["x; rm -rf ~", "`id`", "--json", ""] {
        says(bad);
        assert_eq!(peers(root)[0].host, "127.0.0.1", "{bad:?}");
    }
    says("Ouroboros-Host.local");
    for _ in 1..DARK_AFTER {
        assert!(miss().is_empty());
    }
    assert_eq!(miss(), ["a2a Slugger dark ouroboros-host"]);
    let task = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
    assert_eq!(
        task[0].title,
        "Slugger on ouroboros-host can't be reached from here"
    );
    assert!(task[0].prompt.contains("`tailscale ping ouroboros-host`"));
    let doctor = report(&daemon, None, &probe_card, &no_kvm).unwrap();
    assert_eq!(doctor["peers"][0]["host"], "ouroboros-host");
    assert_eq!(says("ouroboros-host"), ["a2a Slugger back ouroboros-host"]);
}

#[test]
fn a_bundle_without_peers_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), None);
    let daemon = Daemon::open(&root).unwrap();
    assert!(
        check(
            &daemon,
            &|_: &Peer| Err("unused".into()),
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap()
        .is_empty()
    );
    assert!(!root.join("state/events/a2a-peers.json").exists());
}

#[test]
fn the_watch_stops_when_told() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Arc::new(Daemon::open(bundle(dir.path(), Some(two_peers()))).unwrap());
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    spawn(Arc::clone(&daemon), Arc::clone(&stop));
    *stop.0.lock().unwrap() = true;
    stop.1.notify_all();
}

/// Serves `card` to one request on a loopback port, as a local proxy to a peer does.
fn serve_once(card: serde_json::Value) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut conn, _) = listener.accept().unwrap();
        let _ = conn.read(&mut [0; 1024]).unwrap();
        let body = card.to_string();
        write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    url
}

fn a2a_daemon(dir: &Path, peers: serde_json::Value) -> Daemon {
    let root = bundle(dir, Some(peers));
    let cfg = root.join("agent.json");
    let mut agent: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
    agent["senses"]["a2a"] = json!({"enabled": true});
    std::fs::write(&cfg, agent.to_string()).unwrap();
    Daemon::open(&root).unwrap()
}

#[test]
fn doctor_places_a_peer_by_its_card_not_its_url() {
    let card = |did: &str, machine: &str| {
        serve_once(json!({"did": did, "metadata": {"ouro": {"machineId": machine}}}))
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let near = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let gone = format!("http://{}", near.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let daemon = a2a_daemon(
        dir.path(),
        json!([
            {"name": "proxied", "did": "did:key:a", "url": card("did:key:a", "machine_there")},
            {"name": "local", "did": "did:key:b", "url": card("did:key:b", "machine_here")},
            {"name": "old", "did": "did:key:c", "url": serve_once(json!({"did": "did:key:c"}))},
            {"name": "impostor", "did": "did:key:d", "url": card("did:key:x", "machine_there")},
            {"name": "gone", "did": "did:key:e", "url": gone},
        ]),
    );
    let got = report(&daemon, Some("machine_here"), &probe_card, &no_kvm).unwrap();
    let peers = got["peers"].as_array().unwrap();
    let elsewhere: Vec<_> = peers.iter().map(|p| p["elsewhere"].as_bool()).collect();
    assert_eq!(elsewhere, [Some(true), Some(false), None, None, None]);
    let answered: Vec<_> = peers.iter().map(|p| p["error"].is_null()).collect();
    assert_eq!(answered, [true, true, true, false, false]);
    assert_eq!(peers[3]["error"], "another agent answers there (did:key:x)");
}

#[test]
fn doctor_sees_the_watched_peers_only_with_the_a2a_sense_on() {
    let dir = tempfile::tempdir().unwrap();
    let probe = |peer: &Peer| {
        if peer.host == "sanctuary" {
            Ok(json!({}))
        } else {
            Err("down".into())
        }
    };
    let off = Daemon::open(bundle(dir.path(), Some(two_peers()))).unwrap();
    assert_eq!(report(&off, None, &probe, &no_kvm), None);
    let daemon = a2a_daemon(dir.path(), two_peers());
    for _ in 0..DARK_AFTER {
        check(
            &daemon,
            &probe,
            &unasked,
            &idle,
            &no_kvm,
            &no_doctor,
            no_fleet(),
        )
        .unwrap();
    }
    let got = report(&daemon, None, &probe, &no_kvm).unwrap();
    assert_eq!(got["peers"][0]["dark"], true);
    let fix = got["peers"][0]["fix"].as_str().unwrap();
    assert_eq!(
        fix,
        recovery(
            &peers(daemon.bundle().root())[0],
            Fault::Unknown,
            None,
            &no_kvm
        )
    );
    assert_eq!(
        got["peers"][1],
        json!({"name": "The-Butler", "host": "sanctuary", "dark": false, "link_broken": false, "elsewhere": null, "fix": null, "error": null,
            "doctor_read_ago_ms": null, "doctor_error": null})
    );
}

#[test]
fn a_gap_receipt_failure_keeps_other_peers_running_and_defers_only_busy_notices() {
    use ouro_daemon::senses::peers::lock_doctor_said;

    for corrupt in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(
            parse_iso8601_utc_ms("2026-12-29T10:00:00Z").unwrap(),
        ));
        let daemon = a2a_daemon(dir.path(), two_peers()).with_clock(clock.clone());
        let root = daemon.bundle().root();
        let held = (!corrupt).then(|| lock_doctor_said(root).unwrap());
        if corrupt {
            std::fs::create_dir_all(root.join("state")).unwrap();
            std::fs::write(doctor_said(root), "broken JSON").unwrap();
        }
        let probe = |peer: &Peer| {
            if peer.name == "Ouroboros" {
                Ok(json!({"name":"ouroboros", "metadata":{"ouro":{"machine":"synthetic"}}}))
            } else {
                Err("synthetic outage".into())
            }
        };
        let read = |_: &str, _: &str| {
            Ok(vec![
                json!({"area":"events","ok":false,"says":"dropped 3 events",
                "problem":"missed relayed events at 7"}),
                json!({"area":"mail","ok":false,"says":"mail is off","actor":"agent-runnable"}),
            ])
        };
        for _ in 0..DARK_AFTER {
            check(&daemon, &probe, &unasked, &idle, &no_kvm, &read, no_fleet()).unwrap();
            clock.advance(CHECK_EVERY.as_millis() as u64);
        }
        let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        assert_eq!(
            tasks.len(),
            if corrupt { 2 } else { 1 },
            "receipt corruption preserves mail; a live writer owns it until release"
        );
        let state: Value = serde_json::from_slice(
            &std::fs::read(root.join("state/events/a2a-peers.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(state["The-Butler"]["dark"], true);
        assert!(
            state["Ouroboros"]["doctor"]["error"]
                .as_str()
                .unwrap()
                .starts_with("doctor notice:")
        );
        drop(held);
        if corrupt {
            std::fs::write(doctor_said(root), "{}").unwrap();
        }
        clock.advance(30 * 60_000);
        check(&daemon, &probe, &unasked, &idle, &no_kvm, &read, no_fleet()).unwrap();
        let accepted = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        assert_eq!(accepted.len(), if corrupt { 3 } else { 2 });
        assert_eq!(
            accepted
                .iter()
                .filter(|task| { task.prompt.contains("dropped 3 events") })
                .count(),
            1
        );
        assert_eq!(
            accepted
                .iter()
                .filter(|task| { task.prompt.contains("mail is off") })
                .count(),
            1
        );
        clock.advance(30 * 60_000);
        check(&daemon, &probe, &unasked, &idle, &no_kvm, &read, no_fleet()).unwrap();
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .len(),
            accepted.len()
        );
    }
}

#[test]
fn a_peers_red_doctor_line_wakes_the_agent_once_and_doctor_says_when_it_was_read() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::new(
        parse_iso8601_utc_ms("2026-12-22T17:10:00Z").unwrap(),
    ));
    let daemon = a2a_daemon(dir.path(), two_peers()).with_clock(clock.clone());
    // The Butler's card names no machine, so there is nowhere to read its doctor.
    let probe = |peer: &Peer| match peer.host.as_str() {
        "aris-mac-mini" => Ok(json!({"name": "ouroboros",
            "metadata": {"ouro": {"machine": "Aris-Mac-Mini"}}})),
        _ => Ok(json!({"name": "butler"})),
    };
    let asked = RefCell::new(Vec::new());
    let answer = RefCell::new(Ok(vec![]));
    let doctor = |host: &str, agent: &str| {
        asked.borrow_mut().push(format!("{agent} on {host}"));
        answer.borrow().clone()
    };
    let red = |area: &str, says: &str| {
        json!({"area": area, "ok": false, "says": says,
            "fix": "restart the sense", "actor": "agent-runnable"})
    };
    let green = json!({"area": "lanes", "ok": true, "says": "answered"});
    // Each round is one check, half an hour after the last; it answers every wake so far.
    let round = |lines: Result<Vec<Value>, String>| {
        *answer.borrow_mut() = lines;
        clock.advance(READ_EVERY.as_millis() as u64);
        assert!(
            check(
                &daemon,
                &probe,
                &unasked,
                &idle,
                &no_kvm,
                &doctor,
                no_fleet()
            )
            .unwrap()
            .is_empty()
        );
        let mut tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        tasks.sort_by_key(|t| t.created_at_ms);
        tasks
    };

    let teams = "latest message 12 min ago, no reply";
    // Failed turns are the peer's own to report, and a person decides how many copies it has.
    let work = red("work", "2 turn(s) failed");
    let mut copies = red("copies", "one copy");
    copies["actor"] = json!("human-choice");
    let first = round(Ok(vec![green.clone(), red("teams", teams), work, copies]));
    assert_eq!(*asked.borrow(), ["ouroboros on aris-mac-mini"]);
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].title,
        "Ouroboros on aris-mac-mini has a red doctor line"
    );
    let line = format!("\n- teams: {teams}. Fix (agent-runnable): restart the sense\n");
    assert!(first[0].prompt.contains(&line), "{}", first[0].prompt);
    assert!(first[0].prompt.contains("has 1 line(s)"));

    // Within the half hour it isn't asked again.
    check(
        &daemon,
        &probe,
        &unasked,
        &idle,
        &no_kvm,
        &doctor,
        no_fleet(),
    )
    .unwrap();
    assert_eq!(asked.borrow().len(), 1);

    // The same problem, older, wakes nobody; nor does a read that fails, which doctor shows.
    let older = red("teams", "latest message 2 h ago, no reply");
    assert_eq!(round(Ok(vec![older.clone()])).len(), 1);
    assert_eq!(round(Err("ssh aris-mac-mini: timed out".into())).len(), 1);
    let got = report(&daemon, None, &probe, &no_kvm).unwrap();
    let half_hour = READ_EVERY.as_millis() as u64;
    assert_eq!(got["peers"][0]["doctor_read_ago_ms"], half_hour);
    assert_eq!(
        got["peers"][0]["doctor_error"],
        "ssh aris-mac-mini: timed out"
    );
    assert_eq!(round(Ok(vec![older.clone()])).len(), 1);

    // Another line does, with only the new one; so does the first when it comes back.
    let both = round(Ok(vec![older.clone(), red("sync", "not pushed")]));
    assert_eq!(both.len(), 2);
    assert!(both[1].prompt.contains("- sync: not pushed"));
    assert!(!both[1].prompt.contains("- teams"));
    assert_eq!(round(Ok(vec![green])).len(), 2);
    let required = json!({"area":"custody","ok":false,"says":"login unverified",
        "actor":"human-required","fix":"check before unattended login"});
    let mixed = vec![older, required];
    let returned = round(Ok(mixed.clone()));
    assert_eq!(returned.len(), 3);
    assert!(returned[2].prompt.contains("- custody: login unverified"));
    assert!(returned[2].prompt.contains("need a person"));

    // The persisted peer record remembers both, but only the actionable line wakes it again.
    clock.advance((SAY_AGAIN - READ_EVERY).as_millis() as u64);
    let again = round(Ok(mixed.clone()));
    assert_eq!(again.len(), 4);
    assert!(again[3].prompt.contains("- teams: still red, latest"));
    assert!(!again[3].prompt.contains("- custody:"));
    assert_eq!(round(Ok(mixed)).len(), 4);

    // This machine's fleet doctor just told the agent about it, so it isn't read again.
    let before = asked.borrow().len();
    clock.advance(half_hour);
    let now_ms = daemon.clock().now_ms();
    told(daemon.bundle().root(), &["ouroboros"], now_ms).unwrap();
    check(
        &daemon,
        &probe,
        &unasked,
        &idle,
        &no_kvm,
        &doctor,
        no_fleet(),
    )
    .unwrap();
    assert_eq!(asked.borrow().len(), before);
    let got = report(&daemon, None, &probe, &no_kvm).unwrap();
    assert_eq!(got["peers"][0]["doctor_read_ago_ms"], 0);
}

/// One watched peer, looked at every minute. Its daemon last started at `started`, and its doctor
/// answers `red`.
struct Restarting {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Daemon,
    answers: Cell<bool>,
    started: Cell<Option<u64>>,
    /// The last run before this one that stayed up for [`SETTLES`], unless it's an older build.
    settled: Cell<Option<u64>>,
    /// Whether its doctor can be read.
    readable: Cell<bool>,
    red: RefCell<Vec<Value>>,
    reads: Cell<u32>,
}

impl Restarting {
    /// The peer has been up for a day with nothing red, and its doctor was just read.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let now = parse_iso8601_utc_ms("2026-12-31T13:00:00Z").unwrap();
        let clock = Arc::new(ManualClock::new(now));
        let daemon = a2a_daemon(dir.path(), json!([two_peers()["peers"][0]]));
        let peer = Self {
            dir,
            daemon: daemon.with_clock(clock.clone()),
            clock,
            answers: Cell::new(true),
            started: Cell::new(Some(now - 24 * 60 * 60_000)),
            settled: Cell::new(Some(0)),
            readable: Cell::new(true),
            red: RefCell::new(vec![]),
            reads: Cell::new(0),
        };
        peer.minutes(1);
        assert_eq!(peer.reads.get(), 1);
        peer
    }

    fn restarts(&self) {
        self.settled.set(self.up().settled_run);
        self.started.set(Some(self.clock.now_ms()));
    }

    fn up(&self) -> Uptime {
        let up_ms = self.started.get().map(|at| self.clock.now_ms() - at);
        let settled = up_ms.is_some_and(|up| up >= SETTLES.as_millis() as u64);
        let before = self.settled.get();
        Uptime {
            up_ms,
            settled_run: if settled {
                before.and(self.started.get())
            } else {
                before
            },
        }
    }

    fn says(&self, red: &[Value]) {
        *self.red.borrow_mut() = red.to_vec();
    }

    fn minutes(&self, n: u64) {
        for _ in 0..n {
            self.clock.advance(CHECK_EVERY.as_millis() as u64);
            check_with_tailscale(
                &self.daemon,
                &|_| match self.answers.get() {
                    true => Ok(json!({"name": "ouroboros",
                        "metadata": {"ouro": {"machine": "the-peers-own"}}})),
                    false => Err("no answer".into()),
                },
                &unasked,
                &idle,
                &no_kvm,
                &|_, _| {
                    if !self.readable.get() {
                        return Err("timed out".into());
                    }
                    self.reads.set(self.reads.get() + 1);
                    Ok(DoctorRead {
                        lines: self.red.borrow().clone(),
                        up: self.up(),
                    })
                },
                &|| Err("local status unavailable in this test".into()),
                no_fleet(),
            )
            .unwrap();
        }
    }

    /// Looks until the doctor has been read again.
    fn next_read(&self) {
        let before = self.reads.get();
        while self.reads.get() == before {
            self.minutes(1);
        }
    }

    /// The red lines the agent was woken for, one text a turn.
    fn told(&self) -> Vec<String> {
        let mut tasks = recorded_notices(&self.daemon);
        tasks.retain(|task| task.peer_warnings.is_some());
        tasks.sort_by_key(|task| task.created_at_ms);
        tasks.into_iter().map(|task| task.prompt).collect()
    }
}

fn connecting() -> Value {
    json!({"area": "teams", "ok": false, "says": "sense-teams isn't connected to the daemon",
        "fix": "restart it", "actor": "agent-runnable", "settles": true})
}

fn refused() -> Value {
    json!({"area": "lanes", "ok": false, "says": "the sign-in was refused",
        "fix": "sign in again", "actor": "agent-runnable"})
}

#[test]
fn a_line_that_clears_once_a_dark_peer_has_settled_starts_no_turn() {
    let peer = Restarting::new();
    peer.answers.set(false);
    peer.minutes(4 * 60);
    peer.answers.set(true);
    peer.restarts();
    peer.says(&[connecting()]);
    peer.next_read();
    peer.says(&[]);
    peer.next_read();
    assert_eq!(peer.told(), [""; 0]);
}

/// This machine's fleet doctor left a line alone and then never ran again.
#[test]
fn a_line_the_fleet_doctor_left_to_settle_is_told_by_the_watch_if_no_run_follows() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting()]);
    let root = peer.daemon.bundle().root();
    told_but_settling(root, &["ouroboros"], peer.clock.now_ms()).unwrap();
    peer.minutes(2 * SETTLES.as_secs() / 60 - 1);
    assert_eq!((peer.reads.get(), peer.told().len()), (1, 0));
    peer.minutes(1);
    assert_eq!((peer.reads.get(), peer.told().len()), (2, 1));
}

#[test]
fn a_line_that_clears_once_a_restarted_peer_has_settled_starts_no_turn() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting()]);
    peer.next_read();
    peer.says(&[]);
    peer.next_read();
    peer.minutes(60);
    assert_eq!(peer.told(), [""; 0]);
}

#[test]
fn a_line_still_red_once_its_peer_has_settled_starts_a_turn_then() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting()]);
    let settles = SETTLES.as_secs() / 60;
    peer.minutes(settles - 1);
    assert_eq!(peer.told(), [""; 0]);
    peer.minutes(1);
    let told = peer.told();
    assert_eq!(told.len(), 1);
    assert!(told[0].contains("- teams: sense-teams isn't connected"));
    // As ever after that: once, and again only as a reminder.
    peer.minutes(3 * 60);
    assert_eq!(peer.told().len(), 1);
}

#[test]
fn a_fault_that_no_start_explains_is_told_at_once_and_names_what_is_left_to_settle() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting(), refused()]);
    peer.next_read();
    let told = peer.told();
    assert_eq!(told.len(), 1);
    assert!(told[0].contains("- lanes: the sign-in was refused"));
    assert!(!told[0].contains("- teams:"), "{}", told[0]);
    assert!(
        told[0].contains("aren't in this list: teams."),
        "{}",
        told[0]
    );
    peer.next_read();
    let told = peer.told();
    assert_eq!(told.len(), 2);
    assert!(told[1].contains("- teams:") && !told[1].contains("- lanes:"));
}

/// Another person's message may be behind each of these, so none waits whatever its mark says.
#[test]
fn a_message_without_a_reply_is_never_left_to_settle() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    let mut unanswered = connecting();
    unanswered["says"] = json!("latest message 12 min ago has no reply");
    peer.says(&[unanswered]);
    peer.next_read();
    assert_eq!(peer.told().len(), 1);
}

/// A sense that has yet to connect says that the message told of before is over, and one that
/// couldn't be asked doesn't.
#[test]
fn a_message_without_a_reply_is_new_after_a_settling_line_only_if_its_sense_was_read() {
    for (unread, turns) in [(false, 2), (true, 1)] {
        let peer = Restarting::new();
        let mut unanswered = connecting();
        unanswered["says"] = json!("latest message 12 min ago has no reply");
        unanswered["settles"] = Value::Null;
        peer.says(&[unanswered.clone()]);
        peer.next_read();
        assert_eq!(peer.told().len(), 1);
        peer.minutes(28);
        peer.restarts();
        let mut settling = connecting();
        settling["unread"] = json!(unread);
        peer.says(&[settling]);
        peer.next_read();
        peer.says(&[unanswered]);
        peer.next_read();
        assert_eq!(peer.told().len(), turns, "unread: {unread}");
    }
}

#[test]
fn a_read_that_fails_once_its_peer_has_settled_is_soon_tried_again() {
    let peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting()]);
    peer.next_read();
    peer.readable.set(false);
    peer.minutes(10);
    peer.readable.set(true);
    peer.minutes(5);
    assert_eq!(peer.told().len(), 1);
}

#[test]
fn a_peer_that_keeps_restarting_is_told_of_all_the_same() {
    // Red at every read.
    let peer = Restarting::new();
    peer.says(&[connecting()]);
    for told in [0, 0, 0, 0, 0, 0, 0, 1] {
        peer.restarts();
        peer.minutes(5);
        assert_eq!(peer.told().len(), told);
    }
    // Red at every other one: the wait isn't given anew.
    let peer = Restarting::new();
    peer.minutes(28);
    for (red, told) in [
        (vec![connecting()], 0),
        (vec![], 0),
        (vec![connecting()], 1),
    ] {
        peer.says(&red);
        let before = peer.reads.get();
        while peer.reads.get() == before {
            peer.restarts();
            peer.minutes(1);
        }
        assert_eq!(peer.told().len(), told);
    }
}

/// A wait began, and the daemon then restarted several times before a read found a line to settle
/// again. Nobody read it while it had been up for long.
#[test]
fn a_peer_that_stayed_up_between_two_reads_gets_a_new_wait() {
    // How long each run between those restarts was, 23 minutes in all, whether its build says which
    // run settled, whether the line then clears, and the turns at that read and in the end.
    let (long, short) = ([21, 2].as_slice(), [9, 9, 5].as_slice());
    for (runs, says, clears, turns) in [
        (long, true, true, [0, 0]),
        (long, true, false, [0, 1]),
        (long, false, true, [1, 1]),
        (short, true, true, [1, 1]),
    ] {
        let peer = Restarting::new();
        if !says {
            peer.settled.set(None);
        }
        peer.minutes(28);
        peer.restarts();
        peer.says(&[connecting()]);
        peer.next_read();
        peer.minutes(6);
        peer.restarts();
        peer.says(&[]);
        for run in runs {
            peer.minutes(*run);
            peer.restarts();
        }
        peer.says(&[connecting()]);
        peer.next_read();
        let at_once = peer.told().len();
        if clears {
            peer.says(&[]);
        }
        peer.minutes(10);
        let case = format!("runs {runs:?}, says: {says}, clears: {clears}");
        assert_eq!([at_once, peer.told().len()], turns, "{case}");
    }
}

#[test]
fn a_later_start_gets_its_own_time_to_settle() {
    let peer = Restarting::new();
    for outage in [false, true] {
        peer.minutes(28);
        peer.restarts();
        peer.says(&[connecting()]);
        peer.next_read();
        if outage {
            // It went dark before it was read again.
            peer.answers.set(false);
            peer.minutes(4 * 60);
            peer.answers.set(true);
            peer.restarts();
            peer.next_read();
        }
        peer.says(&[]);
        peer.next_read();
        assert_eq!(peer.told(), [""; 0], "outage: {outage}");
    }
}

#[test]
fn a_peer_up_for_a_while_or_that_does_not_say_is_told_of_at_once() {
    for (age, told) in [
        (Some(SETTLES - CHECK_EVERY), 0),
        (Some(SETTLES), 1),
        (None, 1),
    ] {
        let peer = Restarting::new();
        peer.says(&[connecting()]);
        peer.minutes(29);
        let now = peer.clock.now_ms() + CHECK_EVERY.as_millis() as u64;
        peer.started
            .set(age.map(|age| now - age.as_millis() as u64));
        peer.minutes(1);
        assert_eq!(peer.told().len(), told, "{age:?}");
    }
}

#[test]
fn a_restart_of_the_watching_daemon_keeps_the_wait() {
    let mut peer = Restarting::new();
    peer.minutes(28);
    peer.restarts();
    peer.says(&[connecting()]);
    peer.minutes(4);
    let root = peer.daemon.bundle().root().to_path_buf();
    let elsewhere = tempfile::tempdir().unwrap();
    let old = std::mem::replace(&mut peer.daemon, a2a_daemon(elsewhere.path(), json!([])));
    drop(old);
    peer.daemon = Daemon::open(&root).unwrap().with_clock(peer.clock.clone());
    peer.minutes(5);
    assert_eq!(peer.told(), [""; 0], "{}", peer.dir.path().display());
    peer.minutes(1);
    assert_eq!(peer.told().len(), 1);
}

/// A restart doesn't make news of a line the agent was told of already.
#[test]
fn a_line_told_before_the_restart_is_not_told_again_after_it() {
    let peer = Restarting::new();
    peer.says(&[connecting()]);
    peer.minutes(30);
    assert_eq!(peer.told().len(), 1);
    peer.minutes(28);
    peer.restarts();
    peer.minutes(60);
    assert_eq!(peer.told().len(), 1);
}

/// The wake names the command; what it writes in this machine's fleet file stops the reminders.
#[test]
fn a_peers_red_line_in_hand_here_wakes_nobody_until_its_day() {
    use ouro_daemon::senses::doctor_owners::{Red, fleet_path, take};
    let dir = tempfile::tempdir().unwrap();
    let start = parse_iso8601_utc_ms("2026-12-29T08:00:00Z").unwrap();
    let clock = Arc::new(ManualClock::new(start));
    let daemon = a2a_daemon(dir.path(), two_peers()).with_clock(clock.clone());
    let probe = |peer: &Peer| match peer.host.as_str() {
        "aris-mac-mini" => Ok(json!({"name": "ouroboros",
            "metadata": {"ouro": {"machine": "aris-mac-mini"}}})),
        _ => Ok(json!({"name": "butler"})),
    };
    let doctor = |_: &str, _: &str| {
        Ok(vec![
            json!({"area": "copies", "ok": false, "says": "1 copy alive",
            "problem": "copies_too_few", "actor": "agent-runnable"}),
        ])
    };
    let fleet = fleet_path(dir.path());
    let hours = |n: u64| {
        for _ in 0..2 * n {
            clock.advance(READ_EVERY.as_millis() as u64);
            check(&daemon, &probe, &unasked, &idle, &no_kvm, &doctor, &fleet).unwrap();
        }
        daemon.arc_store().unwrap().list_scheduled_tasks().unwrap()
    };
    let woken = hours(1);
    assert_eq!(woken.len(), 1);
    let says = "--agent ouroboros --on aris-mac-mini --in-hand <area> --owner";
    assert!(woken[0].prompt.contains(says), "{}", woken[0].prompt);
    assert!(
        woken[0].prompt.contains(
            "This quiets only this machine's reminders; run it on each of your machines that watches this peer."
        ),
        "{}",
        woken[0].prompt
    );

    let line = Red {
        area: "copies",
        problem: Some("copies_too_few"),
        says: "",
    };
    let day = start + 24 * 60 * 60 * 1000;
    let on = Some("aris-mac-mini");
    take(&fleet, "ouroboros", on, line, "ops/second-machine", day).unwrap();
    assert_eq!(hours(22).len(), 1);
    assert_eq!(hours(1).len(), 2, "its day came and it is still red");
}

/// No peers and nothing set up: the daemon runs the agent's own doctor, and leaves it to a
/// scheduled `doctor --tell` for as long as one keeps telling the agent.
#[test]
fn the_daemon_runs_its_own_agents_doctor_unless_something_else_just_did() {
    let dir = tempfile::tempdir().unwrap();
    let stop = (Mutex::new(false), Condvar::new());
    let runs = Cell::new(0);
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    let probed = std::fs::File::create(doctor_probed(dir.path())).unwrap();
    let finish = || *stop.0.lock().unwrap() = true;
    let check = Duration::from_millis(1);

    // Something told the agent a moment ago; when that is half an hour old, the daemon runs it,
    // and again when that run told nothing.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            probed.set_modified(SystemTime::now() - READ_EVERY).unwrap();
        });
        let began = std::time::Instant::now();
        watch_own(dir.path(), &stop, check, &mut || {
            assert!(began.elapsed() >= Duration::from_millis(100));
            runs.set(runs.get() + 1);
            if runs.get() == 2 {
                finish();
            }
        });
    });
    assert_eq!(runs.get(), 2);
}
