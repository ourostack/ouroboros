//! Git commands for the bundle that end in time and aren't steered by whoever started the daemon.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

/// What a command that ended said.
pub struct Said {
    pub ok: bool,
    pub out: String,
    /// What went wrong, by its stderr or else its exit status, after its name.
    pub problem: String,
}

/// Runs `command` as [`run`] does and returns its stdout, or what went wrong.
pub fn run_until(
    command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<String, String> {
    let said = run(command, stdin, limit, stop)?;
    if said.ok {
        Ok(said.out)
    } else {
        Err(said.problem)
    }
}

/// Runs `command` for at most `limit` and returns what it said. It ends early once `stop` is
/// set, and is asked to end before it is killed, so git can take its locks away.
pub fn run(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<Said, String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let io = |e: std::io::Error| format!("{name}: {e}");
    let (mut out, mut err) = (
        tempfile::tempfile().map_err(io)?,
        tempfile::tempfile().map_err(io)?,
    );
    // From a file, so a command that never reads it can't hold this up.
    let given = match stdin {
        Some(text) => {
            let mut file = tempfile::tempfile().map_err(io)?;
            file.write_all(text.as_bytes()).map_err(io)?;
            file.seek(SeekFrom::Start(0)).map_err(io)?;
            Stdio::from(file)
        }
        None => Stdio::null(),
    };
    command
        .stdin(given)
        .stdout(out.try_clone().map_err(io)?)
        .stderr(err.try_clone().map_err(io)?);
    let mut child = command.spawn().map_err(io)?;
    let started = Instant::now();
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
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let read = |file: &mut std::fs::File| {
        let mut bytes = Vec::new();
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let said = read(&mut err);
    let said = said.trim();
    let problem = if said.is_empty() {
        format!("{name}: {status}")
    } else {
        format!("{name}: {said}")
    };
    Ok(Said {
        ok: status.success(),
        out: read(&mut out),
        problem,
    })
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
