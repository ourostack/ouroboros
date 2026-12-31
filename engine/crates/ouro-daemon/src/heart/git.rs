//! Git commands for the bundle that end in time and aren't steered by whoever started the daemon.

use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Without a finished try for this long, the bundle's sync has stopped.
pub const SYNC_STALE_MS: u64 = 60 * 60 * 1000;

/// How long one failed bundle sync that may pass isn't called a failure. Chosen with #5235 on
/// 2026-12-30 by the agent that built it, as a guess: the next try starts after 3 minutes, and a
/// busy Mac took up to 7 more over one.
const SYNC_NEXT_TRY_MS: u64 = 10 * 60 * 1000;

/// Whether bundle sync's record `last` is of one failed try that the next may put right, while
/// that next one is still due or running.
pub fn sync_trying_again(last: &serde_json::Value, now_ms: u64) -> bool {
    last["trying_again"] == true
        && last["at_ms"]
            .as_u64()
            .is_some_and(|at| now_ms.saturating_sub(at) <= SYNC_NEXT_TRY_MS)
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

/// What git said, without the sign-in an address in it can hold.
pub fn safe_problem(why: &str) -> String {
    let mut said = String::new();
    let mut rest = why;
    while let Some((before, address)) = rest.split_once("://") {
        said.push_str(before);
        said.push_str("://");
        // Up to the end of the address, not of its host: a sign-in can hold a `/`.
        let ends = |c: char| c.is_whitespace() || "'\"".contains(c);
        let end = address.find(ends).unwrap_or(address.len());
        let from = address[..end].rfind('@').map_or(0, |at| at + 1);
        said.push_str(&address[from..end]);
        rest = &address[end..];
    }
    said.push_str(rest);
    ouro_core::redact::SecretRedactor::new().redact(&said)
}

/// The most of a reason that is kept, from its start and from its end. #4626, 2026-12-28, the agent
/// that built it: room for a refusal with its details, such as GitHub's rule violations at about
/// 300, and for one that follows a long banner, while a hook that prints pages can't flood doctor's
/// line. A rough choice; raise it if a reason ends too soon.
const REASON_START: usize = 500;
const REASON_END: usize = 200;

/// What went wrong in git's own words, from all it said: on one line, without a sign-in from the
/// address or the commit's name, which differs at each try.
pub fn reason(said: &str) -> String {
    let said = said.strip_prefix("git: ").unwrap_or(said);
    let mut lines = said.lines().map(str::trim).filter(|l| {
        // GitLab frames its reason in bare and ruled-off `remote:` lines.
        let words = l.strip_prefix("remote:").unwrap_or(l);
        // Git says this first when nobody can be asked, and then what it couldn't sign in to.
        words.contains(char::is_alphanumeric) && !l.contains("read askpass response")
    });
    // ` ! [remote rejected] <commit> -> <ref> (<why>)`
    let refused = lines.clone().find_map(|l| {
        let (kind, rest) = l.strip_prefix("! ")?.split_once(']')?;
        Some((kind, &rest[rest.find(" (")?..]))
    });
    let remote: Vec<_> = lines
        .clone()
        .filter_map(|l| Some(l.strip_prefix("remote:")?.trim()))
        .collect();
    // SSH can put warnings and a banner before what went wrong.
    let fault = lines.clone().find(|l| {
        if l.starts_with("remote:") {
            return false;
        }
        ["ERROR:", "error:", "fatal:", "ssh:"]
            .iter()
            .any(|start| l.starts_with(start))
            || l.contains("Permission denied")
            || l.contains("verification failed")
    });
    let said = if !remote.is_empty() {
        // What the remote says can be no more than a welcome.
        let git = refused.map_or_else(
            || fault.map_or_else(String::new, |l| format!(" {l}")),
            |(_, why)| why.into(),
        );
        format!("remote: {}{git}", remote.join(" "))
    } else if let Some((kind, why)) = refused {
        format!("{kind}]{why}")
    } else {
        let line = fault.or_else(|| lines.next());
        line.unwrap_or("git gave no reason").to_string()
    };
    let said = safe_problem(&said).replace(char::is_control, " ");
    let said = said.trim().trim_end_matches('.');
    let chars: Vec<char> = said.chars().collect();
    if chars.len() <= REASON_START + REASON_END {
        return said.to_string();
    }
    let part = |chars: &[char]| chars.iter().collect::<String>();
    let end = &chars[chars.len() - REASON_END..];
    format!("{} … {}", part(&chars[..REASON_START]), part(end))
}

/// Runs `command` for at most `limit` and returns its stdout, or what went wrong. It ends early
/// once `stop` is set, and is asked to end before it is killed, so git can take its locks away.
pub fn run_until(
    mut command: Command,
    stdin: Option<&str>,
    limit: Duration,
    stop: &AtomicBool,
) -> Result<String, String> {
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
                ask_to_end(child.id());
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

fn read_output(file: &mut std::fs::File) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Asks a process and all it started to end. Git doesn't take the `ssh` or `git-remote-https` it
/// started along, and one whose remote never answers would stay for good.
#[cfg(unix)]
fn ask_to_end(pid: u32) {
    let listed = Command::new("ps").args(["-axo", "pid=,ppid="]).output();
    let listed = listed.map_or_else(
        |_| String::new(),
        |o| String::from_utf8_lossy(&o.stdout).into_owned(),
    );
    let _ = Command::new("kill")
        .args(tree(pid, &listed))
        .stderr(Stdio::null())
        .status();
}

/// Windows has no signal that asks, so there it is killed.
#[cfg(windows)]
fn ask_to_end(pid: u32) {
    ouro_sandbox::kill_tree(pid, None);
}

/// `pid` and all below it, from `ps`'s lines of a process and its parent.
#[cfg(unix)]
fn tree(pid: u32, listed: &str) -> Vec<String> {
    let mut found = vec![pid.to_string()];
    let mut next = 0;
    while let Some(parent) = found.get(next).cloned() {
        for line in listed.lines() {
            let mut ids = line.split_whitespace();
            if let (Some(id), Some(of)) = (ids.next(), ids.next())
                && of == parent
                && !found.iter().any(|f| f == id)
            {
                found.push(id.into());
            }
        }
        next += 1;
    }
    found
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_command_out_of_time_takes_what_it_started_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let noted = dir.path().join("pid");
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 600 & echo $! > \"$0\"; wait"])
            .arg(&noted);
        let ending = AtomicBool::new(false);
        let said = std::thread::scope(|s| {
            let run = s.spawn(|| run_until(c, None, Duration::from_secs(60), &ending));
            while std::fs::read_to_string(&noted).map_or(true, |t| !t.ends_with('\n')) {
                std::thread::sleep(Duration::from_millis(10));
            }
            ending.store(true, Ordering::SeqCst);
            run.join().unwrap()
        });
        assert_eq!(said, Err("sh: stopped".into()));
        let pid = std::fs::read_to_string(&noted).unwrap();
        let gone = || {
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .unwrap()
                .stdout;
            // A container's first process may never collect it.
            state.is_empty() || state.trim_ascii().starts_with(b"Z")
        };
        let asked = Instant::now();
        while !gone() {
            assert!(asked.elapsed() < Duration::from_secs(30), "still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_tree_is_a_process_and_all_below_it() {
        let listed = "1 0\n 7 1\n 9 8\n 8 7\n 70 1\n";
        assert_eq!(tree(7, listed), ["7", "8", "9"]);
    }
}

#[cfg(test)]
mod reasons {
    use super::*;

    #[test]
    fn the_reason_is_the_fault_without_the_sign_in() {
        let said = "git: Warning: Permanently added 'host' to the list of known hosts.\nWelcome\nfatal: unable to access 'https://me:s3cr@t@host.invalid/b.git/': The requested URL returned error: 403";
        assert_eq!(
            reason(said),
            "fatal: unable to access 'https://host.invalid/b.git/': The requested URL returned error: 403"
        );
        assert_eq!(reason("git: no answer in 8 s"), "no answer in 8 s");
        let said = "error: unable to read askpass response from 'false'\nfatal: could not read Username for 'https://host.invalid': terminal prompts disabled";
        assert_eq!(
            reason(said),
            "fatal: could not read Username for 'https://host.invalid': terminal prompts disabled"
        );
        let said = "remote: \nremote: =====\nremote: ERROR: You may not push.\nfatal: unable to access 'https://host.invalid/b.git/'";
        assert_eq!(
            reason(said),
            "remote: ERROR: You may not push. fatal: unable to access 'https://host.invalid/b.git/'"
        );
        let said = "fatal: unable to access 'https://me:s3/cr3t@host.invalid/b.git/': no";
        assert_eq!(
            reason(said),
            "fatal: unable to access 'https://host.invalid/b.git/': no"
        );
        // A hook's lines are one message, and the refusal without the note's own commit.
        let said = "git: remote: error: Rule violations found.\nremote: \nremote: - Cannot create ref.\nTo host:b.git\n ! [remote rejected] 0a1b -> refs/ouro/copies/m (pre-receive hook declined)\nerror: failed to push some refs to 'host:b.git'";
        assert_eq!(
            reason(said),
            "remote: error: Rule violations found. - Cannot create ref. (pre-receive hook declined)"
        );
        // Only that line says why.
        let said = "To host:b.git\n ! [remote rejected] 0a1b -> refs/ouro/copies/m (deny updating a hidden ref)\nerror: failed to push some refs to 'host:b.git'";
        assert_eq!(
            reason(said),
            "[remote rejected] (deny updating a hidden ref)"
        );
        let long = format!("remote: {}", "é".repeat(2 * REASON_START));
        assert_eq!(reason(&long).chars().count(), REASON_START + REASON_END + 3);
        let banner = "Be kind. ".repeat(REASON_START);
        let long = format!(
            "remote: {banner}\nremote: Notes are not allowed.\n ! [remote rejected] 0a1b -> r (pre-receive hook declined)"
        );
        assert!(
            reason(&long).ends_with("Notes are not allowed. (pre-receive hook declined)"),
            "{}",
            reason(&long)
        );
        let help = "Ask us. ".repeat(100);
        let long = format!("remote: {} Not allowed.\nremote: {help}", "a".repeat(300));
        assert!(reason(&long).contains("Not allowed."));
        assert_eq!(
            reason(
                "remote: Permission denied for bob\nfatal: Could not read from remote repository."
            ),
            "remote: Permission denied for bob fatal: Could not read from remote repository"
        );
        assert_eq!(
            reason("remote: Welcome.\nfatal: the remote end hung up unexpectedly"),
            "remote: Welcome. fatal: the remote end hung up unexpectedly"
        );
        assert_eq!(
            reason("remote: \u{1b}[31mno\u{1b}[0m"),
            "remote:  [31mno [0m"
        );
    }
}
