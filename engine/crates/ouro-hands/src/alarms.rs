//! What else will wake the agent for the work it just scheduled.

use crate::monitor::JOB_WOKE;
use ouro_arc::{ArcStore, JobMonitor, MadeFor, ScheduledTask, WakeOn, format_iso8601_utc};
use ouro_core::{ToolContext, Trust, redact::SecretRedactor};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// How much of a prompt, command or title a list of tasks shows. Slugger chose about 120 on
/// 2026-12-24 (ourostack/ouroboros#3509): enough to tell two tasks with similar titles apart, a
/// guess to be changed if it isn't. `id` shows the whole.
const BRIEF_CHARS: usize = 120;

/// The start of `text` on one line. Secrets are hidden before it is cut, since half of one isn't
/// recognized. Its links are whole, so `hide_link_keys` must follow for another session; the cut
/// leaves nothing of a key that it can't recognize.
pub fn brief(redactor: &SecretRedactor, text: &str) -> String {
    let clean = redactor.redact(text);
    let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    match ouro_core::redact::cut_before_key(&line, BRIEF_CHARS) {
        whole if whole.len() == line.len() => line,
        start => format!("{start}…"),
    }
}

/// [`brief`], with the keys in links hidden unless this chat wrote it.
pub fn brief_for(redactor: &SecretRedactor, text: &str, own: bool) -> String {
    match own {
        true => brief(redactor, text),
        false => brief(redactor, &redactor.redact_elsewhere(text)),
    }
}

/// A guest can see and cancel only alarms made by the same chat.
pub fn visible_chat(store: &ArcStore, ctx: &ToolContext) -> Option<String> {
    ctx.trust
        .is_guest()
        .then(|| crate::chat_of(Some(store), ctx))
}

/// Whether `ctx`'s chat made `task`, so may read the links in it whole.
pub fn made_here(store: &ArcStore, task: &ScheduledTask, ctx: &ToolContext) -> bool {
    task.created_by_session
        .as_ref()
        .is_some_and(|by| *by == ctx.session_id || *by == crate::chat_of(Some(store), ctx))
}

/// Says whom an alarm wakes, for the turn that asks, when it only wakes the job that set it.
pub type Wakes = dyn Fn(&ScheduledTask, &ToolContext) -> Option<String> + Send + Sync;

/// Reads which work an alarm is for, and whom it wakes. Whether a `track/slug` is a card is for the
/// caller to say, because `and/or`, `src/main.rs` and a repository's name look the same.
pub struct Names<'a> {
    pub redactor: &'a SecretRedactor,
    pub is_card: &'a dyn Fn(&str) -> bool,
    pub wakes: &'a Wakes,
}

/// The GitHub items that `gh pr` and `gh issue` commands in `text` name as a number and a `-R`.
/// Each command ends where the shell ends it, so a loop's `sleep 60` is no pull request.
#[allow(clippy::expect_used)] // A fixed expression exercised by the tool tests.
fn gh_items(text: &str) -> Vec<String> {
    static REPO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(?:https://)?github\.com/)?([a-z0-9][a-z0-9-]*/[a-z0-9_.-]+)$")
            .expect("GitHub repository pattern")
    });
    let mut items = Vec::new();
    // A command goes on after a backslash that ends its line.
    let text = text.replace("\\\n", " ");
    for command in text.split(['\n', ';', '|', '&', '(', ')', '`']) {
        let words = command.split_whitespace();
        let mut words = words
            .map(|w| {
                w.trim_matches(['"', '\''])
                    .trim_end_matches(['.', ',', ':'])
            })
            .skip_while(|w| *w != "gh" && !w.ends_with("/gh"))
            .skip(1);
        let (mut kind, mut verb, mut repo, mut item) = (None, None, None, None);
        while let Some(word) = words.next() {
            match word {
                "-R" | "--repo" => repo = words.next(),
                "-i" | "--interval" | "-L" | "--limit" => {
                    words.next();
                }
                _ if word.starts_with("--repo=") => repo = word.strip_prefix("--repo="),
                _ if word.starts_with('-') => {}
                _ if kind.is_none() => kind = Some(word),
                _ if verb.is_none() => verb = Some(word),
                _ if item.is_none() => item = Some(word),
                _ => {}
            }
        }
        if let (Some("pr" | "issue"), Some(verb), Some(repo), Some(number)) =
            (kind, verb, repo.and_then(|r| REPO.captures(r)), item)
            && !matches!(verb, "list" | "status" | "create")
            && !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
        {
            items.push(format!("{}#{number}", repo[1].to_ascii_lowercase()));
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
            Regex::new(r"(?i)^(?:(?:https?://)?(?:api\.)?github\.com/)?(?:/?repos/)?([a-z0-9-]+/[a-z0-9_.-]+)(?:#|/pulls?/|/issues/)([0-9]+)(?:[/#?].*)?$")
                .expect("GitHub item pattern")
        });
        // `boats/dock PR 42`, `issue #7 in boats/dock` and an event's `boats/dock#(42|43)`.
        static SAID: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?ix)
                \b([a-z0-9-]+/[a-z0-9_.-]+) \s+ (?:pr|pull\ request|pull|issue) \s+ \#?([0-9]+)\b
                | \b(?:pr|pull\ request|pull|issue) \s+ \#?([0-9]+) \s+ (?:(?:on|in|of) \s+ | \() ([a-z0-9-]+/[a-z0-9_.-]*[a-z0-9_-])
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

/// The start of a handed-off job's id. The wake that tells of one has `wake-` before it.
///
/// The id says so, because another machine has the wake without the record of its job.
pub const HANDED_OFF: &str = "handoff-";

/// Whether a turn with `trust` may see `task`: a handed-off job and its wake, only with the trust
/// it was handed off with.
pub fn trusted_with(task: &ScheduledTask, trust: Trust) -> bool {
    let id = task.id.strip_prefix("wake-").unwrap_or(&task.id);
    let needs = task.trust.as_deref().and_then(Trust::parse);
    needs.unwrap_or(Trust::Family) <= trust || !id.starts_with(HANDED_OFF)
}

/// Whether the turn in `chat`, `None` when it may see every chat, may see `task`: only what was
/// scheduled there, and where another agent asks for several people, only what was scheduled for
/// `mine`. Watches didn't always keep whose they are, so one that doesn't say is the chat's.
pub fn is_shown(
    chat: Option<&str>,
    mine: Option<&MadeFor>,
    task: &ScheduledTask,
    watch: bool,
) -> bool {
    chat.is_none_or(|chat| {
        crate::made_in(task) == Some(chat)
            && (watch && task.made_for.is_none() || MadeFor::same(task.made_for.as_ref(), mine))
    })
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
        for (other, monitor) in store.local_alarms(&task.id)? {
            let mine = task.made_for.as_ref();
            if !trusted_with(&other, ctx.trust)
                || !is_shown(chat.as_deref(), mine, &other, monitor.is_some())
            {
                continue;
            }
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
            let brief = |text: &str| brief_for(redactor, text, made_here(store, &other, ctx));
            let mut entry = json!({
                "id": redactor.redact(&other.id),
                "shared": redactor.redact(shared),
                "purpose": brief(purpose),
                "schedule": brief(&other.schedule),
            });
            // Without what it does, agents left a duplicate alone: they couldn't tell it was one.
            let prompt = brief(&other.prompt);
            if other.prompt != JOB_WOKE && entry["purpose"] != json!(prompt) {
                entry["prompt"] = json!(prompt);
            }
            // One that tells somebody else is no duplicate, however alike the words are.
            if let (Some(sense), Some(chat)) = (&other.target_sense, &other.target_conversation_id)
            {
                entry["target_sense"] = json!(redactor.redact(sense));
                entry["target_conversation_id"] = json!(redactor.redact(chat));
            }
            if let Some(whom) = (names.wakes)(&other, ctx) {
                entry["wakes"] = json!(whom);
            }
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
                "These other alarms of yours, set earlier for the same card or GitHub item as the new one, are still set. Counts are turns started in the last 24 hours and how many ended in rest. If the new alarm does all that one of them does, cancel that one now: pass its id to cancel_scheduled_task. Keep any that does something else, reports to another chat or, by its `wakes`, only wakes another job: that job waits for it. list_scheduled_tasks with an id shows a cut prompt whole."
            );
        }
        Err(_) => {
            reply["related_alarms_note"] = json!(
                "Alarm set. Could not check other alarms here. Use list_scheduled_tasks to inspect them."
            );
        }
    }
}
