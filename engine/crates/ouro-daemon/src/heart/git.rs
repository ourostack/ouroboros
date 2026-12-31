//! Git commands for the bundle that end in time and aren't steered by whoever started the daemon.

use std::fs::{File, TryLockError};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ouro_core::CancelToken;
use ouro_sandbox::{BackendKind, Launch, Limits, run_foreground};
use serde_json::Value;

/// Without a finished try for this long, the bundle's sync has stopped.
pub const SYNC_STALE_MS: u64 = 60 * 60 * 1000;

/// Held while the bundle in `root` syncs or tidies.
pub fn sync_lock(root: &Path) -> PathBuf {
    root.join("state/bundle-sync.lock")
}

/// Whether the sync that wrote `last` is tidying the repository now. A dead one holds no lock.
pub fn tidying(root: &Path, last: &Value) -> bool {
    last["maintenance"] == true
        && File::options()
            .read(true)
            .write(true)
            .open(sync_lock(root))
            .is_ok_and(|lock| matches!(lock.try_lock(), Err(TryLockError::WouldBlock)))
}

/// When tidying counts as hung. It has its own limit, so that a slow one never fails a sync.
// 1 day: slugger-mini-ouroboros-4080 2026-12-30, #4791 saw one outlast 15 min on a busy Mac; guess, far past any seen
const TIDY_LIMIT_MS: u64 = 24 * 60 * 60 * 1000;

/// Tidies the repository when git finds it due, by git's own thresholds. The sync thread waits, so
/// neither another tidy nor the next sync overlaps it, and a stop ends all that git started.
pub fn tidy(root: &Path, stopped: &AtomicBool) -> Result<(), String> {
    // `gc` and not `maintenance`: git skips that without a word while `maintenance.lock` is there,
    // and one that was killed leaves it. `gc` sees that the process its own lock names is gone.
    let mut command = git_in(root);
    command.args(["-c", "gc.auto=6700", "-c", "gc.autoDetach=false"]);
    command.args(["gc", "--auto", "--quiet"]);
    ouro_core::exec::find_program(&mut command);
    let launch = Launch {
        command,
        backend: BackendKind::Unsandboxed,
        container: None,
    };
    let limits = Limits {
        timeout_ms: TIDY_LIMIT_MS,
        ..Limits::default()
    };
    let cancel = CancelToken::new();
    let ended = std::thread::scope(|scope| {
        let tidying = scope.spawn(|| run_foreground(launch, false, &limits, &cancel, None));
        while !tidying.is_finished() {
            if stopped.load(Ordering::SeqCst) {
                cancel.cancel();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        tidying.join()
    });
    Err(match ended {
        Ok(Ok(out)) if out.exit_code == Some(0) || out.cancelled => return Ok(()),
        Ok(Ok(out)) if out.timed_out => "it took longer than a day".to_string(),
        Ok(Ok(out)) => format!("exit {:?}: {}", out.exit_code, out.stderr.trim()),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "the step that runs it panicked".to_string(),
    })
}

/// The address to commit under in the bundle's repository, which `git` runs in. A work remote may
/// refuse one it doesn't know. With none set for the repository, one the remote already took is
/// right, from the commits `taken` names: this agent's, or else the last.
pub fn address(
    git: impl Fn(&[&str]) -> Result<String, String>,
    agent: &str,
    taken: &str,
) -> String {
    let mine = format!("--author=^{agent} <");
    let known: [&[&str]; 3] = [
        &["config", "--local", "--get", "user.email"],
        &["log", "-1", "--format=%ae", &mine, taken, "--"],
        &["log", "-1", "--format=%ae", taken, "--"],
    ];
    known
        .iter()
        .find_map(|args| git(args).ok().filter(|email| !email.trim().is_empty()))
        .map_or_else(|| format!("{agent}@ouro.local"), |e| e.trim().to_string())
}

/// Runs `command` for at most `limit` and returns its stdout, or what went wrong. It ends early
/// once `stop` is set, and is asked to end before it is killed, so git can take its locks away.
pub fn run_until(
    command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<String, String> {
    bytes_until(command, stdin, limit, stop).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// `run_until`, with stdout as it came. As a string, what isn't UTF-8 in it is replaced.
pub fn bytes_until(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let io = |e: std::io::Error| format!("{name}: {e}");
    ouro_core::exec::find_program(&mut command);
    let (mut out, mut err) = (
        tempfile::tempfile().map_err(io)?,
        tempfile::tempfile().map_err(io)?,
    );
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(out.try_clone().map_err(io)?)
        .stderr(err.try_clone().map_err(io)?);
    let mut child = command.spawn().map_err(io)?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(text.as_bytes());
    }
    let started = Instant::now();
    // Most git commands end within milliseconds, so the first looks come soon after each other.
    let mut pause = Duration::from_millis(1);
    let status = loop {
        match child.try_wait().map_err(io)? {
            Some(status) => break status,
            None if started.elapsed() > limit || stop.load(Ordering::SeqCst) => {
                let _ = Command::new("kill").arg(child.id().to_string()).status();
                let asked = Instant::now();
                while asked.elapsed() < Duration::from_secs(5)
                    && child.try_wait().map_err(io)?.is_none()
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(if stop.load(Ordering::SeqCst) {
                    format!("{name}: stopped")
                } else {
                    format!("{name}: no answer in {} s", limit.as_secs())
                });
            }
            None => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
        }
    };
    if status.success() {
        return read_output(&mut out).map_err(io);
    }
    let said = read_output(&mut err).map_err(io)?;
    let said = String::from_utf8_lossy(&said);
    let said = said.trim();
    Err(format!(
        "{name}: {}",
        if said.is_empty() {
            status.to_string()
        } else {
            said.into()
        }
    ))
}

fn read_output(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `git` in `root`, whatever repository the process that started this one was working in.
pub fn git_in(root: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(root);
    // The bundle's own hooks guard the agent's commits, not these. Tidying up can take minutes,
    // so only a step that has them asks for it.
    c.args(["-c", "core.hooksPath=/dev/null"]);
    c.args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
    // What `git rev-parse --local-env-vars` lists: they name another repository.
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_GRAFT_FILE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_REPLACE_REF_BASE",
        "GIT_SHALLOW_FILE",
        "GIT_WORK_TREE",
    ] {
        c.env_remove(name);
    }
    c.env("GIT_TERMINAL_PROMPT", "0");
    c
}

#[test]
fn unreadable_output_is_not_a_clean_history_check() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut output = std::fs::File::create(dir.path().join("write-only"))?;
    output.write_all(b"state/local\0")?;
    assert!(read_output(&mut output).is_err());
    Ok(())
}
