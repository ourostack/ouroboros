#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Prompt-prefix reuse between two real turns, and the payload shapes its checks must catch.

use ouro_eval::harness_evals::{
    HISTORY_PREFIX_REUSE_REQUIRED, measure_prompt_prefix_reuse, prefix_reuse,
};
use serde_json::{Value, json};

fn tool(name: &str, cached: bool) -> Value {
    let mut t = json!({"name": name, "description": format!("{name} tool"), "input_schema": {"type": "object"}});
    if cached {
        t["cache_control"] = json!({"type": "ephemeral"});
    }
    t
}

fn block(text: &str, cached: bool) -> Value {
    let mut b = json!({"type": "text", "text": text});
    if cached {
        b["cache_control"] = json!({"type": "ephemeral"});
    }
    b
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
}

fn payload(tools: Vec<Value>, system: Vec<Value>, messages: Vec<Value>) -> Value {
    json!({"model": "m", "max_tokens": 64, "stream": true, "tools": tools, "system": system, "messages": messages})
}

fn tools() -> Vec<Value> {
    vec![tool("alpha", false), tool("beta", true)]
}

const STABLE: &str = "You are a synthetic agent. Keep promises.";

fn volatile(time: &str) -> String {
    format!("time_utc: {time}\nsense: imessage\ntrust: family")
}

/// Today's layout: volatile metadata in an uncached system block between the stable block and
/// the history.
fn main_shaped() -> (Value, Value) {
    let turn1 = payload(
        tools(),
        vec![
            block(STABLE, true),
            block(&volatile("2026-12-01T10:00:00Z"), false),
        ],
        vec![user("Good morning.")],
    );
    let turn2 = payload(
        tools(),
        vec![
            block(STABLE, true),
            block(&volatile("2026-12-01T10:04:00Z"), false),
        ],
        vec![
            user("Good morning."),
            assistant("Acknowledged."),
            user("Thanks."),
        ],
    );
    (turn1, turn2)
}

#[test]
fn real_turns_reuse_the_stable_prefix_and_report_history_honestly() {
    let r = measure_prompt_prefix_reuse().unwrap();
    println!("{}", r.summary());
    assert_eq!(r.wire, "anthropic-messages");
    assert!(
        r.turn1_bytes > 0 && r.turn2_bytes > r.turn1_bytes,
        "{}",
        r.summary()
    );
    assert!(r.stable_prefix_bytes > 0, "{}", r.summary());
    assert!(
        r.common_prefix_bytes >= r.stable_prefix_bytes,
        "{}",
        r.summary()
    );
    assert!(
        r.volatile_offset
            .is_some_and(|v| v >= r.stable_prefix_bytes),
        "{}",
        r.summary()
    );
    assert!(
        r.reuse_ratio > 0.0 && r.reuse_ratio <= 1.0,
        "{}",
        r.summary()
    );
    assert!(r.history_bytes > 0, "{}", r.summary());
    assert_eq!(r.check(HISTORY_PREFIX_REUSE_REQUIRED), Ok(()));
}

#[test]
fn main_shaped_payloads_reuse_the_stable_prefix_but_not_the_history() {
    let (turn1, turn2) = main_shaped();
    let r = prefix_reuse(&turn1, &turn2);
    assert_eq!(r.diverges_in, "system[1]");
    assert_eq!(r.history_reused_bytes, 0);
    assert!(r.history_bytes > 0);
    assert!(!r.history_reusable);
    assert!(r.common_prefix_bytes > r.stable_prefix_bytes);
    assert_eq!(r.check(false), Ok(()));
    let required = r.check(true).unwrap_err();
    assert!(
        required.contains("system[1] changes ahead of the conversation history"),
        "{required}"
    );
}

#[test]
fn a_moved_breakpoint_marker_is_not_a_content_change() {
    let (mut turn1, mut turn2) = main_shaped();
    turn1["messages"][0]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    turn2["messages"][1]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    let stripped = prefix_reuse(&turn1, &turn2);
    let (plain1, plain2) = main_shaped();
    let plain = prefix_reuse(&plain1, &plain2);
    assert_eq!(stripped, plain);
}

#[test]
fn volatile_metadata_ahead_of_the_stable_block_fails() {
    let turn1 = payload(
        tools(),
        vec![
            block(&volatile("2026-12-01T10:00:00Z"), false),
            block(STABLE, true),
        ],
        vec![user("Good morning.")],
    );
    let turn2 = payload(
        tools(),
        vec![
            block(&volatile("2026-12-01T10:04:00Z"), false),
            block(STABLE, true),
        ],
        vec![
            user("Good morning."),
            assistant("Acknowledged."),
            user("Thanks."),
        ],
    );
    let err = prefix_reuse(&turn1, &turn2).check(false).unwrap_err();
    assert!(err.contains("sits ahead of the stable blocks"), "{err}");
}

#[test]
fn a_reordered_stable_block_fails() {
    let (turn1, mut turn2) = main_shaped();
    turn2["tools"] = json!([tool("beta", false), tool("alpha", true)]);
    let r = prefix_reuse(&turn1, &turn2);
    assert_eq!(r.diverges_in, "tools[0]");
    let err = r.check(false).unwrap_err();
    assert!(err.contains("stable prefix"), "{err}");
}

#[test]
fn a_drifting_stable_system_block_fails() {
    let (turn1, mut turn2) = main_shaped();
    turn2["system"][0] = block(
        "You are a synthetic agent. Keep promises. Today is Tuesday.",
        true,
    );
    let err = prefix_reuse(&turn1, &turn2).check(false).unwrap_err();
    assert!(err.contains("system[0]"), "{err}");
}

#[test]
fn volatile_metadata_behind_the_history_makes_the_history_reusable() {
    let latest = |text: &str, time: &str| {
        json!({"role": "user", "content": [
            {"type": "text", "text": text},
            {"type": "text", "text": volatile(time)},
        ]})
    };
    let turn1 = payload(
        tools(),
        vec![block(STABLE, true)],
        vec![latest("Good morning.", "2026-12-01T10:00:00Z")],
    );
    let turn2 = payload(
        tools(),
        vec![block(STABLE, true)],
        vec![
            user("Good morning."),
            assistant("Acknowledged."),
            latest("Thanks.", "2026-12-01T10:04:00Z"),
        ],
    );
    let r = prefix_reuse(&turn1, &turn2);
    assert_eq!(r.diverges_in, "messages[1].content[0]");
    assert!(r.history_reusable);
    assert!(r.history_reused_bytes > 0);
    assert!(r.volatile_offset.is_some_and(|v| v > r.stable_prefix_bytes));
    assert_eq!(r.check(true), Ok(()), "{}", r.summary());
}

#[test]
fn summary_names_every_number() {
    let (turn1, turn2) = main_shaped();
    let r = prefix_reuse(&turn1, &turn2);
    let s = r.summary();
    for needle in [
        "anthropic-messages prefix reuse",
        "stable prefix",
        "volatile at",
        "history reused 0/",
        "(not reusable)",
        "diverges in system[1]",
    ] {
        assert!(s.contains(needle), "{s}");
    }
    let empty = prefix_reuse(&json!({}), &json!({}));
    assert_eq!(empty.reuse_ratio, 0.0);
    assert!(empty.summary().contains("volatile at absent"));
    assert!(empty.check(false).unwrap_err().contains("no cached"));
}
