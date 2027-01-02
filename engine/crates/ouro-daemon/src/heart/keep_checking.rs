//! Goes on checking what a finished card made, against the real world, for as long as the card
//! says so in a `## Keep checking` section. The card alone says what to check and until when.

use super::untold::{Step, steps};
use ouro_arc::{ArcStore, ScheduleExpr, parse_iso8601_utc_ms};
use ouro_core::Trust;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const SECTION: &str = "## Keep checking";
const RECEIPT: &str = "checks-ended";
const TASK: &str = "check-";

/// Whether the task `id` is such a check.
pub(crate) fn is_check(id: &str) -> bool {
    id.starts_with(TASK)
}

/// What the title of such a check starts with; the card's id comes after it.
const TITLE: &str = "Keep checking ";

/// The folder of the card that `task` is a check of.
pub(crate) fn card_checked(task: &ouro_arc::ScheduledTask) -> Option<&str> {
    let card = is_check(&task.id).then(|| task.title.strip_prefix(TITLE))??;
    card.rsplit('/').next()
}

/// How often to check when the card's `Every:` can't be read, so that a slip there doesn't leave
/// it unchecked. The plan for #4137 chose a day on 2027-01-01; a guess, not measured.
const EVERY_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a card has to be gone before its check ends: one that was renamed or folded into
/// another may turn up again. The plan for #4137 chose a day on 2027-01-01, so a daily check gets
/// to look for it once; a guess, not measured.
const GONE_MS: u64 = 24 * 60 * 60 * 1000;

/// What this copy remembers of checks that no task says.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Kept {
    /// The first task that may start for a check that ended and is asked for again. One that
    /// somebody cancelled while its card still asks for it stays off.
    first: BTreeMap<String, u64>,
    /// The checked cards that were here, each with its desk.
    seen: BTreeMap<String, Option<String>>,
    /// Since when such a card is gone.
    gone: BTreeMap<String, u64>,
}

struct Card {
    id: String,
    desk: Option<String>,
    /// Stays the same when the card is renamed or moved.
    key: String,
    /// When the card last changed, in seconds, or 0. Desk sets it at every change, so it tells
    /// which of two copies' cards is the newer.
    updated: u64,
    check: Option<Check>,
}

struct Check {
    section: String,
    /// Tells this check from an earlier one the card asked for.
    asked: String,
    schedule: ScheduleExpr,
    /// Whether the card's `Every:` could be read.
    read: bool,
    /// Whether what it checks is there to be checked.
    made: bool,
}

fn short_hash(text: &str) -> String {
    crate::sha256_hex(text.as_bytes())[..12].to_string()
}

fn check(card: &str) -> Option<Check> {
    let field = |name| super::cards::card_field(card, name);
    let status = field("status");
    // One that is only being talked about has nobody's yes.
    if matches!(&*status, "drafting" | "cancelled") {
        return None;
    }
    let lines = card.lines().skip_while(|l| l.trim_end() != SECTION).skip(1);
    let plain = |l: &str| {
        l.trim_start_matches(['-', '*', ' '])
            .replace(['*', '`'], "")
    };
    let asks = |l: &str| {
        let name = plain(l)
            .split(':')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        matches!(name.trim(), "every" | "look at" | "compare with")
    };
    let mut next_step = false;
    let section = lines.take_while(|l| !l.starts_with("## ")).filter(|l| {
        // Desk puts the card's next step at its end, so here when this is the last section. It
        // changes with the work, and would pass for somebody asking for another check.
        next_step =
            l.starts_with("**Next step:**") || next_step && !l.trim().is_empty() && !asks(l);
        !next_step
    });
    let section = section.collect::<Vec<_>>().join("\n");
    let section = section.trim();
    if section.is_empty() {
        return None;
    }
    let every = section.lines().find_map(|l| {
        // A cron line has `*` of its own.
        let (name, every) = l.split_once(':')?;
        let every = every.trim_start_matches("**");
        let every = every.trim_matches(|c: char| c == '`' || c.is_whitespace());
        plain(name).eq_ignore_ascii_case("every").then_some(every)
    });
    let every = every.and_then(|every| ScheduleExpr::parse(every).ok());
    let every = every.filter(|e| !e.is_one_shot() && e.next_run_after(0).is_some());
    let read = every.is_some();
    let daily = || ScheduleExpr::Interval {
        interval_ms: EVERY_MS,
        raw: "1d".into(),
    };
    let work = |all: Vec<Step>| all.iter().filter(|s| !s.tells()).all(Step::settled);
    Some(Check {
        section: section.into(),
        asked: short_hash(section),
        schedule: every.unwrap_or_else(daily),
        read,
        made: status == "done" || steps(card).is_some_and(work),
    })
}

/// Every card here, with the check it asks for. Archived ones count: what they made is still
/// used. A live card comes before an archived one of the same name.
fn read_cards(bundle_root: &Path) -> Vec<Card> {
    let mut cards = BTreeMap::new();
    for (desk, root) in ouro_mind::bundle::desk_roots(bundle_root) {
        let live = super::cards::live_card_files(&root);
        for file in live.into_iter().chain(super::cards::card_files(&root)) {
            let id = file.parent().and_then(|dir| dir.strip_prefix(&root).ok());
            let id = id.into_iter().flat_map(Path::components);
            let id = id.map(|part| part.as_os_str().to_string_lossy().into_owned());
            let id = id.filter(|part| part != "_archive");
            let id = desk.iter().cloned().chain(id).collect::<Vec<_>>().join("/");
            if cards.contains_key(&id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let field = |name| super::cards::card_field(&text, name);
            let created = Some(field("created")).filter(|created| !created.is_empty());
            let updated = parse_iso8601_utc_ms(&field("updated")).unwrap_or_default();
            let card = Card {
                id: id.clone(),
                desk: desk.clone(),
                key: short_hash(created.as_ref().unwrap_or(&id)),
                updated: updated / 1000,
                check: check(&text),
            };
            cards.insert(id, card);
        }
    }
    cards.into_values().collect()
}

fn prompt(card: &str, check: &Check) -> String {
    let mut prompt = format!(
        "Somebody was given something that has to stay right, and its desk card says to keep \
         checking it. This turn is one such check: {}\n\n\
         Read the card first, in the archive too, and settle whether the check is still wanted. \
         `check` above is what its `{SECTION}` section said when this began: what to look at and \
         what to compare it with.\n\
         - The card is there without a `{SECTION}` section, or it's cancelled: they stopped it. \
         End the turn here, change nothing and tell nobody, whatever the live thing shows.\n\
         - No card has that name: it was renamed or folded into another, or hasn't come to this \
         machine yet. Look for the one that has the ask now. If it was folded into one without \
         the section, put the section there. Make the check even if you find none.\n\n\
         Open the live thing now, the way the person does, and read \
         what it tells them. Then look up the same facts at the source, now, and compare the two \
         one by one, dates and times included. Something that loads, answers or looks fine \
         hasn't passed: only what it says agreeing with the source has. What the card, a log or \
         an earlier check says doesn't count as having looked.\n\n\
         If they agree, stop: nobody needs to hear it. Don't change the section, as it's what was \
         agreed.\n\n\
         If it's wrong, or you couldn't open it, somebody has to have it before this turn ends. \
         If an open step on the card has it already, leave it there. Otherwise take the card out \
         of the archive if it's in there, add a pending step that says what it shows, what the \
         source says and when you looked, and set the card to `processing`, so the work starts. \
         Check again that the card says so. If you found no card, make one with that step. If \
         the person could act on what's wrong before it's \
         right again, tell them in the chat they asked in, once.\n\n\
         If only the source couldn't be reached, you don't know whether it's right: say that on \
         the card, never that it passed. If the card says that of the last check too, add a step \
         to find a source that can be reached, as above.\n\n\
         If the person has said they no longer want it, take the section off the card, which ends \
         these checks.",
        json!({"card": card, "check": check.section})
    );
    if !check.read {
        prompt.push_str(
            "\n\nThe section has no `Every:` line that could be read, so it's checked once a day. \
             Write the line as an interval such as `Every: 6h`, or as a cron line in UTC. That \
             is the one change to make there.",
        );
    }
    prompt
}

/// The card and the check that the task `id` is for, and which of its tasks that is: 0 for the
/// first.
fn parts(id: &str) -> Option<(&str, &str, u64)> {
    let mut parts = id.strip_prefix(TASK)?.splitn(3, '-');
    let (card, asked) = (parts.next()?, parts.next()?);
    Some((
        card,
        asked,
        parts.next().map_or(Some(0), |n| n.parse().ok())?,
    ))
}

/// The task's id. Every copy names a check's first task the same, so that one that never heard of
/// it can't start it again after somebody cancelled it.
fn task_id(key: &str, n: u64) -> String {
    match n {
        0 => format!("{TASK}{key}"),
        n => format!("{TASK}{key}-{n}"),
    }
}

/// Whether the desk's folder can be read and isn't empty, as one that failed to sync may be.
fn is_here(root: &Path) -> bool {
    let files = std::fs::read_dir(root).into_iter().flatten().flatten();
    let mut names = files.map(|file| file.file_name());
    names.any(|name| !name.to_string_lossy().starts_with('.'))
}

impl crate::Daemon {
    /// Starts the check a finished card asks for, and ends those no card asks for any more.
    pub(super) fn keep_checking_cards(&self, arc: &ArcStore, now_ms: u64) -> ouro_arc::Result<()> {
        let cards = read_cards(self.bundle().root());
        let desks = ouro_mind::bundle::desk_roots(self.bundle().root());
        let receipt = arc.migration_receipt(RECEIPT)?.unwrap_or_default();
        let before: Kept = serde_json::from_value(receipt).unwrap_or_default();
        let mut kept = before.clone();
        // The newest task of each check, and all of them with whether they could still run.
        let mut last: BTreeMap<String, u64> = BTreeMap::new();
        let mut all = Vec::new();
        for task in arc.list_scheduled_tasks()? {
            if let Some((card, asked, n)) = parts(&task.id) {
                let newest = last.entry(format!("{card}-{asked}")).or_default();
                *newest = n.max(*newest);
                // One under way may be what took the section off.
                let on = task.enabled && task.status == "active";
                let began = task.created_at_ms.unwrap_or_default() / 1000;
                let (card, asked) = (card.to_string(), asked.to_string());
                all.push((card, asked, n, began, on, task.id.clone()));
            }
        }
        let mut over = Vec::new();
        // The checks that need no new task.
        let mut begun = BTreeSet::new();
        for (card, asked, n, began, on, id) in all {
            let key = format!("{card}-{asked}");
            // Two copies may have begun it again from different versions of the card.
            // The number is the card's version that ended the one before, and copies may have seen
            // different ones. So a task that began from a later card than that counts too.
            let from = kept.first.get(&key).copied().unwrap_or_default();
            if last[&key] > n || (from > n && from >= began) {
                over.extend(on.then_some(id));
                continue;
            }
            let here: Vec<&Card> = cards.iter().filter(|c| c.key == card).collect();
            let ended = if let Some(newest) = here.iter().map(|c| c.updated).max() {
                kept.seen.insert(card.clone(), here[0].desk.clone());
                kept.gone.remove(&card);
                let asks = |c: &&Card| c.check.as_ref().is_some_and(|c| c.asked == asked);
                // An older card than the one that began it only hasn't caught up. One without a
                // date can't be told from a newer one.
                let newer = newest > began || newest == 0;
                (newer && !here.iter().any(asks)).then_some(newest.max(n + 1).max(began + 1))
            } else if let Some(desk) = kept.seen.get(&card)
                // A desk that can't be read says nothing of its cards.
                && desks.iter().any(|(d, root)| d == desk && is_here(root))
            {
                let since = *kept.gone.entry(card.clone()).or_insert(now_ms);
                (now_ms.saturating_sub(since) >= GONE_MS).then_some(n.max(began) + 1)
            } else {
                kept.gone.remove(&card);
                None
            };
            if let Some(from) = ended {
                kept.first.insert(key, from);
                over.extend(on.then_some(id));
            } else {
                begun.insert(key);
            }
        }
        if kept != before {
            arc.put_migration_receipt(RECEIPT, &json!(kept))?;
        }
        let mut changed = !over.is_empty();
        for id in over {
            arc.cancel_scheduled_task(&id)?;
        }
        for card in &cards {
            let Some(check) = card.check.as_ref().filter(|check| check.made) else {
                continue;
            };
            let key = format!("{}-{}", card.key, check.asked);
            let from = kept.first.get(&key).copied().unwrap_or_default();
            if !begun.insert(key.clone()) {
                continue;
            }
            // Every copy gives it the same id and no machine, so only the first in line runs it.
            let mut task = arc.wake_task(
                task_id(&key, from),
                format!("{TITLE}{}", card.id),
                prompt(&card.id, check),
                Trust::Family.as_str(),
                now_ms,
            );
            let since = match card.updated {
                0 => now_ms,
                updated => updated * 1000,
            };
            // The card's date, to tell later which cards are newer.
            task.created_at_ms = Some(since);
            task.next_run_ms = check.schedule.next_run_after(since);
            task.schedule = check.schedule.as_str().into();
            task.one_shot = false;
            task.machine_id = None;
            arc.create_local_task(&task, None)?;
            changed = true;
        }
        if changed {
            self.mark_snapshots_dirty();
        }
        Ok(())
    }
}
