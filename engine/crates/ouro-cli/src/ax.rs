//! Ouro AX primitives matching `ourostack/ouro-ui-core/rust/ouro-ax` conventions:
//! - `ax: "outcome/1"` typed envelopes with independent postconditions, receipts, and next steps,
//! - machine-readable `help --json` schema (`tool`, `about`, `effects`, `commands`, `exitCodes`, `errorShape`),
//! - single-line `--json` output on stdout,
//! - deterministic exit codes `0` (ok), `1` (error), `2` (usage), `3` (findings),
//! - one-line error messages naming the concrete fix (`ouro-v2: <thing>: <problem>. Fix: <fix>.`),
//! - Damerau-Levenshtein `did_you_mean` suggestions for typos.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const TOOL_NAME: &str = "ouro-v2";
pub const OUTCOME_VERSION: &str = "outcome/1";
pub const OUTCOME_STATES: &[&str] = &[
    "done",
    "queued",
    "planned",
    "needs-human",
    "uncertain",
    "refused",
    "failed",
];

pub const EXIT_DONE: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
/// Compatibility alias for refusal/error exit code `1`.
pub const EXIT_REFUSED: i32 = EXIT_ERROR;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_FINDINGS: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AxEffect {
    Private,
    Others,
}

impl AxEffect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Others => "others",
        }
    }

    pub fn who_sees(self) -> &'static str {
        match self {
            Self::Private => "Only you see these",
            Self::Others => "Other people see these",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutcomeState {
    Done,
    Queued,
    Planned,
    NeedsHuman,
    Uncertain,
    Refused,
    Failed,
}

impl OutcomeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Queued => "queued",
            Self::Planned => "planned",
            Self::NeedsHuman => "needs-human",
            Self::Uncertain => "uncertain",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxRef {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Audience {
    pub only: bool,
    pub who: String,
}

impl Audience {
    pub fn only_you() -> Self {
        Self {
            only: true,
            who: "only you".into(),
        }
    }

    pub fn others(who: impl Into<String>) -> Self {
        Self {
            only: false,
            who: who.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Postcondition {
    pub checked: bool,
    pub holds: Option<bool>,
    pub how: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub id: String,
    pub at: String,
    pub by: String,
    pub why: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NextStep {
    pub command: String,
    pub why: String,
}

pub fn next_step(command: impl Into<String>, why: impl Into<String>) -> NextStep {
    NextStep {
        command: command.into(),
        why: why.into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutcomeHuman {
    pub reason: String,
    pub resume: NextStep,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxErrorShape {
    pub code: String,
    pub exit: i32,
    pub thing: String,
    pub problem: String,
    pub fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

fn trim_sentence(text: &str) -> String {
    text.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .trim()
        .to_string()
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Formats `<thing>: <problem>. Fix: <fix>.` on one line, matching `ouro-ax::error_message`.
pub fn error_message(shape: &AxErrorShape) -> String {
    let head = format!(
        "{}: {}.",
        one_line(&shape.thing),
        trim_sentence(&one_line(&shape.problem))
    );
    match &shape.fix {
        Some(fix) if !fix.trim().is_empty() => {
            format!("{head} Fix: {}.", trim_sentence(&one_line(fix)))
        }
        _ => head,
    }
}

/// Formats `ouro-v2: <thing>: <problem>. Fix: <fix>.` on one line, matching `ouro-ax::error_line`.
pub fn error_line(tool: &str, shape: &AxErrorShape) -> String {
    let msg = if shape.thing == tool {
        let head = format!("{}.", trim_sentence(&one_line(&shape.problem)));
        match &shape.fix {
            Some(fix) if !fix.trim().is_empty() => {
                format!("{head} Fix: {}.", trim_sentence(&one_line(fix)))
            }
            _ => head,
        }
    } else {
        error_message(shape)
    };
    format!("{tool}: {}", one_line(&msg))
}

#[derive(Clone, Debug)]
pub struct OutcomeBuilder {
    pub action: String,
    pub effect: AxEffect,
    pub audience: Audience,
    pub target: Option<AxRef>,
    pub state: OutcomeState,
    pub summary: String,
    pub postcondition: Postcondition,
    pub receipt: Option<Receipt>,
    pub next: Vec<NextStep>,
    pub error: Option<AxErrorShape>,
    pub human: Option<OutcomeHuman>,
    pub data: Option<Value>,
    pub findings: bool,
}

impl OutcomeBuilder {
    pub fn done(action: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            action: action.into(),
            effect: AxEffect::Private,
            audience: Audience::only_you(),
            target: None,
            state: OutcomeState::Done,
            summary: one_line(&summary.into()),
            postcondition: Postcondition {
                checked: true,
                holds: Some(true),
                how: "verified against live state".into(),
            },
            receipt: None,
            next: Vec::new(),
            error: None,
            human: None,
            data: None,
            findings: false,
        }
    }

    pub fn failed(action: impl Into<String>, shape: AxErrorShape) -> Self {
        let state = if shape.exit == EXIT_USAGE {
            OutcomeState::Refused
        } else {
            OutcomeState::Failed
        };
        let summary = error_message(&shape);
        Self {
            action: action.into(),
            effect: AxEffect::Private,
            audience: Audience::only_you(),
            target: None,
            state,
            summary,
            postcondition: Postcondition {
                checked: false,
                holds: Some(false),
                how: "command did not complete".into(),
            },
            receipt: None,
            next: Vec::new(),
            error: Some(shape),
            human: None,
            data: None,
            findings: false,
        }
    }

    pub fn to_json(&self) -> Value {
        let ok = !matches!(self.state, OutcomeState::Refused | OutcomeState::Failed);
        let mut obj = serde_json::Map::new();
        obj.insert("ax".into(), json!(OUTCOME_VERSION));
        obj.insert("ok".into(), json!(ok));
        obj.insert("command".into(), json!(self.action));
        obj.insert("action".into(), json!(self.action));
        obj.insert("effect".into(), json!(self.effect.as_str()));
        obj.insert(
            "audience".into(),
            serde_json::to_value(&self.audience)
                .unwrap_or_else(|_| json!({"only": true, "who": "only you"})),
        );
        obj.insert(
            "target".into(),
            self.target
                .as_ref()
                .and_then(|t| serde_json::to_value(t).ok())
                .unwrap_or(Value::Null),
        );
        obj.insert("state".into(), json!(self.state.as_str()));
        obj.insert("summary".into(), json!(self.summary));
        obj.insert(
            "postcondition".into(),
            serde_json::to_value(&self.postcondition).unwrap_or_else(|_| json!({})),
        );
        obj.insert(
            "receipt".into(),
            self.receipt
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok())
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "next".into(),
            serde_json::to_value(&self.next).unwrap_or_else(|_| json!([])),
        );
        if let Some(data) = &self.data {
            obj.insert("data".into(), data.clone());
        }
        if self.findings {
            obj.insert("findings".into(), json!(true));
        }
        if let Some(human) = &self.human
            && let Ok(hv) = serde_json::to_value(human)
        {
            obj.insert("human".into(), hv);
        }
        if let Some(shape) = &self.error {
            let mut err_obj = serde_json::Map::new();
            err_obj.insert("code".into(), json!(shape.code));
            err_obj.insert("exit".into(), json!(shape.exit));
            err_obj.insert("thing".into(), json!(shape.thing));
            err_obj.insert("problem".into(), json!(shape.problem));
            err_obj.insert(
                "fix".into(),
                shape.fix.as_ref().map(|f| json!(f)).unwrap_or(Value::Null),
            );
            err_obj.insert("message".into(), json!(error_message(shape)));
            if let Some(valid) = &shape.valid {
                err_obj.insert("valid".into(), json!(valid));
            }
            if let Some(detail) = &shape.detail {
                err_obj.insert("detail".into(), detail.clone());
            }
            if let Some(actor) = &shape.actor {
                err_obj.insert(
                    "repair".into(),
                    json!({
                        "actor": actor,
                        "action": shape.fix.as_deref().unwrap_or(""),
                    }),
                );
            }
            obj.insert("error".into(), Value::Object(err_obj));
        }
        Value::Object(obj)
    }

    pub fn exit_code(&self) -> i32 {
        if self.findings {
            return EXIT_FINDINGS;
        }
        if let Some(err) = &self.error {
            return err.exit;
        }
        match self.state {
            OutcomeState::Done
            | OutcomeState::Queued
            | OutcomeState::Planned
            | OutcomeState::NeedsHuman => EXIT_DONE,
            OutcomeState::Refused => EXIT_USAGE,
            OutcomeState::Failed | OutcomeState::Uncertain => EXIT_ERROR,
        }
    }
}

/// Damerau-Levenshtein typo suggestion matching `ouro-ax::did_you_mean`.
pub fn did_you_mean(word: &str, candidates: &[&str]) -> Option<String> {
    if word.is_empty() {
        return None;
    }
    let max_edits = (word.chars().count() / 3).clamp(1, 2);
    let mut best: Option<(usize, String)> = None;
    for &cand in candidates {
        let d = damerau_levenshtein(word, cand);
        if d <= max_edits && best.as_ref().is_none_or(|(bd, _)| d < *bd) {
            best = Some((d, cand.to_string()));
        }
    }
    if let Some((_, cand)) = best {
        return Some(cand);
    }
    let prefixes: Vec<&str> = candidates
        .iter()
        .copied()
        .filter(|c| c.starts_with(word) || word.starts_with(*c))
        .collect();
    (prefixes.len() == 1).then(|| prefixes[0].to_string())
}

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            rows[i][j] = (rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1)
                .min(rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]));
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                rows[i][j] = rows[i][j].min(rows[i - 2][j - 2] + 1);
            }
        }
    }
    rows[a.len()][b.len()]
}

pub fn exit_codes_manifest() -> Value {
    json!([
        {"code": 0, "name": "ok", "short": "ok", "meaning": "ok"},
        {"code": 1, "name": "error", "short": "error", "meaning": "error: the message says what to do"},
        {"code": 2, "name": "usage", "short": "usage", "meaning": "usage: a missing or wrong argument; nothing was done"},
        {"code": 3, "name": "findings", "short": "findings", "meaning": "findings: a check found a problem; its fix says what to do"}
    ])
}

/// Validates an `outcome/1` JSON envelope against the exact rules of
/// `ourostack/ouro-ui-core/rust/ouro-ax/src/outcome.rs`.
pub fn validate_outcome(value: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    if value.get("ax").and_then(Value::as_str) != Some(OUTCOME_VERSION) {
        errors.push(format!("ax must be \"{OUTCOME_VERSION}\""));
    }
    let state = value.get("state").and_then(Value::as_str).unwrap_or("");
    if !OUTCOME_STATES.contains(&state) {
        errors.push(format!("state `{state}` is not in OUTCOME_STATES"));
    }
    let non_empty = |k: &str| {
        value
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    if !non_empty("action") {
        errors.push("action is empty".into());
    }
    if !non_empty("summary") {
        errors.push("summary is empty".into());
    }
    let effect = value.get("effect").and_then(Value::as_str);
    if !matches!(effect, Some("private" | "others")) {
        errors.push("effect must be \"private\" or \"others\"".into());
    }
    let audience = value.get("audience").and_then(Value::as_object);
    if let Some(aud) = audience {
        let only = aud.get("only").and_then(Value::as_bool);
        let who = aud
            .get("who")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if only.is_none() || !who {
            errors.push("audience needs only (bool) and who (non-empty text)".into());
        } else if effect == Some("others") && only == Some(true) {
            errors.push("others effect cannot have audience.only == true".into());
        }
    } else {
        errors.push("audience must be an object".into());
    }
    let post = value.get("postcondition").and_then(Value::as_object);
    if let Some(p) = post {
        if p.get("checked").and_then(Value::as_bool).is_none()
            || !p
                .get("how")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        {
            errors.push("postcondition needs checked (bool) and how (non-empty text)".into());
        }
        let holds = p.get("holds").and_then(Value::as_bool);
        if state == "done" && holds == Some(false) {
            errors.push("done, but postcondition.holds is false".into());
        }
        if matches!(state, "refused" | "failed") && holds == Some(true) {
            errors.push(format!("{state}, but postcondition.holds is true"));
        }
    } else {
        errors.push("postcondition must be an object".into());
    }
    if !value
        .get("next")
        .and_then(Value::as_array)
        .is_some_and(|steps| {
            steps.iter().all(|s| {
                s.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| !c.trim().is_empty())
                    && s.get("why")
                        .and_then(Value::as_str)
                        .is_some_and(|w| !w.trim().is_empty())
            })
        })
    {
        errors.push("next must be an array of {command, why}".into());
    }
    match state {
        "done" => {
            if value.get("error").is_some_and(|e| !e.is_null()) {
                errors.push("done must not carry an error".into());
            }
        }
        "refused" | "failed" => {
            let err = value.get("error").and_then(Value::as_object);
            let ok = err.is_some_and(|e| {
                e.get("code")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                    && e.get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty() && !s.contains('\n'))
            });
            if !ok {
                errors.push(format!(
                    "{state} needs error with non-empty code and single-line message"
                ));
            }
        }
        "needs-human" => {
            let h = value.get("human").and_then(Value::as_object);
            let ok = h.is_some_and(|h| {
                h.get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                    && h.get("resume")
                        .and_then(|r| r.get("command"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
            });
            if !ok {
                errors.push("needs-human requires human.reason and human.resume".into());
            }
        }
        _ => {}
    }
    if effect == Some("others")
        && matches!(state, "done" | "queued" | "uncertain")
        && !value
            .pointer("/receipt/why")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    {
        errors.push("others effect in done/queued/uncertain needs receipt.why".into());
    }
    errors
}
