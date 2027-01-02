//! Bundle diagnostics: what `ouro doctor` and `ouro migrate check` show, with a named repair actor.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Who performs the repair: only what a person's body must do is `HumanRequired`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepairActor {
    AgentRunnable,
    HumanRequired,
    HumanChoice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub actor: RepairActor,
    pub repair: String,
}

impl Diagnostic {
    pub fn new(
        severity: Severity,
        code: &str,
        message: impl Into<String>,
        actor: RepairActor,
        repair: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code: code.into(),
            message: message.into(),
            actor,
            repair: repair.into(),
        }
    }
}

pub mod codes {
    pub const LANE_MISSING: &str = "lane_missing";
    pub const PROVIDER_MODEL_MISSING: &str = "provider_model_missing";
    pub const LEGACY_LANE_ALIAS: &str = "legacy_lane_alias";
    pub const LANE_OPTION_INVALID: &str = "lane_option_invalid";
    pub const SECRET_IN_AGENT_JSON: &str = "secret_in_agent_json";
    pub const SMTP_REJECTED: &str = "smtp_rejected";
    pub const VERTICAL_PLUGIN_REQUIRED: &str = "vertical_plugin_required";
    pub const CONTEXT_SETTINGS_INVALID: &str = "context_settings_invalid";
    pub const CONTEXT_WINDOW_SMALL: &str = "context_window_small";
    pub const BUNDLE_META_INVALID: &str = "bundle_meta_invalid";
    pub const ENGINE_MARKER_LEGACY: &str = "engine_marker_legacy";
    pub const PSYCHE_FILE_MISSING: &str = "psyche_file_missing";
    pub const HABIT_FRONTMATTER_MISSING: &str = "habit_frontmatter_missing";
    pub const IMESSAGE_WEBHOOK_REJECTED: &str = "imessage_webhook_rejected";
    pub const IMESSAGE_SEND_FAILING: &str = "imessage_send_failing";
    pub const SCHEDULER_SETTINGS_INVALID: &str = "scheduler_settings_invalid";
    pub const AGENT_JSON_KEY_UNREAD: &str = "agent_json_key_unread";
    pub const LIMIT_UNOWNED: &str = "limit_unowned";
    pub const AUTO_UPDATE_INVALID: &str = "auto_update_invalid";
    pub const SEALED_INVALID: &str = "sealed_invalid";
    pub const FRONT_TOOLS_INVALID: &str = "front_tools_invalid";
}
