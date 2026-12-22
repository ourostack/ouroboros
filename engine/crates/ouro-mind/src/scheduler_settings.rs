//! `agent.json`'s `scheduler` block: how long a turn nobody waits on may stand still.
//!
//! ```json
//! "scheduler": { "detachedTurnIdleMinutes": 15 }
//! ```
//!
//! `detachedTurnIdleMinutes` (15 unless set, up to 1440; also read as
//! `detached_turn_idle_minutes`) is how long a turn whose client has gone may make no tool call or
//! model step before it is stopped. It never limits a turn that works, so it is always longer than
//! one shell command may take ([`MAX_SHELL_TIMEOUT_MS`]). A value the block gets wrong leaves the default,
//! with a `scheduler_settings_invalid` warning that says why and how to fix it.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use ouro_core::exec::MAX_SHELL_TIMEOUT_MS;
use serde_json::{Map, Value};

const IDLE_KEYS: [&str; 2] = ["detachedTurnIdleMinutes", "detached_turn_idle_minutes"];
const DEFAULT_IDLE_MINUTES: u64 = 15;
const MAX_SHELL_MINUTES: u64 = MAX_SHELL_TIMEOUT_MS.div_ceil(60_000);
const IDLE_RANGE: std::ops::RangeInclusive<u64> = MAX_SHELL_MINUTES + 1..=1440;
const _: () = assert!(DEFAULT_IDLE_MINUTES > MAX_SHELL_MINUTES);

/// What `agent.json`'s `scheduler` block sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerSettings {
    /// `scheduler.detachedTurnIdleMinutes`: how long a turn whose client has gone may make no
    /// progress before it is stopped.
    pub detached_turn_idle_minutes: u64,
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            detached_turn_idle_minutes: DEFAULT_IDLE_MINUTES,
        }
    }
}

/// Reads `agent.json`'s `scheduler` block, with a `scheduler_settings_invalid` warning in `diags`
/// for each entry it can't use.
pub(crate) fn parse_scheduler(
    root: &Map<String, Value>,
    diags: &mut Vec<Diagnostic>,
) -> SchedulerSettings {
    let mut settings = SchedulerSettings::default();
    let block = match root.get("scheduler") {
        None | Some(Value::Null) => return settings,
        Some(Value::Object(block)) => block,
        Some(other) => {
            diags.push(invalid(
                format!("`scheduler` in agent.json must be an object, not `{other}`"),
                "Set `scheduler` to an object such as {\"detachedTurnIdleMinutes\": 15}, or \
                 remove it.",
            ));
            return settings;
        }
    };
    for key in block.keys() {
        if !IDLE_KEYS.contains(&key.as_str()) {
            diags.push(invalid(
                format!(
                    "`scheduler.{key}` in agent.json is not a scheduler setting and is ignored"
                ),
                format!("Remove `{key}` from `scheduler`, which takes `detachedTurnIdleMinutes`."),
            ));
        }
    }
    let set = IDLE_KEYS
        .iter()
        .find_map(|key| block.get(*key).map(|raw| (key, raw)));
    let (least, most) = (IDLE_RANGE.start(), IDLE_RANGE.end());
    if let Some((key, raw)) = set {
        match raw.as_u64().filter(|n| IDLE_RANGE.contains(n)) {
            Some(minutes) => settings.detached_turn_idle_minutes = minutes,
            None => diags.push(invalid(
                format!(
                    "`scheduler.{key}` in agent.json must be a whole number of minutes from {least} to \
                     {most} (one command may take {MAX_SHELL_MINUTES}), not `{raw}`, so it stays \
                     {DEFAULT_IDLE_MINUTES}"
                ),
                format!("Set `scheduler.{key}` to a whole number from {least} to {most}, or remove it."),
            )),
        }
    }
    settings
}

fn invalid(message: impl Into<String>, repair: impl Into<String>) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        codes::SCHEDULER_SETTINGS_INVALID,
        message,
        RepairActor::AgentRunnable,
        repair,
    )
}
