//! What else will wake the agent for the work it just scheduled.

use crate::monitor::JOB_WOKE;
use ouro_arc::{ArcStore, JobMonitor, ScheduledTask, WakeOn, format_iso8601_utc};
use ouro_core::{ToolContext, redact::SecretRedactor};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// How much of a prompt, command or title a list of tasks shows. Slugger chose about 120 on
/// 2026-12-24 (ourostack/ouroboros#3509): enough to tell two tasks with similar titles apart, a
/// guess to be changed if it isn't. `id` shows the whole.
const BRIEF_CHARS: usize = 120;

/// Hide secrets before cutting: half of one isn't recognized.
pub fn brief(redactor: &SecretRedactor, text: &str) -> String {
    let clean = redactor.redact(text);
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(BRIEF_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// A guest can see and cancel only alarms made by the same chat.
pub fn visible_chat(store: &ArcStore, ctx: &ToolContext) -> Option<String> {
    ctx.trust
        .is_guest()
        .then(|| crate::chat_of(Some(store), ctx))
}

/// Reads which work an alarm is for. Whether a `track/slug` is a card is for the caller to say,
/// because `and/or`, `src/main.rs` and a repository's name look the same.
pub struct Names<'a> {
    pub redactor: &'a SecretRedactor,
    pub is_card: &'a dyn Fn(&str) -> bool,
}

/// The GitHub items that `gh pr` and `gh issue` commands in `text` name as a number and a `-R`.
fn gh_items(text: &str) -> Vec<String> {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "\"'`();|&".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    let mut items = Vec::new();
    for call in words.split(|w| *w == "gh" || w.ends_with("/gh")).skip(1) {
        if !matches!(call.first(), Some(&"pr" | &"issue")) {
            continue;
        }
        let (mut repo, mut number, mut before) = (None, None, "");
        for word in call {
            if matches!(before, "-R" | "--repo") {
                repo = Some(*word);
            } else if let Some(given) = word.strip_prefix("--repo=") {
                repo = Some(given);
            } else if number.is_none()
                && !matches!(before, "-i" | "--interval" | "-L" | "--limit")
                && word.bytes().all(|b| b.is_ascii_digit())
            {
                number = Some(*word);
            }
            before = *word;
        }
        if let (Some(repo), Some(number)) = (repo, number) {
            let repo = repo.trim_start_matches("https://");
            let repo = repo.trim_start_matches("github.com/").to_ascii_lowercase();
            items.push(format!("{repo}#{number}"));
        }
    }
    items
}

impl Names<'_> {
    /// The GitHub items, and the `track/slug`s that may be cards, that an alarm's own words name.
    /// Never the contents of a card, or a number without its repository.
    #[allow(clippy::expect_used)] // Fixed expressions exercised by the tool tests.
    fn in_alarm(&self, task: &ScheduledTask, watch: Option<&JobMonitor>) -> BTreeSet<String> {
        static ITEM: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:(?:https?://)?(?:api\.)?github\.com/)?(?:repos/)?([a-z0-9-]+/[a-z0-9_.-]+)(?:#|/pulls?/|/issues/)([0-9]+)(?:[/#?].*)?$")
                .expect("GitHub item pattern")
        });
        // `boats/dock PR 42`, `issue #7 in boats/dock` and an event's `boats/dock#(42|43)`.
        static SAID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?ix)
                \b([a-z0-9-]+/[a-z0-9_.-]+) \s+ (?:pr|pull\ request|pull|issue) \s+ \#?([0-9]+)\b
                | \b(?:pr|pull\ request|pull|issue) \s+ \#?([0-9]+) \s+ (?:on|in|of) \s+ ([a-z0-9-]+/[a-z0-9_.-]*[a-z0-9_-])
                | \b([a-z0-9-]+/[a-z0-9_.-]+) \#\( ([0-9|]+) \)")
            .expect("GitHub item in words")
        });
        static CARD: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:task:|card:)?(?:(?:.*/)?desk/)?([A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*)(?:/.*)?$")
                .expect("Desk card pattern")
        });
        let mut names = BTreeSet::new();
        let command = watch.map_or("", |m| m.command.as_str());
        for text in [task.prompt.as_str(), &task.title, &task.schedule, command] {
            if !text.contains('/') {
                continue;
            }
            // Redact before lowercasing a repository, or a mixed-case vault value can leak.
            let clean = self.redactor.redact(text);
            names.extend(gh_items(&clean));
            for said in SAID.captures_iter(&clean) {
                let part = |i: usize| said.get(i).map(|m| m.as_str());
                let (repo, numbers) = match (part(1), part(4), part(5)) {
                    (Some(repo), ..) => (repo, part(2)),
                    (_, Some(repo), _) => (repo, part(3)),
                    (.., repo) => (repo.unwrap_or_default(), part(6)),
                };
                let numbers = numbers.unwrap_or_default().split('|');
                names.extend(
                    numbers
                        .filter(|n| !n.is_empty())
                        .map(|n| format!("{}#{n}", repo.to_ascii_lowercase())),
                );
            }
            let tokens =
                clean.split(|c: char| !c.is_ascii_alphanumeric() && !"-_./#:?".contains(c));
            for token in tokens {
                let word = token.trim_end_matches(['.', ':', '?', '/']);
                if let Some(item) = ITEM.captures(word) {
                    names.insert(format!("{}#{}", item[1].to_ascii_lowercase(), &item[2]));
                } else if let Some(card) = CARD.captures(word) {
                    names.insert(card[1].to_string());
                }
            }
        }
        names
    }
}

/// The write already succeeded. A failed read must not invite a retry or stop a shell job.
pub fn add_related(
    store: &ArcStore,
    ctx: &ToolContext,
    names: &Names<'_>,
    now_ms: u64,
    task: &ScheduledTask,
    watch: Option<&JobMonitor>,
    reply: &mut Value,
) {
    let mut work = names.in_alarm(task, watch);
    // A guest who guessed a card's name would learn from a match that it exists.
    work.retain(|name| name.contains('#') || !ctx.trust.is_guest() && (names.is_card)(name));
    if work.is_empty() {
        return;
    }
    let redactor = names.redactor;
    let related = || -> ouro_arc::Result<Vec<Value>> {
        let chat = visible_chat(store, ctx);
        let elsewhere = store.elsewhere();
        let mut others = Vec::new();
        for (other, monitor) in store.local_alarms(&task.id, chat.as_deref())? {
            let theirs = names.in_alarm(&other, monitor.as_ref());
            let Some(shared) = work.intersection(&theirs).next() else {
                continue;
            };
            let purpose = match &monitor {
                Some(m) if m.wake_on == WakeOn::Event => &other.title,
                // One set without a prompt says only that a job ended; its command tells it apart.
                Some(m) if other.prompt == JOB_WOKE => &m.command,
                Some(_) => &other.prompt,
                None => &other.title,
            };
            let mut entry = json!({
                "id": redactor.redact(&other.id),
                "shared": redactor.redact(shared),
                "purpose": brief(redactor, purpose),
                "schedule": brief(redactor, &other.schedule),
            });
            // The turns another machine ran are recorded there, so a count here would say 0.
            let cost = if elsewhere(other.machine_id.as_deref()) {
                entry["counts"] = json!("not known here: another of your machines runs it");
                None
            } else {
                let (fired, rested) = store.scheduled_turns_24h(&other.id, now_ms)?;
                entry["fired_24h"] = json!(fired);
                entry["rested_24h"] = json!(rested);
                Some((rested, fired))
            };
            if let Some(m) = monitor {
                entry["expires_utc"] = json!(format_iso8601_utc(m.expires_at_ms));
                entry["wakes_left"] = json!(m.max_wakes.saturating_sub(m.wakes));
            }
            others.push((cost, entry));
        }
        // The one that woke the agent for nothing most often comes first.
        others.sort_by_key(|(cost, _)| std::cmp::Reverse(*cost));
        Ok(others.into_iter().map(|(_, entry)| entry).collect())
    };
    match related() {
        Ok(others) if others.is_empty() => {}
        Ok(others) => {
            reply["related_alarms"] = Value::Array(others);
            reply["related_alarms_note"] = json!(
                "Each of these other alarms is still set here and shares the named card or GitHub item with the new alarm. Counts are turns started in the last 24 hours and how many ended in rest. To stop one, pass its id to cancel_scheduled_task."
            );
        }
        Err(_) => {
            reply["related_alarms_note"] = json!(
                "Alarm set. Could not check other alarms here. Use list_scheduled_tasks to inspect them."
            );
        }
    }
}
