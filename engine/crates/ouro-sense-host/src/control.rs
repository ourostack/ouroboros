//! Deterministic control phrases, matched before any model is invoked so that pausing works
//! while the provider is down, rate limited or out of credits.

use ouro_core::exec::Trust;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlIntent {
    Pause,
    Resume,
}

/// Trust needed to flip the switch; anyone below it is treated as an ordinary message.
pub const CONTROL_MIN_TRUST: Trust = Trust::Friend;

const PAUSE: &[&str] = &[
    "/pause",
    "pause",
    "pause checking in",
    "stop checking",
    "stop checking in",
    "stop checking in on me",
    "stop checking on me",
];
const RESUME: &[&str] = &[
    "/resume",
    "resume",
    "resume checking in",
    "start checking",
    "start checking in",
    "start checking in again",
];

/// Exact phrase match, case-insensitive, ignoring surrounding punctuation and spacing. A
/// phrase inside a longer sentence is not a command.
pub fn classify(text: &str) -> Option<ControlIntent> {
    let normalized: String = text
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() && c != '/')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if PAUSE.contains(&normalized.as_str()) {
        Some(ControlIntent::Pause)
    } else if RESUME.contains(&normalized.as_str()) {
        Some(ControlIntent::Resume)
    } else {
        None
    }
}

pub fn acknowledgement(intent: ControlIntent) -> &'static str {
    match intent {
        ControlIntent::Pause => {
            "Paused. I won't check in or send proactive notes until you say /resume."
        }
        ControlIntent::Resume => "Resumed. I'll pick check-ins back up.",
    }
}
