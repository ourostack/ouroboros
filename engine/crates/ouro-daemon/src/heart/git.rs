//! Git commands for the bundle that end in time and aren't steered by whoever started the daemon.

use std::fs::{File, TryLockError};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ouro_core::CancelToken;
use ouro_sandbox::{Launch, Limits, run_foreground};
use serde_json::Value;

/// Without a finished try for this long, the bundle's sync has stopped.
pub const SYNC_STALE_MS: u64 = 60 * 60 * 1000;

/// For an agent with no address anywhere.
pub fn made_up_address(agent: &str) -> String {
    format!("{agent}@ouro.local")
}

/// An address to commit under.
pub struct Address {
    pub email: String,
    /// There was none to be found, so this one is from the agent's name.
    pub made_up: bool,
}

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
    let launch = Launch::unsandboxed(command);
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

/// The address to commit under in the bundle's repository, which `git` runs in, or why git couldn't
/// say. A work remote may refuse one it doesn't know. With none set for the repository, one the
/// remote already took is right, from the commits `taken` names, if there are any: this agent's, or
/// else the last. Only a look that found none leads to the next: one that failed says nothing of
/// what is there.
pub fn address(
    git: impl Fn(&[&str]) -> Result<String, String>,
    agent: &str,
    taken: impl FnOnce() -> Result<String, String>,
) -> Result<Address, String> {
    let ask = |args: &[&str]| git(args).map(|said| said.trim().to_string());
    // With a default, git ends well when none is set, so an error is always a fault.
    let mut email = ask(&["config", "--local", "--default", "", "--get", "user.email"])?;
    if email.is_empty() {
        let taken = taken()?;
        let taken = taken.trim();
        let mine = format!("--author=^{agent} <");
        if !taken.is_empty() {
            email = ask(&["log", "-1", "--format=%ae", &mine, taken, "--"])?;
        }
        if !taken.is_empty() && email.is_empty() {
            email = ask(&["log", "-1", "--format=%ae", taken, "--"])?;
        }
    }
    let made_up = email.is_empty();
    if made_up {
        email = made_up_address(agent);
    }
    Ok(Address { email, made_up })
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
    command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<Vec<u8>, String> {
    run(command, stdin, limit, stop, None)
}

/// [`run_until`] for a command that starts others, as git does to reach a remote and to sign in
/// there: when it is ended, they end with it. `meanwhile` is told how long it has run, again and
/// again until it is over.
pub(crate) fn run_with_all_it_starts(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
    meanwhile: &dyn Fn(Duration),
) -> Result<String, String> {
    ouro_core::hooks::own_process_group(&mut command);
    run(command, stdin, limit, stop, Some(meanwhile))
        .map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// With `meanwhile`, the command leads a process group, which ends with it.
fn run(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
    meanwhile: Option<&dyn Fn(Duration)>,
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
    let status = wait_until(&mut child, &name, Instant::now(), limit, stop, meanwhile)?;
    if status.success() {
        return read_output(&mut out).map_err(io);
    }
    Err(failure(&name, status, &mut err))
}

/// Runs `command` as `bytes_until` does, and gives its stdout to `read` while it runs, so an
/// answer of any size never has to be held whole. `read` works on a thread of its own, and can be
/// at work still when this returns an error.
pub fn read_until(
    mut command: Command,
    stdin: &str,
    limit: Duration,
    stop: &AtomicBool,
    read: impl FnOnce(BufReader<ChildStdout>) -> io::Result<()> + Send + 'static,
) -> Result<(), String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let io = |e: io::Error| format!("{name}: {e}");
    ouro_core::exec::find_program(&mut command);
    // A file: a pipe would fill up while the command waits for its answers to be read.
    let mut asked = tempfile::tempfile().map_err(io)?;
    asked.write_all(stdin.as_bytes()).map_err(io)?;
    asked.rewind().map_err(io)?;
    let mut err = tempfile::tempfile().map_err(io)?;
    command
        .stdin(asked)
        .stdout(Stdio::piped())
        .stderr(err.try_clone().map_err(io)?);
    let started = Instant::now();
    let mut child = command.spawn().map_err(io)?;
    let (done, answer) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || done.send(read(BufReader::new(out))));
    }
    let status = wait_until(&mut child, &name, started, limit, stop, None)?;
    if !status.success() {
        return Err(failure(&name, status, &mut err));
    }
    answer
        .recv_timeout(limit.saturating_sub(started.elapsed()))
        .map_err(|_| format!("{name}: its answer couldn't be read"))?
        .map_err(io)
}

fn wait_until(
    child: &mut Child,
    name: &str,
    started: Instant,
    limit: Duration,
    stop: &AtomicBool,
    meanwhile: Option<&dyn Fn(Duration)>,
) -> Result<ExitStatus, String> {
    let io = |e: io::Error| format!("{name}: {e}");
    // Most git commands end within milliseconds, so the first looks come soon after each other.
    let mut pause = Duration::from_millis(1);
    loop {
        match child.try_wait().map_err(io)? {
            Some(status) => return Ok(status),
            None if started.elapsed() > limit || stop.load(Ordering::SeqCst) => {
                if meanwhile.is_some() {
                    ouro_core::hooks::ask_group_to_end(child.id());
                } else {
                    let _ = Command::new("kill").arg(child.id().to_string()).status();
                }
                let asked = Instant::now();
                while asked.elapsed() < Duration::from_secs(5)
                    && child.try_wait().map_err(io)?.is_none()
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if meanwhile.is_some() {
                    // What it started may go on after it.
                    ouro_core::hooks::kill_group(child.id());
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
                if let Some(meanwhile) = meanwhile {
                    meanwhile(started.elapsed());
                }
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
        }
    }
}

fn failure(name: &str, status: ExitStatus, err: &mut std::fs::File) -> String {
    let said = match read_output(err) {
        Ok(said) => said,
        Err(e) => return format!("{name}: {e}"),
    };
    let said = String::from_utf8_lossy(&said);
    let said = said.trim();
    format!(
        "{name}: {}",
        if said.is_empty() {
            status.to_string()
        } else {
            said.into()
        }
    )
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
fn only_a_look_that_found_no_address_leads_to_the_next() {
    use std::cell::RefCell;
    let answer = |says: [Result<&str, &str>; 3], taken: &str| {
        let asked = RefCell::new(0);
        let git = |_: &[&str]| {
            *asked.borrow_mut() += 1;
            let said = says[*asked.borrow() - 1];
            said.map(String::from).map_err(String::from)
        };
        let address = address(git, "twin", || Ok(taken.into()));
        (address.map(|a| a.email), asked.into_inner())
    };
    let (none, slow) = (Ok("\n"), Err("git: no answer in 20 s"));
    let (set, own, last) = (Ok("set@work\n"), Ok("own@work\n"), Ok("last@work\n"));
    let found = |email: &str, asked| (Ok(email.to_string()), asked);
    assert_eq!(answer([set, own, last], "main"), found("set@work", 1));
    assert_eq!(answer([none, own, last], "main"), found("own@work", 2));
    assert_eq!(answer([none, none, last], "main"), found("last@work", 3));
    let made_up = "twin@ouro.local";
    assert_eq!(answer([none, none, none], "main"), found(made_up, 3));
    assert_eq!(answer([none, own, last], ""), found(made_up, 1));

    let failed = |asked| (slow.map(String::from).map_err(String::from), asked);
    assert_eq!(answer([slow, own, last], "main"), failed(1));
    assert_eq!(answer([none, slow, last], "main"), failed(2));
    assert_eq!(answer([none, none, slow], "main"), failed(3));
    let unread = address(|_| Ok(String::new()), "twin", || Err("git: stopped".into()));
    assert_eq!(unread.err().as_deref(), Some("git: stopped"));
}

#[test]
fn unreadable_output_is_not_a_clean_history_check() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut output = std::fs::File::create(dir.path().join("write-only"))?;
    output.write_all(b"state/local\0")?;
    assert!(read_output(&mut output).is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_command_that_is_ended_takes_what_it_started_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let mut command = Command::new("sh");
    // The one it starts doesn't end when asked to.
    let child = "trap '' TERM; echo $$ > started.new; mv started.new started; \
                 while :; do sleep 1; done";
    command.current_dir(dir.path());
    command.args(["-c", "sh -c \"$0\" & wait", child]);
    let stop = AtomicBool::new(false);
    let ended = run_with_all_it_starts(command, None, Duration::from_secs(600), &stop, &|_| {
        stop.store(started.exists(), Ordering::SeqCst);
    });
    assert_eq!(ended, Err("sh: stopped".into()));
    let pid = std::fs::read_to_string(started).unwrap();
    crate::control_api::patience::until("the one it started ended", || {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
        state.is_empty() || state.starts_with('Z')
    });
}
