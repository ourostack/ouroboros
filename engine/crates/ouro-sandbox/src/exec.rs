//! Running a prepared launch: output capture with caps, timeout, cancellation, and complete
//! process-tree termination.

use crate::procinfo;
use crate::spec::{BackendKind, CommandSpec, ContainerRuntime, Limits, SYSTEM_PATH, SandboxError};
use crate::stop::Foreground;
use crate::timeout;
use ouro_core::{Alive, CancelToken};
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod descendants;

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

/// The code a shell gives: 128 plus the signal for a command a signal ended.
pub fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(128 + signal);
    }
    status.code()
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

/// `cmd` with no confinement, in the daemon's own environment.
pub(crate) fn unsandboxed(cmd: &CommandSpec) -> Launch {
    let mut command = Command::new(&cmd.program);
    // With the folders of tools it may lack: a `ffmpeg` this computer has is one the agent can run.
    let path = std::env::var_os("PATH")
        .map_or_else(|| SYSTEM_PATH.into(), |_| ouro_core::exec::tool_path());
    command
        .env("PATH", timeout::on_path(path))
        .args(&cmd.args)
        .current_dir(&cmd.cwd)
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Launch {
        command,
        backend: BackendKind::Unsandboxed,
        container: None,
    }
}

#[derive(Clone)]
struct Capture {
    cap: usize,
    turn: CancelToken,
    #[cfg(unix)]
    until: Arc<OnceLock<Instant>>,
}

impl Capture {
    fn start(
        &self,
        #[cfg(unix)] mut stream: impl Read + std::os::fd::AsRawFd + Send + 'static,
        #[cfg(not(unix))] mut stream: impl Read + Send + 'static,
    ) -> JoinHandle<std::io::Result<Vec<u8>>> {
        let capture = self.clone();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                #[cfg(unix)]
                if !capture.ready(stream.as_raw_fd())? {
                    continue;
                }
                match stream.read(&mut buf) {
                    Ok(0) => return Ok(kept),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                    Ok(n) => {
                        capture.turn.beat();
                        // Keep draining past the cap so the child never blocks on a full pipe.
                        let room = capture.cap.saturating_sub(kept.len());
                        kept.extend_from_slice(&buf[..n.min(room)]);
                    }
                }
            }
        })
    }

    /// Only this reader owns the pipe. A writer that escaped cleanup must not keep it blocked.
    #[cfg(unix)]
    fn ready(&self, fd: std::os::fd::RawFd) -> std::io::Result<bool> {
        if self.until.get().is_some_and(|end| Instant::now() >= *end) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "a worker still held the command's output open after cleanup",
            ));
        }
        let mut pipe = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pipe` is one live pollfd and the stream owns its descriptor for the call.
        #[allow(unsafe_code)]
        let n = unsafe { libc::poll(&mut pipe, 1, crate::stop::GRACE.as_millis() as i32) };
        if n < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(n > 0)
    }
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

pub(crate) fn start(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn()
}

pub fn run(
    launch: Launch,
    fell_back: bool,
    limits: &Limits,
    cancel: &CancelToken,
    overflow_dir: Option<&Path>,
) -> Result<RunOutput, SandboxError> {
    let mut launch = launch;
    #[cfg(not(windows))]
    launch
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let limit = Duration::from_millis(limits.timeout_ms);
    #[cfg(windows)]
    let deadline = Instant::now() + limit;
    let (mut child, foreground) = Foreground::start(
        &mut launch,
        cancel,
        #[cfg(windows)]
        deadline,
    )?;
    #[cfg(windows)]
    let mut foreground = foreground;
    let capture = Capture {
        cap: limits.max_capture_bytes,
        turn: cancel.clone(),
        #[cfg(unix)]
        until: Arc::default(),
    };
    let out = child.stdout.take().map(|s| capture.start(s));
    let err = child.stderr.take().map(|s| capture.start(s));
    let _within = cancel.within(limit, Alive::Command);
    #[cfg(not(windows))]
    let deadline = Instant::now() + limit;
    let (mut timed_out, mut cancelled) = (false, false);
    loop {
        #[cfg(unix)]
        let ended = procinfo::exited(&mut child);
        #[cfg(not(unix))]
        let ended = child.try_wait().map(|status| status.is_some());
        if !matches!(ended, Ok(false)) {
            break;
        }
        if cancel.is_cancelled() {
            cancelled = true;
        } else if Instant::now() >= deadline {
            timed_out = true;
        }
        if cancelled || timed_out {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The tool call is over: nothing it started may keep running.
    let interrupted = cancelled || timed_out;
    let output_open = || [&out, &err].into_iter().flatten().any(|r| !r.is_finished());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let workers = (interrupted && !matches!(launch.backend, BackendKind::Container { .. }))
        .then(|| descendants::Workers::stop(child.id()));
    let ended = foreground.end(interrupted, output_open);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let ended = workers
        .map_or(Ok(()), descendants::Workers::finish)
        .and(ended);
    #[cfg(unix)]
    let until = *capture
        .until
        .get_or_init(|| Instant::now() + crate::stop::GRACE);
    if let Err(e) = ended
        && (interrupted || output_open())
    {
        // It still runs, so waiting for it or its output could take as long as it likes.
        let pid = child.id();
        std::thread::spawn(move || child.wait());
        return Err(SandboxError::Cleanup(format!("process {pid}: {e}")));
    }
    #[cfg(unix)]
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
            other => {
                let pid = child.id();
                std::thread::spawn(move || child.wait());
                return Err(SandboxError::Cleanup(format!(
                    "process {pid} did not exit: {other:?}"
                )));
            }
        }
    };
    #[cfg(not(unix))]
    let status = child.wait().ok();
    #[cfg(windows)]
    foreground.finish()?;
    let join = |h: Option<JoinHandle<std::io::Result<Vec<u8>>>>| {
        h.map_or(Ok(Vec::new()), |reader| {
            reader
                .join()
                .map_err(|_| SandboxError::Cleanup("output reader panicked".into()))?
                .map_err(|e| SandboxError::Cleanup(e.to_string()))
        })
    };
    let (out_bytes, err_bytes) = (join(out)?, join(err)?);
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
        exit_code: status.and_then(exit_code),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        timed_out,
        cancelled,
        backend: launch.backend.name(),
        fell_back,
        overflow_artifact,
    })
}

fn write_overflow(dir: &Path, out: &str, err: &str) -> Option<PathBuf> {
    ouro_core::private_files::create_dir(dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!("run-{stamp}-{}.log", std::process::id()));
    let body = format!("--- stdout ---\n{out}\n--- stderr ---\n{err}\n");
    ouro_core::private_files::write(&path, body).ok()?;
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
    let child = start(&mut launch.command).map_err(|e| SandboxError::Spawn(e.to_string()))?;
    let pid = child.id();
    Ok(Detached {
        pid,
        pgid: pid,
        backend: launch.backend,
        fell_back,
        child,
        container: launch.container,
    })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_pipe_held_open_after_cleanup_cannot_strand_a_reader() {
        let capture = Capture {
            cap: 12,
            turn: CancelToken::new(),
            until: Arc::default(),
        };
        let (reader, writer) = std::io::pipe().unwrap();
        let thread = capture.start(reader);
        capture
            .until
            .set(Instant::now() + crate::stop::GRACE)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(writer);
        assert_eq!(
            thread.join().unwrap().unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
    }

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

    /// Whether `pid` ends soon: its output closes a moment before it is gone.
    fn ends(pid: &str) -> bool {
        let pid = pid.trim().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::is_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !crate::is_alive(pid)
    }

    /// A command can join another group of its session, which stopping its own group misses.
    #[test]
    fn a_command_that_moved_to_another_group_is_still_stopped() {
        // SAFETY: `getpgrp` takes nothing and returns a plain integer.
        #[allow(unsafe_code)]
        let group = unsafe { libc::getpgrp() };
        let script = format!("$|=1; setpgrp(0, {group}) or die $!; print $$; sleep 20");
        let mut command = Command::new("/usr/bin/perl");
        command.args(["-e", &script]);
        let launch = Launch {
            command,
            backend: BackendKind::Unsandboxed,
            container: None,
        };
        let limits = Limits {
            timeout_ms: 2_000,
            ..Limits::default()
        };
        let start = Instant::now();
        let out = run(launch, false, &limits, &CancelToken::new(), None).unwrap();
        assert!(out.timed_out, "{out:?}");
        assert!(start.elapsed() < Duration::from_secs(15), "{out:?}");
        assert!(ends(&out.stdout), "{out:?}");
    }

    #[test]
    fn cancelling_a_session_lets_its_worker_clean_up_and_leaves_a_sibling_alone() {
        // This unrelated child of the test runner exits on a line, or on EOF if the test fails.
        let mut sibling = Command::new("/usr/bin/head")
            .arg("-n1")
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
        // Closing its input may not end it: on macOS another test's process can hold the pipe open.
        std::io::Write::write_all(&mut sibling.stdin.take().unwrap(), b"\n").unwrap();
        assert!(sibling.wait().unwrap().success());
        assert!(out.cancelled, "{out:?}");
        let mut lines = out.stdout.lines();
        for pid in lines.next().unwrap().split_whitespace() {
            assert!(ends(pid), "{pid} survived: {out:?}");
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
        assert!(ends(&out.stdout), "{out:?}");
    }

    #[test]
    fn timeout_still_stops_a_worker_that_ignores_term() {
        let start = Instant::now();
        let out = worker(
            "trap '' TERM; echo $$; exec sleep 8",
            &CancelToken::new(),
            2_000,
        );
        assert!(out.timed_out, "{out:?}");
        assert!(start.elapsed() < Duration::from_secs(7));
        assert!(ends(&out.stdout), "{out:?}");
    }
}
