//! Running a prepared launch: output capture with caps, timeout, cancellation, and complete
//! process-tree termination.

use crate::procinfo;
use crate::spec::{BackendKind, ContainerRuntime, Limits, SandboxError};
use crate::stop::Foreground;
use ouro_core::CancelToken;
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerHandle {
    pub runtime: ContainerRuntime,
    pub name: String,
}

/// A command a backend has wrapped; nothing has run yet.
pub struct Launch {
    pub command: Command,
    pub backend: BackendKind,
    pub container: Option<ContainerHandle>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub backend: String,
    pub fell_back: bool,
    /// Full captured output when it exceeded the inline cap.
    pub overflow_artifact: Option<PathBuf>,
}

pub struct Detached {
    pub pid: u32,
    pub pgid: u32,
    pub backend: BackendKind,
    pub fell_back: bool,
    pub child: Child,
    pub container: Option<ContainerHandle>,
}

fn capture(
    mut stream: impl Read + Send + 'static,
    cap: usize,
    turn: CancelToken,
) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    turn.beat();
                    // Keep draining past the cap so the child never blocks on a full pipe.
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
        kept
    })
}

fn clip(text: &str, max_chars: usize) -> (String, bool) {
    match text.char_indices().nth(max_chars) {
        Some((i, _)) => (text[..i].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Terminates the whole process tree (and the named container, when there is one).
pub fn kill_tree(pid: u32, container: Option<&ContainerHandle>) {
    procinfo::kill_group(pid);
    if let Some(c) = container {
        remove_container(c);
    }
}

pub(crate) fn remove_container(c: &ContainerHandle) {
    let _ = Command::new(c.runtime.binary())
        .args(["rm", "-f", &c.name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub(crate) fn start(
    mut launch: Launch,
) -> Result<(Child, Option<ContainerHandle>, BackendKind), SandboxError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        launch.command.process_group(0);
    }
    let child = launch
        .command
        .spawn()
        .map_err(|e| SandboxError::Spawn(e.to_string()))?;
    Ok((child, launch.container, launch.backend))
}

pub fn run(
    launch: Launch,
    fell_back: bool,
    limits: &Limits,
    cancel: &CancelToken,
    overflow_dir: Option<&Path>,
) -> Result<RunOutput, SandboxError> {
    let mut launch = launch;
    launch
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let ((mut child, container, backend), foreground) = Foreground::start(
        || start(launch),
        |(child, container, _)| (child.id(), container.clone()),
    )?;
    let pid = child.id();
    let out = child
        .stdout
        .take()
        .map(|s| capture(s, limits.max_capture_bytes, cancel.clone()));
    let err = child
        .stderr
        .take()
        .map(|s| capture(s, limits.max_capture_bytes, cancel.clone()));
    let limit = Duration::from_millis(limits.timeout_ms);
    let _within = cancel.within(limit);
    let deadline = Instant::now() + limit;
    let (mut timed_out, mut cancelled) = (false, false);
    let finished = loop {
        match procinfo::exited(&mut child) {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
        if cancel.is_cancelled() {
            cancelled = true;
        } else if Instant::now() >= deadline {
            timed_out = true;
        }
        if cancelled || timed_out {
            break Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let cleanup = finished.and_then(|()| {
        stop_command(pid, container.as_ref(), cancelled || timed_out, || {
            [&out, &err]
                .iter()
                .any(|reader| reader.as_ref().is_some_and(|h| !h.is_finished()))
        })
    });
    drop(foreground);
    if let Err(e) = cleanup {
        // A refusal is not a successful stop. Don't block the turn on the child's pipes.
        std::thread::spawn(move || child.wait());
        return Err(SandboxError::Cleanup(format!("{pid}: {e}")));
    }
    let status = child
        .wait()
        .map_err(|e| SandboxError::Cleanup(format!("{pid}: {e}")))?;
    let join = |h: Option<JoinHandle<Vec<u8>>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
    let (out_bytes, err_bytes) = (join(out), join(err));
    let out_full = String::from_utf8_lossy(&out_bytes).into_owned();
    let err_full = String::from_utf8_lossy(&err_bytes).into_owned();
    let (stdout, stdout_truncated) = clip(&out_full, limits.max_output_chars);
    let (stderr, stderr_truncated) = clip(&err_full, limits.max_output_chars);
    let overflow_artifact = match overflow_dir {
        Some(dir) if stdout_truncated || stderr_truncated => {
            write_overflow(dir, &out_full, &err_full)
        }
        _ => None,
    };
    Ok(RunOutput {
        exit_code: status.code(),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        timed_out,
        cancelled,
        backend: backend.name(),
        fell_back,
        overflow_artifact,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn stop_command(
    pid: u32,
    container: Option<&ContainerHandle>,
    _: bool,
    _: impl Fn() -> bool,
) -> std::io::Result<()> {
    kill_tree(pid, container);
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn stop_command(
    pid: u32,
    container: Option<&ContainerHandle>,
    interrupted: bool,
    pipes_open: impl Fn() -> bool,
) -> std::io::Result<()> {
    if container.is_some() {
        kill_tree(pid, container);
        return Ok(());
    }
    if interrupted || pipes_open() {
        procinfo::signal_group(pid, libc::SIGTERM)?;
        // Copilot, 2026-12-22: match the MCP server's exit grace for short cleanup
        // handlers without turning cancellation into another long wait (estimate).
        let deadline = Instant::now() + Duration::from_millis(250);
        while (interrupted || pipes_open()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // The unreaped leader still owns the group id even if it exited before its workers.
    procinfo::signal_group(pid, libc::SIGKILL)
}

fn write_overflow(dir: &Path, out: &str, err: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("run-{stamp}-{}.log", std::process::id()));
    let body = format!("--- stdout ---\n{out}\n--- stderr ---\n{err}\n");
    std::fs::write(&path, body).ok()?;
    Some(path)
}

/// Starts the command with output going to `log` and returns without waiting. The process
/// is its own group leader so it survives the caller and can be killed as a tree.
pub fn spawn_detached(
    launch: Launch,
    fell_back: bool,
    log: &Path,
) -> Result<Detached, SandboxError> {
    let mut launch = launch;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| SandboxError::Spawn(format!("cannot open log {}: {e}", log.display())))?;
    let again = file
        .try_clone()
        .map_err(|e| SandboxError::Spawn(e.to_string()))?;
    launch
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(again));
    let (child, container, backend) = start(launch)?;
    let pid = child.id();
    Ok(Detached {
        pid,
        pgid: pid,
        backend,
        fell_back,
        child,
        container,
    })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn worker(script: &str, turn: &CancelToken, timeout_ms: u64) -> RunOutput {
        #[cfg(target_os = "macos")]
        let launch = crate::seatbelt::prepare(
            &crate::SandboxSpec::locked_down("worker"),
            &crate::CommandSpec::new("/bin/sh", &["-c", script], "/usr"),
        )
        .unwrap();
        // Exercise the supervisor even on Linux CI hosts without Landlock.
        #[cfg(target_os = "linux")]
        let launch = {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            Launch {
                command,
                backend: BackendKind::Landlock,
                container: None,
            }
        };
        let limits = Limits {
            timeout_ms,
            ..Limits::default()
        };
        run(launch, false, &limits, turn, None).unwrap()
    }

    #[test]
    fn cancelling_a_session_lets_its_worker_clean_up_and_leaves_a_sibling_alone() {
        // This unrelated child of the test runner exits on EOF, even if the test fails.
        let mut sibling = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let turn = CancelToken::new();
        let cancel = turn.clone();
        let script = r#"
            trap 'wait; exit 0' TERM
            /bin/sh -c 'trap "wait; echo cleaned; exit 0" TERM; sleep 8 & echo $$ $!; wait' &
            wait
        "#;
        let thread = std::thread::spawn(move || worker(script, &turn, 10_000));
        let deadline = Instant::now() + Duration::from_secs(5);
        // The first beat starts the command; the next is the worker reporting readiness.
        while cancel.beats() < 2 && !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.cancel();
        let out = thread.join().unwrap();
        assert!(sibling.try_wait().unwrap().is_none());
        assert!(sibling.wait().unwrap().success());
        assert!(out.cancelled, "{out:?}");
        let mut lines = out.stdout.lines();
        for pid in lines.next().unwrap().split_whitespace() {
            assert!(
                !crate::is_alive(pid.parse().unwrap()),
                "{pid} survived: {out:?}"
            );
        }
        assert_eq!(lines.next(), Some("cleaned"), "{out:?}");
    }

    #[test]
    fn a_launcher_can_exit_first_without_stranding_its_worker_or_losing_its_status() {
        let script = r#"
            ( /bin/sh -c 'trap "wait; echo cleaned >&2; exit 0" TERM; sleep 8 & echo $$; wait' & ) |
                { read pid; echo "$pid"; }
            exit 3
        "#;
        let out = worker(script, &CancelToken::new(), 10_000);
        assert_eq!(out.exit_code, Some(3), "{out:?}");
        assert!(out.stderr.lines().any(|l| l == "cleaned"), "{out:?}");
        assert!(!crate::is_alive(out.stdout.trim().parse().unwrap()));
    }

    #[test]
    fn timeout_still_stops_a_worker_that_ignores_term() {
        let start = Instant::now();
        let out = worker(
            "trap '' TERM; echo $$; exec sleep 8",
            &CancelToken::new(),
            500,
        );
        assert!(out.timed_out, "{out:?}");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!crate::is_alive(out.stdout.trim().parse().unwrap()));
    }
}
