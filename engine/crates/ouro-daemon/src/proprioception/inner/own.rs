//! The agent's own beats: one heartbeat in [`EVERY`] is for what it cares about, whatever is owed,
//! unless somebody is waiting. It writes what it cares about, and how often, in `cares.md`.

use ouro_mind::bundle::split_frontmatter;
use ouro_mind::prompt::neutralize_turn_context_tags;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// One beat in this many is the agent's own until it says otherwise. Chosen by the overhaul plan's
/// author on 2026-12-25: often enough to finish something, with most beats still for others.
const EVERY: u64 = 4;
/// The most often an agent can have its own beats. Every beat being its own would leave none to
/// tell it what changed in its body.
const MOST_OFTEN: u64 = 2;
const KEY: &str = "own_beat_every";

pub(super) struct Page {
    path: PathBuf,
    /// The whole file, so that what the agent writes back keeps its setting.
    text: String,
    /// The page is there but can't be read, so it mustn't be started again.
    unread: bool,
    /// `None` when the agent has turned its own beats off.
    every: Option<u64>,
    /// What stopped the page, or how often it says, from being read.
    problem: Option<String>,
}

impl Page {
    pub(super) fn read(root: &Path) -> Self {
        let path = root.join("cares.md");
        let (text, unread) = match std::fs::read_to_string(&path) {
            Ok(text) => (text, None),
            Err(e) if e.kind() == ErrorKind::NotFound => (String::new(), None),
            Err(e) => (String::new(), Some(format!("It couldn't be read: {e}."))),
        };
        let (every, unclear) = how_often(&text);
        Self {
            path,
            text: text.trim().to_string(),
            every,
            unread: unread.is_some(),
            problem: unread.or(unclear),
        }
    }

    pub(super) fn every(&self) -> Option<u64> {
        self.every
    }

    /// What the agent reads on a beat of its own. `waiting` names the chats still unanswered.
    pub(super) fn render(&self, waiting: &[String]) -> String {
        let path = self.path.display();
        let waiting = match waiting {
            [] => String::new(),
            some => format!(
                " These chats may still be waiting for an answer; check with `peek_session` before you write: {}.",
                some.join(", ")
            ),
        };
        let page = if self.unread {
            format!("Your page of what you care about is {path}.")
        } else if self.text.is_empty() {
            format!(
                "You have no page of what you care about yet. Start one in {path}; it's yours to write."
            )
        } else {
            format!(
                "What you care about, from {path}, yours to rewrite:\n{}",
                self.text
            )
        };
        let problem = self
            .problem
            .as_ref()
            .map(|p| format!("\n{p}"))
            .unwrap_or_default();
        let every = self.every.unwrap_or(EVERY);
        neutralize_turn_context_tags(&format!(
            "body: this beat is your own. A note from past you: what do you care about today? What have we made that could be better?\n\
             It replaces this habit's instructions for this beat, any to rest included. Your list, and what changed in your body, keep until the next.\n\
             If somebody is hurt or needs you now, see to them first.{waiting}\n\
             End with something that exists, or two lines in your diary (`desk_record_write`) on what you found. Either is a good end.\n\
             {page}{problem}\n\
             How often is yours too: one beat in {every} now. To change it, have {path} begin with these three lines, with your own number, or `never` (a number there brings them back):\n\
             ---\n{KEY}: {every}\n---"
        ))
        .into_owned()
    }
}

/// How often the page says the agent's own beats come, and what is wrong with how it says it.
fn how_often(text: &str) -> (Option<u64>, Option<String>) {
    let head = split_frontmatter(text).map(|(head, _)| head);
    let Some(said) = head.as_ref().and_then(|head| head.get(KEY)) else {
        let misplaced = text.lines().any(|l| l.trim_start().starts_with(KEY));
        let problem = misplaced.then(|| {
            format!("Its `{KEY}` isn't between two `---` lines at the very top, so it isn't read.")
        });
        return (Some(EVERY), problem);
    };
    match (said.to_ascii_lowercase().as_str(), said.parse::<u64>()) {
        ("never", _) | (_, Ok(0)) => (None, None),
        (_, Ok(n)) if n >= MOST_OFTEN => (Some(n), None),
        (_, Ok(_)) => (
            Some(MOST_OFTEN),
            Some(format!(
                "Its `{KEY}` is `{said}`; the most often is {MOST_OFTEN}, so that the beats between can tell you what changed."
            )),
        ),
        (_, Err(_)) => (
            Some(EVERY),
            Some(format!(
                "Its `{KEY}` is `{said}`, neither a whole number nor `never`, so it counts as {EVERY}."
            )),
        ),
    }
}
