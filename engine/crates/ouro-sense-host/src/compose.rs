//! Ouro Composed UI fallback: a native card when the sense can draw one, otherwise plain
//! text a phone renders cleanly, with numbered replies for the actions.

use ouro_sense_sdk::{Capabilities, ComposedUi, UiAction};
use std::str::FromStr;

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

/// Whether `text` speaks of an amount ("$3", "3 %"), whose number is no answer's.
pub fn is_amount(text: &str) -> bool {
    text.contains(['$', '€', '£', '¥', '%'])
}

/// The number typed after an answer's word: "3", "#3" or "3.", but not "-3", "3.5" or "3?".
pub fn number_after_word<T: FromStr>(part: &str) -> Option<T> {
    let around = |c: char| "\"'“”‘’`*()[]".contains(c);
    let part = part.trim_start_matches(around);
    let part = part.trim_end_matches(|c: char| around(c) || ".,:!".contains(c));
    let digits = part.strip_prefix('#').unwrap_or(part);
    let plain = digits.bytes().all(|b| b.is_ascii_digit());
    plain.then(|| digits.parse().ok()).flatten()
}

/// A typed reply's word and number: "approve", "3", or the two together, "approve 3".
fn reply_parts(text: &str) -> (Option<String>, Option<usize>) {
    let said = reply_word(text);
    if is_amount(text) {
        return (Some(said), None);
    }
    if let Ok(n) = said.parse() {
        return (None, Some(n));
    }
    if let Some((word, number)) = text.trim().rsplit_once(char::is_whitespace)
        && let Some(n) = number_after_word(number)
    {
        return (Some(reply_word(word)), Some(n));
    }
    (Some(said), None)
}

/// The number a typed reply picks an action by, when it has one.
pub fn reply_number(text: &str) -> Option<usize> {
    reply_parts(text).1
}

/// The actions a typed reply's word and number each name, when they name one.
fn named<'a>(
    ui: &'a ComposedUi,
    first: usize,
    (word, number): &(Option<String>, Option<usize>),
) -> (Option<&'a UiAction>, Option<&'a UiAction>) {
    let called = |t: &String| {
        ui.actions
            .iter()
            .find(|a| a.label.to_lowercase() == *t || a.id.to_lowercase() == *t)
    };
    let at = |n: usize| n.checked_sub(first).and_then(|i| ui.actions.get(i));
    (word.as_ref().and_then(called), number.and_then(at))
}

/// Maps a typed reply ("1", "approve", "approve 1") onto one of the card's actions, numbered from
/// `first`. A word and a number together must name the same one.
pub fn match_reply<'a>(ui: &'a ComposedUi, first: usize, text: &str) -> Option<&'a UiAction> {
    let parts = reply_parts(text);
    let (by_word, by_number) = named(ui, first, &parts);
    match parts {
        (Some(_), Some(_)) => by_word.filter(|a| by_number.is_some_and(|b| a.id == b.id)),
        _ => by_word.or(by_number),
    }
}

/// Whether a typed reply could answer some card with these actions, whatever that card's numbers
/// are: only a number, or the word for an action, with a number or without.
pub fn may_answer(ui: &ComposedUi, text: &str) -> bool {
    let parts = reply_parts(text);
    match parts.0 {
        Some(_) => named(ui, 0, &parts).0.is_some(),
        None => parts.1.is_some(),
    }
}

/// Whether a typed reply has this card's number with the word for another of its actions, such as
/// "deny 1" where 1 approves.
pub fn disagrees(ui: &ComposedUi, first: usize, text: &str) -> bool {
    matches!(named(ui, first, &reply_parts(text)), (Some(a), Some(b)) if a.id != b.id)
}
