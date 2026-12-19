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
        Rendered::Text(text_fallback(ui))
    }
}

/// The text every outbound carries beside a card (and alone for senses without cards).
pub fn text_fallback(ui: &ComposedUi) -> String {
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
            out.push_str(&format!("\nReply {} to {}", i + 1, a.label));
        }
    }
    out
}

/// Maps a typed reply ("1", "approve") onto one of the card's actions.
pub fn match_reply<'a>(ui: &'a ComposedUi, text: &str) -> Option<&'a UiAction> {
    let t = text
        .trim()
        .trim_matches(|c: char| c.is_ascii_punctuation())
        .to_lowercase();
    if let Ok(n) = t.parse::<usize>() {
        return n.checked_sub(1).and_then(|i| ui.actions.get(i));
    }
    ui.actions
        .iter()
        .find(|a| a.label.to_lowercase() == t || a.id.to_lowercase() == t)
}
