//! Agent-turn hooks (RFC 0001 §4.6): commands, or fixed answers, that run at set points of a
//! turn and may allow, block or adjust what happens next.
//!
//! # Events
//!
//! | Event | Runs | `matcher` matches | Can block |
//! |---|---|---|---|
//! | `sessionStart` | when a host opens a session for a turn | the session id | no |
//! | `turnStart` | before a user turn reaches the model | the sense it came from | yes: the turn ends with the reason |
//! | `preToolUse` | before a tool runs | the tool name | yes: the tool does not run |
//! | `postToolUse` | after a tool runs | the tool name | yes: its output is replaced |
//! | `turnEnd` | when a turn that reached the model ends | the sense | no |
//! | `sessionEnd` | when a host closes a session | the session id | no |
//!
//! Claude Code and Copilot CLI event names load as aliases: `UserPromptSubmit` and
//! `userPromptSubmitted` are `turnStart`, `Stop` and `agentStop` are `turnEnd`, and so on.
//!
//! # Config
//!
//! `{"hooks": [{"event", "matcher"?, "timeout_ms"?, "fail_policy"?, "action"}]}`, where
//! `action` is `{"command", "args"?}` or a fixed answer such as `{"decision": "block",
//! "reason": "..."}`. A `matcher` is a name, a `prefix*` or `*`, and `|` separates
//! alternatives. A Claude Code or Copilot CLI hooks file (`{"hooks": {"PreToolUse": [...]}}`)
//! loads too: its commands run through the shell, its matchers are anchored regular
//! expressions, its timeouts are in seconds, and entries Ouro cannot run are listed in
//! [`Hooks::notes`] instead of failing the file.
//!
//! # Contract
//!
//! A command hook reads one JSON object on stdin: `event`, `subject` and `input`, plus the
//! fields Claude Code and Copilot CLI hooks read (`hook_event_name`, `session_id`, `tool_name`,
//! `tool_input`, `tool_response`, `prompt`). Secrets are redacted from all of it.
//! The hook answers through its exit code and stdout:
//!
//! * Exit 0 with empty stdout allows.
//! * Exit 0 with one JSON object decides. Ouro's own fields are `decision` (`allow`, `block`
//!   or `mutate`), `reason`, `mutated_args`, `mutated_content` and `injected_context`. Claude
//!   Code's `hookSpecificOutput` (`permissionDecision`, `permissionDecisionReason`,
//!   `updatedInput`, `additionalContext`), `decision`/`reason` and `continue`/`stopReason`
//!   work, and so do Copilot CLI's `permissionDecision`, `modifiedArgs`, `modifiedResult` and
//!   `additionalContext`. When the object follows progress lines, the last line is read.
//! * Exit 0 with plain text adds that text as context on `sessionStart` and `turnStart`.
//! * Exit 2 blocks, with stderr as the reason.
//! * Any other exit, a timeout or unreadable output is a failure, which `fail_policy` settles:
//!   `fail_closed` (the default) blocks, `fail_open` carries on.
//!
//! `ask` blocks as well, because a hook cannot ask a person: the model is told the call needs
//! confirmation. `allow` means only "no objection": a hook never widens what policy allows.
//! A command hook runs in its own process group, and the whole group is killed when it runs out
//! of time, so a hung hook costs at most its timeout.

use crate::Trust;
use crate::exec::{Alive, CancelToken};
use crate::redact::SecretRedactor;
use crate::telemetry::{Level, TelemetryEvent};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HookEvent {
    #[serde(rename = "sessionStart", alias = "SessionStart")]
    SessionStart,
    #[serde(rename = "sessionEnd", alias = "SessionEnd")]
    SessionEnd,
    #[serde(rename = "preToolUse", alias = "PreToolUse")]
    PreToolUse,
    #[serde(rename = "postToolUse", alias = "PostToolUse")]
    PostToolUse,
    #[serde(
        rename = "turnStart",
        alias = "TurnStart",
        alias = "UserPromptSubmit",
        alias = "userPromptSubmitted"
    )]
    TurnStart,
    #[serde(
        rename = "turnEnd",
        alias = "TurnEnd",
        alias = "afterTurn",
        alias = "Stop",
        alias = "agentStop"
    )]
    TurnEnd,
}

impl HookEvent {
    pub const ALL: [HookEvent; 6] = [
        Self::SessionStart,
        Self::TurnStart,
        Self::PreToolUse,
        Self::PostToolUse,
        Self::TurnEnd,
        Self::SessionEnd,
    ];

    /// The name hooks files and payloads use.
    pub fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "sessionStart",
            Self::SessionEnd => "sessionEnd",
            Self::PreToolUse => "preToolUse",
            Self::PostToolUse => "postToolUse",
            Self::TurnStart => "turnStart",
            Self::TurnEnd => "turnEnd",
        }
    }

    /// The `hook_event_name` Claude Code (and Copilot CLI's VS Code-compatible payload) gives
    /// the same moment.
    pub fn compat_name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::TurnStart => "UserPromptSubmit",
            Self::TurnEnd => "Stop",
        }
    }

    /// Whether a hook on this event can stop what happens next. On the others a block is
    /// recorded and ignored, and a failure never blocks.
    pub fn can_block(self) -> bool {
        matches!(self, Self::PreToolUse | Self::PostToolUse | Self::TurnStart)
    }

    /// Whether plain text on stdout is context for the model rather than bad output.
    fn text_is_context(self) -> bool {
        matches!(self, Self::SessionStart | Self::TurnStart)
    }

    /// Whether a Claude Code or Copilot CLI matcher means the same thing here. Theirs match a
    /// tool name on these events, and a session source elsewhere.
    fn honors_foreign_matcher(self) -> bool {
        matches!(self, Self::PreToolUse | Self::PostToolUse)
    }

    /// Reads an event name or one of its aliases.
    pub fn parse(name: &str) -> Option<Self> {
        serde_json::from_value(Value::String(name.to_string())).ok()
    }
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

/// A fixed answer, in Ouro's own return envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookReturn {
    /// `allow`, `block` or `mutate` (`deny` and `approve` are read as `block` and `allow`).
    pub decision: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub mutated_args: Option<Value>,
    #[serde(default)]
    pub mutated_content: Option<String>,
    #[serde(default, alias = "additionalContext")]
    pub injected_context: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookSpec {
    pub event: HookEvent,
    /// Tool name, sense or session id; a trailing `*` matches a prefix and `|` separates
    /// alternatives. Absent or `*` matches everything.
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

/// Largest stdout a hook may print; more is a failure.
const MAX_HOOK_OUTPUT_BYTES: usize = 256 * 1024;
/// Stderr kept for reasons and diagnostics; the rest is read and dropped.
const MAX_HOOK_STDERR_BYTES: usize = 16 * 1024;
/// Longest stderr excerpt a failure message quotes.
const STDERR_EXCERPT_CHARS: usize = 400;
/// How long stderr may stay open after the hook exited before it is read as empty.
const STDERR_GRACE: Duration = Duration::from_millis(50);
/// Longest pause between two checks on a running hook.
const MAX_POLL: Duration = Duration::from_millis(10);
/// The reason a block gives when the hook gave none.
const DEFAULT_BLOCK_REASON: &str = "blocked by hook";

/// What one hook did. Its text is redacted, so it is safe to log.
#[derive(Debug, Clone, PartialEq)]
pub struct HookRun {
    pub event: HookEvent,
    /// Where the hook was declared: `hooks.json#2`, `plugin:guard:PreToolUse#1.1`.
    pub source: String,
    pub result: HookResult,
    /// The hook's reason, the failure and how it was settled, or a note such as a block an
    /// event could not honor.
    pub detail: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookResult {
    Allowed,
    Mutated,
    Blocked,
    Failed,
    TimedOut,
}

impl HookRun {
    /// This run as a `hook_run` telemetry event from `component`.
    pub fn telemetry(&self, component: &str, ts_ms: u64) -> TelemetryEvent {
        let level = match self.result {
            HookResult::Failed | HookResult::TimedOut => Level::Warn,
            _ => Level::Info,
        };
        let event = TelemetryEvent::new(component, "hook_run", level, ts_ms)
            .attr("hook_event", self.event.name())
            .attr("hook", self.source.as_str())
            .attr("result", self.result.as_str())
            .attr("elapsed_ms", self.elapsed_ms);
        match &self.detail {
            Some(detail) => event.attr("detail", detail.as_str()),
            None => event,
        }
    }
}

impl HookResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Mutated => "mutated",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookOutcome {
    /// Why the step is blocked; set only on events that can block.
    pub blocked: Option<String>,
    pub args: Option<Value>,
    pub content: Option<String>,
    /// Context hooks added for the model, redacted, in hook order.
    pub injected_context: Vec<String>,
    /// One entry per hook that ran, in order.
    pub runs: Vec<HookRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookConfigError {
    #[error("invalid hooks config: {0}")]
    Invalid(String),
}

fn invalid(why: impl Into<String>) -> HookConfigError {
    HookConfigError::Invalid(why.into())
}

/// The hooks a turn runs: bundle hooks first, then each plugin's.
pub struct Hooks {
    entries: Vec<Entry>,
    redactor: Arc<SecretRedactor>,
    notes: Vec<String>,
}

struct Entry {
    spec: HookSpec,
    source: String,
    matcher: Matcher,
    /// The directory the hooks file belongs to: relative command paths resolve against it.
    root: Option<PathBuf>,
    /// Where the command runs.
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl Entry {
    fn native(spec: HookSpec, source: String, root: Option<&Path>) -> Self {
        let matcher = Matcher::names(spec.matcher.as_deref());
        Self {
            spec,
            source,
            matcher,
            root: root.map(Path::to_path_buf),
            cwd: root.map(Path::to_path_buf),
            env: root_env(root),
        }
    }

    fn program(&self, command: &str) -> PathBuf {
        let path = Path::new(command);
        match &self.root {
            Some(root) if path.is_relative() && path.components().count() > 1 => root.join(path),
            _ => path.to_path_buf(),
        }
    }
}

/// Names the hooks file's directory for its commands, under Ouro's name and Claude Code's.
fn root_env(root: Option<&Path>) -> Vec<(String, String)> {
    root.map(|r| r.to_string_lossy().into_owned())
        .map(|r| {
            vec![
                ("OURO_PLUGIN_ROOT".to_string(), r.clone()),
                ("CLAUDE_PLUGIN_ROOT".to_string(), r),
            ]
        })
        .unwrap_or_default()
}

enum Matcher {
    Any,
    Names(Vec<String>),
    Pattern(Regex),
}

impl Matcher {
    fn names(matcher: Option<&str>) -> Self {
        match matcher.map(str::trim) {
            None | Some("" | "*") => Self::Any,
            Some(m) => Self::Names(
                m.split('|')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            ),
        }
    }

    fn pattern(matcher: &str) -> Result<Self, regex::Error> {
        match matcher.trim() {
            "" | "*" => Ok(Self::Any),
            m => Regex::new(&format!("^(?:{m})$")).map(Self::Pattern),
        }
    }

    fn matches(&self, subject: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Names(names) => names.iter().any(|n| match n.strip_suffix('*') {
                Some(prefix) => subject.starts_with(prefix),
                None => n == subject,
            }),
            Self::Pattern(re) => re.is_match(subject),
        }
    }
}

impl Hooks {
    pub fn new(specs: Vec<HookSpec>, redactor: Arc<SecretRedactor>) -> Self {
        let entries = specs
            .into_iter()
            .enumerate()
            .map(|(i, spec)| Entry::native(spec, format!("hooks#{}", i + 1), None))
            .collect();
        Self {
            entries,
            redactor,
            notes: Vec::new(),
        }
    }

    pub fn empty() -> Self {
        Self::new(Vec::new(), Arc::new(SecretRedactor::new()))
    }

    /// Reads a bundle's `hooks.json`.
    pub fn from_json(text: &str, redactor: Arc<SecretRedactor>) -> Result<Self, HookConfigError> {
        Self::parse(text, None, "hooks.json", redactor)
    }

    /// Reads a hooks file that belongs to `dir`, such as a plugin's: relative command paths
    /// resolve against `dir`, commands run in it, and `OURO_PLUGIN_ROOT` and
    /// `CLAUDE_PLUGIN_ROOT` name it. `label` names the file in [`HookRun::source`] and notes.
    pub fn from_json_in(
        text: &str,
        dir: &Path,
        label: &str,
        redactor: Arc<SecretRedactor>,
    ) -> Result<Self, HookConfigError> {
        Self::parse(text, Some(dir), label, redactor)
    }

    /// Appends `other`'s hooks after these, keeping this set's redactor.
    pub fn extend(&mut self, other: Hooks) {
        self.entries.extend(other.entries);
        self.notes.extend(other.notes);
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether any hook listens for `event`, so a caller can skip building its input.
    pub fn handles(&self, event: HookEvent) -> bool {
        self.entries.iter().any(|e| e.spec.event == event)
    }

    /// A command can report an event externally; a static hook cannot.
    pub fn has_command(&self, event: HookEvent, subject: &str) -> bool {
        self.entries.iter().any(|e| {
            e.spec.event == event
                && e.matcher.matches(subject)
                && matches!(&e.spec.action, HookAction::Command { .. })
        })
    }

    /// What loading skipped, such as an event Ouro does not have or a hook type it cannot run.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    fn parse(
        text: &str,
        dir: Option<&Path>,
        label: &str,
        redactor: Arc<SecretRedactor>,
    ) -> Result<Self, HookConfigError> {
        let file: Value = serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
        let Some(file) = file.as_object() else {
            return Err(invalid("expected a JSON object with `hooks`"));
        };
        let mut hooks = Self {
            entries: Vec::new(),
            redactor,
            notes: Vec::new(),
        };
        if file.get("disableAllHooks").and_then(Value::as_bool) == Some(true) {
            hooks
                .notes
                .push(format!("{label}: `disableAllHooks` is set, so none run"));
            return Ok(hooks);
        }
        match file.get("hooks") {
            Some(Value::Array(list)) => {
                for (i, raw) in list.iter().enumerate() {
                    let spec: HookSpec = serde_json::from_value(raw.clone())
                        .map_err(|e| invalid(format!("hook {}: {e}", i + 1)))?;
                    validate_static(&spec)?;
                    let source = format!("{label}#{}", i + 1);
                    hooks.entries.push(Entry::native(spec, source, dir));
                }
            }
            Some(Value::Object(by_event)) => hooks.parse_by_event(by_event, dir, label)?,
            Some(_) => {
                return Err(invalid(
                    "`hooks` must be a list, or an object keyed by event name",
                ));
            }
            None => return Err(invalid("missing `hooks`")),
        }
        Ok(hooks)
    }

    /// Claude Code (`{matcher, hooks: [{type, command, timeout}]}`) and Copilot CLI
    /// (`{type, bash, powershell, command, cwd, env, timeoutSec, matcher}`) entries.
    fn parse_by_event(
        &mut self,
        by_event: &Map<String, Value>,
        dir: Option<&Path>,
        label: &str,
    ) -> Result<(), HookConfigError> {
        for (name, list) in by_event {
            let Some(event) = HookEvent::parse(name) else {
                self.notes.push(format!(
                    "{label}: skipped `{name}` hooks: Ouro has no such event"
                ));
                continue;
            };
            let Some(list) = list.as_array() else {
                return Err(invalid(format!("`{name}` must be a list")));
            };
            for (i, item) in list.iter().enumerate() {
                let source = format!("{label}:{name}#{}", i + 1);
                let Some(item) = item.as_object() else {
                    return Err(invalid(format!("{source}: expected an object")));
                };
                let matcher = item.get("matcher").and_then(Value::as_str);
                match item.get("hooks") {
                    Some(Value::Array(group)) => {
                        for (j, hook) in group.iter().enumerate() {
                            let source = format!("{source}.{}", j + 1);
                            let Some(hook) = hook.as_object() else {
                                return Err(invalid(format!("{source}: expected an object")));
                            };
                            let fallback = FailPolicy::FailOpen;
                            self.push_shell(event, matcher, hook, fallback, dir, source)?;
                        }
                    }
                    Some(_) => return Err(invalid(format!("{source}: `hooks` must be a list"))),
                    None => {
                        // Copilot CLI denies a tool when its preToolUse hook errors.
                        let fallback = if event == HookEvent::PreToolUse {
                            FailPolicy::FailClosed
                        } else {
                            FailPolicy::FailOpen
                        };
                        self.push_shell(event, matcher, item, fallback, dir, source)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn push_shell(
        &mut self,
        event: HookEvent,
        matcher: Option<&str>,
        hook: &Map<String, Value>,
        fallback: FailPolicy,
        dir: Option<&Path>,
        source: String,
    ) -> Result<(), HookConfigError> {
        let kind = hook
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("command");
        if kind != "command" {
            self.notes.push(format!(
                "{source}: skipped a `{kind}` hook: only command hooks run here"
            ));
            return Ok(());
        }
        let Some((command, args)) = shell_command(hook) else {
            return Err(invalid(format!(
                "{source}: needs `command`{}",
                if cfg!(windows) {
                    " or `powershell`"
                } else {
                    " or `bash`"
                }
            )));
        };
        let pattern = match matcher.map(str::trim) {
            None | Some("" | "*") => Matcher::Any,
            Some(m) if !event.honors_foreign_matcher() => {
                self.notes.push(format!(
                    "{source}: matcher `{m}` ignored: every `{}` hook runs",
                    event.name()
                ));
                Matcher::Any
            }
            Some(m) => {
                Matcher::pattern(m).map_err(|e| invalid(format!("{source}: matcher `{m}`: {e}")))?
            }
        };
        let seconds = hook
            .get("timeoutSec")
            .or_else(|| hook.get("timeout"))
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0);
        let timeout_ms = seconds.map_or(MAX_HOOK_TIMEOUT_MS, |s| {
            ((s * 1000.0).ceil() as u64).min(MAX_HOOK_TIMEOUT_MS)
        });
        let fail_policy = match hook.get("fail_policy") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| invalid(format!("{source}: fail_policy: {e}")))?,
            None => fallback,
        };
        let cwd = match hook.get("cwd").and_then(Value::as_str) {
            Some(cwd) => Some(match dir {
                Some(dir) => dir.join(cwd),
                None => PathBuf::from(cwd),
            }),
            None => dir.map(Path::to_path_buf),
        };
        let mut env = root_env(dir);
        if let Some(vars) = hook.get("env").and_then(Value::as_object) {
            env.extend(
                vars.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))),
            );
        }
        self.entries.push(Entry {
            spec: HookSpec {
                event,
                matcher: matcher.map(str::to_string),
                timeout_ms: Some(timeout_ms),
                fail_policy,
                action: HookAction::Command { command, args },
            },
            source,
            matcher: pattern,
            root: None,
            cwd,
            env,
        });
        Ok(())
    }

    /// Runs the hooks for `event` whose matcher takes `subject`, in order. A block on an event
    /// that can block stops the rest; argument changes chain from one hook to the next.
    pub fn run(&self, event: HookEvent, subject: &str, input: &Value) -> HookOutcome {
        self.dispatch(event, None, subject, input, &CancelToken::new())
    }

    /// [`Hooks::run`] for a turn: hooks receive its session as `session_id` and whose it is as
    /// `trust`. While one runs, `turn` has a command alive in it.
    pub fn run_in_session(
        &self,
        session_id: &str,
        trust: Trust,
        event: HookEvent,
        subject: &str,
        input: &Value,
        turn: &CancelToken,
    ) -> HookOutcome {
        self.dispatch(event, Some((session_id, trust)), subject, input, turn)
    }

    fn dispatch(
        &self,
        event: HookEvent,
        session: Option<(&str, Trust)>,
        subject: &str,
        input: &Value,
        turn: &CancelToken,
    ) -> HookOutcome {
        let mut outcome = HookOutcome::default();
        let mut current = input.clone();
        let matching = self
            .entries
            .iter()
            .filter(|e| e.spec.event == event && e.matcher.matches(subject));
        for entry in matching {
            let started = Instant::now();
            let answer = match &entry.spec.action {
                HookAction::Static(r) => Ok(Verdict::from_return(r)),
                HookAction::Command { command, args } => {
                    let envelope = self.envelope(event, session, subject, &current);
                    let timeout_ms = entry
                        .spec
                        .timeout_ms
                        .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
                        .min(MAX_HOOK_TIMEOUT_MS);
                    let _alive = turn.within(Duration::from_millis(timeout_ms), Alive::Command);
                    run_command(entry, command, args, &envelope, timeout_ms)
                        .and_then(|done| done.verdict(event))
                }
            };
            let mut run = HookRun {
                event,
                source: entry.source.clone(),
                result: HookResult::Allowed,
                detail: None,
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            };
            let verdict = match answer {
                Ok(verdict) => verdict,
                Err(failure) => {
                    let why = self.redactor.redact(&failure.message);
                    let closes =
                        entry.spec.fail_policy == FailPolicy::FailClosed && event.can_block();
                    run.result = if failure.timed_out {
                        HookResult::TimedOut
                    } else {
                        HookResult::Failed
                    };
                    let settled = if closes {
                        "failed closed"
                    } else {
                        "failed open"
                    };
                    run.detail = Some(format!("{why} ({settled})"));
                    outcome.runs.push(run);
                    if closes {
                        outcome.blocked = Some(format!("hook failed closed: {why}"));
                        return outcome;
                    }
                    continue;
                }
            };
            outcome.injected_context.extend(
                verdict
                    .context
                    .iter()
                    .map(|c| self.redactor.redact(c.trim()))
                    .filter(|c| !c.is_empty()),
            );
            if let Some(reason) = verdict.block {
                let reason = self.redactor.redact(&reason);
                if event.can_block() {
                    run.result = HookResult::Blocked;
                    run.detail = Some(reason.clone());
                    outcome.runs.push(run);
                    outcome.blocked = Some(reason);
                    return outcome;
                }
                run.detail = Some(format!(
                    "block ignored ({reason}): `{}` hooks cannot block",
                    event.name()
                ));
                outcome.runs.push(run);
                continue;
            }
            let mut mutated = false;
            if let Some(change) = verdict.args {
                current = match change {
                    ArgsChange::Merge(patch) => merge(&current, &patch),
                    ArgsChange::Replace(args) => args,
                };
                outcome.args = Some(current.clone());
                mutated = true;
            }
            if let Some(content) = verdict.content {
                outcome.content = Some(content);
                mutated = true;
            }
            if mutated {
                run.result = HookResult::Mutated;
            }
            run.detail = verdict.note.map(|n| self.redactor.redact(&n));
            outcome.runs.push(run);
        }
        outcome
    }

    /// The stdin payload: Ouro's `event`/`subject`/`input`, plus the fields Claude Code and
    /// Copilot CLI hooks read, all redacted.
    fn envelope(
        &self,
        event: HookEvent,
        session: Option<(&str, Trust)>,
        subject: &str,
        input: &Value,
    ) -> Value {
        let mut map = Map::new();
        map.insert("event".into(), json!(event.name()));
        map.insert("subject".into(), json!(subject));
        map.insert("input".into(), input.clone());
        map.insert("hook_event_name".into(), json!(event.compat_name()));
        if let Some((id, trust)) = session {
            map.insert("session_id".into(), json!(id));
            map.insert("trust".into(), json!(trust.as_str()));
        }
        match event {
            HookEvent::PreToolUse => {
                map.insert("tool_name".into(), json!(subject));
                map.insert("tool_input".into(), input.clone());
            }
            HookEvent::PostToolUse => {
                map.insert("tool_name".into(), json!(subject));
                if let Some(chat) = input.get("chat") {
                    map.insert("chat".into(), chat.clone());
                }
                let args = input.get("args").cloned().unwrap_or(Value::Null);
                map.insert("tool_input".into(), args);
                map.insert(
                    "tool_response".into(),
                    json!({"content": input.get("content"), "is_error": input.get("is_error")}),
                );
            }
            HookEvent::TurnStart => {
                if let Some(prompt) = input.get("prompt") {
                    map.insert("prompt".into(), prompt.clone());
                }
            }
            HookEvent::SessionStart | HookEvent::SessionEnd | HookEvent::TurnEnd => {}
        }
        self.redactor.redact_value(&Value::Object(map))
    }
}

fn validate_static(spec: &HookSpec) -> Result<(), HookConfigError> {
    if let HookAction::Static(r) = &spec.action
        && !matches!(
            r.decision.as_str(),
            "allow" | "approve" | "block" | "deny" | "mutate"
        )
    {
        return Err(invalid(format!(
            "decision `{}` must be allow, block or mutate",
            r.decision
        )));
    }
    Ok(())
}

/// The program and arguments that run a shell hook's script on this platform.
fn shell_command(hook: &Map<String, Value>) -> Option<(String, Vec<String>)> {
    let field = |k: &str| {
        hook.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if cfg!(windows) {
        if let Some(script) = field("powershell") {
            let args = ["-NoProfile", "-NonInteractive", "-Command"];
            let mut args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            args.push(script);
            return Some(("powershell".into(), args));
        }
        return field("command").map(|script| ("cmd".into(), vec!["/C".into(), script]));
    }
    let script = field("bash").or_else(|| field("command"))?;
    let shell = if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    Some((shell.into(), vec!["-c".into(), script]))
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

enum ArgsChange {
    /// Ouro's `mutated_args`: keys merge into the arguments.
    Merge(Value),
    /// Claude Code's `updatedInput` and Copilot CLI's `modifiedArgs`: the new arguments.
    Replace(Value),
}

/// One hook's answer, whatever dialect it spoke.
#[derive(Default)]
struct Verdict {
    block: Option<String>,
    args: Option<ArgsChange>,
    content: Option<String>,
    context: Vec<String>,
    note: Option<String>,
}

impl Verdict {
    fn from_return(r: &HookReturn) -> Self {
        let blocks = matches!(r.decision.as_str(), "block" | "deny");
        Self {
            block: blocks.then(|| {
                r.reason
                    .clone()
                    .unwrap_or_else(|| DEFAULT_BLOCK_REASON.into())
            }),
            args: r.mutated_args.clone().map(ArgsChange::Merge),
            content: r.mutated_content.clone(),
            context: r.injected_context.iter().cloned().collect(),
            note: None,
        }
    }

    fn from_stdout(event: HookEvent, stdout: &str) -> Result<Self, String> {
        let text = stdout.trim();
        if text.is_empty() {
            return Ok(Self::default());
        }
        let parsed = serde_json::from_str::<Value>(text)
            .ok()
            .or_else(|| last_line_object(text));
        match parsed {
            Some(Value::Object(map)) => Self::from_object(&map),
            _ if event.text_is_context() => Ok(Self {
                context: vec![text.to_string()],
                ..Self::default()
            }),
            _ => Err(format!(
                "bad hook output: expected one JSON object, got `{}`",
                excerpt(text, 120)
            )),
        }
    }

    fn from_object(map: &Map<String, Value>) -> Result<Self, String> {
        let specific = map.get("hookSpecificOutput").and_then(Value::as_object);
        let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
        let mut decisions = Vec::new();
        for (key, value) in [
            (
                "permissionDecision",
                specific.and_then(|s| s.get("permissionDecision")),
            ),
            ("permissionDecision", map.get("permissionDecision")),
            ("decision", map.get("decision")),
        ] {
            match value {
                None | Some(Value::Null) => {}
                Some(Value::String(d)) => decisions.push(d.as_str()),
                Some(_) => return Err(format!("bad hook output: `{key}` must be a string")),
            }
        }
        let (mut blocks, mut asks) = (false, false);
        for decision in decisions {
            match decision {
                "allow" | "approve" | "mutate" => {}
                "block" | "deny" => blocks = true,
                "ask" => asks = true,
                other => {
                    return Err(format!(
                        "bad hook output: decision `{other}` must be allow, deny, ask, block or mutate"
                    ));
                }
            }
        }
        let mut reason = text(specific.and_then(|s| s.get("permissionDecisionReason")))
            .or_else(|| text(map.get("permissionDecisionReason")))
            .or_else(|| text(map.get("reason")));
        if map.get("continue").and_then(Value::as_bool) == Some(false) {
            blocks = true;
            reason = reason.or_else(|| text(map.get("stopReason")));
        }
        let block = if blocks {
            Some(reason.unwrap_or_else(|| DEFAULT_BLOCK_REASON.into()))
        } else if asks {
            Some(match reason {
                Some(r) => format!("needs confirmation: {r}"),
                None => "needs confirmation".into(),
            })
        } else {
            None
        };
        let mut context: Vec<String> = Vec::new();
        for value in [
            specific.and_then(|s| s.get("additionalContext")),
            map.get("additionalContext"),
            map.get("injected_context"),
        ] {
            if let Some(c) = text(value)
                && !context.contains(&c)
            {
                context.push(c);
            }
        }
        let replaced = specific
            .and_then(|s| s.get("updatedInput"))
            .or_else(|| map.get("modifiedArgs"))
            .filter(|v| !v.is_null());
        let args = match (replaced, map.get("mutated_args").filter(|v| !v.is_null())) {
            (Some(args), _) => Some(ArgsChange::Replace(args.clone())),
            (None, Some(patch)) => Some(ArgsChange::Merge(patch.clone())),
            (None, None) => None,
        };
        let content = text(map.get("mutated_content")).or_else(|| {
            text(
                map.get("modifiedResult")
                    .and_then(|r| r.get("textResultForLlm")),
            )
        });
        let note = text(map.get("systemMessage")).map(|m| format!("message for the user: {m}"));
        Ok(Self {
            block,
            args,
            content,
            context,
            note,
        })
    }
}

/// The last line of `text`, when it alone is a JSON object: a hook's answer after its progress
/// lines.
fn last_line_object(text: &str) -> Option<Value> {
    let last = text.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    if !last.starts_with('{') {
        return None;
    }
    serde_json::from_str::<Value>(last)
        .ok()
        .filter(Value::is_object)
}

/// At most `max` characters of `text`, marked when cut.
fn excerpt(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

/// Why a hook produced no answer.
struct Failure {
    message: String,
    timed_out: bool,
}

impl Failure {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timed_out: false,
        }
    }

    fn timed_out(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timed_out: true,
        }
    }
}

/// A command hook that exited in time.
struct Finished {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Finished {
    fn verdict(self, event: HookEvent) -> Result<Verdict, Failure> {
        let stderr = self.stderr.trim();
        match self.status.code() {
            Some(0) => Verdict::from_stdout(event, &self.stdout).map_err(Failure::failed),
            Some(2) => Ok(Verdict {
                block: Some(if stderr.is_empty() {
                    "hook exited with code 2".to_string()
                } else {
                    excerpt(stderr, STDERR_EXCERPT_CHARS)
                }),
                ..Verdict::default()
            }),
            code => {
                let status = match code {
                    Some(code) => format!("hook exited with code {code}"),
                    None => "hook was stopped by a signal".to_string(),
                };
                Err(Failure::failed(if stderr.is_empty() {
                    status
                } else {
                    format!("{status}: {}", excerpt(stderr, STDERR_EXCERPT_CHARS))
                }))
            }
        }
    }
}

type Pipe = Receiver<Result<Vec<u8>, String>>;

fn run_command(
    entry: &Entry,
    command: &str,
    args: &[String],
    envelope: &Value,
    timeout_ms: u64,
) -> Result<Finished, Failure> {
    let mut cmd = Command::new(entry.program(command));
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = &entry.cwd {
        cmd.current_dir(dir);
    }
    for (key, value) in &entry.env {
        cmd.env(key, value);
    }
    own_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| Failure::failed(format!("cannot start `{command}`: {e}")))?;
    let identity = child_identity(&child).map_err(|error| {
        let _ = child.kill();
        let _ = child.wait();
        Failure::failed(format!("cannot identify `{command}`: {error}"))
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = envelope.to_string();
        if cfg!(windows) {
            // A hook reads its input in the console's character set, and every one has ASCII.
            payload = ascii_json(&payload);
        }
        // A hook that never reads stdin is fine: the write fails once it exits.
        std::thread::spawn(move || {
            let _ = stdin.write_all(payload.as_bytes());
        });
    }
    let stdout = read_pipe(child.stdout.take(), MAX_HOOK_OUTPUT_BYTES, true);
    let stderr = read_pipe(child.stderr.take(), MAX_HOOK_STDERR_BYTES, false);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut early = None;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if early.is_none()
            && let Ok(read) = stdout.try_recv()
        {
            if let Err(why) = read {
                stop_process_group(&mut child, &identity);
                return Err(Failure::failed(why));
            }
            early = Some(read);
        }
        match peek_child(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop_process_group(&mut child, &identity);
                return Err(Failure::failed(format!("cannot wait for `{command}`: {e}")));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            stop_process_group(&mut child, &identity);
            return Err(Failure::timed_out(format!(
                "timed out after {timeout_ms} ms"
            )));
        }
        std::thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(MAX_POLL);
    };
    let out = match early {
        Some(read) => read,
        None => match stdout.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(read) => read,
            Err(_) => {
                stop_process_group(&mut child, &identity);
                return Err(Failure::timed_out(format!(
                    "timed out after {timeout_ms} ms: the hook exited, but a process it started kept its output open"
                )));
            }
        },
    };
    let _ = child.wait();
    let out = out.map_err(Failure::failed)?;
    let stdout =
        crate::console::read(&out).ok_or_else(|| Failure::failed("hook output is not UTF-8"))?;
    let stderr = stderr
        .recv_timeout(STDERR_GRACE)
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    Ok(Finished {
        status,
        stdout,
        stderr: crate::console::read_lossy(&stderr),
    })
}

/// The same JSON with every letter past ASCII written as `\uXXXX`. In JSON those are only in
/// strings.
fn ascii_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Reads a pipe to its end on its own thread. Past `cap` bytes a `strict` pipe is an error;
/// any other keeps the first `cap` bytes and drains the rest so the writer never stalls.
fn read_pipe<R: Read + Send + 'static>(pipe: Option<R>, cap: usize, strict: bool) -> Pipe {
    let (tx, rx) = mpsc::channel();
    let Some(mut pipe) = pipe else {
        let _ = tx.send(Ok(Vec::new()));
        return rx;
    };
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let read = (&mut pipe).take(cap as u64 + 1).read_to_end(&mut buf);
        let result = match read {
            Err(e) => Err(format!("cannot read hook output: {e}")),
            Ok(_) if buf.len() > cap && strict => Err(format!("hook output exceeded {cap} bytes")),
            Ok(_) => {
                if buf.len() > cap {
                    buf.truncate(crate::console::before_cut(&buf[..cap]).len());
                    let _ = std::io::copy(&mut pipe, &mut std::io::sink());
                }
                Ok(buf)
            }
        };
        let _ = tx.send(result);
    });
    rx
}

pub struct ChildIdentity {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    inner: crate::process_tree::ChildIdentity,
}

pub fn child_identity(child: &Child) -> std::io::Result<ChildIdentity> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::process_tree::child_identity(child).map(|inner| ChildIdentity { inner })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = child;
        Ok(ChildIdentity {})
    }
}

/// Signals the original launcher and its workers without synchronously reaping it.
pub fn signal_process_group(child: &mut Child, _identity: &ChildIdentity) -> std::io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::process_tree::stop_child(child, &_identity.inner)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if child.try_wait()?.is_some() {
            return Ok(false);
        }
        kill_group(child.id());
        child.kill().map(|()| true)
    }
}

/// Stops a child launched with [`own_process_group`] and everything it started, then reaps it.
pub fn stop_process_group(child: &mut Child, _identity: &ChildIdentity) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if !matches!(
            crate::process_tree::stop_child(child, &_identity.inner),
            Ok(false)
        ) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        kill_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub fn peek_child(child: &mut Child) -> std::io::Result<Option<std::process::ExitStatus>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::process_tree::try_wait(child)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        child.try_wait()
    }
}

#[cfg(unix)]
pub fn own_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
pub fn own_process_group(_cmd: &mut Command) {}

/// Stops the group even when the launcher exited but its children kept the pipes open.
#[cfg(unix)]
pub fn kill_group(pid: u32) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = crate::process_tree::Workers::stop(pid).finish_tree();
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let group = format!("-{pid}");
        for kill in ["/bin/kill", "/usr/bin/kill"] {
            let sent = Command::new(kill)
                .args(["-s", "KILL", "--", &group])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if sent.is_ok_and(|status| status.success()) {
                return;
            }
        }
    }
}

#[cfg(windows)]
pub fn kill_group(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(any(unix, windows)))]
pub fn kill_group(_pid: u32) {}
