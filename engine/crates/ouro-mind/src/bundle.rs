//! `.ouro` bundle loader. Loading only reads: it never creates, mutates or deletes a file.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use crate::fsutil::{join_rel, list_files_recursive, read_dir_names, read_text};
use crate::migration::{EXTRACTED_VERTICALS, agent_json_diagnostics};
use crate::origins::unowned_limit_diagnostics;
use crate::scheduler_settings::{SchedulerSettings, parse_scheduler};
use crate::sealed::Sealed;
use ouro_core::Trust;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Fixed read order of the stable system-prompt prefix.
pub const PSYCHE_FILES: [&str; 5] = [
    "SOUL.md",
    "IDENTITY.md",
    "LORE.md",
    "TACIT.md",
    "ASPIRATIONS.md",
];

/// The psyche files a guest's turn is shown: who the agent is. Any other stays the agent's own.
pub const GUEST_PSYCHE: [&str; 4] = ["SOUL.md", "IDENTITY.md", "LORE.md", "ASPIRATIONS.md"];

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// `contextMargin`: percent of the chat's room a trim leaves free.
    pub context_margin: u8,
    /// `maxTokens`: a window tighter than the model's.
    pub max_tokens: Option<usize>,
    /// `nowBoardHours`: how far back the now board reads the other sessions.
    pub now_board_hours: u64,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            context_margin: crate::budget::DEFAULT_CONTEXT_MARGIN,
            max_tokens: None,
            now_board_hours: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentConfig {
    pub name: String,
    pub phrases: BTreeMap<String, Vec<String>>,
    pub senses: BTreeMap<String, SenseConfig>,
    pub vault: VaultCoordinates,
    pub context: ContextSettings,
    pub outward: Lane,
    pub inner: Lane,
    /// Opt-in automatic provider fallback; `None` when absent or disabled.
    pub provider_fallback: Option<Value>,
    /// Whether the agent has the built-in Desk: on unless `"desk": false`.
    pub desk: bool,
    pub desks: BTreeMap<String, Value>,
    /// Tool names shown in full before the first search; absent means the engine defaults.
    pub front_tools: Option<Vec<String>>,
    /// Other plugins of Desk's repository whose skills the agent wants, by name.
    pub plugins: Vec<String>,
    /// The models that never take over a turn that another model's provider blocked (`neverStandIn`).
    pub never_stand_in: Vec<String>,
    /// How long a turn nobody waits on may stand still (`scheduler` in `agent.json`).
    pub scheduler: SchedulerSettings,
    /// Whether the daemon installs a newer `v2-*` release by itself at a lull: on unless
    /// `"autoUpdate": false`. Any other value turns it off, with a warning.
    pub auto_update: bool,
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

/// The strings listed under `key`.
fn strings(obj: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    let listed = obj.get(key).and_then(Value::as_array);
    let listed = listed.into_iter().flatten().filter_map(Value::as_str);
    listed.map(str::to_string).collect()
}

fn parse_auto_update(obj: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> bool {
    match obj.get("autoUpdate") {
        None => true,
        Some(Value::Bool(on)) => *on,
        Some(_) => {
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::AUTO_UPDATE_INVALID,
                "`autoUpdate` in agent.json is not true or false, so this agent's install updates only by hand",
                RepairActor::AgentRunnable,
                "Set `autoUpdate` in agent.json to true or false, or remove it to update at a lull.",
            ));
            false
        }
    }
}

fn sealed_diagnostic(obj: &Map<String, Value>) -> Option<Diagnostic> {
    let sealed = Sealed::of(&Value::Object(obj.clone()));
    (sealed == Sealed::Unreadable).then(|| {
        Diagnostic::new(
            Severity::Warning,
            codes::SEALED_INVALID,
            "`sealed` in agent.json can't be read, so every chat is sealed by itself: what is said in one is shown in no other",
            RepairActor::AgentRunnable,
            "Write `sealed` as names with lists of chats, each starting with a sense you have, such as {\"acme\": [\"tenant:<id>\", \"teams:<chat>\"]}, or remove it to seal nothing.",
        )
    })
}

fn parse_front_tools(obj: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> Option<Vec<String>> {
    let value = obj.get("frontTools")?;
    let names = value
        .as_array()
        .and_then(|a| a.iter().map(|v| non_blank(Some(v))).collect());
    if names.is_none() {
        diags.push(Diagnostic::new(
            Severity::Warning,
            codes::FRONT_TOOLS_INVALID,
            "`frontTools` in agent.json must be a list of tool names. Using the default tools.",
            RepairActor::AgentRunnable,
            "Use nonempty names, for example \"frontTools\": [\"shell\", \"read_file\"], or remove the setting.",
        ));
    }
    names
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
    known_as: &str,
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
        "ouro use --agent {known_as} --lane {lane_name} --provider <provider> --model <model>"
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
    "providerFallback",
    "phrases",
    "senses",
    "vault",
    "desk",
    "desks",
    "frontTools",
    "plugins",
    "neverStandIn",
    "autoUpdate",
    "sealed",
    "presence",
    "scheduler",
    "sync",
    "mcpServers",
    "integrations",
    "codingTools",
    "smtp",
    "origins",
    // `ouro` writes these two when it makes an agent, and reads them.
    "version",
    "enabled",
];
/// Keys read inside `context`.
const CONTEXT_KEYS: &[&str] = &[
    "maxTokens",
    "max_tokens",
    "contextMargin",
    "context_margin",
    "nowBoardHours",
    "now_board_hours",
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
    let now_board_hours = match first_key(ctx, &["nowBoardHours", "now_board_hours"]) {
        None => defaults.now_board_hours,
        Some(value) => value.as_u64().unwrap_or_else(|| {
            let default = defaults.now_board_hours;
            diags.push(Diagnostic::new(
                Severity::Warning,
                codes::CONTEXT_SETTINGS_INVALID,
                format!(
                    "context.nowBoardHours must be a whole number of hours (got {value}); {default} is used meanwhile"
                ),
                RepairActor::AgentRunnable,
                "Set `context.nowBoardHours` in agent.json to a whole number of hours, or remove it.",
            ));
            default
        }),
    };
    ContextSettings {
        context_margin,
        max_tokens,
        now_board_hours,
    }
}

/// The person's home folder.
pub fn user_home_dir() -> Option<PathBuf> {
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

/// A program on this machine that can do a handed-off job, as four shell commands.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct CodingTool {
    pub start: String,
    pub status: String,
    pub say: String,
    pub stop: String,
}

impl CodingTool {
    fn all(bundle_root: &Path) -> Map<String, Value> {
        let agent = fs::read(bundle_root.join("agent.json")).ok();
        let agent = agent.and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
        let tools = agent.and_then(|mut agent| Some(agent.get_mut("codingTools")?.take()));
        match tools {
            Some(Value::Object(tools)) => tools,
            _ => Map::new(),
        }
    }

    /// The names under `codingTools` in `agent.json`.
    pub fn names(bundle_root: &Path) -> Vec<String> {
        Self::all(bundle_root).keys().cloned().collect()
    }

    /// The coding tool `name`, or what to put in `agent.json` to have it.
    pub fn find(bundle_root: &Path, name: &str) -> Result<Self, String> {
        const SHAPE: &str = r#"{"start": "...", "status": "...", "say": "...", "stop": "..."}"#;
        let mut tools = Self::all(bundle_root);
        let Some(tool) = tools.remove(name) else {
            let have: Vec<String> = tools.keys().map(|name| format!("`{name}`")).collect();
            return Err(if have.is_empty() {
                format!(
                    "no coding tool is set up here; `agent.json` can hold one, as \"codingTools\": \
                     {{\"{name}\": {SHAPE}}}, each a shell command"
                )
            } else {
                format!("no coding tool `{name}` here; there is {}", have.join(", "))
            });
        };
        let tool: Option<Self> = serde_json::from_value(tool).ok();
        let whole = |t: &Self| {
            let commands = [&t.start, &t.status, &t.say, &t.stop];
            commands.iter().all(|c| !c.trim().is_empty())
        };
        tool.filter(whole).ok_or_else(|| {
            format!("coding tool `{name}` in `agent.json` needs all four shell commands: {SHAPE}")
        })
    }
}

/// The desks holding the agent's cards: its bundle's own, which has no name, then each folder
/// `agent.json` names under `desks`.
pub fn desk_roots(bundle_root: &Path) -> Vec<(Option<String>, PathBuf)> {
    DeskRoots::read(bundle_root).roots
}

/// The usable desks, and whether the configuration left any unknown.
pub struct DeskRoots {
    pub roots: Vec<(Option<String>, PathBuf)>,
    pub partial: bool,
}

impl DeskRoots {
    pub fn read(bundle_root: &Path) -> Self {
        let mut roots = vec![(None, bundle_root.join("desk"))];
        let agent = fs::read(bundle_root.join("agent.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok());
        let Some(Value::Object(agent)) = agent else {
            return Self {
                roots,
                partial: true,
            };
        };
        let Some(desks) = agent.get("desks") else {
            return Self {
                roots,
                partial: false,
            };
        };
        let Some(named) = desks.as_object() else {
            return Self {
                roots,
                partial: true,
            };
        };
        let home = user_home_dir();
        let mut partial = false;
        for (name, dir) in named {
            match dir.as_str().and_then(|s| expand_tilde(s, home.as_deref())) {
                Some(path) => roots.push((Some(name.clone()), path)),
                None => partial = true,
            }
        }
        Self { roots, partial }
    }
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

fn unquote(key: &str, s: &str) -> String {
    let s = s.trim();
    if key == "pause_reason"
        && let Ok(reason) = serde_json::from_str::<String>(s)
    {
        return reason;
    }
    for q in ['"', '\''] {
        if s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            return s[1..s.len() - 1].to_string();
        }
    }
    s.to_string()
}

/// Splits `---` frontmatter off a markdown document; `None` when there is none.
pub fn split_frontmatter(text: &str) -> Option<(BTreeMap<String, String>, String)> {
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
                fm.insert(key.to_string(), unquote(key, v));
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
        let known_as = ouro_core::ouro_cli::agent_word(&root);
        let outward = parse_lane(&obj, LaneName::Outward, &known_as, &mut diagnostics);
        let inner = parse_lane(&obj, LaneName::Inner, &known_as, &mut diagnostics);
        let context = parse_context(&obj, &mut diagnostics);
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
            outward,
            inner,
            provider_fallback,
            desk: obj.get("desk") != Some(&Value::Bool(false)),
            front_tools: parse_front_tools(&obj, &mut diagnostics),
            desks: obj
                .get("desks")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
            plugins: strings(&obj, "plugins"),
            never_stand_in: strings(&obj, "neverStandIn"),
            scheduler: parse_scheduler(&obj, &mut diagnostics),
            auto_update: parse_auto_update(&obj, &mut diagnostics),
        };
        diagnostics.extend(sealed_diagnostic(&obj));
        diagnostics.extend(agent_json_diagnostics(&obj, &name, &root));
        diagnostics.extend(unread_key_diagnostics(&obj));
        diagnostics.extend(unowned_limit_diagnostics(&obj));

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

    /// The psyche files a turn of `trust` is shown: all of them, or [`GUEST_PSYCHE`] for a guest.
    pub fn psyche_for(&self, trust: Trust) -> impl Iterator<Item = &PsycheFile> {
        (self.psyche.iter()).filter(move |f| !trust.is_guest() || GUEST_PSYCHE.contains(&f.name))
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
