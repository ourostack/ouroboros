//! Moving an agent onto a newer model: which of the models its own credential lists are later
//! releases of the ones its lanes use, and a switch that writes `agent.json` only after the new
//! model has answered a test request on each lane it moves.

use crate::credentials::CredentialManager;
use crate::providers::{self, ProviderOffer};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, NullSink, TelemetryEvent, TelemetrySink};
use ouro_core::{Clock, ModelError};
use ouro_mind::{AgentConfig, Bundle, LaneName};
use ouro_providers::{BuildContext, HttpTransport, Sleeper};
use serde_json::Value;
use std::cmp::Ordering;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

/// A model id split into its line (the words, with each version number as `#`) and its version
/// numbers: `claude-opus-5.6` is line `claude-opus-#`, version `[5, 6]`.
fn line_and_version(id: &str) -> (String, Vec<u64>) {
    let id = id.rsplit('/').next().unwrap_or(id).to_ascii_lowercase();
    let mut line = Vec::new();
    let mut version = Vec::new();
    for token in id.split('-') {
        let numeric = !token.is_empty() && token.chars().all(|c| c.is_ascii_digit() || c == '.');
        let parts: Option<Vec<u64>> = numeric
            .then(|| token.split('.').map(|p| p.parse().ok()).collect())
            .flatten();
        match parts {
            Some(parts) => {
                line.push("#".to_string());
                version.extend(parts);
            }
            None => line.push(token.to_string()),
        }
    }
    (line.join("-"), version)
}

/// Whether `candidate` is a later release of the same model line as `current`: the same words
/// and shape with a higher version (`claude-opus-5.7` after `claude-opus-5.6`, `gpt-6.2-sol`
/// after `gpt-6.1-sol`). Ids of different shapes (`gpt-5.5` and `gpt-5.5-mini`) never compare.
pub fn is_later_release(candidate: &str, current: &str) -> bool {
    let (line, version) = line_and_version(candidate);
    let (current_line, current_version) = line_and_version(current);
    line == current_line
        && !version.is_empty()
        && version.cmp(&current_version) == Ordering::Greater
}

/// Whether two ids name the same model, ignoring case and a `vendor/` prefix.
pub fn same_model(a: &str, b: &str) -> bool {
    let last = |id: &str| id.rsplit('/').next().unwrap_or(id).to_ascii_lowercase();
    last(a) == last(b)
}

/// A model a provider lists that is a later release of a lane's model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Newer {
    pub provider: String,
    pub model: String,
    /// The lanes it is newer than, each with the model it is on now.
    pub lanes: Vec<(LaneName, String)>,
}

impl Newer {
    /// `provider/model`: what `state/models-told.json` remembers.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// Where a bundle's `state/` keeps the later releases the agent has been told of.
pub const TOLD_FILE: &str = "models-told.json";

/// The `provider/model` keys in a told file; none when it is missing or unreadable.
pub fn read_told(path: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn write_told(path: &Path, told: &std::collections::BTreeSet<String>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(told).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// What a turn is told of later releases it hasn't heard of.
pub fn notice(fresh: &[&Newer]) -> String {
    let lines: Vec<String> = fresh
        .iter()
        .map(|n| {
            let on: Vec<String> = n
                .lanes
                .iter()
                .map(|(l, m)| format!("your {} lane runs {m}", l.as_str()))
                .collect();
            format!(
                "{} now offers {}, a later release ({}); `ouro-v2 models --use {}` tests it on each lane and moves you onto it only if it answers.",
                n.provider,
                n.model,
                on.join(", "),
                n.model
            )
        })
        .collect();
    format!(
        "New model news (said once; worth telling the person you are with): {}",
        lines.join(" ")
    )
}

/// The models in `offers` that are later releases of a lane's model on the same provider,
/// newest first. A model already on one lane is not newer for it.
pub fn newer_models(agent: &AgentConfig, offers: &[ProviderOffer]) -> Vec<Newer> {
    let mut out: Vec<Newer> = Vec::new();
    for offer in offers {
        for info in &offer.models {
            let lanes: Vec<(LaneName, String)> = [LaneName::Outward, LaneName::Inner]
                .into_iter()
                .filter_map(|lane| {
                    let l = agent.lane(lane);
                    let current = l.model.as_deref()?;
                    (l.provider.as_deref() == Some(offer.provider.as_str())
                        && is_later_release(&info.id, current))
                    .then(|| (lane, current.to_string()))
                })
                .collect();
            if !lanes.is_empty() {
                out.push(Newer {
                    provider: offer.provider.clone(),
                    model: info.id.clone(),
                    lanes,
                });
            }
        }
    }
    out.sort_by(|a, b| {
        let (va, vb) = (line_and_version(&a.model).1, line_and_version(&b.model).1);
        vb.cmp(&va).then_with(|| a.model.cmp(&b.model))
    });
    out
}

/// The lanes a switch to `model` moves when it names none: each lane on an earlier release of
/// the same line, on `provider` when one is given.
pub fn lanes_to_move(agent: &AgentConfig, model: &str, provider: Option<&str>) -> Vec<LaneName> {
    [LaneName::Outward, LaneName::Inner]
        .into_iter()
        .filter(|&lane| {
            let l = agent.lane(lane);
            provider.is_none_or(|p| l.provider.as_deref() == Some(p))
                && l.model
                    .as_deref()
                    .is_some_and(|current| is_later_release(model, current))
        })
        .collect()
}

/// What a switch asks for: put `lanes` on `provider`'s `model`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub lanes: Vec<LaneName>,
    pub provider: String,
    pub model: String,
}

/// A lane the switch moved, and how long the new model took to answer its test request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub lane: LaneName,
    /// The model it was on before.
    pub from: Option<String>,
    /// That model's provider.
    pub from_provider: Option<String>,
    pub answered_ms: u64,
}

/// Why a new model didn't answer its test request, as far as it decides what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestFailure {
    /// Over its rate limit, with the wait it asked for if it named one.
    RateLimited { retry_after_ms: Option<u64> },
    /// It answered with an outage, with something that isn't a model's answer, or not at all.
    Unavailable,
    /// No connection to it could be made.
    Unreachable,
    /// Anything else, such as a refused credential or no credit.
    Refused,
}

impl From<&ModelError> for TestFailure {
    fn from(error: &ModelError) -> Self {
        match error {
            ModelError::RateLimited { retry_after_ms } => Self::RateLimited {
                retry_after_ms: *retry_after_ms,
            },
            ModelError::Unavailable(_) => Self::Unavailable,
            ModelError::Unreachable(_) => Self::Unreachable,
            _ => Self::Refused,
        }
    }
}

impl TestFailure {
    /// How long to leave a rate limited provider: never less than it asked for.
    pub fn leave_it(retry_after_ms: Option<u64>) -> String {
        match retry_after_ms.unwrap_or(0).div_ceil(60_000) {
            0..=2 => "wait a few minutes".into(),
            minutes => format!("wait {minutes} minutes"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    /// The provider's live listing doesn't have the model; `close` are listed ids of its line.
    NotOffered { url: String, close: Vec<String> },
    /// The agent has no stored credential for the provider, so nothing was asked.
    NoCredential { provider: String },
    /// The new model didn't answer the test request for `lane`: the provider's error.
    TestFailed {
        lane: LaneName,
        error: String,
        cause: TestFailure,
    },
    /// `agent.json` changed while the test ran, so it was left as it is now.
    ChangedMeanwhile,
    /// Writing `agent.json`, or reading it back, failed.
    Write(String),
}

impl std::fmt::Display for SwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotOffered { url, close } if close.is_empty() => {
                write!(f, "it is not in the provider's listing at {url}")
            }
            Self::NotOffered { url, close } => write!(
                f,
                "it is not in the provider's listing at {url}; of its line it lists {}",
                close.join(", ")
            ),
            Self::NoCredential { provider } => {
                write!(f, "the agent has no stored `{provider}` credential")
            }
            Self::TestFailed { lane, error, .. } => write!(
                f,
                "it didn't answer the `{}` lane's test request: {error}",
                lane.as_str()
            ),
            Self::ChangedMeanwhile => write!(f, "agent.json changed while the test ran"),
            Self::Write(e) => write!(f, "{e}"),
        }
    }
}

/// Puts `switch.lanes` on the new model: refuses a model the provider's live listing doesn't
/// have (a listing it can't read doesn't stop the test), asks the new model a test request with
/// each lane's own effort and thinking, waiting out a provider that is busy for a moment, and only
/// when every lane's request is answered writes those lanes' `provider` and `model` into
/// `agent.json`, leaving every other byte as it was.
/// Nothing is written on any failure.
#[allow(clippy::too_many_arguments)]
pub fn switch_lanes(
    root: &Path,
    agent: &AgentConfig,
    switch: &Switch,
    creds: &Arc<CredentialManager>,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    redactor: &SecretRedactor,
    sink: &dyn TelemetrySink,
) -> Result<Vec<Moved>, SwitchError> {
    let path = root.join("agent.json");
    let before = std::fs::read_to_string(&path)
        .map_err(|e| SwitchError::Write(format!("could not read {}: {e}", path.display())))?;
    let ctx = BuildContext {
        transport,
        clock: Arc::clone(&clock),
        sink: Arc::new(NullSink),
    };
    if let Ok(offer) = providers::provider_offer(&switch.provider, creds, &ctx, redactor)
        && !offer.models.is_empty()
        && !offer
            .models
            .iter()
            .any(|m| same_model(&m.id, &switch.model))
    {
        let (line, _) = line_and_version(&switch.model);
        let close = offer
            .models
            .iter()
            .filter(|m| line_and_version(&m.id).0 == line)
            .map(|m| m.id.clone())
            .collect();
        return Err(SwitchError::NotOffered {
            url: offer.url,
            close,
        });
    }
    let mut moved = Vec::new();
    let mut lost_ms = 0;
    for &lane in &switch.lanes {
        let answered_ms = providers::test_model(
            agent,
            lane,
            &switch.provider,
            &switch.model,
            creds,
            &ctx,
            sleeper.as_ref(),
            &mut lost_ms,
            redactor,
        )?;
        moved.push(Moved {
            lane,
            from: agent.lane(lane).model.clone(),
            from_provider: agent.lane(lane).provider.clone(),
            answered_ms,
        });
    }
    let now = std::fs::read_to_string(&path)
        .map_err(|e| SwitchError::Write(format!("could not read {}: {e}", path.display())))?;
    if now != before {
        return Err(SwitchError::ChangedMeanwhile);
    }
    let mut text = now;
    for &lane in &switch.lanes {
        text =
            set_lane(&text, lane, &switch.provider, &switch.model).map_err(SwitchError::Write)?;
    }
    write_atomically(&path, &text).map_err(SwitchError::Write)?;
    let reloaded = Bundle::load(root)
        .map_err(|e| SwitchError::Write(format!("agent.json no longer loads: {e}")))?;
    for &lane in &switch.lanes {
        let l = reloaded.agent.lane(lane);
        if l.provider.as_deref() != Some(switch.provider.as_str())
            || l.model.as_deref() != Some(switch.model.as_str())
        {
            return Err(SwitchError::Write(format!(
                "agent.json was written but its `{}` lane does not read back as {}/{}",
                lane.as_str(),
                switch.provider,
                switch.model
            )));
        }
    }
    sink.emit(
        TelemetryEvent::new("daemon", "lanes_switched", Level::Info, clock.now_ms())
            .attr(
                "lanes",
                switch
                    .lanes
                    .iter()
                    .map(|l| l.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
            .attr("model", format!("{}/{}", switch.provider, switch.model)),
    );
    Ok(moved)
}

pub(crate) fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("could not write {}: {e}", path.display())
        })
}

/// `text` (an `agent.json`) with `lane`'s `provider` and `model` set, every other byte kept. A
/// lane object without those string fields is written whole instead (keys then sorted).
pub fn set_lane(text: &str, lane: LaneName, provider: &str, model: &str) -> Result<String, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = &text[..text.len() - body.len()];
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("agent.json is not valid JSON: {e}"))?;
    let key = [lane.as_str(), legacy_key(lane)]
        .into_iter()
        .find(|k| root.get(*k).is_some_and(Value::is_object))
        .unwrap_or(lane.as_str());
    let spans = (
        string_span(body, key, "provider"),
        string_span(body, key, "model"),
    );
    if let (Some(p), Some(m)) = spans {
        let quoted = |s: &str| Value::String(s.to_string()).to_string();
        let (first, second) = if p.start < m.start {
            ((p, quoted(provider)), (m, quoted(model)))
        } else {
            ((m, quoted(model)), (p, quoted(provider)))
        };
        let mut out = String::with_capacity(body.len() + 32);
        out.push_str(bom);
        out.push_str(&body[..first.0.start]);
        out.push_str(&first.1);
        out.push_str(&body[first.0.end..second.0.start]);
        out.push_str(&second.1);
        out.push_str(&body[second.0.end..]);
        return Ok(out);
    }
    let mut root = root;
    let Some(obj) = root.as_object_mut() else {
        return Err("agent.json must hold a JSON object".into());
    };
    let entry = obj
        .entry(key.to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(serde_json::Map::new());
    }
    entry["provider"] = Value::String(provider.into());
    entry["model"] = Value::String(model.into());
    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    Ok(format!("{bom}{pretty}\n"))
}

fn legacy_key(lane: LaneName) -> &'static str {
    match lane {
        LaneName::Outward => "humanFacing",
        LaneName::Inner => "agentFacing",
    }
}

/// The byte range (quotes included) of the string at `top`.`field` in `text`, where `top` is a
/// key of the root object holding an object.
fn string_span(text: &str, top: &str, field: &str) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    // The key each open container was entered under, root first.
    let mut keys: Vec<Option<String>> = Vec::new();
    let mut pending: Option<String> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                keys.push(pending.take());
                i += 1;
            }
            b'}' | b']' => {
                keys.pop();
                pending = None;
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                let end = (i + 1).min(bytes.len());
                i = end;
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let raw = text
                    .get(start + 1..end.saturating_sub(1))
                    .unwrap_or_default();
                if bytes.get(j) == Some(&b':') {
                    pending = Some(raw.to_string());
                } else {
                    let in_lane = keys.len() == 2 && keys[1].as_deref() == Some(top);
                    if in_lane && pending.as_deref() == Some(field) {
                        return Some(start..end);
                    }
                    pending = None;
                }
            }
            b',' => {
                pending = None;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_later_release_is_the_same_line_with_a_higher_version() {
        assert!(is_later_release("claude-opus-5.7", "claude-opus-5.6"));
        assert!(is_later_release("claude-opus-6", "claude-opus-5.6"));
        assert!(is_later_release("gpt-6.2-sol", "gpt-6.1-sol"));
        assert!(is_later_release("gpt-5.1", "gpt-5"));
        assert!(is_later_release(
            "anthropic/Claude-Opus-5.7",
            "claude-opus-5.6"
        ));
        assert!(!is_later_release("claude-opus-5.6", "claude-opus-5.6"));
        assert!(!is_later_release("claude-opus-5.5", "claude-opus-5.6"));
        assert!(!is_later_release("claude-sonnet-5.7", "claude-opus-5.6"));
        assert!(!is_later_release("gpt-5.6-mini", "gpt-5.5"));
        assert!(!is_later_release("claude-opus-4-7", "claude-opus-4.6"));
        assert!(!is_later_release("auto", "auto"));
    }

    #[test]
    fn setting_a_lane_keeps_every_other_byte() {
        let text = "{\n  \"name\": \"me\",\n  \"outward\": { \"model\": \"claude-opus-5.6\", \"effort\": \"high\", \"provider\": \"github-copilot\" },\n  \"inner\": {\"provider\": \"github-copilot\", \"model\": \"claude-opus-5.6\"},\n  \"senses\": {\"x\": {\"model\": \"keep\"}}\n}\n";
        let out = set_lane(text, LaneName::Outward, "github-copilot", "claude-opus-5.7").unwrap();
        assert_eq!(
            out,
            text.replacen(
                "\"claude-opus-5.6\", \"effort\"",
                "\"claude-opus-5.7\", \"effort\"",
                1
            )
        );
        let both = set_lane(&out, LaneName::Inner, "anthropic", "claude-opus-5.7").unwrap();
        assert!(
            both.contains(
                "\"inner\": {\"provider\": \"anthropic\", \"model\": \"claude-opus-5.7\"}"
            )
        );
        assert!(both.contains("{\"model\": \"keep\"}"));
    }

    #[test]
    fn setting_a_lane_writes_a_legacy_key_where_it_is_and_creates_a_missing_lane() {
        let text = r#"{"humanFacing": {"provider": "a", "model": "m\"1"}}"#;
        let out = set_lane(text, LaneName::Outward, "a", "m2").unwrap();
        assert_eq!(out, r#"{"humanFacing": {"provider": "a", "model": "m2"}}"#);
        let created = set_lane(text, LaneName::Inner, "a", "m2").unwrap();
        let v: Value = serde_json::from_str(&created).unwrap();
        assert_eq!(v["inner"]["model"], "m2");
        assert_eq!(v["humanFacing"]["model"], "m\"1");
    }
}
