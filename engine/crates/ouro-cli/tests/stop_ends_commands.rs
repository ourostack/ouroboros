//! A daemon that stops takes the foreground commands of its turns with it, so the turn that goes
//! on in the next daemon never repeats what one left behind is still doing.

use ouro_daemon::{ControlClient, read_descriptor};
use serde_json::json;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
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
        $null = $leaf.Handle, $shell.Handle; \
        Set-Content watching ready; \
        try {{ \
        if (-not $shell.WaitForExit(60000) -or -not $leaf.WaitForExit(60000)) {{ throw 'fixture still running' }}; \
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
    daemon.0.kill().unwrap();
    daemon.0.wait().unwrap();
    let (_next, _) = start(&root);
    let store = ArcStore::open_bundle(&root).unwrap();
    wait_for("the new daemon resumes the interrupted turn", || {
        (store.turn_attempt("k").unwrap()?.attempts == 2).then_some(())
    });
    // Let a surviving command finish, so even a failing run waits for both processes.
    std::fs::write(root.join("release"), "now").unwrap();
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
    wait_for("the new daemon finishes the interrupted turn", || {
        let turn = store.turn_attempt("k").unwrap().unwrap();
        (turn.status == TurnStatus::Completed && turn.attempts == 2).then_some(())
    });
}
