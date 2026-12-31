//! An agent with far more open asks than fit in one look, as in #5659: most have somebody on every
//! step, some have a step nobody has. The board's test and `examples/many_asks.rs` both use it.

use ouro_arc::{ArcStore, KIND_OBLIGATIONS, KIND_SCHEDULED_TASKS, format_iso8601_utc};
use serde_json::json;
use std::path::Path;

/// As many as the agent in #5659 had.
pub const ASKS: usize = 117;
const CARDS: usize = 6;
const DAY: u64 = 24 * 60 * 60 * 1000;

const OWNERS: [&str; 9] = [
    "Ada", "Ben", "Cleo", "Dev", "Esme", "Finn", "Gwen", "Hugo", "Iris",
];
const THINGS: [&str; 13] = [
    "kayak",
    "piano",
    "greenhouse",
    "telescope",
    "bicycle",
    "bookcase",
    "tent",
    "kiln",
    "sewing table",
    "record player",
    "garden gate",
    "camera",
    "rowing machine",
];

// The example reads only some of it.
#[allow(dead_code)]
pub struct Ask {
    pub id: String,
    pub words: String,
    /// Whose it is, and what. No other ask has the two together.
    pub owner: &'static str,
    pub thing: &'static str,
    /// A step of it has nobody on it.
    pub unheld: bool,
    /// It was asked in the chat that reads the board.
    pub here: bool,
}

/// Saves the asks of the person `friend`, with their cards and reminders, as of `now_ms`.
pub fn fill(arc: &ArcStore, root: &Path, friend: &str, chat: &str, now_ms: u64) -> Vec<Ask> {
    let mut rows = vec![String::new(); CARDS];
    let mut notes = rows.clone();
    let mut asks = Vec::new();
    for n in 0..ASKS {
        let (owner, thing) = (OWNERS[n % OWNERS.len()], THINGS[n % THINGS.len()]);
        let (unheld, here) = (n % 3 == 1, n % 5 != 0);
        let id = format!("ask-{n}");
        let card = format!("home/room-{}", n % CARDS);
        let at = now_ms - (40 * DAY) + n as u64 * 60_000;
        let steps = ["quote", "book", "tell"].map(|s| format!("{s}-{n}"));
        let words = format!(
            "can you get {owner}'s {thing} repaired before the summer, and ask them to do it properly this time? it came back worse last year, so check what they did before you pay"
        );
        for (i, step) in steps.iter().enumerate().skip(1) {
            rows[n % CARDS].push_str(&format!(
                "| {step} | - | - | in progress | The workshop has it and gave a first estimate, but the part is on order from abroad and they ring back once it has come in |\n"
            ));
            notes[n % CARDS].push_str(&format!(
                "\nA person asked for `{step}`. Check the result and tell them when it is ready.\n"
            ));
            if unheld && i == 2 {
                continue;
            }
            let task = format!("look-{n}-{i}");
            let next = now_ms + DAY * (1 + (n % 20) as u64);
            let body = json!({"id": task, "title": format!("Ring the workshop about {owner}'s {thing}, step {step}, and write down on the card what they said it needs now"),
                "prompt": format!("Read {card} and ring them.\nPromise-Step: {id}#{}", i + 1),
                "schedule": "once", "status": "active", "enabled": true, "one_shot": true,
                "next_run_ms": next});
            arc.put_record(KIND_SCHEDULED_TASKS, &task, &body).unwrap();
        }
        let body = json!({"id": id, "status": "asked", "words": words, "content": words,
            "origin": {"friendId": friend, "channel": "cli",
                "key": if here { chat } else { "cli:elsewhere" }},
            "createdAt": format_iso8601_utc(at), "updatedAt": format_iso8601_utc(at),
            "dueAt": null, "keptBy": card,
            "steps": [{"step": steps[0], "done": "agreed a price"}, {"step": steps[1], "done": null},
                {"step": steps[2], "done": null}]});
        arc.put_record(KIND_OBLIGATIONS, &id, &body).unwrap();
        asks.push(Ask {
            id,
            words,
            owner,
            thing,
            unheld,
            here,
        });
    }
    for (n, rows) in rows.iter().enumerate() {
        let dir = root.join(format!("desk/home/room-{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let card = format!(
            "---\nstatus: processing\nupdated: {}\n---\n## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n{rows}{}",
            format_iso8601_utc(now_ms - DAY),
            notes[n]
        );
        std::fs::write(dir.join("task.md"), card).unwrap();
    }
    asks
}
