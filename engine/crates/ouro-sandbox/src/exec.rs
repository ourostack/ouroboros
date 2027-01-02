//! Running a prepared launch: output capture with caps, timeout, cancellation, and complete
//! process-tree termination.

use crate::procinfo;
use crate::spec::{BackendKind, CommandSpec, ContainerRuntime, Limits, SYSTEM_PATH, SandboxError};
use crate::stop::Foreground;
use crate::timeout;
use ouro_core::{Alive, CancelToken};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    #[cfg(windows)]
    pub(crate) windows_shell_source: Option<String>,
}

impl Launch {
    /// An owner's command with no confinement, keeping its arguments and environment intact.
    pub fn unsandboxed(command: Command) -> Self {
        Self {
            command,
            backend: BackendKind::Unsandboxed,
            container: None,
            #[cfg(windows)]
            windows_shell_source: None,
        }
    }
}

/// The code a shell gives: 128 plus the signal for a command a signal ended.
pub fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(128 + signal);
    }
    status.code()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// The streams that said more than `max_capture_bytes`, so their ends were not kept.
    pub cut_streams: Vec<String>,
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
    #[cfg(not(windows))]
    let mut command = Command::new(&cmd.program);
    #[cfg(not(windows))]
    command.args(&cmd.args);
    #[cfg(windows)]
    let mut command = crate::windows::unconfined_command(cmd);
    // With the folders of tools it may lack: a `ffmpeg` this computer has is one the agent can run.
    let path = std::env::var_os("PATH")
        .map_or_else(|| SYSTEM_PATH.into(), |_| ouro_core::exec::tool_path());
    command
        .env("PATH", timeout::on_path(path))
        .current_dir(&cmd.cwd)
        .envs(cmd.env.iter().map(|(k, v)| (k, v)));
    Launch {
        command,
        backend: BackendKind::Unsandboxed,
        container: None,
        #[cfg(windows)]
        windows_shell_source: cmd.windows_shell_source.clone(),
    }
}

/// What `stream` said up to `cap` bytes, and whether it said more. Reads until it closes, or until
/// `ended` is set and what was written by then is read. macOS can't make a pipe that new processes
/// never inherit, so an unrelated one started at that moment can hold it open for as long as it
/// lives.
fn capture(
    #[cfg(unix)] mut stream: impl Read + std::os::fd::AsRawFd + Send + 'static,
    #[cfg(not(unix))] mut stream: impl Read + Send + 'static,
    cap: usize,
    turn: CancelToken,
    ended: Arc<AtomicBool>,
) -> JoinHandle<(Vec<u8>, bool)> {
    #[cfg(not(unix))]
    drop(ended);
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut cut = false;
        let mut buf = [0u8; 8192];
        #[cfg(unix)]
        let mut left = None;
        loop {
            #[cfg(unix)]
            let read = read_until_ended(&mut stream, &mut buf, &ended, &mut left);
            #[cfg(not(unix))]
            let read = stream.read(&mut buf);
            match read {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    turn.beat();
                    // Keep draining past the cap so the child never blocks on a full pipe.
                    let room = cap.saturating_sub(kept.len());
                    kept.extend_from_slice(&buf[..n.min(room)]);
                    cut |= n > room;
                }
            }
        }
        if cut {
            kept.truncate(ouro_core::console::before_cut(&kept).len());
        }
        (kept, cut)
    })
}

/// Reads from `stream`, or answers 0 once `ended` is set and all written by then was read. `left`
/// is how much of that there still is.
#[cfg(unix)]
fn read_until_ended(
    stream: &mut (impl Read + std::os::fd::AsRawFd),
    buf: &mut [u8],
    ended: &AtomicBool,
    left: &mut Option<usize>,
) -> std::io::Result<usize> {
    let fd = stream.as_raw_fd();
    loop {
        if left.is_none() && ended.load(Ordering::SeqCst) {
            let mut waiting: libc::c_int = 0;
            // SAFETY: `stream` keeps `fd` open, and FIONREAD writes one int.
            #[allow(unsafe_code)]
            if unsafe { libc::ioctl(fd, libc::FIONREAD as _, &raw mut waiting) } == -1 {
                return Err(std::io::Error::last_os_error());
            }
            *left = Some(usize::try_from(waiting).unwrap_or(0));
        }
        if let Some(left) = left {
            let room = buf.len().min(*left);
            // No other thread reads it, so this much is there and the read can't wait.
            let n = stream.read(&mut buf[..room])?;
            *left -= n;
            return Ok(n);
        }
        let mut look = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // Woken at once by output or its end. 20 ms is only how soon it sees `ended`, an estimate
        // from slugger-mini-ouroboros-3590 on 2026-12-29: short beside any command.
        // SAFETY: `look` is one valid pollfd that outlives the call.
        #[allow(unsafe_code)]
        if unsafe { libc::poll(&raw mut look, 1, 20) } > 0 {
            return stream.read(buf);
        }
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

/// How long a container runtime gets to answer.
// 10s: agent slugger-mini 2026-12-30, ouroboros#4820, an answer takes about a second, and a
// runtime that is stuck must not hold up the daemon's start; guess
pub(crate) const RUNTIME_WAIT: Duration = Duration::from_secs(10);

/// Unlike best-effort cleanup, a job stop needs to know whether anything was signalled.
pub fn try_kill_tree(pid: u32, container: Option<&ContainerHandle>) -> std::io::Result<bool> {
    let stopped = procinfo::try_kill_group(pid)?;
    if let Some(c) = container {
        try_remove_container(c)?;
        return Ok(true);
    }
    Ok(stopped)
}

pub fn remove_container(c: &ContainerHandle) {
    remove_container_by(c, Instant::now() + RUNTIME_WAIT);
}

pub(crate) fn container_removal(c: &ContainerHandle) -> Command {
    let mut command = Command::new(c.runtime.binary());
    command
        .args(["rm", "-f", &c.name])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn try_remove_container(c: &ContainerHandle) -> std::io::Result<()> {
    let status = container_removal(c).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "container removal returned {status}"
        )))
    }
}

/// Runs `verb` on the container, such as `pause`.
pub(crate) fn on_container(c: &ContainerHandle, verb: &str) -> std::io::Result<()> {
    let status = Command::new(c.runtime.binary())
        .args([verb, &c.name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    match status.success() {
        true => Ok(()),
        false => Err(std::io::Error::other(format!(
            "container {verb} returned {status}"
        ))),
    }
}

pub(crate) fn remove_container_by(c: &ContainerHandle, deadline: Instant) {
    let mut remove = Command::new(c.runtime.binary());
    remove
        .args(["rm", "-f", &c.name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(child) = remove.spawn() {
        ended_by(child, deadline);
    }
}

/// How `child` ended, or `None` when it hadn't by `deadline`, and is killed. One stuck in the system
/// may not end even then, so another thread waits for that.
fn ended_by(mut child: Child, deadline: Instant) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    let _ = child.kill();
    std::thread::spawn(move || child.wait());
    None
}

/// Whether the container still runs, or `None` when its runtime can't say: it isn't installed, it
/// isn't up, or it doesn't answer in time.
pub fn container_running(c: &ContainerHandle) -> Option<bool> {
    container_running_by(c, Instant::now() + RUNTIME_WAIT)
}

pub(crate) fn container_running_by(c: &ContainerHandle, deadline: Instant) -> Option<bool> {
    let mut list = Command::new(c.runtime.binary());
    list.args(["ps", "--format", "{{.Names}}"]);
    listed(&mut list, &c.name, deadline)
}

fn listed(list: &mut Command, name: &str, deadline: Instant) -> Option<bool> {
    let mut child = list
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tell, told) = std::sync::mpsc::channel();
    // Read on its own thread, so neither a long list nor a stuck runtime can block this one.
    std::thread::spawn(move || {
        let mut names = String::new();
        let read = out.read_to_string(&mut names);
        let _ = tell.send(read.map(|_| names));
    });
    let names = told.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    let ended = ended_by(child, deadline)?;
    let names = names.ok()?.ok()?;
    ended.success().then(|| {
        names
            .lines()
            .flat_map(|l| l.split(','))
            .any(|n| n.trim() == name)
    })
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
    run_until(launch, fell_back, limits, cancel, overflow_dir, None)
}

pub(crate) fn run_until(
    launch: Launch,
    fell_back: bool,
    limits: &Limits,
    cancel: &CancelToken,
    overflow_dir: Option<&Path>,
    _deadline: Option<Instant>,
) -> Result<RunOutput, SandboxError> {
    let mut launch = launch;
    let Some(stops) = cancel.may_start_command() else {
        return Ok(RunOutput {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
            cancelled: true,
            backend: launch.backend.name(),
            fell_back,
            overflow_artifact: None,
            cut_streams: Vec::new(),
        });
    };
    #[cfg(not(windows))]
    launch
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let limit = Duration::from_millis(limits.timeout_ms);
    #[cfg(windows)]
    let deadline = {
        let end = Instant::now() + limit;
        _deadline.map_or(end, |until| until.min(end))
    };
    let (mut child, foreground) = Foreground::start(
        &mut launch,
        cancel,
        #[cfg(windows)]
        deadline,
    )?;
    cancel.acted();
    #[cfg(windows)]
    let mut foreground = foreground;
    let ended = Arc::new(AtomicBool::new(false));
    let cap = limits.max_capture_bytes;
    let out = child
        .stdout
        .take()
        .map(|s| capture(s, cap, cancel.clone(), Arc::clone(&ended)));
    let err = child
        .stderr
        .take()
        .map(|s| capture(s, cap, cancel.clone(), Arc::clone(&ended)));
    #[cfg(windows)]
    let limit = deadline.saturating_duration_since(Instant::now());
    let _within = cancel.within(limit, Alive::Command);
    #[cfg(not(windows))]
    let deadline = Instant::now() + limit;
    let (mut timed_out, mut cancelled) = (false, false);
    // Only the time it really stood still for doesn't count.
    let (mut still_since, mut stood_still) = (None::<Instant>, Duration::ZERO);
    let mut frozen = false;
    let (mut try_again, mut look_again) = (Instant::now(), Instant::now());
    // A second: slugger-mini-ouroboros-3854, 2026-12-31, an estimate, soon enough for whoever
    // waits and seldom enough for a container that can't be paused.
    let second = Duration::from_secs(1);
    loop {
        #[cfg(unix)]
        let ended = procinfo::exited(&mut child);
        #[cfg(not(unix))]
        let ended = child.try_wait().map(|status| status.is_some());
        if !matches!(ended, Ok(false)) {
            break;
        }
        let mut stopped = cancel.is_cancelled() || cancel.command_stops() != stops;
        let pause = cancel.is_paused();
        let now = Instant::now();
        if !stopped && pause != frozen && now >= try_again {
            if foreground.freeze(pause) {
                frozen = pause;
                stood_still += still_since.take().map_or(Duration::ZERO, |s| s.elapsed());
                still_since = pause.then(Instant::now);
            } else {
                try_again = now + second;
            }
        }
        if pause && now >= look_again {
            stopped |= cancel.must_stop();
            look_again = now + second;
        }
        if pause {
            cancel.beat();
        }
        if stopped {
            cancelled = true;
        } else if still_since.is_none() && Instant::now() >= deadline + stood_still {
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
    let stopped = foreground.end(interrupted, output_open, || {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(workers) = workers {
            return workers.finish();
        }
        Ok(())
    });
    if let Err(e) = stopped
        && (interrupted || output_open())
    {
        // It still runs, so waiting for it or its output could take as long as it likes.
        let pid = child.id();
        std::thread::spawn(move || child.wait());
        ended.store(true, Ordering::SeqCst);
        return Err(SandboxError::Cleanup(format!("process {pid}: {e}")));
    }
    // `timeout` runs its command in another group, and ends it a moment after it is ended itself.
    // 2 s: slugger-mini-ouroboros-3590, 2026-12-29, an estimate, far more than that takes.
    let by = Instant::now() + Duration::from_secs(2);
    #[cfg(unix)]
    let status = loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < by => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let pid = child.id();
                std::thread::spawn(move || child.wait());
                ended.store(true, Ordering::SeqCst);
                return Err(SandboxError::Cleanup(format!("process {pid} did not exit")));
            }
            status => break status.ok().flatten(),
        }
    };
    #[cfg(not(unix))]
    let status = child.wait().ok();
    #[cfg(windows)]
    foreground.finish()?;
    while interrupted && output_open() && Instant::now() < by {
        std::thread::sleep(Duration::from_millis(5));
    }
    // The command is over, so whoever still holds its output isn't part of it.
    ended.store(true, Ordering::SeqCst);
    let join =
        |h: Option<JoinHandle<(Vec<u8>, bool)>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
    let ((out_bytes, out_cut), (err_bytes, err_cut)) = (join(out), join(err));
    let cut_streams = [("stdout", out_cut), ("stderr", err_cut)]
        .into_iter()
        .filter(|(_, cut)| *cut)
        .map(|(name, _)| name.to_string())
        .collect();
    let out_full = ouro_core::console::read_lossy(&out_bytes);
    let err_full = ouro_core::console::read_lossy(&err_bytes);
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
        cut_streams,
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
    held: bool,
) -> Result<Detached, SandboxError> {
    if launch.backend == BackendKind::Windows {
        return Err(crate::windows::unavailable(
            "the AppContainer cannot outlive its job; run the command in the foreground",
        ));
    }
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
        .stdin(if held { Stdio::piped() } else { Stdio::null() })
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
    use ouro_core::Pause;

    #[cfg(unix)]
    #[test]
    fn a_container_is_gone_only_when_its_runtime_says_so() {
        let ask = |script: &str, wait| {
            let mut list = Command::new("/bin/sh");
            list.args(["-c", script]);
            let deadline = Instant::now() + Duration::from_millis(wait);
            listed(&mut list, "ouro-a", deadline)
        };
        assert_eq!(ask("printf 'ouro-ab\nouro-a\n'", 60_000), Some(true));
        assert_eq!(ask("echo ouro-ab", 60_000), Some(false));
        assert_eq!(ask("true", 60_000), Some(false));
        assert_eq!(ask("echo ouro-ab; exit 1", 60_000), None);
        let asked = Instant::now();
        assert_eq!(ask("exec sleep 60", 50), None);
        // It has given its whole answer, but never ends.
        assert_eq!(ask("echo ouro-a; exec sleep 60 >&-", 1_000), None);
        assert!(asked.elapsed() < Duration::from_secs(30));
        let mut missing = Command::new("/no/such/runtime");
        assert_eq!(listed(&mut missing, "ouro-a", Instant::now()), None);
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

    #[test]
    fn output_past_the_limit_is_named_and_keeps_only_whole_letters() {
        for (cap, kept, cut) in [(3, "aé", vec![]), (2, "a", vec!["stdout".to_string()])] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", r"printf 'a\303\251'"]);
            let launch = Launch {
                command,
                backend: BackendKind::Unsandboxed,
                container: None,
            };
            let limits = Limits {
                max_capture_bytes: cap,
                ..Limits::default()
            };
            let out = run(launch, false, &limits, &CancelToken::new(), None).unwrap();
            assert_eq!((out.stdout.as_str(), out.cut_streams), (kept, cut));
        }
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
            /bin/sh -c '
                trap "wait; echo cleaned; exit 0" TERM
                /usr/bin/perl -e "$1" | { read pid; echo $$ "$pid"; }
            ' sh '$|=1; print "$$\n"; sleep 8' &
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
    fn a_paused_command_carries_on_and_its_limit_leaves_out_the_pause() {
        let turn = CancelToken::new();
        let pause = Arc::new(Pause::default());
        turn.heed_pause(&pause);
        let cancel = turn.clone();
        let script = "for i in 1 2 3 4 5 6 7 8 9 10; do echo $i; sleep 0.2; done";
        let thread = std::thread::spawn(move || worker(script, &turn, 8_000));
        let deadline = Instant::now() + Duration::from_secs(5);
        while cancel.beats() < 2 && !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        pause.pause();
        std::thread::sleep(Duration::from_secs(9));
        assert!(!thread.is_finished(), "it ran on or was stopped");
        pause.carry_on();
        let out = thread.join().unwrap();
        assert!(!out.timed_out && !out.cancelled, "{out:?}");
        assert_eq!(out.stdout.lines().last(), Some("10"), "{out:?}");
    }

    #[test]
    fn a_paused_command_they_stop_cleans_up_and_leaves_nothing_frozen() {
        let turn = CancelToken::new();
        let cancel = turn.clone();
        // Its worker has a group of its own and goes on after it is told, so it must be killed.
        let script = r#"
            trap 'echo cleaned; exit 0' TERM
            /usr/bin/perl -e '$SIG{TERM} = sub { print "told\n" }; setpgrp(0, 0); $| = 1; print "$$\n"; sleep 1 for 1..30' &
            wait
        "#;
        let pause = Arc::new(Pause::default());
        turn.heed_pause(&pause);
        let thread = std::thread::spawn(move || worker(script, &turn, 10_000));
        let deadline = Instant::now() + Duration::from_secs(5);
        // The first beat starts the command; the next is the worker reporting readiness.
        while cancel.beats() < 2 && !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        pause.pause();
        std::thread::sleep(Duration::from_millis(500));
        pause.stop_commands();
        let stopped = Instant::now();
        let out = thread.join().unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(15), "{out:?}");
        assert!(out.cancelled, "{out:?}");
        let mut lines = out.stdout.lines();
        assert!(ends(lines.next().unwrap()), "{out:?}");
        let said: Vec<_> = lines.collect();
        assert!(
            said.contains(&"cleaned") && said.contains(&"told"),
            "{out:?}"
        );
    }

    #[test]
    fn a_command_they_stop_before_it_starts_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let script = format!("touch '{}'", marker.display());
        for paused in [false, true] {
            let turn = CancelToken::new();
            let pause = Arc::new(Pause::default());
            turn.heed_pause(&pause);
            if paused {
                pause.pause();
            } else {
                pause.stop_commands();
            }
            let out = std::thread::scope(|scope| {
                let command = scope.spawn(|| worker(&script, &turn, 10_000));
                if paused {
                    std::thread::sleep(Duration::from_millis(500));
                    pause.stop_commands();
                    pause.carry_on();
                }
                command.join().unwrap()
            });
            assert!(out.cancelled, "{out:?}");
            assert!(!marker.exists(), "paused: {paused}");
        }
    }

    #[test]
    fn a_paused_command_ends_when_the_daemon_stops() {
        let turn = CancelToken::new();
        let stopping = Arc::new(AtomicBool::new(false));
        let stops = Arc::clone(&stopping);
        let pause = Arc::new(Pause::new(move || stops.load(Ordering::SeqCst)));
        turn.heed_pause(&pause);
        let cancel = turn.clone();
        let thread = std::thread::spawn(move || worker("sleep 30", &turn, 40_000));
        let deadline = Instant::now() + Duration::from_secs(5);
        while cancel.beats() < 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        pause.pause();
        std::thread::sleep(Duration::from_millis(1_500));
        let early = thread.is_finished();
        stopping.store(true, Ordering::SeqCst);
        let told = Instant::now();
        let out = thread.join().unwrap();
        assert!(!early, "{out:?}");
        assert!(out.cancelled, "{out:?}");
        assert!(told.elapsed() < Duration::from_secs(15), "{out:?}");
    }

    #[test]
    fn a_launcher_can_exit_first_without_stranding_its_worker_or_losing_its_status() {
        // A shell's background child can inherit its TERM trap before exec: signalling in that
        // window leaves `sleep` running and the handler stuck in `wait`. Let the sleeper report
        // its own readiness after exec instead of taking the parent's fork as readiness.
        let script = r#"
            ( /bin/sh -c '
                trap "wait; echo cleaned >&2; exit 0" TERM
                /usr/bin/perl -e "$1" | { read pid; echo $$; }
            ' sh '$|=1; print "$$\n"; sleep 8' & ) | { read pid; echo "$pid"; }
            exit 3
        "#;
        let out = worker(script, &CancelToken::new(), 10_000);
        assert_eq!(out.exit_code, Some(3), "{out:?}");
        assert!(out.stderr.lines().any(|l| l == "cleaned"), "{out:?}");
        assert!(ends(&out.stdout), "{out:?}");
    }

    /// The process that leaves the command's session stands in for one macOS let inherit its
    /// output: both hold it open, and stopping the command misses both.
    #[test]
    fn a_finished_commands_output_waits_for_no_other_process() {
        let script = "use POSIX; $|=1; print 'x' x 300000; if (!fork) { POSIX::setsid(); \
                      print STDERR $$; sleep 60; exit } sleep 1; print 'last'; exit 3";
        let mut command = Command::new("/usr/bin/perl");
        command.args(["-e", script]);
        let launch = Launch {
            command,
            backend: BackendKind::Unsandboxed,
            container: None,
        };
        let start = Instant::now();
        let limits = Limits {
            max_output_chars: 400_000,
            ..Limits::default()
        };
        let out = run(launch, false, &limits, &CancelToken::new(), None).unwrap();
        let took = start.elapsed();
        let left = out.stderr.parse().unwrap();
        assert!(crate::is_alive(left), "nothing held the output open");
        procinfo::kill_group(left);
        assert!(took < Duration::from_secs(30), "{took:?}");
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.stdout.len(), 300_004);
        assert!(out.stdout.ends_with("last"));
    }

    /// Runs until its limit outside the sandbox, which would refuse `top`.
    fn interrupted(script: &str) -> RunOutput {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let launch = Launch {
            command,
            backend: BackendKind::Unsandboxed,
            container: None,
        };
        let limits = Limits {
            timeout_ms: 2_000,
            ..Limits::default()
        };
        run(launch, false, &limits, &CancelToken::new(), None).unwrap()
    }

    /// A shell that is told to stop can run something else first, in a group of its own.
    #[test]
    fn what_a_command_starts_while_it_is_being_stopped_is_stopped_too() {
        for script in [
            // The shell's own cleanup.
            r#"later='setpgrp(0, 0) or die $!; $|=1; print "$$ "; sleep 30'
               trap '/usr/bin/perl -e "$later"' TERM
               echo $$; /bin/sleep 20; /bin/sleep 20"#,
            // The cleanup of a worker that had already left the group.
            r#"/usr/bin/perl -e 'setpgrp(0, 0) or die $!; $|=1; print "$$ ";
               $SIG{TERM} = sub { if (!fork) { print "$$ "; sleep 30; exit } wait };
               sleep 20' ; :"#,
        ] {
            let out = interrupted(script);
            assert!(out.timed_out, "{out:?}");
            let pids: Vec<_> = out.stdout.split_whitespace().collect();
            assert_eq!(pids.len(), 2, "its cleanup never started: {out:?}");
            for pid in pids {
                assert!(ends(pid), "{pid} survived: {out:?}");
            }
        }
    }

    /// `top` runs as root for everybody, and macOS tells others less about such a process.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_command_running_as_another_user_does_not_hide_the_others() {
        let out = interrupted(
            r#"/usr/bin/top -l 0 -s 5 >/dev/null 2>&1 & echo $!
               /usr/bin/perl -e 'setpgrp(0, 0) or die $!; $|=1; print "$$\n"; sleep 30' &
               /usr/bin/top -l 0 -s 5 >/dev/null 2>&1 & echo $!
               wait"#,
        );
        assert!(out.timed_out, "{out:?}");
        let pids: Vec<_> = out.stdout.split_whitespace().collect();
        assert_eq!(pids.len(), 3, "{out:?}");
        for pid in pids {
            assert!(ends(pid), "{pid} survived: {out:?}");
        }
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
