//! Peers watch peers: an A2A peer that stops answering is dark after three missed checks, the
//! agent is woken once with the machine and how to bring it back, and the peer's return is one
//! event line.

use ouro_arc::{events_log_path, parse_iso8601_utc_ms};
use ouro_core::ManualClock;
use ouro_daemon::Daemon;
use ouro_daemon::senses::peers::{
    CHECK_EVERY, DARK_AFTER, Peer, READ_EVERY, SAY_AGAIN, Seen, check, dark_prompt, doctor_said,
    names_an_upgrade, observe, peers, probe_card, recovery, report, spawn, told, watch_own,
};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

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

fn idle(_: &str) -> bool {
    false
}

fn no_kvm(_: &str) -> bool {
    false
}

fn no_doctor(_: &str, _: &str) -> Result<Vec<Value>, String> {
    Err("no ssh here".into())
}

const MINI: &str = "https://aris-mac-mini.tail.ts.net:18921";

fn two_peers() -> serde_json::Value {
    json!({"peers": [
        {"name": "Ouroboros", "did": "did:key:z6MkA", "url": MINI},
        {"name": "The Butler", "did": "did:key:z6MkB", "url": "https://sanctuary.tail.ts.net:18941/a2a"},
        {"did": "did:key:z6MkC", "relayHandle": "c", "relaySendCredential": "secret"},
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
        assert_eq!(observe(&mut seen, &peer, false, &idle), None);
    }
    assert_eq!(
        observe(&mut seen, &peer, false, &idle).as_deref(),
        Some("a2a Ouroboros dark aris-mac-mini")
    );
    assert_eq!(
        observe(&mut seen, &peer, false, &idle),
        None,
        "dark is said once"
    );
    assert_eq!(
        observe(&mut seen, &peer, true, &idle).as_deref(),
        Some("a2a Ouroboros back aris-mac-mini")
    );
    assert_eq!(observe(&mut seen, &peer, true, &idle), None);
    assert_eq!(seen, Seen::default());
    // One miss and an answer is no event.
    assert_eq!(observe(&mut seen, &peer, false, &idle), None);
    assert_eq!(observe(&mut seen, &peer, true, &idle), None);
}

#[test]
fn the_dark_prompt_tells_a_dead_agent_from_a_gone_machine() {
    let peer = Peer {
        name: "Ouroboros".into(),
        did: "did:key:z6MkA".into(),
        card_url: MINI.into(),
        host: "aris-mac-mini".into(),
    };
    let kept = |host: &str| host == "aris-mac-mini";
    let says = |tailnet| {
        dark_prompt(
            &peer,
            DARK_AFTER,
            "timed out",
            &recovery(&peer.host, tailnet, &kept),
        )
    };
    let (up, gone, unknown) = (says(Some(true)), says(Some(false)), says(None));
    for text in [&up, &gone, &unknown] {
        for want in [
            "Ouroboros, your A2A peer on aris-mac-mini, has not answered for 3 minutes",
            "timed out",
            "`housesitter status aris-mac-mini`",
            "don't start a second one",
            "If aris-mac-mini and its agent are both up, check that its `url`",
            "`gh pr list --author @me --state open`",
            "`a2a Ouroboros back aris-mac-mini`",
        ] {
            assert!(text.contains(want), "missing {want:?} in {text}");
        }
    }
    assert!(up.contains("still on the tailnet, so the machine is up and its agent is not: ssh in"));
    assert!(up.contains("If an upgrade or restart of the agent is running there, let it finish"));
    assert!(gone.contains("off the tailnet too, so the machine is down or frozen"));
    assert!(gone.contains("`tailscale ping aris-mac-mini`"));
    assert!(unknown.contains("`tailscale ping aris-mac-mini`"));
    // A machine without a KVM is offered only what reaches it, and a proxy only itself.
    for tailnet in [Some(true), Some(false), None] {
        let text = recovery("ouroboros-host", tailnet, &kept);
        assert!(!text.contains("housesitter"), "{text}");
        assert!(text.contains("If ssh doesn't answer, it needs someone at the machine"));
    }
    let proxy = recovery("127.0.0.1", None, &kept);
    assert!(proxy.starts_with("Check the agent, or the proxy to it"));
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
            check(&daemon, &probe, &idle, &no_kvm, &no_doctor)
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        check(&daemon, &probe, &idle, &no_kvm, &no_doctor).unwrap(),
        vec!["a2a Ouroboros dark aris-mac-mini"]
    );
    let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.title, "Ouroboros on aris-mac-mini is dark");
    assert!(task.one_shot && task.enabled && task.status == "active");
    assert_eq!(
        task.next_run_ms,
        Some(parse_iso8601_utc_ms("2026-12-21T08:10:00Z").unwrap())
    );
    assert!(task.prompt.contains("connection timed out"));
    assert!(
        task.prompt.contains("off the tailnet too"),
        "the wake reads the tailnet watch"
    );

    // A daemon that starts again reads what was seen: no second wake while it stays dark.
    let again = Daemon::open(&root).unwrap();
    assert!(
        check(&again, &probe, &idle, &no_kvm, &no_doctor)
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
        check(&again, &probe, &idle, &no_kvm, &no_doctor).unwrap(),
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
        let upgrading = |host: &str| host == "sanctuary" && shipping.get();
        (0..times)
            .flat_map(|_| check(&daemon, &probe, &upgrading, &no_kvm, &no_doctor).unwrap())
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
        wakes()[0].1.contains("has not answered for 7 minutes"),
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
    assert!(live[0].1.contains("has not answered for 30 minutes"));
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
            check(&daemon, &probe, &idle, &no_kvm, &no_doctor).unwrap()
        })
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("a2a Slugger dark"), "{lines:?}");
    assert!(lines[1].starts_with("a2a Slugger back"), "{lines:?}");
    let tasks = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
    assert!(tasks[0].prompt.contains("its daemon does not"));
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
            &idle,
            &no_kvm,
            &no_doctor,
        )
        .unwrap()
    };
    let miss = || {
        check(
            &daemon,
            &|_: &Peer| Err("refused".into()),
            &idle,
            &no_kvm,
            &no_doctor,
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
    assert_eq!(task[0].title, "Slugger on ouroboros-host is dark");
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
            &idle,
            &no_kvm,
            &no_doctor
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
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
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
        check(&daemon, &probe, &idle, &no_kvm, &no_doctor).unwrap();
    }
    let got = report(&daemon, None, &probe, &no_kvm).unwrap();
    assert_eq!(got["peers"][0]["dark"], true);
    let fix = got["peers"][0]["fix"].as_str().unwrap();
    assert_eq!(fix, recovery("aris-mac-mini", None, &no_kvm));
    assert_eq!(
        got["peers"][1],
        json!({"name": "The-Butler", "host": "sanctuary", "dark": false, "elsewhere": null, "fix": null, "error": null,
            "doctor_read_ago_ms": null, "doctor_error": null})
    );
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
            check(&daemon, &probe, &idle, &no_kvm, &doctor)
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
    check(&daemon, &probe, &idle, &no_kvm, &doctor).unwrap();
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
    check(&daemon, &probe, &idle, &no_kvm, &doctor).unwrap();
    assert_eq!(asked.borrow().len(), before);
    let got = report(&daemon, None, &probe, &no_kvm).unwrap();
    assert_eq!(got["peers"][0]["doctor_read_ago_ms"], 0);
}

/// No peers and nothing set up: the daemon runs the agent's own doctor, and leaves it to a
/// scheduled `doctor --tell` for as long as one keeps telling the agent.
#[test]
fn the_daemon_runs_its_own_agents_doctor_unless_something_else_just_did() {
    let dir = tempfile::tempdir().unwrap();
    let stop = (Mutex::new(false), Condvar::new());
    let runs = Cell::new(0);
    std::fs::create_dir_all(dir.path().join("state")).unwrap();
    let said = std::fs::File::create(doctor_said(dir.path())).unwrap();
    let finish = || *stop.0.lock().unwrap() = true;
    let check = Duration::from_millis(1);

    // Something told the agent a moment ago; when that is half an hour old, the daemon runs it,
    // and again when that run told nothing.
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            said.set_modified(SystemTime::now() - READ_EVERY).unwrap();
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
