//! `ouro-v2 mcp doctor`: starts the agent's own MCP server as a coding tool would, asks it for the
//! agent's status once and stops it again. It says whether the trouble a person has in Claude Code
//! or Codex is on the agent's side.
//!
//! `mcp canary` is the same check for a script that wants everything well: it also fails when the
//! agent isn't ready or one of its senses isn't running.

use crate::ax::{EXIT_ERROR, Postcondition, TOOL_NAME, one_line};
use crate::memory_cli::{agent_ref, finish};
use crate::{ExecResult, OutcomeBuilder, Parsed, failure, flag, has, ouro_update};
use ouro_arc::format_iso8601_utc;
use ouro_core::ouro_cli::agent_word;
use ouro_daemon::Daemon;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

pub(crate) const CANARY: &str = "mcp canary";
/// The flag a script gives once for each sense it needs.
pub(crate) const REQUIRE_SENSE: &str = "require-sense";

/// 60 s: v1's `mcp canary` chose it for a busy computer; carried over by Ouroboros 1-2, not
/// measured. A healthy server answers in well under a second.
const ANSWERS_WITHIN: Duration = Duration::from_secs(60);
/// How long a server whose input closed has to end by itself. 1 s: Ouroboros 1-2; guess, not
/// measured. Running out only means it is ended.
const ENDS_WITHIN: Duration = Duration::from_secs(1);
/// The end of what a server wrote to its error output that is kept: 4 KB: Ouroboros 1-2, a screen
/// or two; guess, not measured.
const ERRORS_KEPT: usize = 4_096;

/// What one try at the agent's MCP server found.
pub(crate) struct Tried {
    /// What its `status` tool answered, or why there is no answer.
    answer: Result<Answer, String>,
    /// How far it got: `spawn`, `initialize`, `status` or `complete`.
    phase: &'static str,
    at_ms: u64,
    took: Duration,
    pid: Option<u32>,
    exit: Option<i32>,
    errors: String,
}

struct Answer {
    /// `running`, `not-running`, `not-answering` or `answering-with-errors`.
    daemon: String,
    /// The daemon's own word for how it is, such as `ready`.
    health: String,
    senses: BTreeMap<String, String>,
    text: String,
}

/// The senses that are on, each in one word. The status names a sense's last report, which stays
/// `ready` after the sense disconnects or is paused.
fn senses(status: &Value) -> BTreeMap<String, String> {
    let all = status.pointer("/status/senses/senses");
    all.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|sense| sense["enabled"] == true)
        .map(|sense| {
            let name = sense["id"].as_str().unwrap_or("unknown");
            let said = sense["status"].as_str().unwrap_or("unknown");
            let now = match said {
                _ if sense["paused"] == true => "paused",
                // The terminal has no program that could connect.
                "configured" if name == "cli" => "interactive",
                "ready" | "connected" | "running" if sense["connected"] == true => "running",
                "ready" | "connected" | "running" => "disconnected",
                said => said,
            };
            (name.to_string(), now.to_string())
        })
        .collect()
}

fn read_answer(result: &Value) -> Result<Answer, String> {
    let text = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .ok_or("its `status` tool answered with no text")?;
    if result["isError"] == true {
        return Err(text.to_string());
    }
    let field = |name: &str| {
        text.lines()
            .next()
            .into_iter()
            .flat_map(|line| line.split('\t'))
            .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or("unknown")
            .to_string()
    };
    Ok(Answer {
        daemon: field("daemon"),
        health: field("status"),
        senses: senses(&result["structuredContent"]),
        text: text.to_string(),
    })
}

/// The result of request `id` among `lines`, before `deadline`.
fn result_of(
    lines: &Receiver<String>,
    id: u64,
    asked: &str,
    deadline: Instant,
) -> Result<Value, String> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = lines.recv_timeout(left).map_err(|e| match e {
            RecvTimeoutError::Timeout => format!("it didn't answer `{asked}` in time"),
            RecvTimeoutError::Disconnected => format!("it ended before it answered `{asked}`"),
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = serde_json::from_str(&line)
            .map_err(|_| format!("it wrote something that isn't JSON: {}", one_line(&line)))?;
        if message["id"] != id {
            continue;
        }
        if let Some(error) = message.get("error") {
            return Err(format!("it refused `{asked}`: {error}"));
        }
        return message
            .get("result")
            .cloned()
            .ok_or_else(|| format!("its answer to `{asked}` has no result"));
    }
}

/// Starts `program` with `args`, which serve MCP on their input and output, and asks for the
/// agent's status.
fn try_server(program: &Path, args: &[&std::ffi::OsStr], now_ms: u64, within: Duration) -> Tried {
    let began = Instant::now();
    let mut tried = Tried {
        answer: Err(String::new()),
        phase: "spawn",
        at_ms: now_ms,
        took: Duration::ZERO,
        pid: None,
        exit: None,
        errors: String::new(),
    };
    let started = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(why) => {
            tried.answer = Err(format!("{} can't be started: {why}", program.display()));
            tried.took = began.elapsed();
            return tried;
        }
    };
    tried.pid = Some(child.id());
    let (say, lines) = channel();
    let (say_errors, errors) = channel();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if say.send(line).is_err() {
                    return;
                }
            }
        });
    }
    if let Some(mut out) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let _ = out.read_to_end(&mut all);
            let end = all.len().saturating_sub(ERRORS_KEPT);
            let _ = say_errors.send(String::from_utf8_lossy(&all[end..]).trim().to_string());
        });
    }
    let mut stdin = child.stdin.take();
    let mut ask = |message: Value| {
        stdin
            .as_mut()
            .map_or(Ok(()), |to| {
                writeln!(to, "{message}").and_then(|()| to.flush())
            })
            // Why it ended is in its answer, or in its silence.
            .unwrap_or_default();
    };
    let deadline = began + within;
    tried.phase = "initialize";
    ask(
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "ouro-mcp-doctor", "version": "1.0"},
        }}),
    );
    tried.answer = result_of(&lines, 1, "initialize", deadline).and_then(|_| {
        tried.phase = "status";
        ask(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "status", "arguments": {}}}));
        let answer = read_answer(&result_of(&lines, 2, "status", deadline)?)?;
        tried.phase = "complete";
        Ok(answer)
    });
    drop(stdin);
    let give_up = Instant::now() + ENDS_WITHIN;
    while tried.exit.is_none() && Instant::now() < give_up {
        match child.try_wait() {
            Ok(Some(status)) => tried.exit = status.code(),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    tried.errors = errors.recv_timeout(ENDS_WITHIN).unwrap_or_default();
    tried.took = began.elapsed();
    tried
}

/// Tries the MCP server of the agent at `root`: this very program, as a coding tool starts it.
pub(crate) fn try_bridge(root: &Path, now_ms: u64) -> Tried {
    let program = std::env::current_exe().unwrap_or_else(|_| TOOL_NAME.into());
    let args = ["mcp-serve".as_ref(), "--bundle".as_ref(), root.as_os_str()];
    try_server(&program, &args, now_ms, ANSWERS_WITHIN)
}

/// What is wrong, and what to do about it.
pub(crate) struct Fault {
    pub(crate) code: &'static str,
    pub(crate) problem: String,
    pub(crate) fix: String,
}

impl Tried {
    /// What is wrong between a coding tool and the agent: `None` when it can be talked to.
    pub(crate) fn fault(&self) -> Option<Fault> {
        let doctor = format!("run `{TOOL_NAME} doctor` and do what it says");
        let answer = match &self.answer {
            Ok(answer) => answer,
            Err(why) => {
                let said = match self.errors.as_str() {
                    "" => String::new(),
                    errors => format!("; it said: {}", one_line(errors)),
                };
                return Some(Fault {
                    code: "mcp_bridge_failed",
                    problem: format!("the agent's MCP server doesn't work: {why}{said}"),
                    fix: doctor,
                });
            }
        };
        let (problem, fix) = match answer.daemon.as_str() {
            "running" => return None,
            "not-running" => (
                "the agent's MCP server works, and the agent isn't running (daemon=not-running)"
                    .to_string(),
                format!("run `{TOOL_NAME} up`"),
            ),
            state => (
                format!(
                    "the agent's MCP server works, and the agent doesn't answer it (daemon={state})"
                ),
                doctor,
            ),
        };
        Some(Fault {
            code: "agent_not_answering",
            problem,
            fix,
        })
    }

    /// [`Self::fault`], or what else isn't well: the agent's own health and its senses when
    /// `all_well` is asked for, and each of the senses `needed`.
    fn fault_for(&self, all_well: bool, needed: &[&str]) -> Option<Fault> {
        if let Some(fault) = self.fault() {
            return Some(fault);
        }
        let answer = self.answer.as_ref().ok()?;
        let well = |now: &str| matches!(now, "running" | "interactive");
        let mut wrong = Vec::new();
        if all_well {
            if answer.health != "ready" {
                wrong.push(format!("health={}", answer.health));
            }
            let senses = answer.senses.iter();
            wrong.extend(
                senses
                    .filter(|(name, now)| !well(now) && !needed.contains(&name.as_str()))
                    .map(|(name, now)| format!("sense={name}:{now}")),
            );
        }
        for name in needed {
            match answer.senses.get(*name) {
                None => wrong.push(format!("required sense missing: {name}")),
                Some(now) if !well(now) => {
                    wrong.push(format!("required sense unhealthy: {name}:{now}"));
                }
                Some(_) => {}
            }
        }
        (!wrong.is_empty()).then(|| Fault {
            code: "agent_not_well",
            problem: wrong.join("; "),
            fix: format!("run `{TOOL_NAME} doctor` and do what it says"),
        })
    }

    /// What v1's `mcp doctor` calls each finding (docs/known-issues-and-recovery.md).
    fn classification(&self, stalled: bool) -> &'static str {
        match (&self.answer, stalled) {
            (Err(_), _) => "ouro-bridge-failed",
            (Ok(_), true) => "host-stall-unexplained",
            (Ok(_), false) => "ouro-bridge-healthy-at-capture",
        }
    }

    fn data(&self, stalled: bool) -> Value {
        let answer = self.answer.as_ref().ok();
        json!({
            "classification": self.classification(stalled),
            "evidence": {
                "capturedAt": format_iso8601_utc(self.at_ms),
                "durationMs": u64::try_from(self.took.as_millis()).unwrap_or(u64::MAX),
                "childPid": self.pid,
                "phase": self.phase,
                "exitCode": self.exit,
                "stderr": self.errors,
            },
            "daemon": answer.map(|a| &a.daemon),
            "health": answer.map(|a| &a.health),
            "senses": answer.map(|a| &a.senses),
            "status": answer.map(|a| &a.text),
        })
    }
}

/// The refusal of `action` for an agent on v1, whose own `ouro` does it when given `words`. `None`
/// for any other agent.
pub(crate) fn refuse_v1(action: &str, words: &str, root: &Path) -> Option<OutcomeBuilder> {
    ouro_update::runs_on_v1(root).then(|| {
        let agent = agent_word(root);
        failure(
            action,
            "runs_on_v1",
            format!("{agent} runs on v1, which `{TOOL_NAME} {action}` doesn't work with"),
            format!("use v1's own command: `ouro {words} --agent {agent}`"),
        )
    })
}

pub(crate) fn run(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let action = p.invoked_as.as_str();
    let root = daemon.bundle().root();
    let redactor = daemon.redactor();
    if let Some(refusal) = refuse_v1(action, action, root) {
        return finish(refusal, "", &redactor);
    }
    let needed: Vec<&str> = flag(p, REQUIRE_SENSE)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    let stalled = has(p, "host-stall-observed");
    let tried = try_bridge(root, daemon.clock().now_ms());
    let fault = tried.fault_for(action == CANARY, &needed);
    let data = tried.data(stalled);
    let mut out = match fault {
        Some(fault) => {
            let mut out = failure(action, fault.code, fault.problem, fault.fix);
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(false),
                how: "started the agent's MCP server and asked it for the agent's status".into(),
            };
            debug_assert_eq!(out.exit_code(), EXIT_ERROR);
            out
        }
        None => {
            let mut out = OutcomeBuilder::done(
                action,
                format!("{agent} answers coding tools through its MCP server"),
            );
            out.postcondition.how =
                "started the agent's MCP server and asked it for the agent's status".into();
            out
        }
    };
    let text = format!(
        "{action}: ok\nclassification: {}\n{}. It took {} ms.\n{}\nIf a coding tool still can't reach it, connect the tool again with `ouro setup --tool claude-code --agent {name}` or `--tool codex`, then open a new session there: one that is open keeps the server it started with.",
        tried.classification(stalled),
        out.summary,
        tried.took.as_millis(),
        tried.answer.as_ref().map_or("", |a| a.text.as_str()),
        name = agent_word(root),
    );
    out.target = Some(agent_ref(agent));
    out.data = Some(data);
    finish(out, &text, &redactor)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// A server that says `script` and then does what it says.
    fn server(script: &str, within: Duration) -> Tried {
        let args = ["-c".as_ref(), script.as_ref()];
        try_server(Path::new("/bin/sh"), &args, 0, within)
    }

    fn status(senses: Value, first: &str) -> String {
        let result = json!({"jsonrpc": "2.0", "id": 2, "result": {
            "content": [{"type": "text", "text": first}],
            "structuredContent": {"status": {"senses": {"senses": senses}}},
        }});
        format!(
            "read a; echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}'; read b; read c; echo '{result}'"
        )
    }

    /// Long enough that a busy machine never uses it up.
    const PLENTY: Duration = Duration::from_secs(600);

    #[test]
    fn a_server_that_ends_early_says_what_it_wrote() {
        let tried = server("echo 'no such agent' >&2; exit 4", PLENTY);
        let fault = tried.fault().unwrap();
        assert_eq!(fault.code, "mcp_bridge_failed");
        assert!(
            fault
                .problem
                .contains("ended before it answered `initialize`")
        );
        assert!(fault.problem.contains("no such agent"), "{}", fault.problem);
        assert_eq!((tried.phase, tried.exit), ("initialize", Some(4)));
        assert_eq!(tried.classification(true), "ouro-bridge-failed");
    }

    #[test]
    fn a_silent_server_is_given_up_on_and_ended() {
        let tried = server("exec sleep 3600", Duration::from_millis(50));
        let fault = tried.fault().unwrap();
        assert!(fault.problem.contains("in time"), "{}", fault.problem);
        let pid = tried.pid.unwrap();
        assert!(!ouro_core::turn::is_os_pid_alive(pid), "{pid} still runs");
    }

    #[test]
    fn a_server_that_writes_something_else_is_broken() {
        let tried = server("read a; echo Welcome; read b", PLENTY);
        let fault = tried.fault().unwrap();
        assert!(
            fault.problem.contains("isn't JSON: Welcome"),
            "{}",
            fault.problem
        );
    }

    #[test]
    fn senses_fail_only_the_one_who_asked_about_them() {
        let on = |id: &str, status: &str, more: Value| {
            let mut sense = json!({"id": id, "enabled": true, "status": status});
            for (key, value) in more.as_object().unwrap() {
                sense[key] = value.clone();
            }
            sense
        };
        let senses = json!([
            on("cli", "configured", json!({})),
            on("mail", "ready", json!({"connected": true})),
            on("teams", "ready", json!({"connected": false})),
            on("voice", "ready", json!({"connected": true, "paused": true})),
            {"id": "telegram", "enabled": false, "status": "failed"},
        ]);
        let tried = server(
            &status(senses, "agent=ada\tdaemon=running\tstatus=ready"),
            PLENTY,
        );
        assert_eq!(
            tried.data(false)["senses"],
            json!({"cli": "interactive", "mail": "running", "teams": "disconnected", "voice": "paused"}),
            "{:?}",
            tried.answer.as_ref().err()
        );
        assert_eq!(tried.phase, "complete");
        assert!(tried.fault_for(false, &[]).is_none());
        assert!(tried.fault_for(false, &["mail", "cli"]).is_none());
        let strict = tried.fault_for(true, &[]).unwrap().problem;
        assert_eq!(strict, "sense=teams:disconnected; sense=voice:paused");
        let needed = tried.fault_for(false, &["teams", "telegram"]).unwrap();
        assert_eq!(
            needed.problem,
            "required sense unhealthy: teams:disconnected; required sense missing: telegram"
        );
        assert_eq!(tried.classification(true), "host-stall-unexplained");
    }

    #[test]
    fn an_agent_that_is_down_or_silent_gets_its_own_fix() {
        let down = server(&status(json!([]), "agent=ada\tdaemon=not-running"), PLENTY);
        assert!(down.fault().unwrap().fix.contains("ouro-v2 up"));
        let silent = server(
            &status(json!([]), "agent=ada\tdaemon=not-answering"),
            PLENTY,
        );
        assert!(silent.fault().unwrap().fix.contains("ouro-v2 doctor"));
        let unwell = server(
            &status(json!([]), "agent=ada\tdaemon=running\tstatus=degraded"),
            PLENTY,
        );
        assert!(unwell.fault_for(false, &[]).is_none());
        assert_eq!(
            unwell.fault_for(true, &[]).unwrap().problem,
            "health=degraded"
        );
    }
}
