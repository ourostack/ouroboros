//! Declarative user agent-turn hooks (`hooks.json`): sessionStart, sessionEnd, preToolUse, postToolUse.

use crate::redact::SecretRedactor;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    #[serde(rename = "sessionStart", alias = "SessionStart")]
    SessionStart,
    #[serde(rename = "sessionEnd", alias = "SessionEnd")]
    SessionEnd,
    #[serde(rename = "preToolUse", alias = "PreToolUse")]
    PreToolUse,
    #[serde(rename = "postToolUse", alias = "PostToolUse")]
    PostToolUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailPolicy {
    #[default]
    FailClosed,
    FailOpen,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HookAction {
    Command {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Static(HookReturn),
}

/// The structured return envelope every hook produces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookReturn {
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub mutated_args: Option<Value>,
    #[serde(default)]
    pub mutated_content: Option<String>,
    #[serde(default)]
    pub injected_context: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookSpec {
    pub event: HookEvent,
    /// Tool name; a trailing `*` matches a prefix. Absent or `*` matches everything.
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub fail_policy: FailPolicy,
    pub action: HookAction,
}

pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;
pub const MAX_HOOK_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookOutcome {
    pub blocked: Option<String>,
    pub args: Option<Value>,
    pub content: Option<String>,
    pub injected_context: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookConfigError {
    #[error("invalid hooks config: {0}")]
    Invalid(String),
}

pub struct Hooks {
    specs: Vec<HookSpec>,
    redactor: Arc<SecretRedactor>,
}

impl Hooks {
    pub fn new(specs: Vec<HookSpec>, redactor: Arc<SecretRedactor>) -> Self {
        Self { specs, redactor }
    }

    pub fn empty() -> Self {
        Self::new(Vec::new(), Arc::new(SecretRedactor::new()))
    }

    pub fn from_json(text: &str, redactor: Arc<SecretRedactor>) -> Result<Self, HookConfigError> {
        #[derive(Deserialize)]
        struct File {
            hooks: Vec<HookSpec>,
        }
        let file: File =
            serde_json::from_str(text).map_err(|e| HookConfigError::Invalid(e.to_string()))?;
        for spec in &file.hooks {
            if let HookAction::Static(r) = &spec.action
                && !matches!(r.decision.as_str(), "allow" | "block" | "mutate")
            {
                return Err(HookConfigError::Invalid(format!(
                    "decision `{}` must be allow, block or mutate",
                    r.decision
                )));
            }
        }
        Ok(Self::new(file.hooks, redactor))
    }

    fn matches(spec: &HookSpec, event: HookEvent, subject: &str) -> bool {
        if spec.event != event {
            return false;
        }
        match spec.matcher.as_deref() {
            None | Some("*") => true,
            Some(m) => match m.strip_suffix('*') {
                Some(prefix) => subject.starts_with(prefix),
                None => m == subject,
            },
        }
    }

    /// Runs matching hooks in order. A block short-circuits; mutations chain.
    pub fn run(&self, event: HookEvent, subject: &str, input: &Value) -> HookOutcome {
        let mut outcome = HookOutcome::default();
        let mut current = input.clone();
        for spec in self
            .specs
            .iter()
            .filter(|s| Self::matches(s, event, subject))
        {
            let envelope = json!({
                "event": spec.event,
                "subject": subject,
                "input": self.redactor.redact_value(&current),
            });
            let ret = match &spec.action {
                HookAction::Static(r) => Ok(r.clone()),
                HookAction::Command { command, args } => {
                    let timeout = spec
                        .timeout_ms
                        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
                        .min(MAX_HOOK_TIMEOUT_MS);
                    run_command(command, args, &envelope, timeout)
                }
            };
            let ret = match ret {
                Ok(r) => r,
                Err(why) => match spec.fail_policy {
                    FailPolicy::FailClosed => {
                        outcome.blocked = Some(format!("hook failed closed: {why}"));
                        return outcome;
                    }
                    FailPolicy::FailOpen => continue,
                },
            };
            if let Some(ctx) = ret.injected_context {
                outcome.injected_context.push(ctx);
            }
            match ret.decision.as_str() {
                "block" => {
                    outcome.blocked =
                        Some(ret.reason.unwrap_or_else(|| "blocked by hook".to_string()));
                    return outcome;
                }
                "mutate" => {
                    if let Some(args) = ret.mutated_args {
                        current = merge(&current, &args);
                        outcome.args = Some(current.clone());
                    }
                    if let Some(content) = ret.mutated_content {
                        outcome.content = Some(content);
                    }
                }
                _ => {}
            }
        }
        outcome
    }
}

/// Object patches merge key by key; anything else replaces.
fn merge(base: &Value, patch: &Value) -> Value {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            let mut out = b.clone();
            for (k, v) in p {
                out.insert(k.clone(), v.clone());
            }
            Value::Object(out)
        }
        _ => patch.clone(),
    }
}

const MAX_HOOK_OUTPUT_BYTES: u64 = 256 * 1024;

fn run_command(
    command: &str,
    args: &[String],
    envelope: &Value,
    timeout_ms: u64,
) -> Result<HookReturn, String> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start `{command}`: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = envelope.to_string().into_bytes();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        });
    }
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read_res = stdout
            .take(MAX_HOOK_OUTPUT_BYTES.saturating_add(1))
            .read_to_end(&mut buf);
        let outcome = match read_res {
            Ok(_) if (buf.len() as u64) > MAX_HOOK_OUTPUT_BYTES => Err(format!(
                "hook output exceeded {MAX_HOOK_OUTPUT_BYTES} bytes"
            )),
            Ok(_) => String::from_utf8(buf).map_err(|_| "hook output is not UTF-8".to_string()),
            Err(e) => Err(format!("failed reading hook output: {e}")),
        };
        let _ = tx.send(outcome);
    });
    match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(Ok(text)) => {
            let status = child
                .wait()
                .map_err(|e| format!("failed waiting for hook `{command}`: {e}"))?;
            if !status.success() {
                return Err(format!("hook exited with status {status}"));
            }
            serde_json::from_str(text.trim()).map_err(|e| format!("bad hook output: {e}"))
        }
        Ok(Err(why)) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(why)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("timed out after {timeout_ms} ms"))
        }
    }
}
