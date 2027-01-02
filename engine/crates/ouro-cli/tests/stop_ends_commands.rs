//! A daemon that stops for good takes the foreground commands of its turns with it. On Unix one that
//! is replaced leaves them running, and the turn that goes on in the next daemon waits for them.

use crate::patience::until_some as wait_for;
use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
fn signal(signal: &str, pid: &str) -> bool {
    let kill = Command::new("kill").args([signal, pid]).output().unwrap();
    kill.status.success()
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

mod final_sync {
    use super::*;
    use ouro_daemon::control_api::Startup;
    use serde_json::Value;
    use std::fs;
    use std::io::{BufRead, BufReader};

    fn cli(root: &Path, command: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        c.args([command, "--bundle"])
            .arg(root)
            .arg("--json")
            .env("HOME", root.parent().unwrap())
            .env("USERPROFILE", root.parent().unwrap())
            .env_remove("OURO_AGENT_HOME")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .stdin(Stdio::null());
        c
    }

    fn up(root: &Path) -> Daemon {
        Daemon(
            cli(root, "up")
                .args(["--synthetic", "--foreground", "--addr", "127.0.0.1:0"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn answers(root: &Path, child: &Child) -> bool {
        read_descriptor(root).is_some_and(|desc| {
            desc.pid == child.id() && ControlClient::from_descriptor(&desc).health().is_ok()
        })
    }

    fn launch(root: &Path) -> Daemon {
        let mut daemon = up(root);
        wait_for("the new daemon to answer", || {
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "child failed to start"
            );
            answers(root, &daemon.0).then_some(())
        });
        daemon
    }

    fn finish(root: &Path, d: &mut Daemon) {
        let out = cli(root, "down").output().unwrap();
        assert!(out.status.success(), "down refused fixture");
        assert!(wait_for("child exits", || d.0.try_wait().unwrap()).success());
    }

    #[test]
    fn a_crash_leaves_a_record_but_does_not_block_a_new_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let mut old = launch(&root);
        let pid = old.0.id();
        assert!(Startup::held(&root), "a running daemon keeps the bundle");
        old.0.kill().unwrap();
        let status = old.0.wait().unwrap();
        assert!(!status.success());
        assert_eq!(read_descriptor(&root).unwrap().pid, pid);
        wait_for("the bundle to be free", || {
            (!Startup::held(&root)).then_some(())
        });
        let mut next = launch(&root);
        eprintln!(
            "CRASH: reaped pid {pid}, descriptor still there, healthy replacement pid {}",
            next.0.id()
        );
        finish(&root, &mut next);
    }

    // Git holds the index lock while a clean filter runs. Sync must let that write finish.
    fn hold_git_add(dir: &Path, root: &Path) {
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(root)
                .args(args)
                .env("HOME", dir)
                .env("USERPROFILE", dir)
                .env("GIT_ALLOW_PROTOCOL", "file")
                .status()
                .unwrap();
            assert!(status.success());
        };
        fs::create_dir_all(root.join("state")).unwrap();
        let mut agent: Value =
            serde_json::from_slice(&fs::read(root.join("agent.json")).unwrap()).unwrap();
        agent["sync"] = json!({"enabled": true, "branch": "main"});
        fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["init", "-q", "--bare", "-b", "main", "../remote.git"]);
        git(&[
            "remote",
            "add",
            "origin",
            dir.join("remote.git").to_str().unwrap(),
        ]);
        git(&["config", "--local", "filter.gate.clean", "sh state/hold.sh"]);
        git(&["config", "--local", "filter.gate.required", "true"]);
        fs::write(root.join(".gitattributes"), "held.txt filter=gate\n").unwrap();
        fs::write(root.join("held.txt"), "fixture\n").unwrap();
        // #4292, tooling drain, 2026-12-28: twice wait_for's budget as a backstop if the
        // test process dies. A normal run releases the filter explicitly.
        fs::write(
            root.join("state/hold.sh"),
            r#"set -e
: > state/entered
i=0
while test ! -f state/release && test "$i" -lt 120; do
    sleep 1
    i=$((i+1))
done
cat
: > state/left
"#,
        )
        .unwrap();
    }

    #[test]
    fn up_refuses_until_the_old_daemon_finishes_sync_even_without_its_record() {
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = fs::write(&self.0, "go");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        hold_git_add(dir.path(), &root);
        let mut old = launch(&root);
        let release = Release(root.join("state/release"));
        let desc = read_descriptor(&root).unwrap();
        wait_for("git add held in the clean filter", || {
            root.join("state/entered").exists().then_some(())
        });
        assert!(root.join(".git/index.lock").exists());
        let down = cli(&root, "down").output().unwrap();
        let reply: Value = serde_json::from_slice(&down.stdout).unwrap();
        assert!(
            down.status.success() || reply["error"]["code"] == "still_running",
            "{reply}"
        );
        if let Some(socket) = desc.sense_socket {
            wait_for("old sense socket removed", || {
                (!Path::new(&socket).exists()).then_some(())
            });
        }
        // Neither the sense socket nor the descriptor should be needed to exclude another start.
        ouro_daemon::remove_descriptor(&root, old.0.id());
        assert!(read_descriptor(&root).is_none());
        let status = cli(&root, "status").output().unwrap();
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["data"]["status"], "stopping", "{status}");
        assert_eq!(status["data"]["daemon_running"], true);
        assert_eq!(status["data"]["can_answer"], false);
        let again = cli(&root, "down").output().unwrap();
        let again: Value = serde_json::from_slice(&again.stdout).unwrap();
        assert_eq!(again["error"]["code"], "still_running", "{again}");
        let mut contender = up(&root);
        let refusal = wait_for("foreground up to refuse or answer", || {
            if let Some(exit) = contender.0.try_wait().unwrap() {
                return Some(Ok(exit));
            }
            answers(&root, &contender.0).then_some(Err(contender.0.id()))
        });
        assert!(old.0.try_wait().unwrap().is_none());
        assert!(root.join(".git/index.lock").exists() && !root.join("state/left").exists());
        let mut detached = Daemon(
            cli(&root, "up")
                .args(["--synthetic", "--addr", "127.0.0.1:0"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stderr = detached.0.stderr.take().unwrap();
        let (sent, waiting) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(stderr).read_line(&mut line).unwrap();
            sent.send(line).unwrap();
        });
        let waiting = waiting.recv_timeout(Duration::from_secs(60)).unwrap();
        reader.join().unwrap();
        assert!(waiting.contains("stopping"), "{waiting}");
        assert!(detached.0.try_wait().unwrap().is_none());
        assert!(old.0.try_wait().unwrap().is_none());
        assert!(
            read_descriptor(&root).is_none(),
            "no replacement during sync"
        );
        drop(release);
        let exit = wait_for("original exits after sync", || old.0.try_wait().unwrap());
        assert!(exit.success());
        assert!(root.join("state/left").exists());
        let exit = refusal.unwrap_or_else(|pid| {
            finish(&root, &mut contender);
            panic!(
                "daemon {pid} answered while {} was still syncing",
                old.0.id()
            );
        });
        let refused: Value = serde_json::from_reader(contender.0.stdout.take().unwrap()).unwrap();
        assert!(!exit.success(), "{refused}");
        assert!(
            refused["error"]["problem"]
                .as_str()
                .is_some_and(|why| why.contains("stopping")),
            "{refused}"
        );
        assert!(
            wait_for("detached up returns after sync", || detached
                .0
                .try_wait()
                .unwrap())
            .success()
        );
        let detached: Value = serde_json::from_reader(detached.0.stdout.take().unwrap()).unwrap();
        let replacement = read_descriptor(&root).unwrap();
        assert_ne!(replacement.pid, old.0.id());
        assert!(
            ControlClient::from_descriptor(&replacement)
                .health()
                .is_ok()
        );
        eprintln!("Detached up: {waiting}After sync: {detached}");
        assert!(cli(&root, "down").output().unwrap().status.success());
        let mut next = launch(&root);
        eprintln!(
            "up refused while {} held git add; {} answered after the first process exited",
            old.0.id(),
            next.0.id()
        );
        finish(&root, &mut next);
    }
}

fn spawn(root: &Path) -> Daemon {
    Daemon(
        Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["up", "--foreground", "--bundle"])
            .arg(root)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn start(root: &Path) -> (Daemon, ControlClient) {
    let mut daemon = spawn(root);
    let client = wait_for("the daemon answers", || {
        assert!(daemon.0.try_wait().unwrap().is_none(), "failed to start");
        let desc = read_descriptor(root).filter(|d| d.pid == daemon.0.id())?;
        let client = ControlClient::from_descriptor(&desc);
        client.health().is_ok().then_some(client)
    });
    (daemon, client)
}

#[test]
#[ignore = "started by a_fatal_panic_records_only_safe_daemon_interruption_evidence"]
fn panicking_process() {
    use ouro_core::{Clock, SystemClock};
    use ouro_daemon::{ControlConfig, ControlServer, SyntheticModel};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ShutdownClock(std::thread::ThreadId, AtomicBool);
    impl Clock for ShutdownClock {
        fn now_ms(&self) -> u64 {
            if self.1.load(Ordering::SeqCst) && std::thread::current().id() == self.0 {
                panic!("private shutdown text");
            }
            SystemClock.now_ms()
        }
    }

    let root = std::env::current_dir().unwrap().join("companion.ouro");
    let phase = std::fs::read_to_string(root.join("phase")).unwrap();
    let clock = Arc::new(ShutdownClock(
        std::thread::current().id(),
        AtomicBool::new(false),
    ));
    ouro_core::panics::end_process_on_panic();
    let _startup = ouro_daemon::control_api::Startup::begin(&root).unwrap();
    let mut daemon = ouro_daemon::Daemon::open(&root)
        .unwrap()
        .with_clock(clock.clone());
    daemon.watch_for_exit();
    if phase == "startup" {
        panic!("private startup text");
    }
    let mut server = ControlServer::start(
        Arc::new(daemon),
        Arc::new(SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .unwrap();
    let _ = ouro_core::panics::catch(|| panic!("caught turn"));
    if root.join("state/daemon-panic.json").exists() {
        std::process::exit(1);
    }
    if phase == "shutdown" {
        clock.1.store(true, Ordering::SeqCst);
        server.shutdown();
        std::process::exit(1);
    }
    if phase == "final cleanup" {
        server.shutdown();
        panic!("private cleanup text");
    }
    std::thread::Builder::new()
        .name("private thread".into())
        .spawn(|| panic!("private fatal text"))
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn a_fatal_panic_records_only_safe_daemon_interruption_evidence() {
    for phase in ["startup", "serving", "shutdown", "final cleanup"] {
        panic_and_recover(phase);
    }
}

fn panic_and_recover(phase: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::write(root.join("phase"), phase).unwrap();
    let mut child = Daemon(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--nocapture",
                "--exact",
                "stop_ends_commands::panicking_process",
            ])
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env_remove("OURO_AGENT_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let exit = wait_for("fatal panic aborts", || child.0.try_wait().unwrap());
    assert!(!exit.success());
    #[cfg(unix)]
    assert_eq!(exit.signal(), Some(6));
    let log = std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
    assert!(
        log.contains("panicked at") && log.contains("private"),
        "{phase}: {log}"
    );
    let record = std::fs::read_to_string(root.join("state/daemon-panic.json")).unwrap();
    assert!(!record.contains("private") && !record.contains(&*root.to_string_lossy()));
    let (_, text) = crate::cli::status_process(&root, true);
    let down =
        &serde_json::from_str::<serde_json::Value>(&text).unwrap()["data"]["last_interruption"];
    assert_eq!(down["reason"], "panic");
    let place = down["panic_at"].as_str().unwrap();
    assert!(place.contains("stop_ends_commands.rs:"), "{place}");
    assert!(down["summary"].as_str().unwrap().contains(place));
    let stopped = down["stopped_at_ms"].as_u64().unwrap();
    assert!(down["downtime_ms"].is_null());
    let (mut next, client) = start(&root);
    let back = &client.status().unwrap()["last_interruption"];
    assert_eq!(back["stopped_at_ms"], stopped);
    assert_eq!(
        back["downtime_ms"],
        back["restarted_at_ms"].as_u64().unwrap() - stopped
    );
    let summary = back["summary"].as_str().unwrap();
    assert!(summary.contains("down for at most "), "{summary}");
    let (_, text) = crate::cli::status_process(&root, false);
    assert!(text.contains(summary) && !text.contains("private"));
    eprintln!("{phase}: {}", back["summary"]);
    client.shutdown().unwrap();
    assert!(wait_for("recovered daemon exits", || next.0.try_wait().unwrap()).success());
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    let tasks = store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].prompt, back["summary"]);

    if phase == "serving" {
        let (mut later, client) = start(&root);
        assert_eq!(client.status().unwrap()["last_interruption"], *back);
        assert_eq!(store.list_scheduled_tasks().unwrap().len(), 1);
        later.0.kill().unwrap();
        assert!(!wait_for("later kill exits", || later.0.try_wait().unwrap()).success());
        // Hold the next start between claiming the bundle and publishing its descriptor.
        let _startup = ouro_daemon::control_api::Startup::begin(&root).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .open(root.join("state/daemon-running.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let (_, text) = crate::cli::status_process(&root, true);
        let starting = &serde_json::from_str::<serde_json::Value>(&text).unwrap()["data"];
        assert_eq!(starting["status"], "starting");
        let latest = &starting["last_interruption"];
        assert!(
            latest["summary"]
                .as_str()
                .unwrap()
                .contains("no reason recorded")
        );
        assert!(latest["reason"].is_null() && latest["downtime_ms"].is_null());
    }
}

#[test]
fn a_daemon_interruption_reaches_the_agent_once_even_after_reading_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let status = || {
        let (code, text) = crate::cli::status_process(&root, true);
        assert_eq!(code, 0, "{text}");
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["data"].clone()
    };
    let (mut first, _) = start(&root);
    assert!(status().get("last_interruption").is_none());
    let served = read_descriptor(&root).unwrap().started_at_ms;
    wait_for("the running daemon notes that it is", || {
        let noted = std::fs::metadata(root.join("state/daemon-running.lock"))
            .and_then(|m| m.modified())
            .unwrap();
        let noted = noted.duration_since(std::time::UNIX_EPOCH).unwrap();
        (noted.as_millis() as u64 >= served).then_some(())
    });
    first.0.kill().unwrap();
    assert!(!wait_for("killed daemon exits", || first.0.try_wait().unwrap()).success());

    let down = status();
    assert_eq!(down["daemon_running"], false);
    let last = &down["last_interruption"];
    assert_eq!(status()["last_interruption"], *last);
    // A kill leaves no note, only when the daemon was last seen running.
    let started = last["started_at_ms"].as_u64().unwrap();
    assert!(last["last_seen_at_ms"].as_u64().unwrap() >= started);
    let seen = started + 1;
    std::fs::File::options()
        .write(true)
        .open(root.join("state/daemon-running.lock"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(seen))
        .unwrap();
    let down = status();
    let last = &down["last_interruption"];
    assert_eq!(last["last_seen_at_ms"], seen);
    for key in ["stopped_at_ms", "restarted_at_ms", "downtime_ms", "reason"] {
        assert_eq!(last.get(key), Some(&serde_json::Value::Null));
    }
    let (_, text) = crate::cli::status_process(&root, false);
    assert!(
        text.contains("no reason recorded") && text.contains("last seen running at"),
        "{text}"
    );

    // A failed descriptor write must not announce a recovery or end the downtime.
    let blocked = root.join("state/daemon.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let mut failed = spawn(&root);
    assert!(!wait_for("refused startup exits", || failed.0.try_wait().unwrap()).success());
    assert_eq!(status()["last_interruption"], *last);
    std::fs::rename(blocked, root.join("blocked")).unwrap();

    let (mut next, client) = start(&root);
    let recovered = status()["last_interruption"].clone();
    assert_eq!(recovered["started_at_ms"], last["started_at_ms"]);
    assert_eq!(
        recovered["restarted_at_ms"],
        read_descriptor(&root).unwrap().started_at_ms
    );
    assert_eq!(recovered["last_seen_at_ms"], seen);
    assert_eq!(
        recovered["downtime_ms"],
        recovered["restarted_at_ms"].as_u64().unwrap() - seen
    );
    assert!(
        recovered["summary"]
            .as_str()
            .unwrap()
            .contains("down for at most ")
    );
    assert_eq!(client.status().unwrap()["last_interruption"], recovered);
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    let tasks = store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert!(task.one_shot && task.target_sense.is_none() && task.target_conversation_id.is_none());
    assert_eq!(task.prompt, recovered["summary"]);
    eprintln!("after kill and refused start: {}", task.prompt);
    wait_for("synthetic model heard the notice", || {
        store
            .list_habit_receipts(Some(&task.id))
            .unwrap()
            .into_iter()
            .find(|r| r.outcome == "completed")
    });
    client.shutdown().unwrap();
    assert!(wait_for("clean daemon exit", || next.0.try_wait().unwrap()).success());
    let (mut third, client) = start(&root);
    assert_eq!(status()["last_interruption"], recovered);
    client.shutdown().unwrap();
    assert!(wait_for("clean restart exits", || third.0.try_wait().unwrap()).success());
    assert_eq!(store.list_scheduled_tasks().unwrap().len(), 1);
    assert_eq!(store.list_habit_receipts(Some(&task.id)).unwrap().len(), 1);
}

#[test]
fn the_notice_of_an_interruption_names_the_chats_it_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut first, _) = start(&root);
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let store = ouro_arc::ArcStore::open(&ouro_arc::bundle_db_path(&root)).unwrap();
    let params = |chat: &str| {
        json!({"sense_id": "teams", "params": {
            "transport": "teams", "idempotency_key": chat, "conversation_id": chat,
            "sender_external_id": "guest", "sent_at": 1, "content_blocks": [],
        }})
    };
    let request = serde_json::to_value(ouro_daemon::TurnRequest::new("desk", "hi")).unwrap();
    for (key, payload, over) in [
        ("cut-off", params("cut-off"), false),
        ("answered", params("answered"), true),
        ("desk-1", request, false),
    ] {
        let event = ouro_arc::InboundEvent {
            transport: "teams",
            idempotency_key: key,
            payload: &payload,
        };
        store.record_inbound(&event, 1).unwrap();
        store.begin_turn(key, 9, 1).unwrap();
        if over {
            store.complete_turn(key).unwrap();
        }
    }
    let (_next, _) = start(&root);
    let tasks = store.list_scheduled_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].cut_off_sessions, ["desk", "teams:cut-off"]);
}

#[test]
fn a_start_that_panics_does_not_hide_the_death_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut first, _) = start(&root);
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let panic = json!({"id": 7, "pid": 1, "started_at_ms": 1000, "panic_at_ms": 2000, "panic_at": "made_up.rs:1"});
    std::fs::write(root.join("state/daemon-panic.json"), panic.to_string()).unwrap();
    let (_next, client) = start(&root);
    assert_eq!(
        client.status().unwrap()["last_interruption"]["reason"],
        "panic"
    );
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    let told: Vec<_> = (store.list_scheduled_tasks().unwrap().into_iter())
        .map(|task| task.prompt)
        .collect();
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told.iter().any(|t| t.contains("no reason recorded")));
    assert!(told.iter().any(|t| t.contains("made_up.rs:1")));
}

#[test]
fn a_panic_is_still_told_when_the_next_start_panics_too() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let run = |id: u64, place: &str| json!({"id": id, "pid": 1, "started_at_ms": 1000, "panic_at_ms": 2000, "panic_at": place});
    let mut served = run(7, "");
    served["panic_at_ms"] = json!(null);
    served["panic_at"] = json!(null);
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/daemon-run.json"),
        json!({"active": served, "last": null, "seen_panic": null}).to_string(),
    )
    .unwrap();
    let panic = root.join("state/daemon-panic.json");
    std::fs::write(&panic, run(7, "served.rs:1").to_string()).unwrap();
    // This start is refused after it takes the lock, as one that panics would be.
    let blocked = root.join("state/daemon.json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    let mut failed = spawn(&root);
    assert!(!wait_for("refused startup exits", || failed.0.try_wait().unwrap()).success());
    std::fs::remove_dir(&blocked).unwrap();
    std::fs::write(&panic, run(8, "starting.rs:1").to_string()).unwrap();
    let (_next, client) = start(&root);
    let last = client.status().unwrap()["last_interruption"].clone();
    assert_eq!(last["panic_at"], "starting.rs:1");
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    let told = store.list_scheduled_tasks().unwrap();
    assert_eq!(told.len(), 2);
    assert!(told.iter().any(|t| t.prompt.contains("served.rs:1")));
    assert!(told.iter().any(|t| t.prompt.contains("starting.rs:1")));
}

#[test]
fn a_daemon_waits_briefly_for_the_one_before_it_and_starts_either_way() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::create_dir_all(root.join("state")).unwrap();
    let outgoing = std::fs::File::create(root.join("state/daemon-running.lock")).unwrap();
    outgoing.try_lock().unwrap();
    let (mut unrecorded, client) = start(&root);
    assert!(!root.join("state/daemon-run.json").exists());
    client.shutdown().unwrap();
    assert!(wait_for("it stops", || unrecorded.0.try_wait().unwrap()).success());

    let mut next = spawn(&root);
    std::thread::sleep(Duration::from_millis(500));
    assert!(read_descriptor(&root).is_none());
    outgoing.unlock().unwrap();
    wait_for("the next run is recorded", || {
        root.join("state/daemon-run.json").exists().then_some(())
    });
    next.0.kill().unwrap();
    next.0.wait().unwrap();
}

#[test]
fn a_damaged_run_record_never_stops_the_daemon_starting() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    std::fs::create_dir_all(root.join("state")).unwrap();
    for path in ["state/daemon-run.json", "state/daemon-panic.json"] {
        std::fs::write(root.join(path), "{\"act").unwrap();
    }
    std::fs::write(root.join("state/daemon-running.lock"), "").unwrap();
    let (_, text) = crate::cli::status_process(&root, false);
    assert!(text.contains("invalid daemon exit evidence"), "{text}");
    let (mut first, _) = start(&root);
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    // The record works again from that start on.
    let (_next, client) = start(&root);
    assert!(client.status().unwrap()["last_interruption"]["downtime_ms"].is_number());
}

#[cfg(unix)]
#[test]
fn a_handled_update_stop_is_not_a_daemon_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut old, _) = start(&root);
    assert!(signal("-TERM", &old.0.id().to_string()));
    assert_eq!(
        wait_for("TERM exits", || old.0.try_wait().unwrap()).signal(),
        Some(15)
    );
    let (mut new, client) = start(&root);
    assert!(client.status().unwrap().get("last_interruption").is_none());
    client.shutdown().unwrap();
    assert!(wait_for("updated daemon exits", || new.0.try_wait().unwrap()).success());
    let store = ouro_arc::ArcStore::open_for_status(&ouro_arc::bundle_db_path(&root))
        .unwrap()
        .unwrap();
    assert!(store.list_scheduled_tasks().unwrap().is_empty());
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("companion.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "companion", "outward": lane, "inner": lane, "desk": false});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    root
}

fn ask(root: &Path, command: &str) -> std::thread::JoinHandle<Result<serde_json::Value, String>> {
    ask_in("desk".into(), "k", root, command)
}

fn ask_in(
    session: String,
    key: &str,
    root: &Path,
    command: &str,
) -> std::thread::JoinHandle<Result<serde_json::Value, String>> {
    let call = json!({"command": command, "cwd": root});
    let message =
        json!({"message": format!("/tool shell {call}"), "inbound_key": key, "trust": "family"});
    std::thread::spawn({
        let desc = read_descriptor(root).unwrap();
        move || ControlClient::from_descriptor(&desc).post_message(&session, &message)
    })
}

/// Puts a pipe where the daemon's loop reads a file each time it writes its snapshots, unless one
/// is there. Answers whether it had to.
#[cfg(unix)]
fn put_pipe(root: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let path = root.join("arc/SUMMARY.md");
    if std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_fifo()) {
        return false;
    }
    std::fs::create_dir_all(root.join("arc")).unwrap();
    let pipe = root.join("state/pipe");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    std::fs::rename(&pipe, &path).unwrap();
    true
}

/// Stops a daemon with `stop` while a turn's command runs. Answers the signal that ended it.
#[cfg(unix)]
fn stopped_by(stop: impl FnOnce(&str, &ControlClient)) -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    let asked = ask(
        &root,
        // Longer than `wait_for` waits, so the command can't reach its end on a slow machine.
        "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300; touch x",
    );
    let pid = wait_for("the command runs", || {
        assert!(!asked.is_finished(), "the turn ended without running it");
        std::fs::read_to_string(root.join("pid")).ok()
    });
    let pid = pid.trim();
    assert!(signal("-0", pid));

    stop(&daemon.0.id().to_string(), &client);
    let ended = daemon.0.wait().unwrap();
    wait_for("the command is gone", || (!signal("-0", pid)).then_some(()));
    assert!(!root.join("x").exists());
    assert!(asked.join().unwrap().is_err(), "no result is reported");
    ended.signal()
}

#[cfg(unix)]
#[test]
fn a_daemon_that_stops_for_good_leaves_no_command_running() {
    // As Ctrl+C does. It ends by the signal it was sent.
    let ended = stopped_by(|daemon, _| assert!(signal("-INT", daemon)));
    assert_eq!(ended, Some(2));
    let ended = stopped_by(|_, client| drop(client.shutdown().unwrap()));
    assert_eq!(ended, None);
}

#[cfg(unix)]
#[test]
fn a_daemon_that_let_go_ends_by_itself_and_the_next_one_repeats_no_command() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    let asked = ask(
        &root,
        "echo ran >> runs; while [ ! -e go ]; do sleep 0.05; done; echo finished >> runs",
    );
    wait_for("the command runs", || {
        root.join("runs").exists().then_some(())
    });
    let letting = std::thread::spawn({
        let client = client.clone();
        move || {
            let body = json!({"within_ms": 60_000, "ends_in_ms": 15_000});
            client.post("/v1/actions/let_go", &body).unwrap()
        }
    });
    // Once it has let go, it answers no new message any more.
    wait_for("it lets go", || {
        let late = client
            .post_message("late", &json!({"message": "hello"}))
            .unwrap();
        (late["status"] == "in_progress").then_some(())
    });
    std::fs::write(root.join("go"), "").unwrap();
    let (_, said) = letting.join().unwrap();
    assert!(said["ran"].as_u64() >= Some(1), "{said}");
    assert_eq!(said["still"], 0);
    // The command goes on without this daemon, and what came of it is for the next one.
    assert!(asked.join().unwrap().is_err(), "no result is reported");
    // Whoever asked never comes to stop it.
    let ended = wait_for("it ends by itself", || daemon.0.try_wait().unwrap());
    assert_eq!(ended.signal(), Some(15), "as if launchd had stopped it");

    let (_next, _) = start(&root);
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    wait_for("the next daemon ends the turn", || {
        let turn = store.poll_turn_attempt("k").unwrap()?;
        (turn.status == ouro_arc::TurnStatus::Completed).then_some(())
    });
    let runs = std::fs::read_to_string(root.join("runs")).unwrap();
    assert_eq!(runs, "ran\nfinished\n");
}

#[cfg(unix)]
#[test]
fn a_command_that_died_with_its_process_is_told_as_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    let asked = ask(&root, "touch began; sleep 300");
    wait_for("the command runs", || {
        root.join("began").exists().then_some(())
    });
    let body = json!({"within_ms": 100});
    let (_, said) = client.post("/v1/actions/let_go", &body).unwrap();
    // The command goes on without the daemon, so nothing holds the restart up.
    assert_eq!((&said["ran"], &said["still"]), (&json!(1), &json!(0)));
    assert!(signal("-TERM", &daemon.0.id().to_string()));
    daemon.0.wait().unwrap();
    assert!(asked.join().unwrap().is_err(), "no result is reported");
    let mut folders = std::fs::read_dir(root.join("state/commands")).unwrap();
    let started = folders.next().unwrap().unwrap().path().join("started.json");
    let started: serde_json::Value =
        serde_json::from_slice(&std::fs::read(started).unwrap()).unwrap();
    assert!(signal("-KILL", &started["pid"].to_string()));

    let (_next, _) = start(&root);
    let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
    wait_for("the next daemon ends the turn", || {
        let turn = store.poll_turn_attempt("k").unwrap()?;
        (turn.status == ouro_arc::TurnStatus::Completed).then_some(())
    });
    let told = store.session_history_blob("desk").unwrap().unwrap();
    assert!(told.contains("You were cut off"), "{told}");
    assert!(!told.contains("cut nothing off"), "{told}");
}

#[cfg(unix)]
#[test]
fn a_daemon_told_to_stop_writes_its_last_changes_first() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    let task =
        json!({"title": "ferns", "prompt": "water the ferns", "run_at": "2099-01-01T09:00:00Z"});
    let message = json!({"message": format!("/tool schedule_task {task}"), "inbound_key": "p", "trust": "family"});
    let reply = client.post_message("desk", &message).unwrap();
    // Snapshots wait for two quiet seconds, and this comes well before.
    assert!(signal("-TERM", &daemon.0.id().to_string()));
    assert_eq!(daemon.0.wait().unwrap().signal(), Some(15));
    let grep = Command::new("grep")
        .args(["-rl", "water the ferns"])
        .arg(root.join("arc"))
        .output()
        .unwrap();
    assert!(grep.status.success(), "{reply}");
}

/// Starts a daemon that finds its commands on `path`.
#[cfg(unix)]
fn start_with(root: &Path, path: &str) -> (Daemon, ControlClient) {
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    daemon
        .args(["up", "--foreground", "--bundle"])
        .arg(root)
        .env("PATH", path)
        .env("HOME", root)
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let daemon = Daemon(daemon.spawn().unwrap());
    let client = wait_for("the daemon answers", || {
        let desc = read_descriptor(root).filter(|d| d.pid == daemon.0.id())?;
        let client = ControlClient::from_descriptor(&desc);
        client.health().is_ok().then_some(client)
    });
    (daemon, client)
}

#[cfg(unix)]
#[test]
fn a_daemon_told_to_stop_ends_bundle_tidying_and_still_writes_its_last_changes() {
    use std::os::unix::fs::PermissionsExt;

    for stop in ["-TERM", "control", "-KILL"] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let agent_path = root.join("agent.json");
        let mut agent: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&agent_path).unwrap()).unwrap();
        agent["sync"] = json!({"enabled": true});
        std::fs::write(&agent_path, agent.to_string()).unwrap();
        let sh = |script: &str| {
            let out = Command::new("sh")
                .args(["-ec", script])
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        sh(
            r#"export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=commit.gpgsign GIT_CONFIG_VALUE_0=false
export GIT_AUTHOR_NAME=s GIT_AUTHOR_EMAIL=s@example.invalid
export GIT_COMMITTER_NAME=s GIT_COMMITTER_EMAIL=s@example.invalid
git init -q --bare -b main remote.git
cd companion.ouro
git init -q -b main
git remote add origin ../remote.git
git add -A && git commit -qm first
git push -q origin main
echo local > local.md
cd .. && git clone -q remote.git other && cd other
echo remote > remote.md && git add -A && git commit -qm remote
git push -q origin main"#,
        );

        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let git = bin.join("git");
        // A repack that takes a minute, in a child of git's, as the real one is.
        std::fs::write(
            &git,
            r#"#!/bin/sh
case " $* " in
  *" gc --auto "*)
    sh -c 'trap "echo asked > \"$1/state/tidy-asked\"; exit 1" TERM
      echo $$ > "$1/state/pid.tmp"; mv "$1/state/pid.tmp" "$1/state/tidy-child"
      sleep 60 & wait; touch "$1/state/tidied"' sh "$2"
    exit ;;
esac
export PATH="${PATH#*:}"
exec git "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let (mut daemon, client) = start_with(&root, &path);
        let child = wait_for("tidying runs", || {
            assert!(daemon.0.try_wait().unwrap().is_none());
            std::fs::read_to_string(root.join("state/tidy-child")).ok()
        });
        let child = child.trim();
        assert!(signal("-0", child));
        let both =
            sh("git -C remote.git show main:local.md; git -C remote.git show main:remote.md");
        assert_eq!(both, "local\nremote\n", "saved before it tidies");

        let task = json!({"title": "ferns", "prompt": "water the ferns", "run_at": "2099-01-01T09:00:00Z"});
        let message = json!({"message": format!("/tool schedule_task {task}"), "inbound_key": "p", "trust": "family"});
        let reply = client.post_message("desk", &message).unwrap();
        let told = Instant::now();
        if stop == "control" {
            client.shutdown().unwrap();
        } else {
            assert!(signal(stop, &daemon.0.id().to_string()));
        }
        let ended = daemon.0.wait().unwrap();
        // `restart` gives a daemon 20 s before it stops it harder.
        assert!(told.elapsed() < Duration::from_secs(20), "{stop}");
        let by = match stop {
            "-TERM" => Some(15),
            "-KILL" => Some(9),
            _ => None,
        };
        assert_eq!(ended.signal(), by);
        // Nothing runs in a killed daemon, so the next one ends what it left and saves the rest.
        let _next = (stop == "-KILL").then(|| start(&root));
        if stop != "-KILL" {
            let saved = Command::new("grep")
                .args(["-rl", "water the ferns"])
                .arg(root.join("arc"))
                .output()
                .unwrap();
            assert!(saved.status.success(), "{stop}: {reply}");
        }
        wait_for("tidying is gone", || (!signal("-0", child)).then_some(()));
        assert!(!root.join("state/tidied").exists());
        // Git takes its locks away when it is asked to end, not when it is killed.
        if stop != "control" {
            // That one asks too, but waits only 250 ms, which a busy machine can miss.
            assert!(root.join("state/tidy-asked").exists(), "{stop}");
        }
    }
}

/// launchd kills a daemon 5 s after it asked it to stop, and the loop may be busy for longer.
#[cfg(unix)]
#[test]
fn a_stop_is_recorded_while_the_loop_is_held_up() {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    for killed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let (mut daemon, client) = start(&root);
        // One after another, so that a slow machine has to start only one at a time.
        let mut asked = Vec::new();
        let mut pids = Vec::new();
        for n in 0..20 {
            let command = format!("echo $$ > {n}.tmp; mv {n}.tmp {n}.pid; sleep 300");
            let turn = ask_in(format!("desk-{n}"), &format!("k{n}"), &root, &command);
            pids.push(wait_for("the command runs", || {
                assert!(!turn.is_finished(), "turn {n} ended without running it");
                std::fs::read_to_string(root.join(format!("{n}.pid"))).ok()
            }));
            asked.push(turn);
        }
        // It opens only once the loop reads the other end, which then waits until this is dropped.
        let mut puts = 0;
        let held = wait_for("the loop is held up", || {
            // A write that was under way can replace the pipe, so each pipe gets a change to write.
            if put_pipe(&root) {
                puts += 1;
                let task = json!({"title": "ferns", "prompt": "water the ferns", "run_at": "2099-01-01T09:00:00Z"});
                let message = json!({"message": format!("/tool schedule_task {task}"), "inbound_key": format!("p{puts}"), "trust": "family"});
                client.post_message("desk", &message).unwrap();
            }
            std::fs::File::options()
                .write(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(root.join("arc/SUMMARY.md"))
                .ok()
                // An ordinary file opens too, and holds nothing up.
                .filter(|file| file.metadata().unwrap().file_type().is_fifo())
        });
        let active = || {
            let record = std::fs::read(root.join("state/daemon-run.json")).unwrap();
            serde_json::from_slice::<serde_json::Value>(&record).unwrap()["active"].is_object()
        };
        assert!(active());

        let id = daemon.0.id().to_string();
        assert!(signal("-TERM", &id));
        wait_for("the stop is recorded", || (!active()).then_some(()));
        assert!(daemon.0.try_wait().unwrap().is_none(), "its loop goes on");
        if killed {
            assert!(signal("-KILL", &id));
        }
        drop(held);
        let ended = wait_for("it ends", || daemon.0.try_wait().unwrap());
        assert_eq!(ended.signal(), Some(if killed { 9 } else { 15 }));
        drop((client, asked));
        let _ = std::fs::remove_file(root.join("arc/SUMMARY.md"));

        let (mut next, client) = start(&root);
        let status = client.status().unwrap();
        assert!(status.get("last_interruption").is_none(), "{status}");
        client.shutdown().unwrap();
        wait_for("the next one ends", || next.0.try_wait().unwrap());
        wait_for("no command is left", || {
            let left = pids.iter().any(|pid| signal("-0", pid.trim()));
            (!left).then_some(())
        });
    }
}

#[cfg(unix)]
#[test]
fn a_command_goes_on_while_its_daemon_is_replaced() {
    // How launchd stops one, a crash, and a restart of one that was started by hand.
    for stop in ["-TERM", "-KILL", "replaced"] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let (mut daemon, client) = start(&root);
        let asked = ask(
            &root,
            "echo ran >> runs; until [ -e go ]; do sleep 0.05; done; echo made it",
        );
        wait_for("the command runs", || {
            root.join("runs").exists().then_some(())
        });
        // So that restarts while it runs don't count towards giving the turn up.
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        assert_eq!(
            store.find_payload(sql, &["k"]).unwrap().unwrap()["stepped"],
            1
        );
        if stop == "replaced" {
            client.shutdown_for_another().unwrap();
        } else {
            assert!(signal(stop, &daemon.0.id().to_string()));
        }
        daemon.0.wait().unwrap();
        assert!(asked.join().unwrap().is_err(), "no result is reported");

        let (_next, _) = start(&root);
        let turn = || store.poll_turn_attempt("k").unwrap().unwrap();
        wait_for("the next daemon takes up the turn", || {
            (turn().attempts == 2).then_some(())
        });
        wait_for("the turn waits for its command", || {
            let payload = store.find_payload(sql, &["k"]).unwrap().unwrap();
            (payload["stepped"] == 2).then_some(())
        });
        let held = Duration::from_millis(300);
        std::thread::sleep(held);
        std::fs::write(root.join("go"), "").unwrap();
        wait_for("the next daemon ends the turn", || {
            (turn().status == ouro_arc::TurnStatus::Completed).then_some(())
        });
        let runs = std::fs::read_to_string(root.join("runs")).unwrap();
        assert_eq!(runs, "ran\n", "{stop}: it ran once");
        let told = store.session_history_blob("desk").unwrap().unwrap();
        assert!(told.contains("made it\\\\n"), "{stop}: {told}");
        let marks = told.matches("a command's output").count();
        assert_eq!(marks, 1, "{stop}: what it printed is marked once: {told}");
        assert!(told.contains("cut nothing off"), "{stop}: {told}");
        assert!(!told.contains("You were cut off"), "{stop}: {told}");
        // The row says what the turn waited for, not that its history was slow to read.
        let row = wait_for("the turn's preparation is kept", || {
            let sql = "SELECT preparation FROM daemon_events WHERE kind = 'turn_preparation' \
                ORDER BY seq DESC LIMIT 1";
            store.find_payload(sql, &[]).unwrap()
        });
        let waited = row["phases_ms"]["command"].as_u64().unwrap_or_default();
        assert!(u128::from(waited) >= held.as_millis(), "{stop}: {row}");
    }
}

#[cfg(unix)]
#[test]
fn down_ends_the_command_of_a_daemon_that_was_killed() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, _) = start(&root);
    let asked = ask(&root, "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300");
    let pid = wait_for("the command runs", || {
        std::fs::read_to_string(root.join("pid")).ok()
    });
    let pid = pid.trim();
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    assert!(asked.join().unwrap().is_err());
    assert!(signal("-0", pid), "it outlived its daemon");
    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle"])
        .arg(&root)
        .env("HOME", dir.path())
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    assert!(down.status.success(), "{down:?}");
    wait_for("the command is gone", || (!signal("-0", pid)).then_some(()));
}

/// Its other machines wait for one that only went quiet, and launchd's signal ends the daemon
/// before it can say more, so `down` leaves word for them itself.
#[cfg(unix)]
#[test]
fn an_agent_put_down_tells_its_other_machines_however_its_daemon_ended() {
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    for by_signal in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        git(dir.path(), &["init", "-q", "--bare", "remote.git"]);
        git(&root, &["init", "-q"]);
        git(&root, &["config", "user.email", "twin@ouro.local"]);
        let remote = dir.path().join("remote.git");
        git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let mut agent: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("agent.json")).unwrap()).unwrap();
        agent["sync"] = json!({"enabled": true, "remote": "origin"});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        // The process's own home: the machine's id is made there.
        let mut daemon = Daemon(
            Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .args(["up", "--foreground", "--bundle"])
                .arg(&root)
                .env("HOME", dir.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        // Another machine, new to the agent and with the same key. It reads the remote itself.
        let laptop = dir.path().join("laptop.ouro");
        std::fs::create_dir_all(laptop.join("state")).unwrap();
        std::os::unix::fs::symlink(&remote, laptop.join("state/copies.git")).unwrap();
        let doctor_reads = || {
            std::fs::copy(
                root.join("state/copies.key"),
                laptop.join("state/copies.key"),
            )
            .ok()?;
            let place = ouro_daemon::heart::copies::Place {
                bundle: laptop.clone(),
                remote: "origin".into(),
                machine: "laptop".into(),
                name: "laptop".into(),
                host: String::new(),
                vault: None,
            };
            let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
            let said = ouro_daemon::heart::copies::report_at(&place, now.as_millis() as u64);
            said.as_array()?
                .iter()
                .find(|c| c["unreadable"] != true)
                .cloned()
        };
        wait_for("it answers", || read_descriptor(&root));
        let before = wait_for("its first note", doctor_reads);
        assert_eq!(
            (&before["stopped"], &before["alive"]),
            (&json!(false), &json!(true)),
            "{before}"
        );

        let down = || -> serde_json::Value {
            let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
                .args(["down", "--json", "--bundle"])
                .arg(&root)
                .env("HOME", dir.path())
                .output()
                .unwrap();
            serde_json::from_slice(&out.stdout).unwrap()
        };
        if by_signal {
            // As launchd and systemd do, which leaves the note as it was.
            assert!(signal("-TERM", &daemon.0.id().to_string()));
            assert_eq!(daemon.0.wait().unwrap().signal(), Some(15));
            assert_eq!(doctor_reads().unwrap()["stopped"], false);

            // Word that can't be left now is left by the next try.
            let away = dir.path().join("away.git");
            std::fs::rename(&remote, &away).unwrap();
            let said = down();
            assert_eq!(said["data"]["other_machines"], "not_told", "{said}");
            assert_eq!(said["ok"], true, "{said}");
            std::fs::rename(&away, &remote).unwrap();
            assert_eq!(down()["data"]["other_machines"], "told");
        } else {
            // Its process is this test's to clear away once it ends.
            let ends = std::thread::spawn(move || daemon.0.wait().unwrap().code());
            down();
            assert_eq!(ends.join().unwrap(), Some(0));
        }
        let after = doctor_reads().unwrap();
        assert_eq!(after["stopped"], true, "{after}");
        // It is said once: the note stays as it was left.
        let note = || git(&remote, &["for-each-ref", "refs/ouro/copies/"]);
        let left = note();
        down();
        assert_eq!(note(), left);
    }
}

#[cfg(windows)]
#[test]
fn killing_a_daemon_ends_its_foreground_shell_and_child_before_resume() {
    use ouro_arc::ArcStore;

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    // Both commands time out on their own even if the test stops before killing the daemon.
    let asked = ask(
        &root,
        "powershell -NoProfile -NonInteractive -Command \
        Set-Content -Encoding ascii leaf $PID; \
        $end = [DateTime]::UtcNow.AddSeconds(60); \
        while (-not (Test-Path release) -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 50 }; \
        Add-Content -Encoding ascii ('finished-' + $PID) done",
    );
    let leaf: u32 = wait_for("the foreground child starts", || {
        assert!(
            !asked.is_finished(),
            "the turn ended before the command ran"
        );
        std::fs::read_to_string(root.join("leaf"))
            .ok()?
            .trim()
            .parse()
            .ok()
    });

    // A real background job holds handles to both original processes across the crash.
    // Their OS exit times, not when we happen to poll them, must precede attempt 2.
    let observer = format!(
        "powershell -NoProfile -NonInteractive -Command \
        $ErrorActionPreference = 'Stop'; \
        $leaf = Get-Process -Id {leaf}; \
        $shell = Get-Process -Id (Get-CimInstance Win32_Process -Filter 'ProcessId={leaf}').ParentProcessId; \
        if ($shell.ProcessName -ne 'cmd') {{ throw 'expected cmd' }}; \
        $leafHandle = $leaf.Handle; $shellHandle = $shell.Handle; \
        Set-Content watching ready; \
        try {{ \
        if (-not $shell.WaitForExit(60000) -or -not $leaf.WaitForExit(60000)) {{ throw 'fixture still running' }}; \
        $end = [DateTime]::UtcNow.AddSeconds(90); \
        while (-not (Test-Path replayed) -and [DateTime]::UtcNow -lt $end) {{ Start-Sleep -Milliseconds 20 }}; \
        if (-not (Test-Path replayed) -or $leaf.Handle -ne $leafHandle -or $shell.Handle -ne $shellHandle) {{ throw 'handles did not survive replay' }}; \
        $s = ([DateTimeOffset]$shell.ExitTime).ToUnixTimeMilliseconds(); \
        $c = ([DateTimeOffset]$leaf.ExitTime).ToUnixTimeMilliseconds(); \
        Set-Content -Encoding ascii result (ConvertTo-Json -Compress -InputObject @($s, $c)) \
        }} catch {{ Set-Content -Encoding ascii result $_.Exception.Message; exit 1 }}"
    );
    let call = json!({"command": observer, "cwd": root, "background": true});
    let message = json!({"message": format!("/tool shell {call}"), "inbound_key": "watch", "trust": "family"});
    let job = client.post_message("observer", &message).unwrap();
    assert!(job.to_string().contains("job_id"), "{job}");
    wait_for("the background job holds both handles", || {
        root.join("watching").exists().then_some(())
    });
    let jobs = root.join("state/foreground-jobs");
    let pending: Vec<_> = std::fs::read_dir(&jobs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "job"))
        .collect();
    assert_eq!(pending.len(), 1, "only the foreground command is watched");
    let record = std::fs::read_to_string(&pending[0]).unwrap();
    assert!(record.ends_with("\nobserving\n"));
    let record: serde_json::Value = serde_json::from_str(record.lines().next().unwrap()).unwrap();
    assert_eq!(record["session"], "desk");
    assert_eq!(
        record["invocation"].as_str(),
        pending[0].file_stem().unwrap().to_str()
    );
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    let (_next, _) = start(&root);
    let store = ArcStore::open_bundle(&root).unwrap();
    // As last saved. `turn_attempt` waits for the write lock, and repeating that while the new
    // daemon is saving can fail with "database is locked".
    let sql = "SELECT json_array(status, attempts) FROM turn_attempts WHERE inbound_key = ?1";
    let turn = || store.find_payload(sql, &["k"]).unwrap();
    wait_for("the new daemon resumes the interrupted turn", || {
        (turn()?[1] == 2).then_some(())
    });
    // Let a surviving command finish, so even a failing run waits for both processes.
    std::fs::write(root.join("release"), "now").unwrap();
    wait_for("attempt 2 completes while both handles remain open", || {
        (turn()? == json!(["completed", 2])).then_some(())
    });
    std::fs::write(root.join("replayed"), "now").unwrap();
    assert!(asked.join().unwrap().is_err());
    let [shell, child]: [u64; 2] = wait_for("the background job sees both exits", || {
        let text = std::fs::read_to_string(root.join("result")).ok()?;
        text.ends_with('\n')
            .then(|| serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}")))
    });
    let resumed = store
        // Those of "desk" and "observer", and the one that tells the agent of the kill.
        .recent_turns(0, 3)
        .unwrap()
        .iter()
        .find(|turn| turn.key == "k")
        .and_then(|turn| turn.started_ms)
        .unwrap();
    let finished = root.join(format!("finished-{leaf}")).exists();
    println!(
        "attempt 2 started at {resumed}, shell exited at {shell}, child exited at {child}, original marker written: {finished}"
    );
    assert!(shell < resumed && child < resumed && !finished);
    assert!(!pending[0].exists());
}

#[cfg(windows)]
#[test]
fn windows_subagent_foreground_belongs_to_the_parent_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (_daemon, client) = start(&root);
    let shell = json!({"command":"powershell -NoProfile -NonInteractive -Command Set-Content active yes; \
        $end = [DateTime]::UtcNow.AddSeconds(30); \
        while (-not (Test-Path release) -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 20 }; \
        Set-Content ended yes","cwd":root});
    let task = json!({"task":format!("/tool shell {shell}"),"allowed_tools":["shell"]});
    let message = json!({"message":format!("/tool subagent_spawn {task}"),"inbound_key":"parent","trust":"family"});
    let reply = client.post_message("desk", &message).unwrap();
    assert!(reply.to_string().contains("sub-"), "{reply}");
    wait_for("the child's foreground command", || {
        root.join("active").exists().then_some(())
    });
    let records: Vec<_> = std::fs::read_dir(root.join("state/foreground-jobs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|s| s == "job"))
        .collect();
    let sessions: Vec<_> = records
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).unwrap();
            let record: serde_json::Value =
                serde_json::from_str(text.lines().next().unwrap()).unwrap();
            record["session"].clone()
        })
        .collect();
    std::fs::write(root.join("release"), "now").unwrap();
    wait_for("the child's exit", || {
        root.join("ended").exists().then_some(())
    });
    assert_eq!(sessions, [json!("desk")]);
}

#[cfg(windows)]
fn keep_name(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
    std::fs::File::options()
        .read(true)
        .share_mode(1 | 2)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
#[test]
fn windows_reader_cannot_fail_a_finished_command_or_its_owners_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (_daemon, client) = start(&root);
    let asked = ask(
        &root,
        "powershell -NoProfile -NonInteractive -Command Set-Content active yes; \
        $end = [DateTime]::UtcNow.AddSeconds(30); \
        while (-not (Test-Path release) -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 20 }; \
        Write-Output ('fixture' + '-finished')",
    );
    wait_for("the command is running", || {
        assert!(!asked.is_finished());
        root.join("active").exists().then_some(())
    });
    let job = std::fs::read_dir(root.join("state/foreground-jobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "job"))
        .unwrap();
    let reader = keep_name(&job);
    std::fs::write(root.join("release"), "go").unwrap();
    let result = asked.join().unwrap();
    let ask_again = |session: &str, key: &str| {
        client.post_message(session, &json!({"message":"hello","inbound_key":key}))
    };
    let unrelated = ask_again("kitchen", "other");
    let same = ask_again("desk", "next");
    assert!(
        result.as_ref().is_ok_and(|r| r["text"]
            .as_str()
            .is_some_and(|text| text.contains("fixture-finished"))),
        "command: {result:?}, unrelated: {unrelated:?}, next: {same:?}"
    );
    assert!(
        result.unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event == "foreground_cleanup_deferred")
    );
    assert_eq!(unrelated.unwrap()["status"], "completed");
    assert_eq!(same.unwrap()["status"], "completed");
    assert!(job.exists() && job.with_extension("pending").exists());
    drop(reader);
    assert_eq!(ask_again("desk", "cleanup").unwrap()["status"], "completed");
    assert!(!job.exists() && !job.with_extension("pending").exists());
}

#[cfg(windows)]
#[test]
fn recovery_waits_for_actual_job_exit_even_after_the_original_owner_is_gone() {
    delayed_recovery(false);
}

#[cfg(windows)]
#[test]
fn losing_the_observer_keeps_a_command_in_doubt_across_restarts() {
    delayed_recovery(true);
}

#[cfg(windows)]
fn delayed_recovery(lose_observer: bool) {
    use ouro_arc::{ArcStore, InboundEvent, TurnStatus};
    use ouro_daemon::{Daemon as Runtime, SyntheticModel, TurnRequest};
    use std::io::Write;
    use windows_spawn::{Job, SpawnOptions};

    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open_bundle(&root).unwrap();
    let gates = root.join("state/foreground-jobs");
    std::fs::create_dir_all(&gates).unwrap();
    let path = gates.join("held.job");
    let mut file = std::fs::File::create_new(&path).unwrap();
    writeln!(file, "{}", json!({"session":"desk","invocation":"held"})).unwrap();

    // Keep one last handle until recovery has actually tried to claim the turn.
    let outer = Job::create().unwrap();
    let inner = Job::create().unwrap();
    inner.set_kill_on_close(true).unwrap();
    let mut shell = windows_spawn::Command::new("cmd");
    let mut child = shell.current_dir(&root).args(["/C",
        "powershell -NoProfile -NonInteractive -Command Set-Content running yes; Start-Sleep -Seconds 60; Set-Content late yes"
    ]).spawn_with(SpawnOptions::new().job(&outer).job(&inner)).unwrap();
    let mut observer = windows_spawn::Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg("--observe-foreground-exit")
        .arg_handle(&outer)
        .unwrap()
        .stdout(file)
        .spawn()
        .unwrap();
    wait_for("the command is in flight", || {
        root.join("running").exists().then_some(())
    });

    let mut req = TurnRequest::new("desk", "synthetic");
    req.inbound_key = Some("held".into());
    let mut payload = json!(req);
    payload["owner"] = json!({"boot":"previous","owner_pid":std::process::id()});
    store
        .record_inbound(
            &InboundEvent {
                transport: "cli",
                idempotency_key: "held",
                payload: &payload,
            },
            1,
        )
        .unwrap();
    store.begin_turn("held", 3, 1).unwrap();
    let daemon = Runtime::open(&root).unwrap();
    daemon.capture_test_telemetry();
    let attempt = || store.turn_attempt("held").unwrap().unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert_eq!(attempt().attempts, 1);
    assert!(child.try_wait().unwrap().is_none());
    assert!(observer.try_wait().unwrap().is_none());
    assert_eq!(
        daemon
            .run_turn(&TurnRequest::new("other", "unrelated"), &SyntheticModel)
            .unwrap()
            .status,
        "completed"
    );
    assert_eq!(attempt().status, TurnStatus::Running);
    if lose_observer {
        observer.kill().unwrap();
        observer.wait().unwrap();
        drop(inner);
        wait_for("the fixture command exits", || child.try_wait().unwrap());
        // The test has seen exit. Neither daemon has: an absent pid is not proof.
        for runtime in [daemon, Runtime::open(&root).unwrap()] {
            assert!(runtime.interrupted_turns().unwrap().is_empty());
            assert_eq!(
                runtime.status().unwrap()["waiting_for_foreground_exit"][0],
                "desk"
            );
            assert_eq!(attempt().attempts, 1);
        }
        return;
    }
    drop(inner);
    assert!(
        wait_for("the real observer confirms exit", || observer
            .try_wait()
            .unwrap())
        .success()
    );
    assert!(child.try_wait().unwrap().is_some());
    assert!(!root.join("late").exists());
    let reader = keep_name(&path);
    let recovered = daemon.interrupted_turns().unwrap();
    assert_eq!(recovered.len(), 1);
    assert!(daemon.status().unwrap()["waiting_for_foreground_exit"].is_null());
    assert_eq!(
        daemon
            .run_turn(&TurnRequest::new("kitchen", "unrelated"), &SyntheticModel)
            .unwrap()
            .status,
        "completed"
    );
    daemon.run_turn(&recovered[0], &SyntheticModel).unwrap();
    assert_eq!(attempt().attempts, 2);
    assert_eq!(attempt().status, TurnStatus::Completed);
    assert!(path.exists() && path.with_extension("pending").exists());
    assert!(
        daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "foreground_cleanup_deferred"
                && e.attrs["invocation"] == "held"
                && e.attrs["os_error"] == 32)
    );
    drop(reader);
    // A cleanup retry cannot remove something else now using the same name.
    let original = gates.join("original");
    std::fs::rename(&path, &original).unwrap();
    std::fs::write(&path, "replacement").unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
    assert!(path.with_extension("pending").exists());
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(original, &path).unwrap();
    assert!(daemon.interrupted_turns().unwrap().is_empty());
    assert!(!path.exists() && !path.with_extension("pending").exists());
    assert_eq!(attempt().attempts, 2);
}

/// Closing a terminal, or Ctrl-C in it, signals the process group of the command it runs.
#[cfg(unix)]
#[test]
fn a_daemon_started_in_the_background_outlives_its_terminal() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let ouro = |command: &str| {
        let mut ouro = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        ouro.args([command, "--bundle"]).arg(&root);
        ouro.env("HOME", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        ouro.spawn().unwrap()
    };
    let mut up = ouro("up");
    assert!(up.wait().unwrap().success());
    // Without `--`, some Linux versions of kill read only the first digit of a group.
    let hang_up = ["-s", "HUP", "--", &format!("-{}", up.id())];
    let hung_up = Command::new("kill").args(hang_up).output().unwrap();
    let still = read_descriptor(&root).map(|d| ControlClient::from_descriptor(&d).health());
    let down = ouro("down").wait().unwrap();
    assert!(
        !hung_up.status.success(),
        "the daemon is still in the terminal's group"
    );
    assert!(still.is_some_and(|health| health.is_ok()));
    assert!(down.success());
}

#[cfg(unix)]
fn command_apart(folder: &Path, root: &Path, command: &str) -> ouro_sandbox::Apart {
    use ouro_sandbox::{Apart, Asked, Capabilities, CommandSpec, HostOs, SandboxSpec};
    let asked = Asked {
        turn: "turn".into(),
        session: "desk".into(),
        call: "call".into(),
        spec: SandboxSpec::unsandboxed("owner"),
        command: CommandSpec::new("/bin/sh", &["-c", command], root),
        capabilities: Capabilities {
            os: HostOs::current(),
            native: None,
            containers: Vec::new(),
        },
        overflow_dir: None,
    };
    Apart::ask(folder, &asked).unwrap()
}

/// A version this one replaces, or is put back over, can start it for a command.
#[cfg(unix)]
#[test]
fn run_command_runs_what_its_folder_asks_for() {
    use ouro_sandbox::Stands;
    let dir = tempfile::tempdir().unwrap();
    let command = command_apart(&dir.path().join("command"), dir.path(), "echo made it");
    let run = |folder: &Path| {
        let mut ouro = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        ouro.arg("run-command").arg(folder).output().unwrap()
    };
    assert!(run(command.folder()).status.success());
    let Stands::Ended(Ok(out)) = command.stands() else {
        panic!("{:?}", command.stands())
    };
    assert_eq!(out.stdout, "made it\n");
    let none = run(&dir.path().join("none"));
    assert!(!none.status.success() && !none.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn down_ends_a_command_that_outlived_its_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let folder = root.join("state/commands/one");
    let command = command_apart(
        &folder,
        &root,
        "echo $$ > pid.tmp; mv pid.tmp pid; sleep 300",
    );
    let mut runs = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .arg("run-command")
        .arg(command.folder())
        .spawn()
        .unwrap();
    let pid = wait_for("the command runs", || {
        std::fs::read_to_string(root.join("pid")).ok()
    });
    let down = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["down", "--bundle"])
        .arg(&root)
        .env("HOME", dir.path())
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    assert!(down.status.success(), "{down:?}");
    assert!(runs.wait().unwrap().success());
    assert!(!signal("-0", pid.trim()) && !folder.exists());
}
