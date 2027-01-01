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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    #[cfg(windows)]
    pub(crate) windows_shell_source: Option<String>,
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
    /// The streams that said more than `max_capture_bytes`, so their ends were not kept.
    pub cut_streams: Vec<&'static str>,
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
    let _ = try_kill_tree(pid, container);
}

fn stop_tree(
    pid: u32,
    _same: impl FnOnce(&crate::ProcInfo) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        ouro_core::process_tree::Workers::stop_if(pid, || {
            procinfo::inspect(pid)?
                .as_ref()
                .map_or(Ok(false), _same)
        })
        .finish_tree()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    procinfo::try_kill_group(pid)
}

/// Unlike best-effort cleanup, a job stop needs to know whether anything was signalled.
pub fn try_kill_tree(pid: u32, container: Option<&ContainerHandle>) -> std::io::Result<bool> {
    try_kill_tree_if(pid, container, |_| true)
}

/// A saved job or foreground note must still name the root after its handle has been opened.
pub fn try_kill_tree_if(
    pid: u32,
    container: Option<&ContainerHandle>,
    same: impl FnOnce(&crate::ProcInfo) -> bool,
) -> std::io::Result<bool> {
    try_kill_tree_checked(pid, container, |info| Ok(same(info)))
}

/// Checks saved identity after opening the root, preserving inspection failures.
pub fn try_kill_tree_checked(
    pid: u32,
    container: Option<&ContainerHandle>,
    same: impl FnOnce(&crate::ProcInfo) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let stopped = stop_tree(pid, same);
    if let Some(c) = container {
        let removed = try_remove_container(c);
        return stopped.and(removed).map(|_| true);
    }
    stopped
}

pub(crate) fn remove_container(c: &ContainerHandle) {
    let _ = try_remove_container(c);
}

fn try_remove_container(c: &ContainerHandle) -> std::io::Result<()> {
    let status = Command::new(c.runtime.binary())
        .args(["rm", "-f", &c.name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "container removal returned {status}"
        )))
    }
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
    loop {
        #[cfg(unix)]
        let ended = procinfo::exited(&mut child);
        #[cfg(not(unix))]
        #[cfg(not(windows))]
        let ended = ouro_core::hooks::peek_child(&mut child).map(|status| status.is_some());
        #[cfg(windows)]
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
        .then(|| ouro_core::process_tree::Workers::stop(child.id()));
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
        .filter_map(|(name, cut)| cut.then_some(name))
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
        for (cap, kept, cut) in [(3, "aé", vec![]), (2, "a", vec!["stdout"])] {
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
