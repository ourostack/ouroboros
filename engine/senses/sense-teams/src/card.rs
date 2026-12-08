//! Ouro Composed UI to an Adaptive Card 1.4 attachment, and the answers that come back.

use ouro_sense_sdk::{ComposedUi, Decision, UiAction, UiStyle};
use serde_json::{Value, json};

pub const ADAPTIVE_CARD_CONTENT_TYPE: &str = "application/vnd.microsoft.card.adaptive";

/// Decision a button stands for. Rendered into the button's data so the answer round-trips
/// without the sense having to remember the card.
pub fn decision_for(action: &UiAction) -> Decision {
    let id = action.id.to_ascii_lowercase();
    let denies = matches!(
        id.as_str(),
        "deny" | "denied" | "reject" | "decline" | "no" | "cancel"
    );
    if denies || action.style == UiStyle::Destructive {
        Decision::Denied
    } else {
        Decision::Granted
    }
}

fn decision_name(d: Decision) -> &'static str {
    match d {
        Decision::Granted => "granted",
        Decision::Denied => "denied",
    }
}

pub fn parse_decision(s: &str) -> Option<Decision> {
    match s {
        "granted" => Some(Decision::Granted),
        "denied" => Some(Decision::Denied),
        _ => None,
    }
}

/// The Adaptive Card JSON for a Composed UI declaration.
pub fn adaptive_card(ui: &ComposedUi) -> Value {
    let mut body = vec![json!({
        "type": "TextBlock",
        "text": ui.title,
        "weight": "Bolder",
        "size": "Medium",
        "wrap": true,
    })];
    if !ui.body.trim().is_empty() {
        body.push(json!({"type": "TextBlock", "text": ui.body, "wrap": true}));
    }
    if !ui.facts.is_empty() {
        let facts: Vec<Value> = ui
            .facts
            .iter()
            .map(|f| json!({"title": f.label, "value": f.value}))
            .collect();
        body.push(json!({"type": "FactSet", "facts": facts}));
    }
    let actions: Vec<Value> = ui.actions.iter().map(action_json).collect();
    let mut card = json!({
        "type": "AdaptiveCard",
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "version": "1.4",
        "body": body,
    });
    if !actions.is_empty() {
        card["actions"] = Value::Array(actions);
    }
    card
}

fn action_json(a: &UiAction) -> Value {
    let mut data = json!({"action_id": a.id, "decision": decision_name(decision_for(a))});
    if let Some(d) = &a.approval_digest {
        data["approval_digest"] = Value::from(d.clone());
    }
    let style = match a.style {
        UiStyle::Primary => Some("positive"),
        UiStyle::Destructive => Some("destructive"),
        UiStyle::Secondary => None,
    };
    let mut out = json!({"type": "Action.Submit", "title": a.label, "data": data});
    if let Some(s) = style {
        out["style"] = Value::from(s);
    }
    out
}

/// Plain-text rendering with numbered options, for clients that cannot show a card.
pub fn fallback_text(ui: &ComposedUi) -> String {
    let mut lines = vec![format!("**{}**", ui.title)];
    if !ui.body.trim().is_empty() {
        lines.push(ui.body.trim().to_string());
    }
    for f in &ui.facts {
        lines.push(format!("- {}: {}", f.label, f.value));
    }
    if !ui.actions.is_empty() {
        lines.push("Reply with a number:".into());
        for (i, a) in ui.actions.iter().enumerate() {
            lines.push(format!("{}. {}", i + 1, a.label));
        }
    }
    lines.join("\n")
}

/// What a button (or its numbered text fallback) answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalChoice {
    pub action_id: String,
    pub digest: String,
    pub decision: Decision,
}

/// The answerable options of a card, in numbered-fallback order (only digest-bound ones).
pub fn choices(ui: &ComposedUi) -> Vec<Option<ApprovalChoice>> {
    ui.actions
        .iter()
        .map(|a| {
            a.approval_digest.as_ref().map(|d| ApprovalChoice {
                action_id: a.id.clone(),
                digest: d.clone(),
                decision: decision_for(a),
            })
        })
        .collect()
}

/// Reads a card submit payload (`message.value` or `invoke.value.action.data`).
pub fn choice_from_value(value: &Value) -> Option<ApprovalChoice> {
    let digest = value.get("approval_digest")?.as_str()?;
    let action_id = value.get("action_id")?.as_str()?;
    let decision = value
        .get("decision")
        .and_then(Value::as_str)
        .and_then(parse_decision)
        .unwrap_or_else(|| {
            decision_for(&UiAction {
                id: action_id.into(),
                label: String::new(),
                style: UiStyle::Secondary,
                approval_digest: None,
            })
        });
    Some(ApprovalChoice {
        action_id: action_id.into(),
        digest: digest.into(),
        decision,
    })
}
