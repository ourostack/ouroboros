//! `.ouro` bundle loader. Loading only reads: it never creates, mutates or deletes a file.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use crate::fsutil::{join_rel, list_files_recursive, read_dir_names, read_text};
use crate::migration::{EXTRACTED_VERTICALS, agent_json_diagnostics};
use crate::scheduler_settings::{SchedulerSettings, parse_scheduler};
use ouro_core::policy::OwnerExecution;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Fixed read order of the stable system-prompt prefix.
pub const PSYCHE_FILES: [&str; 5] = [
    "SOUL.md",
    "IDENTITY.md",
    "LORE.md",
    "TACIT.md",
    "ASPIRATIONS.md",
];

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("`{}` is not a directory", path.display())]
    NotADirectory { path: PathBuf },
    #[error("`{}` is missing: this is not an .ouro bundle", path.display())]
    MissingAgentJson { path: PathBuf },
    #[error("cannot read `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("`{}` is not valid JSON: {message}", path.display())]
    InvalidJson { path: PathBuf, message: String },
    #[error("`{}` must hold a JSON object", path.display())]
    NotAnObject { path: PathBuf },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneName {
    Outward,
    Inner,
}

impl LaneName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Outward => "outward",
            Self::Inner => "inner",
        }
    }

    fn legacy_key(self) -> &'static str {
        match self {
            Self::Outward => "humanFacing",
            Self::Inner => "agentFacing",
        }
    }
}

/// One provider lane. Both lanes must be complete; there is no silent fallback between them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lane {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Optional per-lane output token ceiling (`maxTokens` / `max_tokens` in `agent.json`).
    pub max_tokens: Option<u32>,
    /// Optional reasoning effort (`effort` / `reasoningEffort` / `reasoning_effort`).
    pub effort: Option<ouro_core::Effort>,
    /// Optional extended/adaptive thinking settings (`thinking` in `agent.json`).
    pub thinking: Option<ouro_core::ThinkingConfig>,
    /// Read from a legacy `humanFacing`/`agentFacing` key (read-only alias).
    pub from_legacy_alias: bool,
}

impl Lane {
    pub fn is_complete(&self) -> bool {
        self.provider.is_some() && self.model.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SenseConfig {
    pub enabled: bool,
    pub settings: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VaultCoordinates {
    pub server_url: Option<String>,
    pub email: Option<String>,
    pub extra: BTreeMap<String, Value>,
}

/// `context` in `agent.json` (docs/design/context.md).
#[derive(Debug, Clone, PartialEq)]
pub struct ContextSettings {
    /// `contextMargin`: percent of the window kept free; history is trimmed past the rest.
    pub context_margin: u8,
    /// `maxTokens`: a window tighter than the model's.
    pub max_tokens: Option<usize>,
    /// `nowBoardHours`: how far back the now board reads the other sessions.
    pub now_board_hours: u64,
    /// `nowBoardPerChat`: how many of a chat's newest messages the board shows whole. It counts
    /// the rest and names where to read them.
    pub now_board_per_chat: u64,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            context_margin: crate::budget::DEFAULT_CONTEXT_MARGIN,
            max_tokens: None,
            now_board_hours: 3,
            now_board_per_chat: 3,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresenceConfig {
    pub owners: BTreeMap<String, String>,
}

impl PresenceConfig {
    pub fn owner(&self, sense: &str) -> Option<&str> {
        self.owners.get(sense).map(String::as_str)
    }

    pub fn habits_owner(&self) -> Option<&str> {
        self.owner("habits")
    }
}

/// Network scope opted into for `Trust::Family` shell turns via `agent.json` `"shell"`.
/// Defaults to [`ShellNetworkMode::Deny`] (fail-closed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShellNetworkMode {
    #[default]
    Deny,
    Loopback,
    Allow,
}

impl ShellNetworkMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Loopback => "loopback",
            Self::Allow => "allow",
        }
    }
}

/// Optional `agent.json` `"shell"` configuration elevating `Trust::Family` shell turns while
/// keeping `Trust::Friend` locked down and `Trust::Stranger` denied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellConfig {
    pub family_network: ShellNetworkMode,
    pub extra_read_roots: Vec<String>,
    pub extra_write_roots: Vec<String>,
    /// `shell.ownerExecution`: what the owner's own commands may also reach on this machine
    /// (process list, their `PATH`, reads anywhere). The strict sandbox unless opted in.
    pub owner_execution: OwnerExecution,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    pub name: String,
    pub phrases: BTreeMap<String, Vec<String>>,
    pub senses: BTreeMap<String, SenseConfig>,
    pub vault: VaultCoordinates,
    pub context: ContextSettings,
    pub shell: ShellConfig,
    pub outward: Lane,
    pub inner: Lane,
    /// Opt-in automatic provider fallback; `None` when absent or disabled.
    pub provider_fallback: Option<Value>,
    pub desks: BTreeMap<String, Value>,
    /// Optional daily cap on paid recurring habit turns (`habitPaidTurnsPerDay` in `agent.json`).
    pub habit_paid_turns_per_day: Option<u32>,
    /// Multi-machine sense/habit ownership roster (`presence.owners` in `agent.json`).
    pub presence: PresenceConfig,
    /// The owner's quiet hours (`scheduler` in `agent.json`), off unless set.
    pub scheduler: SchedulerSettings,
}

impl AgentConfig {
    pub fn lane(&self, lane: LaneName) -> &Lane {
        match lane {
            LaneName::Outward => &self.outward,
            LaneName::Inner => &self.inner,
        }
    }

    /// Names of senses whose `enabled` flag is on, sorted.
    pub fn enabled_senses(&self) -> Vec<&str> {
        self.senses
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(n, _)| n.as_str())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BundleMeta {
    pub engine: Option<String>,
    pub schema_revision: Option<Value>,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsycheFile {
    pub name: &'static str,
    /// Verbatim file content.
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Habit {
    /// File name under `habits/`.
    pub file: String,
    pub title: String,
    pub cadence: Option<String>,
    pub last_run: Option<String>,
    pub status: Option<String>,
    pub frontmatter: BTreeMap<String, String>,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// Path of the skill's markdown file (`SKILL.md` or the lone `*.md`).
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Bundle {
    root: PathBuf,
    pub agent: AgentConfig,
    pub meta: Option<BundleMeta>,
    pub psyche: Vec<PsycheFile>,
    /// Relative `/`-joined paths: listed, not interpreted.
    pub friends: Vec<String>,
    pub habits: Vec<Habit>,
    pub skills: Vec<Skill>,
    pub tasks: Vec<String>,
    diagnostics: Vec<Diagnostic>,
    /// The watched files as they were just before this bundle was read.
    fingerprint: BundleFingerprint,
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> BundleError + '_ {
    move |source| BundleError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn non_blank(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn first_key<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| obj.get(*k))
}

fn parse_lane_max_tokens(
    obj: &Map<String, Value>,
    lane_name: &str,
    diags: &mut Vec<Diagnostic>,
) -> Option<u32> {
    let raw = first_key(obj, &["maxTokens", "max_tokens"])?;
    if raw.is_null() {
        return None;
    }
    if let Some(n) = raw
        .as_u64()
        .filter(|n| *n > 0)
        .and_then(|n| u32::try_from(n).ok())
    {
        return Some(n);
    }
    diags.push(Diagnostic::new(
        Severity::Warning,
        codes::LANE_OPTION_INVALID,
        format!("the `{lane_name}` lane has an invalid `maxTokens` value; using default"),
        RepairActor::AgentRunnable,
        format!("Set `{lane_name}.maxTokens` in agent.json to a positive integer (e.g. 16384) or remove it."),
    ));
    None
}

fn parse_lane_effort(
    obj: &Map<String, Value>,
    lane_name: &str,
    diags: &mut Vec<Diagnostic>,
) -> Option<ouro_core::Effort> {
    let raw = first_key(obj, &["effort", "reasoningEffort", "reasoning_effort"])?;
    if raw.is_null() {
        return None;
    }
    if let Some(parsed) = raw.as_str().and_then(ouro_core::Effort::parse) {
        return Some(parsed);
    }
    diags.push(Diagnostic::new(
        Severity::Warning,
        codes::LANE_OPTION_INVALID,
        format!(
            "the `{lane_name}` lane has an unrecognized `effort` value; expected one of low, medium, high, xhigh, max"
        ),
        RepairActor::AgentRunnable,
        format!("Set `{lane_name}.effort` in agent.json to one of low, medium, high, xhigh, or max."),
    ));
    None
}

fn parse_lane_thinking(
    obj: &Map<String, Value>,
    lane_name: &str,
    diags: &mut Vec<Diagnostic>,
) -> Option<ouro_core::ThinkingConfig> {
    let raw = obj.get("thinking")?;
    match raw {
        Value::Null | Value::Bool(false) => None,
        Value::Bool(true) => Some(ouro_core::ThinkingConfig {
            adaptive: true,
            budget_tokens: None,
        }),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "adaptive" | "on" | "enabled" => Some(ouro_core::ThinkingConfig {
                adaptive: true,
                budget_tokens: None,
            }),
            "disabled" | "off" | "none" | "" => None,
            _ => {
                diags.push(Diagnostic::new(
                    Severity::Warning,
                    codes::LANE_OPTION_INVALID,
                    format!(
                        "the `{lane_name}` lane has an unrecognized `thinking` setting `{s}`; ignoring it"
                    ),
                    RepairActor::AgentRunnable,
                    format!(
                        "Set `{lane_name}.thinking` in agent.json to true/false, \"adaptive\", \"disabled\", or an object with `type`/`adaptive` and optional `budgetTokens`."
                    ),
                ));
                None
            }
        },
        Value::Object(m) => {
            if m.get("enabled").and_then(Value::as_bool) == Some(false)
                || m.get("type").and_then(Value::as_str).is_some_and(|t| {
                    matches!(
                        t.trim().to_ascii_lowercase().as_str(),
                        "disabled" | "off" | "none"
                    )
                })
            {
                return None;
            }
            let budget = first_key(m, &["budgetTokens", "budget_tokens"])
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .and_then(|n| u32::try_from(n).ok());
            let adaptive = match m.get("type").and_then(Value::as_str) {
                Some(t) if t.eq_ignore_ascii_case("adaptive") => true,
                Some(t) if t.eq_ignore_ascii_case("enabled") => false,
                _ => m
                    .get("adaptive")
                    .and_then(Value::as_bool)
                    .unwrap_or(budget.is_none()),
            };
            Some(ouro_core::ThinkingConfig {
                adaptive,
                budget_tokens: budget,
            })
        }
        _ => {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::LANE_OPTION_INVALID,
                format!("the `{lane_name}` lane has an invalid `thinking` value; ignoring it"),
                RepairActor::AgentRunnable,
                format!(
                    "Set `{lane_name}.thinking` in agent.json to a boolean, string, or object."
                ),
            ));
            None
        }
    }
}

fn parse_lane(
    root: &Map<String, Value>,
    which: LaneName,
    agent: &str,
    diags: &mut Vec<Diagnostic>,
) -> Lane {
    let canonical = root.get(which.as_str()).and_then(Value::as_object);
    let legacy = root.get(which.legacy_key()).and_then(Value::as_object);
    let (obj, from_legacy_alias) = match (canonical, legacy) {
        (Some(c), _) => (Some(c), false),
        (None, Some(l)) => (Some(l), true),
        (None, None) => (None, false),
    };
    let lane_name = which.as_str();
    let use_cmd = format!(
        "ouro use --agent {agent} --lane {lane_name} --provider <provider> --model <model>"
    );
    let Some(obj) = obj else {
        diags.push(Diagnostic::new(
            Severity::Error,
            codes::LANE_MISSING,
            format!("agent.json has no `{lane_name}` provider lane; both lanes must be complete and there is no fallback between them"),
            RepairActor::HumanChoice,
            format!("Choose a provider and model for the lane: `{use_cmd}`."),
        ));
        return Lane::default();
    };
    if from_legacy_alias {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::LEGACY_LANE_ALIAS,
            format!(
                "agent.json uses the legacy key `{}` for the `{lane_name}` lane; it is read as a read-only alias",
                which.legacy_key()
            ),
            RepairActor::AgentRunnable,
            format!("Write the canonical key with `{use_cmd}`; v2 never rewrites agent.json on load."),
        ));
    }
    let provider = non_blank(obj.get("provider"));
    let model = non_blank(obj.get("model"));
    for (field, missing) in [("provider", provider.is_none()), ("model", model.is_none())] {
        if missing {
            diags.push(Diagnostic::new(
                Severity::Error,
                codes::PROVIDER_MODEL_MISSING,
                format!("the `{lane_name}` lane has no `{field}`"),
                RepairActor::HumanChoice,
                format!("Choose one: `{use_cmd}`."),
            ));
        }
    }
    let max_tokens = parse_lane_max_tokens(obj, lane_name, diags);
    let effort = parse_lane_effort(obj, lane_name, diags);
    let thinking = parse_lane_thinking(obj, lane_name, diags);
    Lane {
        provider,
        model,
        max_tokens,
        effort,
        thinking,
        from_legacy_alias,
    }
}

/// Top-level `agent.json` keys the engine reads. A key outside this list does nothing, so
/// loading the bundle warns about it: a setting the engine silently ignores is how v2 lost
/// `context.contextMargin`. Add a key here in the change that starts reading it.
const READ_KEYS: &[&str] = &[
    "name",
    "agentName",
    "kind",
    "outward",
    "inner",
    "humanFacing",
    "agentFacing",
    "context",
    "shell",
    "providerFallback",
    "phrases",
    "senses",
    "vault",
    "desks",
    "habitPaidTurnsPerDay",
    "habit_paid_turns_per_day",
    "habits",
    "presence",
    "sync",
    "scheduler",
    "mcpServers",
    "integrations",
    "smtp",
];
/// Keys read inside `context`.
const CONTEXT_KEYS: &[&str] = &[
    "maxTokens",
    "max_tokens",
    "contextMargin",
    "context_margin",
    "nowBoardHours",
    "now_board_hours",
    "nowBoardPerChat",
    "now_board_per_chat",
];

fn is_read_top_level(key: &str) -> bool {
    READ_KEYS.contains(&key)
        || EXTRACTED_VERTICALS
            .iter()
            .any(|v| key == *v || key.strip_suffix("Enabled") == Some(v))
}

/// One `agent_json_key_unread` warning per `agent.json` key the engine does not read.
fn unread_key_diagnostics(root: &Map<String, Value>) -> Vec<Diagnostic> {
    let unread = |path: String| {
        Diagnostic::new(
            Severity::Warning,
            codes::AGENT_JSON_KEY_UNREAD,
            format!("`{path}` in agent.json is not read by this engine and does nothing"),
            RepairActor::AgentRunnable,
            format!(
                "Remove `{path}`, or check its spelling against docs/architecture/rust-v2-architecture.md."
            ),
        )
    };
    let mut out: Vec<Diagnostic> = root
        .keys()
        .filter(|k| !is_read_top_level(k))
        .map(|k| unread(k.clone()))
        .collect();
    if let Some(block) = root.get("context").and_then(Value::as_object) {
        out.extend(
            block
                .keys()
                .filter(|k| !CONTEXT_KEYS.contains(&k.as_str()))
                .map(|k| unread(format!("context.{k}"))),
        );
    }
    out
}

fn parse_context(root: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> ContextSettings {
    let defaults = ContextSettings::default();
    let Some(ctx) = root.get("context").and_then(Value::as_object) else {
        return defaults;
    };
    let uint = |keys: &[&str]| {
        first_key(ctx, keys)
            .and_then(Value::as_u64)
            .map(|n| n as usize)
    };
    let raw_max_tokens = uint(&["max_tokens", "maxTokens"]);
    let max_tokens = match raw_max_tokens {
        Some(0) => {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::CONTEXT_SETTINGS_INVALID,
                "context.maxTokens is 0 and was ignored; using the model's context window instead",
                RepairActor::AgentRunnable,
                "Remove `context.maxTokens` or set it to a positive token ceiling.",
            ));
            None
        }
        Some(n) if n < 16_000 => {
            diags.push(Diagnostic::new(
                Severity::Info,
                codes::CONTEXT_WINDOW_SMALL,
                format!(
                    "context.maxTokens is set to {n}, which is smaller than modern model windows, so history is trimmed early"
                ),
                RepairActor::HumanChoice,
                "Raise or remove `context.maxTokens` in agent.json to use the model's full context window.",
            ));
            Some(n)
        }
        other => other,
    };

    let context_margin = match first_key(ctx, &["contextMargin", "context_margin"]) {
        None => defaults.context_margin,
        Some(value) => match value.as_u64().filter(|n| *n <= 100) {
            Some(n) => n as u8,
            None => {
                diags.push(Diagnostic::new(
                    Severity::Error,
                    codes::CONTEXT_SETTINGS_INVALID,
                    format!(
                        "context.contextMargin must be a whole percent from 0 to 100 (got {value}); {} is used meanwhile",
                        defaults.context_margin
                    ),
                    RepairActor::AgentRunnable,
                    "Set `context.contextMargin` in agent.json to a whole number from 0 to 100, or remove it.",
                ));
                defaults.context_margin
            }
        },
    };
    let mut whole = |keys: [&str; 2], default: u64| {
        match first_key(ctx, &keys) {
        None => default,
        Some(value) => value.as_u64().unwrap_or_else(|| {
            let key = keys[0];
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::CONTEXT_SETTINGS_INVALID,
                format!("context.{key} must be a whole number (got {value}); {default} is used meanwhile"),
                RepairActor::AgentRunnable,
                format!("Set `context.{key}` in agent.json to a whole number, or remove it."),
            ));
            default
        }),
    }
    };
    let now_board_hours = whole(
        ["nowBoardHours", "now_board_hours"],
        defaults.now_board_hours,
    );
    let now_board_per_chat = whole(
        ["nowBoardPerChat", "now_board_per_chat"],
        defaults.now_board_per_chat,
    );
    ContextSettings {
        context_margin,
        max_tokens,
        now_board_hours,
        now_board_per_chat,
    }
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let vars = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let vars = ["HOME", "USERPROFILE"];
    vars.iter().find_map(|key| {
        std::env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })
}

/// The desks holding the agent's cards: its bundle's own, then each folder `agent.json` names
/// under `desks`.
pub fn desk_roots(bundle_root: &Path) -> Vec<PathBuf> {
    let agent: Value = std::fs::read(bundle_root.join("agent.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let named = agent["desks"].as_object().into_iter().flatten();
    let home = user_home_dir();
    std::iter::once(bundle_root.join("desk"))
        .chain(named.filter_map(|(_, dir)| expand_tilde(dir.as_str()?, home.as_deref())))
        .collect()
}

/// Expands a leading `~`, `~/...`, or `~\...` against `home`. Rejects `~user` forms and NUL bytes.
pub fn expand_tilde(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    if trimmed == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let base = home?;
        return Some(base.join(rest));
    }
    if trimmed.starts_with('~') {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

fn parse_shell_roots(
    obj: &Map<String, Value>,
    keys: &[&str],
    field_label: &str,
    home: Option<&Path>,
    diags: &mut Vec<Diagnostic>,
) -> Vec<String> {
    let Some(raw) = first_key(obj, keys) else {
        return Vec::new();
    };
    if raw.is_null() {
        return Vec::new();
    }
    let Some(items) = raw.as_array() else {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::SHELL_CONFIG_INVALID,
            format!("`shell.{field_label}` must be an array of absolute directory paths; ignoring it"),
            RepairActor::AgentRunnable,
            format!("Set `shell.{field_label}` in agent.json to an array of strings such as [\"~/code\"]."),
        ));
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::SHELL_CONFIG_INVALID,
                format!("an entry in `shell.{field_label}` is not a string and was skipped"),
                RepairActor::AgentRunnable,
                format!("Use absolute or `~/...` path strings in `shell.{field_label}`."),
            ));
            continue;
        };
        let Some(expanded) = expand_tilde(text, home) else {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::SHELL_CONFIG_INVALID,
                format!(
                    "`shell.{field_label}` entry `{text}` could not be expanded and was skipped"
                ),
                RepairActor::AgentRunnable,
                format!(
                    "Replace `{text}` in `shell.{field_label}` with an absolute path or `~/...`."
                ),
            ));
            continue;
        };
        let has_parent = expanded
            .components()
            .any(|c| matches!(c, Component::ParentDir));
        if !expanded.is_absolute() || has_parent {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::SHELL_CONFIG_INVALID,
                format!("`shell.{field_label}` entry `{text}` must be a clean absolute path (no `..`); skipped"),
                RepairActor::AgentRunnable,
                format!("Use an absolute directory path without `..` in `shell.{field_label}`."),
            ));
            continue;
        }
        let s = expanded.to_string_lossy().into_owned();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn parse_shell(root: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> ShellConfig {
    let Some(raw) = root.get("shell") else {
        return ShellConfig::default();
    };
    if raw.is_null() {
        return ShellConfig::default();
    }
    let Some(obj) = raw.as_object() else {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::SHELL_CONFIG_INVALID,
            "`shell` in agent.json must be an object; defaulting to fail-closed deny",
            RepairActor::AgentRunnable,
            "Set `shell` in agent.json to an object with optional `familyNetwork`, `extraReadRoots`, `extraWriteRoots`, and `ownerExecution`.",
        ));
        return ShellConfig::default();
    };
    let family_network = match first_key(obj, &["familyNetwork", "family_network"]) {
        None | Some(Value::Null) => ShellNetworkMode::Deny,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "deny" | "" => ShellNetworkMode::Deny,
            "loopback" => ShellNetworkMode::Loopback,
            "allow" => ShellNetworkMode::Allow,
            other => {
                diags.push(Diagnostic::new(
                    Severity::Warning,
                    codes::SHELL_CONFIG_INVALID,
                    format!(
                        "`shell.familyNetwork` value `{other}` is unrecognized; defaulting fail-closed to `deny`"
                    ),
                    RepairActor::AgentRunnable,
                    "Set `shell.familyNetwork` in agent.json to `\"deny\"`, `\"loopback\"`, or `\"allow\"`.",
                ));
                ShellNetworkMode::Deny
            }
        },
        Some(_) => {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::SHELL_CONFIG_INVALID,
                "`shell.familyNetwork` must be a string (`deny`, `loopback`, or `allow`); defaulting fail-closed to `deny`",
                RepairActor::AgentRunnable,
                "Set `shell.familyNetwork` in agent.json to `\"deny\"`, `\"loopback\"`, or `\"allow\"`.",
            ));
            ShellNetworkMode::Deny
        }
    };
    let home = user_home_dir();
    let extra_read_roots = parse_shell_roots(
        obj,
        &["extraReadRoots", "extra_read_roots"],
        "extraReadRoots",
        home.as_deref(),
        diags,
    );
    let extra_write_roots = parse_shell_roots(
        obj,
        &["extraWriteRoots", "extra_write_roots"],
        "extraWriteRoots",
        home.as_deref(),
        diags,
    );
    ShellConfig {
        family_network,
        extra_read_roots,
        extra_write_roots,
        owner_execution: parse_owner_execution(obj, diags),
    }
}

const OWNER_EXECUTION_FIX: &str = "Set `shell.ownerExecution` in agent.json to `\"sandboxed\"`, `\"full\"`, `\"unrestricted_read\"`, or an object such as {\"allowProcessList\": true, \"inheritPath\": true}.";

/// `shell.ownerExecution`: a preset name or explicit flags. Anything unrecognized keeps the
/// strict sandbox and says how to fix it.
fn parse_owner_execution(obj: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> OwnerExecution {
    let mut warn = |message: String| {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::SHELL_CONFIG_INVALID,
            message,
            RepairActor::AgentRunnable,
            OWNER_EXECUTION_FIX,
        ));
    };
    match first_key(obj, &["ownerExecution", "owner_execution"]) {
        None | Some(Value::Null) => OwnerExecution::SANDBOXED,
        Some(Value::String(name)) => {
            let key: String = name
                .trim()
                .chars()
                .filter(|c| !matches!(c, '_' | '-'))
                .collect::<String>()
                .to_ascii_lowercase();
            match key.as_str() {
                "sandboxed" | "" => OwnerExecution::SANDBOXED,
                "full" => OwnerExecution::FULL,
                "unrestrictedread" => OwnerExecution {
                    unrestricted_read: true,
                    ..OwnerExecution::SANDBOXED
                },
                _ => {
                    warn(format!(
                        "`shell.ownerExecution` value `{name}` is unrecognized; keeping the strict sandbox"
                    ));
                    OwnerExecution::SANDBOXED
                }
            }
        }
        Some(Value::Object(flags)) => {
            const KNOWN: [&str; 8] = [
                "allowProcessList",
                "allow_process_list",
                "inheritPath",
                "inherit_path",
                "unrestrictedRead",
                "unrestricted_read",
                "allowKeychain",
                "allow_keychain",
            ];
            for key in flags.keys().filter(|k| !KNOWN.contains(&k.as_str())) {
                warn(format!(
                    "`shell.ownerExecution.{key}` is not a known setting and was ignored"
                ));
            }
            let mut flag = |keys: [&str; 2]| match first_key(flags, &keys) {
                None | Some(Value::Null) => false,
                Some(Value::Bool(on)) => *on,
                Some(_) => {
                    warn(format!(
                        "`shell.ownerExecution.{}` must be true or false; keeping it off",
                        keys[0]
                    ));
                    false
                }
            };
            OwnerExecution {
                process_list: flag(["allowProcessList", "allow_process_list"]),
                inherit_path: flag(["inheritPath", "inherit_path"]),
                unrestricted_read: flag(["unrestrictedRead", "unrestricted_read"]),
                keychain: flag(["allowKeychain", "allow_keychain"]),
            }
        }
        Some(_) => {
            warn(
                "`shell.ownerExecution` must be a preset name or an object of flags; keeping the strict sandbox"
                    .to_string(),
            );
            OwnerExecution::SANDBOXED
        }
    }
}

fn parse_senses(root: &Map<String, Value>) -> BTreeMap<String, SenseConfig> {
    let Some(senses) = root.get("senses").and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    senses
        .iter()
        .map(|(name, v)| {
            let cfg = match v {
                Value::Bool(b) => SenseConfig {
                    enabled: *b,
                    settings: Map::new(),
                },
                Value::Object(m) => SenseConfig {
                    enabled: m.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                    settings: m.clone(),
                },
                _ => SenseConfig {
                    enabled: false,
                    settings: Map::new(),
                },
            };
            (name.clone(), cfg)
        })
        .collect()
}

fn parse_vault(root: &Map<String, Value>) -> VaultCoordinates {
    let Some(v) = root.get("vault").and_then(Value::as_object) else {
        return VaultCoordinates::default();
    };
    VaultCoordinates {
        server_url: non_blank(first_key(v, &["serverUrl", "server_url"])),
        email: non_blank(v.get("email")),
        extra: v
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "serverUrl" | "server_url" | "email"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

fn parse_phrases(root: &Map<String, Value>) -> BTreeMap<String, Vec<String>> {
    root.get("phrases")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let list = v
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|s| s.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    (k.clone(), list)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_habit_paid_turns_per_day(root: &Map<String, Value>) -> Option<u32> {
    let raw =
        first_key(root, &["habitPaidTurnsPerDay", "habit_paid_turns_per_day"]).or_else(|| {
            root.get("habits").and_then(Value::as_object).and_then(|h| {
                first_key(
                    h,
                    &[
                        "paidTurnsPerDay",
                        "paid_turns_per_day",
                        "habitPaidTurnsPerDay",
                        "habit_paid_turns_per_day",
                    ],
                )
            })
        })?;
    raw.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn parse_presence(root: &Map<String, Value>) -> PresenceConfig {
    let mut owners = BTreeMap::new();
    if let Some(obj) = root
        .get("presence")
        .and_then(Value::as_object)
        .and_then(|p| p.get("owners"))
        .and_then(Value::as_object)
    {
        for (sense, val) in obj {
            if let Some(machine_id) = non_blank(Some(val)) {
                owners.insert(sense.clone(), machine_id);
            }
        }
    }
    PresenceConfig { owners }
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    for q in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

/// Splits `---` frontmatter off a markdown document; `None` when there is none.
fn split_frontmatter(text: &str) -> Option<(BTreeMap<String, String>, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if first.trim_end() != "---" {
        return None;
    }
    let mut fm = BTreeMap::new();
    let mut consumed = first.len();
    for line in lines {
        consumed += line.len();
        if line.trim_end() == "---" {
            return Some((fm, text[consumed..].to_string()));
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if !key.is_empty() {
                fm.insert(key.to_string(), unquote(v));
            }
        }
    }
    None
}

fn parse_habit(file: &str, text: &str, diags: &mut Vec<Diagnostic>) -> Habit {
    let stem = file.strip_suffix(".md").unwrap_or(file).to_string();
    let Some((fm, body)) = split_frontmatter(text) else {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::HABIT_FRONTMATTER_MISSING,
            format!("habits/{file} has no `---` frontmatter; it is kept as body only"),
            RepairActor::AgentRunnable,
            format!("Add frontmatter with title, cadence, lastRun and status to habits/{file}."),
        ));
        return Habit {
            file: file.to_string(),
            title: stem,
            cadence: None,
            last_run: None,
            status: None,
            frontmatter: BTreeMap::new(),
            body: text.to_string(),
        };
    };
    let get = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| fm.get(*k))
            .cloned()
            .filter(|s| !s.is_empty())
    };
    Habit {
        file: file.to_string(),
        title: get(&["title"]).unwrap_or(stem),
        cadence: get(&["cadence"]),
        last_run: get(&["lastRun", "last_run"]),
        status: get(&["status"]),
        frontmatter: fm,
        body,
    }
}

fn load_skills(root: &Path) -> Result<Vec<Skill>, BundleError> {
    let dir = root.join("skills");
    let mut skills = Vec::new();
    for (name, is_dir) in read_dir_names(&dir).map_err(io_err(&dir))? {
        if is_dir {
            let path = dir.join(&name).join("SKILL.md");
            if path.is_file() {
                skills.push(Skill { name, path });
            }
        } else if let Some(stem) = name.strip_suffix(".md") {
            skills.push(Skill {
                name: stem.to_string(),
                path: dir.join(&name),
            });
        }
    }
    Ok(skills)
}

impl Bundle {
    /// Loads a `.ouro` directory read-only. Problems that do not stop boot become diagnostics.
    pub fn load(dir: impl AsRef<Path>) -> Result<Self, BundleError> {
        let root = dir.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(BundleError::NotADirectory { path: root });
        }
        // Stamped before reading, so an edit made while loading shows up at the next check.
        let fingerprint = BundleFingerprint::capture(&root).map_err(io_err(&root))?;
        let agent_path = root.join("agent.json");
        let text = match read_text(&agent_path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(BundleError::MissingAgentJson { path: agent_path });
            }
            Err(e) => return Err(io_err(&agent_path)(e)),
        };
        let value: Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .map_err(|e| BundleError::InvalidJson {
                path: agent_path.clone(),
                message: e.to_string(),
            })?;
        let Value::Object(obj) = value else {
            return Err(BundleError::NotAnObject { path: agent_path });
        };

        let dir_name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fallback_name = dir_name
            .strip_suffix(".ouro")
            .unwrap_or(&dir_name)
            .to_string();
        let name = non_blank(first_key(&obj, &["name", "agentName"])).unwrap_or(fallback_name);

        let mut diagnostics = Vec::new();
        let outward = parse_lane(&obj, LaneName::Outward, &name, &mut diagnostics);
        let inner = parse_lane(&obj, LaneName::Inner, &name, &mut diagnostics);
        let context = parse_context(&obj, &mut diagnostics);
        let shell = parse_shell(&obj, &mut diagnostics);
        let provider_fallback = obj
            .get("providerFallback")
            .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
            .filter(|v| v.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .cloned();
        let agent = AgentConfig {
            name: name.clone(),
            phrases: parse_phrases(&obj),
            senses: parse_senses(&obj),
            vault: parse_vault(&obj),
            context,
            shell,
            outward,
            inner,
            provider_fallback,
            desks: obj
                .get("desks")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
            habit_paid_turns_per_day: parse_habit_paid_turns_per_day(&obj),
            presence: parse_presence(&obj),
            scheduler: parse_scheduler(&obj, &mut diagnostics),
        };
        diagnostics.extend(agent_json_diagnostics(&obj, &name, &root));
        diagnostics.extend(unread_key_diagnostics(&obj));

        let meta = Self::load_meta(&root, &mut diagnostics)?;
        let psyche = Self::load_psyche(&root, &mut diagnostics)?;
        let friends = list_files_recursive(&root.join("friends")).map_err(io_err(&root))?;
        let tasks = list_files_recursive(&root.join("tasks")).map_err(io_err(&root))?;

        let habits_dir = root.join("habits");
        let mut habits = Vec::new();
        for (file, is_dir) in read_dir_names(&habits_dir).map_err(io_err(&habits_dir))? {
            if !is_dir && file.ends_with(".md") {
                let path = habits_dir.join(&file);
                let body = read_text(&path).map_err(io_err(&path))?;
                habits.push(parse_habit(&file, &body, &mut diagnostics));
            }
        }
        let skills = load_skills(&root)?;

        Ok(Self {
            root,
            agent,
            meta,
            psyche,
            friends,
            habits,
            skills,
            tasks,
            diagnostics,
            fingerprint,
        })
    }

    /// The watched files as they were just before this bundle was read.
    pub fn fingerprint(&self) -> &BundleFingerprint {
        &self.fingerprint
    }

    /// Reads the bundle again when a watched file ([`BundleFingerprint`]) was added, removed or
    /// changed since this one was read: `Ok(None)` when none was. An `Err` means the edit
    /// cannot be loaded, such as an `agent.json` that is no longer valid JSON: keep using this
    /// bundle. [`BundleWatcher`] does that, and records why.
    pub fn reload_if_changed(&self) -> Result<Option<Bundle>, BundleError> {
        let now = BundleFingerprint::capture_after(&self.root, Some(&self.fingerprint))
            .map_err(io_err(&self.root))?;
        if now == self.fingerprint {
            return Ok(None);
        }
        Bundle::load(&self.root).map(Some)
    }

    fn load_meta(
        root: &Path,
        diags: &mut Vec<Diagnostic>,
    ) -> Result<Option<BundleMeta>, BundleError> {
        let path = root.join("bundle-meta.json");
        let text = match read_text(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err(&path)(e)),
        };
        let Ok(raw) = serde_json::from_str::<Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
        else {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::BUNDLE_META_INVALID,
                "bundle-meta.json is not valid JSON and was not read",
                RepairActor::AgentRunnable,
                "Restore bundle-meta.json from git history or re-run `ouro migrate check`.",
            ));
            return Ok(None);
        };
        let engine = non_blank(raw.get("engine"));
        if engine.as_deref() != Some("rust-v2") && engine.is_some() {
            diags.push(Diagnostic::new(
                Severity::Info,
                codes::ENGINE_MARKER_LEGACY,
                format!(
                    "bundle-meta.json marks engine `{}`; v2 records a migration receipt on first boot",
                    engine.as_deref().unwrap_or_default()
                ),
                RepairActor::AgentRunnable,
                "Run `ouro migrate check`; no action is needed to keep v1 files.",
            ));
        }
        Ok(Some(BundleMeta {
            engine,
            schema_revision: raw
                .get("schemaRevision")
                .or_else(|| raw.get("schema_revision"))
                .cloned(),
            raw,
        }))
    }

    fn load_psyche(
        root: &Path,
        diags: &mut Vec<Diagnostic>,
    ) -> Result<Vec<PsycheFile>, BundleError> {
        let mut files = Vec::new();
        for name in PSYCHE_FILES {
            let path = join_rel(&root.join("psyche"), name);
            match read_text(&path) {
                Ok(content) => files.push(PsycheFile { name, content }),
                Err(e) if e.kind() == io::ErrorKind::NotFound => diags.push(Diagnostic::new(
                    Severity::Info,
                    codes::PSYCHE_FILE_MISSING,
                    format!("psyche/{name} is missing and is left out of the system prompt"),
                    RepairActor::HumanChoice,
                    format!("Write psyche/{name} if the agent should carry it."),
                )),
                Err(e) => return Err(io_err(&path)(e)),
            }
        }
        Ok(files)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn diagnostic(&self, code: &str) -> Option<&Diagnostic> {
        self.diagnostics.iter().find(|d| d.code == code)
    }
}

/// A file stamped within this long of its last change is hashed as well: a second edit inside
/// one timestamp tick can keep both size and modification time (FAT keeps 2-second times).
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// The code of the diagnostic for an edit a reload could not use.
pub const BUNDLE_RELOAD_REJECTED: &str = "bundle_reload_rejected";

/// The bundle files a running agent picks up without a restart, by size and modification
/// time: `agent.json`, the psyche files, `skills/*/SKILL.md`, `skills/*.md` and
/// `habits/*.md`. Taking one costs a directory listing and a `stat` per file, plus a hash of
/// any file changed in the last two seconds. `bundle-meta.json`, `friends/` and `tasks/` are
/// left out: the harness writes them as it runs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BundleFingerprint {
    files: BTreeMap<String, FileStamp>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    /// For a file whose timestamp was too recent to trust when it was stamped.
    sha256: Option<[u8; 32]>,
}

impl BundleFingerprint {
    /// Stamps the watched files under `root` as they are now.
    pub fn capture(root: &Path) -> io::Result<Self> {
        Self::capture_after(root, None)
    }

    /// Like [`BundleFingerprint::capture`], hashing again every file `previous` hashed, so a
    /// file that was racy then is compared by content.
    fn capture_after(root: &Path, previous: Option<&Self>) -> io::Result<Self> {
        let now = SystemTime::now();
        let mut files = BTreeMap::new();
        for rel in watched_files(root)? {
            let path = join_rel(root, &rel);
            let meta = match fs::metadata(&path) {
                Ok(meta) if meta.is_file() => meta,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let modified = meta.modified().ok();
            let racy = modified
                .is_none_or(|m| now.duration_since(m).map_or(true, |age| age < RACY_WINDOW));
            let hashed_before = previous
                .and_then(|p| p.files.get(&rel))
                .is_some_and(|stamp| stamp.sha256.is_some());
            let sha256 = if racy || hashed_before {
                match fs::read(&path) {
                    Ok(bytes) => Some(Sha256::digest(&bytes).into()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            files.insert(
                rel,
                FileStamp {
                    len: meta.len(),
                    modified,
                    sha256,
                },
            );
        }
        Ok(Self { files })
    }

    /// The watched files that exist, as `/`-joined paths relative to the bundle.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Paths added, removed or changed between this fingerprint and `newer`, sorted.
    pub fn changes(&self, newer: &Self) -> Vec<String> {
        let mut changed: Vec<String> = newer
            .files
            .iter()
            .filter(|(path, stamp)| self.files.get(*path) != Some(stamp))
            .map(|(path, _)| path.clone())
            .chain(
                self.files
                    .keys()
                    .filter(|path| !newer.files.contains_key(*path))
                    .cloned(),
            )
            .collect();
        changed.sort();
        changed
    }
}

/// The watched paths that may exist under `root`, relative and `/`-joined.
fn watched_files(root: &Path) -> io::Result<Vec<String>> {
    let mut paths = vec!["agent.json".to_string()];
    paths.extend(PSYCHE_FILES.iter().map(|f| format!("psyche/{f}")));
    for (name, is_dir) in read_dir_names(&root.join("skills"))? {
        if is_dir {
            paths.push(format!("skills/{name}/SKILL.md"));
        } else if name.ends_with(".md") {
            paths.push(format!("skills/{name}"));
        }
    }
    for (name, is_dir) in read_dir_names(&root.join("habits"))? {
        if !is_dir && name.ends_with(".md") {
            paths.push(format!("habits/{name}"));
        }
    }
    Ok(paths)
}

/// What [`BundleWatcher::check`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum BundleReload {
    /// No watched file changed since the last check.
    Unchanged,
    /// Watched files changed and the bundle was read again.
    Reloaded { changed: Vec<String> },
    /// Watched files changed, but the edit cannot be used: the previous bundle stays, and
    /// this diagnostic (also in its [`Bundle::diagnostics`]) says why.
    Rejected(Diagnostic),
    /// The watched files cannot be listed or read, so whether they changed is unknown: the
    /// bundle in use stays, and the next check looks again.
    Unreadable(String),
}

/// Holds the bundle a running agent uses and picks up edits to its watched files. An edit that
/// does not load, or that would add errors to a bundle without any, is rejected: the last
/// bundle that loaded stays in use, carrying a [`BUNDLE_RELOAD_REJECTED`] warning, until the
/// files change again.
#[derive(Debug, Clone)]
pub struct BundleWatcher {
    current: Bundle,
    /// The files as they were at the last rejected edit, so an unchanged broken edit is not
    /// read again at every check.
    rejected: Option<BundleFingerprint>,
}

impl BundleWatcher {
    pub fn new(bundle: Bundle) -> Self {
        Self {
            current: bundle,
            rejected: None,
        }
    }

    pub fn bundle(&self) -> &Bundle {
        &self.current
    }

    pub fn into_bundle(self) -> Bundle {
        self.current
    }

    /// Why the latest edit was rejected, while it still is.
    pub fn rejection(&self) -> Option<&Diagnostic> {
        self.rejected.as_ref()?;
        self.current.diagnostic(BUNDLE_RELOAD_REJECTED)
    }

    /// Compares the watched files with the bundle in use and reloads it when they changed.
    pub fn check(&mut self) -> BundleReload {
        let root = self.current.root.clone();
        let baseline = self.rejected.as_ref().unwrap_or(&self.current.fingerprint);
        let now = match BundleFingerprint::capture_after(&root, Some(baseline)) {
            Ok(now) => now,
            Err(e) => {
                return BundleReload::Unreadable(format!("the bundle files cannot be read: {e}"));
            }
        };
        if &now == baseline {
            return BundleReload::Unchanged;
        }
        let changed = self.current.fingerprint.changes(&now);
        match Bundle::load(&root) {
            Ok(fresh) if fresh.has_errors() && !self.current.has_errors() => {
                let errors: Vec<&str> = fresh
                    .diagnostics()
                    .iter()
                    .filter(|d| d.severity == Severity::Error)
                    .map(|d| d.message.as_str())
                    .collect();
                let why = format!(
                    "it would leave the bundle with errors: {}",
                    errors.join("; ")
                );
                self.reject(now, &changed, why)
            }
            Ok(fresh) => {
                self.current = fresh;
                self.rejected = None;
                BundleReload::Reloaded { changed }
            }
            Err(e) => self.reject(now, &changed, e.to_string()),
        }
    }

    fn reject(&mut self, seen: BundleFingerprint, changed: &[String], why: String) -> BundleReload {
        let what = if changed.is_empty() {
            "the bundle".to_string()
        } else {
            changed.join(", ")
        };
        let diagnostic = Diagnostic::new(
            Severity::Warning,
            BUNDLE_RELOAD_REJECTED,
            format!(
                "the edit to {what} was not loaded: {why}. The agent keeps running on the bundle as it was before the edit"
            ),
            RepairActor::AgentRunnable,
            format!("Fix {what}; the next turn loads it without a restart."),
        );
        self.current
            .diagnostics
            .retain(|d| d.code != BUNDLE_RELOAD_REJECTED);
        self.current.diagnostics.push(diagnostic.clone());
        self.rejected = Some(seen);
        BundleReload::Rejected(diagnostic)
    }
}
