//! What the agent's other machines have heard: the running daemon asks each one, every half
//! minute, for the conversations that changed there and joins them into its own
//! ([`ouro_daemon::heart::histories`]).
//!
//! The other machines are the entries in `~/.ouro-cli/fleet.json` with this agent's name and an
//! `ssh` host. How each one's last try went is in `state/histories.json`, which `ouro-v2 doctor`
//! reads.

use crate::ax::{OutcomeBuilder, Postcondition};
use crate::doctor_fleet::{Member, fleet_path, read_fleet, remote_command, ssh_args};
use crate::{EXIT_ERROR, ExecResult, TOOL_NAME, refused};
use ouro_daemon::Daemon;
use ouro_daemon::heart::{git, histories};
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
        .map_err(|e| {
            let fix = format!(
                "send a JSON object of session ids and digests, or nothing for every session: `{TOOL_NAME} {COMMAND} --json </dev/null`"
            );
            (e, fix)
        })
        .and_then(|have| {
            let fix = format!("run `{TOOL_NAME} doctor` on this machine and repair what it names");
            histories::give(daemon, &have).map_err(|e| (e, fix))
        });
    match given {
        Ok(given) => {
            let n = given.len();
            let s = if n == 1 { " differs" } else { "s differ" };
            let said = format!("{n} conversation{s} from what the other machine has");
            let mut out = OutcomeBuilder::done(COMMAND, &said);
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how: "read the saved histories; none was changed".into(),
            };
            out.data = Some(json!({"sessions": given}));
            ExecResult::Outcome {
                outcome: Box::new(out),
                text: format!("{said}; add `--json` to get them"),
            }
        }
        Err((problem, fix)) => refused(Box::new(OutcomeBuilder::failed(
            COMMAND,
            unreadable(problem, fix),
        ))),
    }
}

fn unreadable(problem: String, fix: String) -> crate::ax::AxErrorShape {
    crate::ax::AxErrorShape {
        code: "history_unreadable".into(),
        exit: EXIT_ERROR,
        thing: "saved histories".into(),
        problem,
        fix: Some(fix),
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

/// Why asking failed: what `sessions give` there said, or the last line of what ssh did.
fn reason(said: &git::Said) -> String {
    let outcome = serde_json::from_str::<Value>(said.out.trim()).unwrap_or_default();
    let ssh = || said.problem.lines().next_back().unwrap_or_default();
    let there = outcome["error"]["message"].as_str();
    there.unwrap_or_else(ssh).into()
}

/// Asks one machine for what it has and joins it in.
fn ask(daemon: &Daemon, from: &Member, stop: &AtomicBool) -> Result<(), String> {
    let host = from.ssh.as_deref().unwrap_or_default();
    let have = serde_json::to_string(&histories::have(daemon)?).map_err(|e| e.to_string())?;
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_args(host, remote_command(from, COMMAND, &[])));
    let said = git::run(ssh, Some(&have), LIMIT, stop)?;
    if !said.ok {
        return Err(reason(&said));
    }
    let mut said: Value = serde_json::from_str(said.out.trim())
        .map_err(|e| format!("answered with something other than its histories: {e}"))?;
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

/// What `doctor` says of the agent's other machines; `None` when it has none. `up_ms` is how
/// long the daemon here has been up, `None` when it is down.
pub(crate) fn report(
    root: &Path,
    agent: &str,
    home: Option<&Path>,
    now_ms: u64,
    up_ms: Option<u64>,
) -> Option<Value> {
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
        // With nothing noted, the first try is still under way.
        let ok = since.map_or(up_ms.is_some_and(|up| up < BEHIND_MS), |at| {
            now_ms.saturating_sub(at) < BEHIND_MS
        });
        json!({"host": host, "ok": ok, "problem": one["problem"], "daemon_up": up_ms.is_some(),
               "age_ms": heard.map(|at| now_ms.saturating_sub(at))})
    });
    let said: Vec<Value> = said.collect();
    (!said.is_empty()).then(|| json!(said))
}

/// The `conversations` line: whether it works, what it says, and what to do about it.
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
    let problem = one["problem"].as_str();
    let mut says = match one["age_ms"].as_u64() {
        Some(age) => format!(
            "conversations from {host} last fetched {} ago",
            ouro_daemon::nerves::sense_checks::age(age)
        ),
        None if ok && problem.is_none() => {
            format!("nothing fetched from {host} yet; the first try can take 5 minutes")
        }
        None => format!("conversations from {host} never fetched"),
    };
    if let Some(why) = problem {
        says.push_str(&format!("; the last try failed: {why}"));
    }
    let fix = (!ok).then(|| {
        if one["daemon_up"] != json!(true) {
            return format!("start the daemon here: `{TOOL_NAME} up`");
        }
        format!(
            "run `ssh -o BatchMode=yes {host} true`; if that fails, repair ssh to {host}. If it works, run `{TOOL_NAME} update` on {host}, then here"
        )
    });
    (ok, says, fix)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn doctor_says_when_a_copy_was_last_heard_and_what_to_do_when_that_is_long_ago() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("a.ouro");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let report = |now, up| report(&root, "a", Some(home.path()), now, up);
        assert_eq!(report(0, None), None);
        std::fs::create_dir_all(home.path().join(".ouro-cli")).unwrap();
        std::fs::write(fleet_path(home.path()), "nonsense").unwrap();
        let (ok, line, fix) = says(&report(0, None).unwrap()[0]);
        assert!(
            !ok && line.contains("can't tell") && fix.is_some(),
            "{line}"
        );
        std::fs::write(
            fleet_path(home.path()),
            r#"{"agents": [{"agent": "a"}, {"agent": "a", "ssh": "box"}, {"agent": "b", "ssh": "other"}]}"#,
        )
        .unwrap();
        let said = |now, up| says(&report(now, up).unwrap()[0]);
        let (ok, line, _) = said(0, Some(5));
        assert!(ok && line.contains("the first try"), "{line}");
        assert!(!said(0, Some(BEHIND_MS)).0);
        let (ok, line, fix) = said(0, None);
        assert!(!ok && line.contains("never fetched"), "{line}");
        assert!(fix.unwrap().contains("ouro-v2 up"));
        std::fs::write(record_path(&root), r#"{"box": {"heard_ms": 1000}}"#).unwrap();
        let (ok, line, fix) = said(21_000, Some(5));
        assert!(ok && fix.is_none(), "{line}");
        assert!(line.contains("from box last fetched 20 s ago"), "{line}");
        std::fs::write(
            record_path(&root),
            r#"{"box": {"heard_ms": 1000, "problem": "ssh: no route"}}"#,
        )
        .unwrap();
        let (ok, line, fix) = said(1000 + BEHIND_MS, Some(BEHIND_MS));
        assert!(!ok && fix.unwrap().contains("ssh -o BatchMode=yes box true"));
        assert!(line.contains("no route"), "{line}");
    }

    #[test]
    fn a_failed_try_says_what_went_wrong_there_or_else_with_ssh() {
        let fails = |script: &str| {
            let mut sh = Command::new("sh");
            sh.args(["-c", script]);
            let said = git::run(sh, None, LIMIT, &AtomicBool::new(false)).unwrap();
            assert!(!said.ok);
            reason(&said)
        };
        let there =
            r#"echo '{"error": {"message": "histories: locked"}}'; echo Welcome >&2; exit 1"#;
        assert_eq!(fails(there), "histories: locked");
        assert_eq!(
            fails("echo Welcome >&2; echo no route >&2; exit 255"),
            "no route"
        );
        assert_eq!(fails("exit 3"), "sh: exit status: 3");
    }
}
