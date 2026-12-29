//! Ouro Composed UI fallback: a native card when the sense can draw one, otherwise plain
//! text a phone renders cleanly, with numbered replies for the actions.

use ouro_sense_sdk::{Capabilities, ComposedUi, UiAction};

#[derive(Debug, Clone, PartialEq)]
pub enum Rendered {
    Native(ComposedUi),
    Text(String),
}

pub fn render(ui: &ComposedUi, caps: &Capabilities) -> Rendered {
    if caps.composed_ui {
        Rendered::Native(ui.clone())
    } else {
        Rendered::Text(text_fallback(ui, 1))
    }
}

/// The text every outbound carries beside a card (and alone for senses without cards). Its
/// replies are numbered from `first`, so two cards open in one chat never share a number.
pub fn text_fallback(ui: &ComposedUi, first: usize) -> String {
    let mut out = format!("**{}**", ui.title.trim());
    if !ui.body.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(ui.body.trim());
    }
    if !ui.facts.is_empty() {
        out.push('\n');
        for f in &ui.facts {
            out.push_str(&format!("\n- {}: {}", f.label, f.value));
        }
    }
    if !ui.actions.is_empty() {
        out.push('\n');
        for (i, a) in ui.actions.iter().enumerate() {
            out.push_str(&format!("\nReply {} to {}", first + i, a.label));
        }
    }
    out
}

fn reply_word(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| c.is_ascii_punctuation())
        .to_lowercase()
}

/// The number a typed reply picks an action by, when it is one.
pub fn reply_number(text: &str) -> Option<usize> {
    reply_word(text).parse().ok()
}

/// Maps a typed reply ("1", "approve") onto one of the card's actions, numbered from `first`.
pub fn match_reply<'a>(ui: &'a ComposedUi, first: usize, text: &str) -> Option<&'a UiAction> {
    if let Some(n) = reply_number(text) {
        return n.checked_sub(first).and_then(|i| ui.actions.get(i));
    }
    let t = reply_word(text);
    ui.actions
        .iter()
        .find(|a| a.label.to_lowercase() == t || a.id.to_lowercase() == t)
}
