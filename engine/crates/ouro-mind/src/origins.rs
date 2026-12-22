//! A limit in `agent.json` needs an origin, or it is nobody's: `origins` says who chose each one.
//!
//! ```json
//! "context": { "maxTokens": 200000 },
//! "origins": { "context.maxTokens": "Ari 12-22, keeps a turn affordable; guess, not measured" }
//! ```
//!
//! A limit is any number under a name that says so (`maxTokens`, `detachedTurnIdleMinutes`), at
//! any depth, whether or not this engine reads it. One without an origin still holds: loading the
//! bundle says so (`limit_unowned`), and bundle sync does not commit a new one.

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use serde_json::{Map, Value};

const NAMES: [&str; 11] = [
    "max", "limit", "cap", "budget", "timeout", "deadline", "idle", "margin", "per", "steps",
    "attempts",
];
const HOW_SURE: [&str; 4] = ["guess", "measured", "documented", "derived"];

/// The words of a key: `maxTokens` and `max_tokens` are both `max`, `tokens`.
fn words(key: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    for c in key.chars() {
        if c.is_ascii_uppercase() || !c.is_ascii_alphanumeric() {
            words.push(String::new());
        }
        if c.is_ascii_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.push(c.to_ascii_lowercase());
        }
    }
    words
}

fn collect(path: &str, block: &Map<String, Value>, limits: &mut Vec<(String, String)>) {
    for (key, value) in block {
        let path = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        match value {
            Value::Object(inner) => collect(&path, inner, limits),
            Value::Number(n) if words(key).iter().any(|w| NAMES.contains(&w.as_str())) => {
                limits.push((path, n.to_string()));
            }
            _ => {}
        }
    }
}

/// Whether `text` says who, when, why and how sure: `Ari 12-22, above the longest call; guess`.
fn is_origin(text: &str) -> bool {
    let date = |word: &str| {
        let parts: Vec<&str> = word.split('-').collect();
        let (year, day) = parts.split_at(parts.len().saturating_sub(2));
        let digits = |p: &&str, n| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
        day.len() == 2
            && day.iter().all(|p| digits(p, 2))
            && (year.is_empty() || (year.len() == 1 && digits(&year[0], 4)))
    };
    let Some((chosen, why)) = text.split_once(',') else {
        return false;
    };
    let Some((why, sure)) = why.rsplit_once(';') else {
        return false;
    };
    let Some((who, when)) = chosen.trim().rsplit_once(' ') else {
        return false;
    };
    let sure = sure.to_ascii_lowercase();
    who.chars().any(char::is_alphabetic)
        && date(when)
        && !why.trim().is_empty()
        && HOW_SURE.iter().any(|w| sure.contains(w))
}

/// The limits in `agent.json` whose origin is not recorded: where each is, and its value.
pub fn unowned_limits(root: &Map<String, Value>) -> Vec<(String, String)> {
    let mut limits = Vec::new();
    collect("", root, &mut limits);
    let origins = root.get("origins");
    limits.retain(|(path, _)| {
        let origin = origins.and_then(|o| o.get(path)).and_then(Value::as_str);
        !origin.is_some_and(is_origin)
    });
    limits
}

pub(crate) fn unowned_limit_diagnostics(root: &Map<String, Value>) -> Vec<Diagnostic> {
    unowned_limits(root)
        .into_iter()
        .map(|(path, value)| {
            Diagnostic::new(
                Severity::Warning,
                codes::LIMIT_UNOWNED,
                format!("unowned limit: `{path}` is {value} in agent.json, and nothing says who chose it"),
                RepairActor::AgentRunnable,
                format!(
                    "Who chose this? If nobody, delete `{path}`. If someone did, record it under \
                     `origins`: {{\"{path}\": \"Ari 12-22, why this number; guess, not measured\"}}."
                ),
            )
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unowned(agent: Value) -> Vec<String> {
        unowned_limits(agent.as_object().unwrap())
            .into_iter()
            .map(|(path, value)| format!("{path}={value}"))
            .collect()
    }

    #[test]
    fn a_limit_is_a_number_whose_name_says_it_stops_something() {
        assert_eq!(
            unowned(json!({
                "version": 2,
                "habitPaidTurnsPerDay": 48,
                "context": {"max_tokens": 9, "nowBoardHours": 4, "contextMargin": 20},
                "scheduler": {"detachedTurnIdleMinutes": 15},
                "senses": {"voice": {"port": 80, "capacity": 3, "maxTokens": "many"}},
            })),
            [
                "context.contextMargin=20",
                "context.max_tokens=9",
                "habitPaidTurnsPerDay=48",
                "scheduler.detachedTurnIdleMinutes=15",
            ]
        );
    }

    #[test]
    fn an_origin_says_who_when_why_and_how_sure() {
        let with = |origin: &str| {
            unowned(json!({"inner": {"maxTokens": 9}, "origins": {"inner.maxTokens": origin}}))
                .is_empty()
        };
        for whole in [
            "Ari 12-22, above the longest shell call; guess, not measured",
            "Slugger 2026-12-22, the provider's own ceiling; documented",
        ] {
            assert!(with(whole), "{whole}");
        }
        for part in [
            "",
            "Ari",
            "12-22, why; guess",
            "Ari today, why; guess",
            "Ari 1-2-3-4, why; guess",
            "Ari 12-22; guess",
            "Ari 12-22, ; guess",
            "Ari 12-22, why",
            "Ari 12-22, why; sure",
        ] {
            assert!(!with(part), "{part}");
        }
    }
}
