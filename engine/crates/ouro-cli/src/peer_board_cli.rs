//! `ouro-v2 peer-board`: what this agent's messages carry to each agent in Family beside their
//! words, and what stays off, as the daemon last left it for the A2A sense to send.

use crate::ExecResult;
use crate::ax::{AxRef, OutcomeBuilder, Postcondition};
use ouro_daemon::Daemon;
use serde_json::Value;

const SETTING: &str = "senses.a2a.keepOffBoard";

/// `2 cards (home/boat, home/shed), 1 lesson, 0 limits`.
fn counted(cards: &[&str], lessons: u64, limits: u64) -> String {
    let some = |n: u64, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    let named = if cards.is_empty() {
        String::new()
    } else {
        format!(" ({})", cards.join(", "))
    };
    let cards = some(cards.len() as u64, "card");
    let (lessons, limits) = (some(lessons, "lesson"), some(limits, "limit"));
    format!("{cards}{named}, {lessons}, {limits}")
}

fn said(left: &Value) -> String {
    let list = |value: &Value| value.as_array().map_or(0, |list| list.len() as u64);
    let mut lines = Vec::new();
    for (did, board) in left["boards"].as_object().into_iter().flatten() {
        let cards = board["cards"].as_array().into_iter().flatten();
        let cards: Vec<&str> = cards.filter_map(|card| card["id"].as_str()).collect();
        lines.push(format!(
            "{} gets {} with each message",
            left["names"][did].as_str().unwrap_or(did),
            counted(&cards, list(&board["lessons"]), list(&board["limits"]))
        ));
    }
    if lines.is_empty() {
        return "no agent in Family gets a board; one is left at the agent's next turn once \
                there is such a friend"
            .into();
    }
    let off = &left["kept_off"];
    let by = off["by"].as_array().map(|by| {
        let by: Vec<&str> = by.iter().filter_map(Value::as_str).collect();
        by.join(", ")
    });
    lines.push(match by {
        None => format!(
            "everything is kept off: `{SETTING}` in agent.json can't be read. Make it a list, \
             as [\"job/\", \"Blue Harbor\"]"
        ),
        Some(by) if by.is_empty() => format!(
            "nothing is kept off; list a track (`job/`) or a name under `{SETTING}` in agent.json \
             to keep every card, lesson and limit about it off"
        ),
        Some(by) => {
            let cards = off["cards"].as_array().into_iter().flatten();
            let cards: Vec<&str> = cards.filter_map(Value::as_str).collect();
            let count = |what: &str| off[what].as_u64().unwrap_or(0);
            let kept = counted(&cards, count("lessons"), count("limits"));
            format!("kept off by `{SETTING}` ({by}): {kept}")
        }
    });
    lines.join("\n")
}

pub(crate) fn run(daemon: &Daemon, agent: String) -> ExecResult {
    let file = daemon.bundle().root().join("state/senses/a2a/board.json");
    let left = std::fs::read(file).ok();
    let left: Value = left
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let text = said(&left);
    let mut out = OutcomeBuilder::done("peer-board", &text);
    out.target = Some(AxRef {
        kind: "bundle".into(),
        id: agent,
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read the board the A2A sense sends, left at the agent's last step".into(),
    };
    out.data = Some(left);
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}
