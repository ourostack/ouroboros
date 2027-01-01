//! Bounded, disposable commands only. The owner is a separate test process, never a live daemon.

use ouro_sandbox::{CommandSpec, Sandbox, SandboxSpec, inspect_process};
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for<T>(mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(value) = look() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "disposable fixture did not become ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[path = "../../../test-support/escaped_command.rs"]
mod escaped_command;

fn command(dir: &Path) -> CommandSpec {
    let script = escaped_command::command();
    CommandSpec::new("/bin/sh", &["-c", &script], dir)
}

struct Fixture {
    owner: Option<Child>,
    workers: Vec<(u32, u64)>,
}

impl Fixture {
    fn read(owner: Option<Child>, dir: &Path) -> Self {
        let mut fixture = Self {
            owner,
            workers: Vec::new(),
        };
        let pids: Vec<u32> = wait_for(|| {
            let text = std::fs::read_to_string(dir.join("workers")).ok()?;
            let pids: Vec<_> = text.split_whitespace().map(str::parse).collect();
            (pids.len() == 2).then(|| pids.into_iter().collect::<Result<_, _>>().ok())?
        });
        let workers = pids
            .into_iter()
            .map(|pid| (pid, inspect_process(pid).unwrap().unwrap().start_token))
            .collect();
        fixture.workers = workers;
        fixture
    }

    fn survivors(&self) -> Vec<u32> {
        self.workers
            .iter()
            .filter_map(|&(pid, start)| {
                inspect_process(pid)
                    .map_or(true, |found| {
                        found.is_some_and(|found| found.start_token == start)
                    })
                    .then_some(pid)
            })
            .collect()
    }

    fn prove_stopped(&self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.survivors().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let survivors = self.survivors();
        eprintln!(
            "test-owned workers={:?}; survivors={survivors:?}",
            self.workers
        );
        assert!(
            survivors.is_empty(),
            "escaped workers remained: {survivors:?}"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(owner) = &mut self.owner {
            let _ = owner.kill();
            if let Err(error) = owner.wait() {
                eprintln!("cleanup_pending: owned process {}: {error}", owner.id());
            }
        }
        // A failed proof waits for the fixture's 60-second expiry; it never reopens a PID to kill it.
        let deadline = Instant::now() + Duration::from_secs(65);
        while !self.survivors().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !self.survivors().is_empty() {
            eprintln!("cleanup_pending: {:?}", self.survivors());
        } else {
            eprintln!("fixture retired: no test-owned workers remain");
        }
    }
}

#[test]
fn escaped_workers_detached_stop() {
    let dir = tempfile::tempdir().unwrap();
    let mut detached = Sandbox::detect()
        .spawn_detached(
            &SandboxSpec::unsandboxed("fixture"),
            &command(dir.path()),
            &dir.path().join("out"),
        )
        .unwrap();
    let fixture = Fixture::read(None, dir.path());
    assert!(ouro_sandbox::try_kill_tree(detached.pid, None).unwrap());
    detached.child.wait().unwrap();
    fixture.prove_stopped();
}

#[test]
#[ignore = "owned subprocess of escaped_workers_shutdown and escaped_workers_left_behind"]
fn escaped_workers_owner() {
    let dir = std::env::current_dir().unwrap();
    ouro_sandbox::note_foreground(dir.join("notes"), serde_json::json!({"fixture": true}));
    let cmd = command(&dir);
    let call = std::thread::spawn(move || {
        Sandbox::detect().run(
            &SandboxSpec::unsandboxed("fixture").timeout_ms(60_000),
            &cmd,
            &ouro_core::CancelToken::new(),
            None,
        )
    });
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    drop(ouro_sandbox::stop_foreground());
    call.join().unwrap().unwrap();
}

fn owner(dir: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "escaped_workers::escaped_workers_owner",
            "--nocapture",
        ])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn escaped_workers_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::read(Some(owner(dir.path())), dir.path());
    fixture
        .owner
        .as_mut()
        .unwrap()
        .stdin
        .take()
        .unwrap()
        .write_all(b"stop\n")
        .unwrap();
    wait_for(|| fixture.owner.as_mut().unwrap().try_wait().unwrap());
    fixture.prove_stopped();
}

#[test]
fn escaped_workers_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let mut fixture = Fixture::read(Some(owner(dir.path())), dir.path());
    fixture.owner.as_mut().unwrap().kill().unwrap();
    fixture.owner.as_mut().unwrap().wait().unwrap();
    assert_eq!(
        ouro_sandbox::stop_left_behind(&dir.path().join("notes"), |_| true),
        1
    );
    fixture.prove_stopped();
}
#[cfg(target_os = "macos")]
#[test]
fn escaped_workers_saved_birth_refuses_same_second_replacement_and_legacy_note() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("12")
        .process_group(0)
        .spawn()
        .unwrap();
    let (seconds, micros) = ouro_sandbox::inspect_process_birth(child.id())
        .unwrap()
        .unwrap();
    let legacy = ouro_sandbox::inspect_process(child.id())
        .unwrap()
        .unwrap()
        .start_token;
    let path = dir.path().join("saved.json");
    // A prior generation in the same second has the same legacy hash, but another raw birth.
    let mut saved = serde_json::json!({
        "pid": child.id(), "start": legacy, "birth": [seconds, micros ^ 1], "owner": "fixture"
    });
    std::fs::write(&path, saved.to_string()).unwrap();
    let stopped = ouro_sandbox::stop_left_behind(dir.path(), |_| true);
    let untouched = child.try_wait().unwrap().is_none();
    let retained = path.exists();
    saved.as_object_mut().unwrap().remove("birth");
    std::fs::write(&path, saved.to_string()).unwrap();
    let legacy_stopped = ouro_sandbox::stop_left_behind(dir.path(), |_| true);
    let legacy_untouched = child.try_wait().unwrap().is_none();
    let legacy_retained = path.exists();
    let _ = child.kill();
    child.wait().unwrap();
    assert!(stopped == 0 && untouched && retained);
    assert!(legacy_stopped == 0 && legacy_untouched && legacy_retained);
}
