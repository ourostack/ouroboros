//! `.ouro` bundle loader. Loading only reads: it never creates, mutates or deletes a file.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use crate::fsutil::{join_rel, list_files_recursive, read_dir_names, read_text};
use crate::migration::agent_json_diagnostics;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, PartialEq)]
pub struct ContextSettings {
    pub soft_compaction_ratio: f64,
    pub hard: f64,
    pub compaction_reserve_tokens: Option<usize>,
    pub max_tokens: Option<usize>,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            soft_compaction_ratio: 0.72,
            hard: 0.92,
            compaction_reserve_tokens: None,
            max_tokens: None,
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
    pub desks: BTreeMap<String, Value>,
    /// Optional daily cap on paid recurring habit turns (`habitPaidTurnsPerDay` in `agent.json`).
    pub habit_paid_turns_per_day: Option<u32>,
    /// Multi-machine sense/habit ownership roster (`presence.owners` in `agent.json`).
    pub presence: PresenceConfig,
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

fn parse_context(root: &Map<String, Value>, diags: &mut Vec<Diagnostic>) -> ContextSettings {
    let defaults = ContextSettings::default();
    let Some(ctx) = root.get("context").and_then(Value::as_object) else {
        return defaults;
    };
    let ratio = |keys: &[&str]| first_key(ctx, keys).map(Value::as_f64);
    let soft = ratio(&["soft_compaction_ratio", "softCompactionRatio"]);
    let hard = ratio(&["hard", "hard_compaction_ratio", "hardCompactionRatio"]);
    let uint = |keys: &[&str]| {
        first_key(ctx, keys)
            .and_then(Value::as_u64)
            .map(|n| n as usize)
    };
    let reserve = uint(&["compaction_reserve_tokens", "compactionReserveTokens"]);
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
                    "context.maxTokens is set to {n}, which is smaller than modern model windows and will trigger compaction early"
                ),
                RepairActor::HumanChoice,
                "Raise or remove `context.maxTokens` in agent.json to use the model's full context window.",
            ));
            Some(n)
        }
        other => other,
    };

    let bad_type = matches!(soft, Some(None)) || matches!(hard, Some(None));
    let soft_v = soft.flatten().unwrap_or(defaults.soft_compaction_ratio);
    let hard_v = hard.flatten().unwrap_or(defaults.hard);
    let ok = !bad_type && soft_v > 0.0 && soft_v < hard_v && hard_v <= 1.0;
    if !ok {
        diags.push(Diagnostic::new(
            Severity::Error,
            codes::CONTEXT_SETTINGS_INVALID,
            format!(
                "context settings need numbers with 0 < soft_compaction_ratio < hard <= 1 (got soft {soft_v}, hard {hard_v}); defaults 0.72/0.92 are used meanwhile"
            ),
            RepairActor::AgentRunnable,
            "Edit `context` in agent.json so the soft ratio is below the hard ratio and both are at most 1.",
        ));
    }
    ContextSettings {
        soft_compaction_ratio: if ok {
            soft_v
        } else {
            defaults.soft_compaction_ratio
        },
        hard: if ok { hard_v } else { defaults.hard },
        compaction_reserve_tokens: reserve,
        max_tokens,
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
            desks: obj
                .get("desks")
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
            habit_paid_turns_per_day: parse_habit_paid_turns_per_day(&obj),
            presence: parse_presence(&obj),
        };
        diagnostics.extend(agent_json_diagnostics(&obj, &name, &root));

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
        })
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
