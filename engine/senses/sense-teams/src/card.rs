//! Ouro Composed UI to an Adaptive Card 1.5 attachment, and the answers that come back.
//!
//! The card stands on its own in Teams: a heading, the body, the facts and one `Action.Submit`
//! button per action. The numbered plain-text options ride along as the card's
//! `fallbackText`, for a client that cannot draw it, and [`summary`] gives the message a
//! plain-text gist.

use ouro_sense_sdk::{ComposedUi, Decision, UiAction, UiStyle};
use serde_json::{Value, json};

pub const ADAPTIVE_CARD_CONTENT_TYPE: &str = "application/vnd.microsoft.card.adaptive";
/// The Adaptive Card schema version cards are written in, within what Teams supports for cards
/// a bot sends (1.6 or earlier, mobile included).
pub const ADAPTIVE_CARD_VERSION: &str = "1.5";
const MAX_SUMMARY_CHARS: usize = 200;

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
        "style": "heading",
        "weight": "Bolder",
        "size": "Medium",
        "wrap": true,
    })];
    for (code, text) in body_parts(&ui.body) {
        body.push(if code {
            // A TextBlock reads `*` and `_` as formatting; a TextRun shows them as they are.
            json!({"type": "RichTextBlock", "inlines": [
                {"type": "TextRun", "text": text, "fontType": "Monospace"}]})
        } else {
            json!({"type": "TextBlock", "text": text, "wrap": true})
        });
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
        "version": ADAPTIVE_CARD_VERSION,
        "fallbackText": fallback_text(ui),
        "body": body,
    });
    if !actions.is_empty() {
        card["actions"] = Value::Array(actions);
    }
    card
}

/// A body's text and its code blocks (without their fences), in order. True marks code.
fn body_parts(body: &str) -> Vec<(bool, String)> {
    let mut parts = vec![(false, Vec::new())];
    for line in body.lines() {
        let code = parts.last().is_some_and(|(code, _)| *code);
        if line.starts_with("```") {
            parts.push((!code, Vec::new()));
        } else if let Some((_, lines)) = parts.last_mut() {
            lines.push(line);
        }
    }
    parts
        .into_iter()
        .map(|(code, lines)| (code, lines.join("\n").trim().to_string()))
        .filter(|(_, text)| !text.is_empty())
        .collect()
}

/// The card as a message attachment.
pub fn card_attachment(ui: &ComposedUi) -> Value {
    json!({
        "contentType": ADAPTIVE_CARD_CONTENT_TYPE,
        "content": adaptive_card(ui),
    })
}

/// One plain line for the message's `summary`, the Bot Framework's plain-text gist of what a
/// message holds: the title, then the body, cut short.
pub fn summary(ui: &ComposedUi) -> String {
    let title = ui.title.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = body_parts(&ui.body)
        .iter()
        .flat_map(|(_, text)| text.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    let line = match (title.is_empty(), body.is_empty()) {
        (false, false) => format!("{title}: {body}"),
        (false, true) => title,
        (true, _) => body,
    };
    if line.chars().count() <= MAX_SUMMARY_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    cut.push('\u{2026}');
    cut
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

/// Reads a card submit payload (`message.value` or `invoke.value.action.data`). What it claims
/// is only a claim: [`crate::hub::Hub::take_pressed`] checks it against the cards this sense
/// sent, and the host checks the digest again before anything runs.
pub fn choice_from_value(value: &Value) -> Option<ApprovalChoice> {
    let present = |key: &str| value.get(key)?.as_str().filter(|s| !s.trim().is_empty());
    let digest = present("approval_digest")?;
    let action_id = present("action_id")?;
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
