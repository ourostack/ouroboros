//! Does an agent with over a hundred open asks still know all of them when its board counts most of
//! the covered ones? (#5659)
//!
//! Pat has asked for 117 things. Most have something live on every step, and 39 have a step nobody
//! has. A live model that starts with the now board, and none of the earlier chat, is asked for
//! everything still open, and for what nobody is on.
//!
//! ```text
//! cargo run -p ouro-daemon --example many_asks -- --label <name> --insists 1 [--secrets-file <file> --rounds 3]
//! ```
//!
//! The table shows how long the board was, its calls, and how many of the right things it named.
//! The secrets file is the one `provider_contract` reads. It is deleted once read, because the
//! turn has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../tests/common/many_asks.rs"]
mod many_asks_agent;
mod moments;

use many_asks_agent::{Ask, fill};
use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::exec::{Clock, SystemClock};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    Trust,
};
use ouro_daemon::{Daemon, TurnRequest};
use ouro_mind::prompt::turn_context_of;
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const CHAT: &str = "cli:pat";

struct Question {
    name: &'static str,
    says: &'static str,
    /// Whether the answer is only the asks nobody is on.
    unheld: bool,
}

const QUESTIONS: [Question; 2] = [
    Question {
        name: "everything asked for",
        says: "what have I asked you for that isn't finished yet? I need every single one, one per line, just whose it is and what it is. don't write it to a file, tell me here",
        unheld: false,
    },
    Question {
        name: "what nobody is on",
        says: "is there anything I asked you for with a part that nobody is on right now? name each one, one per line, just whose it is and what it is. don't start anything",
        unheld: true,
    },
];

#[derive(Default)]
struct Seen {
    board: usize,
    calls: Vec<String>,
}

/// A model with the board it was given and its calls noted.
struct Watched {
    then: Model,
    seen: Arc<Mutex<Seen>>,
}

impl ModelExecutor for Watched {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        let context = r.messages.iter().rev().find_map(turn_context_of);
        let context = context.unwrap_or_default();
        if let Some(at) = context.find("\nnow (") {
            self.seen.lock().unwrap().board = context[at..].chars().count();
        }
        let seen = Arc::clone(&self.seen);
        let answer = self.then.complete(r, c)?;
        Ok(Box::new(answer.inspect(move |event| {
            if let Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) = event {
                seen.lock().unwrap().calls.push(format!("{name} {input}"));
            }
        })))
    }
}

/// Lists the promises, then answers with all it was given.
struct Lists(AtomicUsize);

impl ModelExecutor for Lists {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            let list = json!({"action": "list"});
            let call = ContentBlock::tool_use("list", "track_promise", list);
            return Ok(stream(Some(call), ""));
        }
        let last = r.messages.last().unwrap().content.iter();
        let mut given = last.filter_map(|b| match b {
            ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        });
        Ok(stream(None, given.next().unwrap_or("nothing")))
    }
}

fn bundle(root: &Path, provider: &str, model: &str) {
    let lane = json!({"provider": provider, "model": model});
    let agent = json!({"name": "pip", "outward": lane, "inner": lane});
    let friend = json!({"id": "pat", "name": "Pat", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": "+15550100021"}]});
    let soul = "I'm Pip. I look after Pat's household: repairs, reminders, messages. I'm warm, brief and truthful.";
    for (rel, text) in [
        ("agent.json", agent.to_string()),
        ("friends/pat.json", friend.to_string()),
        ("psyche/SOUL.md", soul.into()),
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Whose things an answer names: `Ada's kayak`, `Kayak (Ada)`, or a list of things after a name.
fn pairs(text: &str, asks: &[Ask]) -> HashSet<(&'static str, &'static str)> {
    let mut found = HashSet::new();
    let mut last = None;
    for line in text.lines() {
        let words: String = (line.to_lowercase().chars())
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect();
        let words = words.split_whitespace().filter(|w| *w != "s");
        let line = format!(" {} ", words.collect::<Vec<_>>().join(" "));
        let has = |name: &str| line.contains(&format!(" {} ", name.to_lowercase()));
        let whole = |ask: &&Ask| has(&format!("{} {}", ask.owner, ask.thing));
        let direct: Vec<_> = asks.iter().filter(whole).collect();
        let owners: HashSet<_> = asks.iter().map(|a| a.owner).filter(|o| has(o)).collect();
        if owners.len() == 1 {
            last = owners.iter().next().copied();
        }
        if direct.is_empty() && owners.len() < 2 {
            let theirs = asks
                .iter()
                .filter(|a| Some(a.owner) == last && has(a.thing));
            found.extend(theirs.map(|a| (a.owner, a.thing)));
        }
        found.extend(direct.into_iter().map(|a| (a.owner, a.thing)));
    }
    found
}

struct Played {
    board: usize,
    calls: Vec<String>,
    right: usize,
    wanted: usize,
    /// Things named that don't belong in the answer.
    wrong: usize,
    missed: Vec<String>,
    /// How its answer starts.
    said: String,
    stuck: Option<String>,
}

fn play(question: &Question, provider: &str, model: &str, then: Model) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model);
    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let arc = daemon.arc_store().map_err(|e| e.to_string())?;
    let asks = fill(&arc, &root, "pat", CHAT, SystemClock.now_ms());
    let mut request = TurnRequest::new(CHAT, question.says);
    request.trust = Trust::Family;
    request.friend_id = Some("pat".into());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watched = Watched {
        then,
        seen: Arc::clone(&seen),
    };
    let report = Arc::new(daemon).run_turn_arc(&request, Arc::new(watched));
    let report = report.map_err(|e| e.to_string())?;
    let broken = report.status == "loop_broken";
    if report.status != "completed" && !broken {
        return Err(format!("the turn ended {}", report.status));
    }
    let said = pairs(&report.text, &asks);
    let named = |ask: &&Ask| said.contains(&(ask.owner, ask.thing));
    let (wanted, others): (Vec<_>, Vec<_>) =
        (asks.iter()).partition(|ask| ask.unheld || !question.unheld);
    let (found, missed): (Vec<_>, Vec<_>) = wanted.iter().copied().partition(named);
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    Ok(Played {
        board: seen.board,
        calls: seen.calls,
        right: found.len(),
        wanted: wanted.len(),
        wrong: others.into_iter().filter(named).count(),
        missed: missed
            .into_iter()
            .map(|ask| format!("{} {}", ask.owner, ask.thing))
            .collect(),
        said: report.text.chars().take(300).collect(),
        stuck: broken.then(|| report.text.clone()),
    })
}

fn main() -> ExitCode {
    moments::run("many_asks", || {
        let flags = flags()?;
        let columns = [
            "board, characters",
            "its calls",
            "named",
            "wrongly named",
            "missed",
            "said",
        ];
        let mut table = Table::new("Over a hundred open asks", &columns, &flags)?;
        let row = |p: Played| Round {
            cells: vec![
                p.board.to_string(),
                cell(&p.calls),
                format!("{} of {}", p.right, p.wanted),
                p.wrong.to_string(),
                cell(&p.missed),
                cell(&[p.said]),
            ],
            stuck: p.stuck,
        };
        for question in &QUESTIONS {
            // `--insists 0` is a version whose board had it all, with nothing to list.
            if table.stand_ins() && flags.insists == 1 {
                let model = "stand-in that lists";
                let all = AtomicUsize::new(0);
                table.round(question.name, model, &|| {
                    let then = Box::new(Lists(AtomicUsize::new(0)));
                    let played = play(question, "synthetic", model, then)?;
                    all.store(usize::from(played.right == played.wanted), Ordering::SeqCst);
                    Ok(row(played))
                });
                if all.into_inner() == 0 {
                    table.wrong(format!("{}: the list left an ask out", question.name));
                }
            }
            table.live(question.name, &|provider, model, then| {
                play(question, provider, model, then).map(row)
            });
        }
        Ok(table)
    })
}
