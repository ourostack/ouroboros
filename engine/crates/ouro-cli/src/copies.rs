//! What the agent's other machines have heard: the running daemon asks each one, every half
//! minute, for the conversations that changed there and joins them into its own
//! ([`ouro_daemon::heart::histories`]).
//!
//! The other machines are the entries in `~/.ouro-cli/fleet.json` with this agent's name and an
//! `ssh` host. How each one's last try went is in `state/histories.json`, which `ouro-v2 doctor`
//! reads.

use crate::ax::{OutcomeBuilder, Postcondition};
use crate::doctor_fleet::{Member, fleet_path, read_fleet, remote_command, ssh_args};
use crate::sync::run_until;
use crate::{EXIT_ERROR, ExecResult, TOOL_NAME, refused};
use ouro_daemon::Daemon;
use ouro_daemon::heart::histories;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const EVERY: Duration = Duration::from_secs(30);
/// The first round carries every conversation.
const LIMIT: Duration = Duration::from_secs(300);
/// A machine not heard for this long is said to be behind.
const BEHIND_MS: u64 = 10 * 60 * 1000;
const COMMAND: &str = "sessions give";

/// `ouro-v2 sessions give`: what the copy on another machine lacks. It reads that copy's digests
/// from stdin and answers with whole histories, unredacted: they go to the same agent.
pub(crate) fn give(daemon: &Daemon, stdin: &mut dyn Read) -> ExecResult {
    let mut have = String::new();
    let given = stdin
        .read_to_string(&mut have)
        .map_err(|e| e.to_string())
        .and_then(|_| match have.trim() {
            "" => Ok(HashMap::new()),
            have => serde_json::from_str(have).map_err(|e| format!("stdin: {e}")),
        })
        .and_then(|have| histories::give(daemon, &have));
    match given {
        Ok(given) => {
            let said = format!("{} differ from what that copy has", given.len());
            let mut out = OutcomeBuilder::done(COMMAND, &said);
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how: "read the saved histories; none was changed".into(),
            };
            out.data = Some(json!({"sessions": given}));
            ExecResult::Outcome {
                outcome: Box::new(out),
                text: format!("{said}; --json has them"),
            }
        }
        Err(problem) => refused(Box::new(OutcomeBuilder::failed(
            COMMAND,
            unreadable(problem),
        ))),
    }
}

fn unreadable(problem: String) -> crate::ax::AxErrorShape {
    crate::ax::AxErrorShape {
        code: "history_unreadable".into(),
        exit: EXIT_ERROR,
        thing: "saved histories".into(),
        problem,
        fix: Some(format!(
            "send a JSON object of session ids and digests, or nothing for every session: `{TOOL_NAME} {COMMAND} --json </dev/null`"
        )),
        actor: Some("agent-runnable".into()),
        valid: None,
        detail: None,
    }
}

/// The agent's other machines, or why the list can't be read. No list means no others.
fn others(home: &Path, agent: &str) -> Result<Vec<Member>, String> {
    let path = fleet_path(home);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut all = read_fleet(&path)?;
    all.retain(|m| m.agent == agent && m.ssh.is_some() && !m.v1);
    Ok(all)
}

/// Asks one machine for what it has and joins it in.
fn ask(daemon: &Daemon, from: &Member, stop: &AtomicBool) -> Result<(), String> {
    let host = from.ssh.as_deref().unwrap_or_default();
    let have = serde_json::to_string(&histories::have(daemon)?).map_err(|e| e.to_string())?;
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_args(host, remote_command(from, COMMAND, &[])));
    let said = run_until(ssh, Some(&have), LIMIT, stop)?;
    let mut said: Value = serde_json::from_str(said.trim())
        .map_err(|e| format!("answered with something else than its histories: {e}"))?;
    let given: Vec<ouro_arc::SharedHistory> =
        serde_json::from_value(said["data"]["sessions"].take()).map_err(|e| e.to_string())?;
    histories::take(daemon, &given)
}

fn record_path(root: &Path) -> PathBuf {
    root.join("state/histories.json")
}

fn last(root: &Path) -> Value {
    std::fs::read_to_string(record_path(root))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

fn round(daemon: &Daemon, others: &[Member], since: u64, stop: &AtomicBool) {
    let root = daemon.bundle().root();
    let before = last(root);
    let mut now = json!({});
    // All at once, so a machine that hangs holds up only itself.
    let problems: Vec<Option<String>> = thread::scope(|scope| {
        let asked: Vec<_> = others
            .iter()
            .map(|other| scope.spawn(move || ask(daemon, other, stop).err()))
            .collect();
        let died = |_| Some("the try ended in a panic".to_string());
        asked
            .into_iter()
            .map(|a| a.join().unwrap_or_else(died))
            .collect()
    });
    if stop.load(Ordering::SeqCst) {
        return;
    }
    for (other, problem) in others.iter().zip(problems) {
        let host = other.ssh.as_deref().unwrap_or_default();
        now[host] = match problem {
            None => json!({"heard_ms": daemon.clock().now_ms()}),
            Some(why) => json!({
                "heard_ms": before[host]["heard_ms"],
                "failing_since_ms": before[host]["failing_since_ms"].as_u64().unwrap_or(since),
                "problem": why,
            }),
        };
    }
    let pending = record_path(root).with_extension("json.new");
    if let Err(e) = std::fs::write(&pending, format!("{now:#}\n"))
        .and_then(|()| std::fs::rename(&pending, record_path(root)))
    {
        eprintln!("histories: could not record what happened: {e}");
    }
}

/// The asking, to stop it with.
pub(crate) struct Asking {
    stopped: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}

impl Asking {
    pub(crate) fn stop(self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.thread.thread().unpark();
        let _ = self.thread.join();
    }
}

pub(crate) fn start(daemon: &Arc<Daemon>, home: Option<PathBuf>) -> Asking {
    let stopped = Arc::new(AtomicBool::new(false));
    let (daemon, stop) = (Arc::clone(daemon), stopped.clone());
    let thread = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            // Read each time: a machine can be added while the daemon runs.
            let others = home
                .as_deref()
                .and_then(|h| others(h, &daemon.bundle().agent.name).ok())
                .unwrap_or_default();
            if !others.is_empty() {
                round(&daemon, &others, daemon.clock().now_ms(), &stop);
            }
            thread::park_timeout(EVERY);
        }
    });
    Asking { stopped, thread }
}

/// What `doctor` says of the agent's other machines; `None` when it has none.
pub(crate) fn report(root: &Path, agent: &str, home: Option<&Path>, now_ms: u64) -> Option<Value> {
    let others = match others(home?, agent) {
        Ok(others) => others,
        Err(why) => return Some(json!([{"ok": false, "problem": why}])),
    };
    let last = last(root);
    let said = others.iter().map(|m| {
        let host = m.ssh.as_deref().unwrap_or_default();
        let one = &last[host];
        let heard = one["heard_ms"].as_u64();
        let since = heard.or(one["failing_since_ms"].as_u64());
        let ok = since.is_some_and(|at| now_ms.saturating_sub(at) < BEHIND_MS);
        json!({"host": host, "ok": ok, "problem": one["problem"],
               "age_ms": heard.map(|at| now_ms.saturating_sub(at))})
    });
    let said: Vec<Value> = said.collect();
    (!said.is_empty()).then(|| json!(said))
}

/// The `histories` line: whether it works, what it says, and what to do about it.
pub(crate) fn says(one: &Value) -> (bool, String, Option<String>) {
    let ok = one["ok"] == json!(true);
    let Some(host) = one["host"].as_str() else {
        let why = one["problem"].as_str().unwrap_or_default();
        return (
            false,
            format!("can't tell if the agent runs on other machines: {why}"),
            Some("fix ~/.ouro-cli/fleet.json".into()),
        );
    };
    let heard = one["age_ms"].as_u64().map_or_else(
        || "never".to_string(),
        |age| format!("{} ago", ouro_daemon::nerves::sense_checks::age(age)),
    );
    let mut says = format!("conversations last taken from the copy on {host}: {heard}");
    if let Some(why) = one["problem"].as_str() {
        says.push_str(&format!("; the last try failed: {why}"));
    }
    let fix = (!ok).then(|| {
        format!(
            "check the daemon here is up and on this build, that `ssh {host}` works without a prompt, and that `{TOOL_NAME}` there has `{COMMAND}`"
        )
    });
    (ok, says, fix)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn doctor_says_when_a_copy_was_last_heard_and_goes_red_when_that_is_long_ago() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("a.ouro");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let report = |now| report(&root, "a", Some(home.path()), now);
        assert_eq!(report(0), None);
        std::fs::create_dir_all(home.path().join(".ouro-cli")).unwrap();
        std::fs::write(
            fleet_path(home.path()),
            r#"{"agents": [{"agent": "a"}, {"agent": "a", "ssh": "box"}, {"agent": "b", "ssh": "other"}]}"#,
        )
        .unwrap();
        let said = |now| says(&report(now).unwrap()[0]);
        assert!(!said(0).0);
        std::fs::write(record_path(&root), r#"{"box": {"heard_ms": 1000}}"#).unwrap();
        let (ok, line, fix) = said(21_000);
        assert!(ok && fix.is_none(), "{line}");
        assert!(line.contains("the copy on box: 20 s ago"), "{line}");
        std::fs::write(
            record_path(&root),
            r#"{"box": {"heard_ms": 1000, "problem": "ssh: no route"}}"#,
        )
        .unwrap();
        let (ok, line, fix) = said(1000 + BEHIND_MS);
        assert!(!ok && fix.is_some(), "{line}");
        assert!(line.contains("no route"), "{line}");
    }
}
