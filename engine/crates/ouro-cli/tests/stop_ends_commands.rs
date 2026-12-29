//! A daemon that stops takes the foreground commands of its turns with it, so the turn that goes
//! on in the next daemon never repeats what one left behind is still doing.

use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let give_up = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < give_up, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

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
        old.0.kill().unwrap();
        let status = old.0.wait().unwrap();
        assert!(!status.success());
        assert_eq!(read_descriptor(&root).unwrap().pid, pid);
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
        assert!(read_descriptor(&root).is_none(), "no replacement during sync");
        drop(release);
        let exit = wait_for("original exits after sync", || old.0.try_wait().unwrap());
        assert!(exit.success());
        assert!(root.join("state/left").exists());
        let exit = refusal.unwrap_or_else(|pid| {
            finish(&root, &mut contender);
            panic!("daemon {pid} answered while {} was still syncing", old.0.id());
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
        assert!(ControlClient::from_descriptor(&replacement).health().is_ok());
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

fn start(root: &Path) -> (Daemon, ControlClient) {
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["up", "--foreground", "--bundle"])
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = wait_for("the daemon answers", || {
        let desc = read_descriptor(root).filter(|d| d.pid == daemon.0.id())?;
        let client = ControlClient::from_descriptor(&desc);
        client.health().is_ok().then_some(client)
    });
    (daemon, client)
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
    let call = json!({"command": command, "cwd": root});
    let message =
        json!({"message": format!("/tool shell {call}"), "inbound_key": "k", "trust": "family"});
    std::thread::spawn({
        let desc = read_descriptor(root).unwrap();
        move || ControlClient::from_descriptor(&desc).post_message("desk", &message)
    })
}

/// Stops a daemon with `stop` while a turn's command runs. Answers the signal that ended it.
#[cfg(unix)]
fn stopped_by(stop: impl FnOnce(&str, &ControlClient)) -> Option<i32> {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (mut daemon, client) = start(&root);
    let asked = ask(
        &root,
        "echo $$ > pid.tmp; mv pid.tmp pid; sleep 30; touch x",
    );
    let pid = wait_for("the command runs", || {
        assert!(!asked.is_finished(), "the turn ended without running it");
        std::fs::read_to_string(root.join("pid")).ok()
    });
    let pid = pid.trim();
    assert!(signal("-0", pid));

    stop(&daemon.0.id().to_string(), &client);
    let ended = daemon.0.wait().unwrap();
    // Nothing a process does can end its commands when it is killed, so the next daemon does.
    let _next = (ended.signal() == Some(9)).then(|| {
        assert!(signal("-0", pid), "it outlived its daemon");
        start(&root).0
    });
    wait_for("the command is gone", || (!signal("-0", pid)).then_some(()));
    assert!(!root.join("x").exists());
    assert!(asked.join().unwrap().is_err(), "no result is reported");
    ended.signal()
}

#[cfg(unix)]
#[test]
fn a_daemon_told_to_stop_leaves_no_command_running() {
    // It ends by the signal it was sent, so launchd sees what it did before.
    let ended = stopped_by(|daemon, _| assert!(signal("-TERM", daemon)));
    assert_eq!(ended, Some(15));
    let ended = stopped_by(|_, client| drop(client.shutdown().unwrap()));
    assert_eq!(ended, None);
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

#[cfg(unix)]
#[test]
fn the_daemon_after_one_that_was_killed_ends_the_command_it_left() {
    let ended = stopped_by(|daemon, _| assert!(signal("-KILL", daemon)));
    assert_eq!(ended, Some(9));
}

#[cfg(windows)]
#[test]
fn killing_a_daemon_ends_its_foreground_shell_and_child_before_resume() {
    use ouro_arc::{ArcStore, TurnStatus};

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
    wait_for("the new daemon resumes the interrupted turn", || {
        (store.turn_attempt("k").unwrap()?.attempts == 2).then_some(())
    });
    // Let a surviving command finish, so even a failing run waits for both processes.
    std::fs::write(root.join("release"), "now").unwrap();
    wait_for("attempt 2 completes while both handles remain open", || {
        let turn = store.turn_attempt("k").unwrap().unwrap();
        (turn.status == TurnStatus::Completed && turn.attempts == 2).then_some(())
    });
    std::fs::write(root.join("replayed"), "now").unwrap();
    assert!(asked.join().unwrap().is_err());
    let [shell, child]: [u64; 2] = wait_for("the background job sees both exits", || {
        let text = std::fs::read_to_string(root.join("result")).ok()?;
        text.ends_with('\n')
            .then(|| serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}")))
    });
    let resumed = store
        .recent_turns(0, 2)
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
