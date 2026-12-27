//! What else will wake the agent for the work it just scheduled.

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

/// Only explicit references, never the contents of a card or a bare issue number.
#[allow(clippy::expect_used)] // Fixed expressions exercised by the tool tests.
fn references(
    task: &ScheduledTask,
    watch: Option<&JobMonitor>,
    redactor: &SecretRedactor,
) -> BTreeSet<String> {
    static ITEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(?:https?://)?github\.com/)?([a-z0-9-]+/[a-z0-9_.-]+)(?:#|/pull/|/issues/)([0-9]+)(?:[/#?].*)?$")
            .expect("GitHub item pattern")
    });
    static CARD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?:task:|(?:.*/)?desk/)?([a-z][a-z0-9._-]*/[a-z0-9][a-z0-9._-]*)(?:/task\.md)?$",
        )
        .expect("Desk card pattern")
    });
    let mut refs = BTreeSet::new();
    let command = watch.map_or("", |m| m.command.as_str());
    for (text, cards) in [
        (task.prompt.as_str(), true),
        (&task.title, false),
        (&task.schedule, false),
        (command, false),
    ] {
        if !text.contains('/') {
            continue;
        }
        // Redact before lowercasing a repository, or a mixed-case vault value can leak.
        let clean = redactor.redact(text);
        let tokens = clean.split(|c: char| !c.is_ascii_alphanumeric() && !"-_./#:?".contains(c));
        let mut previous = "";
        for token in tokens.filter(|t| !t.is_empty()) {
            let word = token.trim_end_matches(['.', ':', '?']);
            if let Some(item) = ITEM.captures(word) {
                refs.insert(format!("{}#{}", item[1].to_ascii_lowercase(), &item[2]));
            } else if cards
                && !matches!(previous, "--repo" | "-R" | "repo" | "repository")
                && let Some(card) = CARD.captures(word)
            {
                refs.insert(card[1].to_string());
            }
            previous = word;
        }
    }
    refs
}

/// The write already succeeded. A failed read must not invite a retry or stop a shell job.
pub fn add_related(
    store: &ArcStore,
    ctx: &ToolContext,
    redactor: &SecretRedactor,
    now_ms: u64,
    task: &ScheduledTask,
    watch: Option<&JobMonitor>,
    reply: &mut Value,
) {
    let work = references(task, watch, redactor);
    if work.is_empty() {
        return;
    }
    let related = || -> ouro_arc::Result<Vec<Value>> {
        let chat = visible_chat(store, ctx);
        let mut others = Vec::new();
        for (other, monitor) in store.local_alarms(&task.id, chat.as_deref())? {
            let refs = references(&other, monitor.as_ref(), redactor);
            let Some(shared) = work.intersection(&refs).next() else {
                continue;
            };
            let (fired, rested) = store.scheduled_turns_24h(&other.id, now_ms)?;
            let shell = monitor.as_ref().is_some_and(|m| m.wake_on != WakeOn::Event);
            let purpose = if shell { &other.prompt } else { &other.title };
            let mut entry = json!({
                "id": redactor.redact(&other.id),
                "shared": redactor.redact(shared),
                "purpose": brief(redactor, purpose),
                "schedule": brief(redactor, &other.schedule),
                "fired_24h": fired,
                "rested_24h": rested,
            });
            if let Some(m) = monitor {
                entry["expires_utc"] = json!(format_iso8601_utc(m.expires_at_ms));
                entry["wakes_left"] = json!(m.max_wakes.saturating_sub(m.wakes));
            }
            others.push(entry);
        }
        Ok(others)
    };
    match related() {
        Ok(others) if others.is_empty() => {}
        Ok(others) => {
            reply["related_alarms"] = Value::Array(others);
            reply["related_alarms_note"] = json!(
                "Each of these other alarms is still set here and shares the named card or GitHub item with the new alarm. Counts are turns started and how many ended in rest. To stop one, pass its id to cancel_scheduled_task."
            );
        }
        Err(_) => {
            reply["related_alarms_note"] = json!(
                "Alarm set. Could not check other alarms here. Use list_scheduled_tasks to inspect them."
            );
        }
    }
}
