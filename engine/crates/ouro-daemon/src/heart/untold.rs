//! Gives a card that is finished, except that nobody told the person, a turn to tell them.
//! Desk opens no worker for that step: it belongs to the agent that talks to them.

use super::asks_to_cards::{NOT_HERE, TELL, slashed};
use ouro_arc::{ArcStore, ScheduledTask, parse_iso8601_utc_ms};
use ouro_core::Trust;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

const MINUTE: u64 = 60 * 1000;
pub(super) const LOOK_EVERY_MS: u64 = 5 * MINUTE;
/// A turn that just finished the work is often still telling them.
const QUIET_MS: u64 = 10 * MINUTE;
const AGAIN_AFTER_MS: u64 = 24 * 60 * MINUTE;
// 3 turns: the plan for #4112 12-25, so a step no turn can settle doesn't start one every day for
// good; guess, not measured. A date on the step starts another.
const TURNS_LIMIT: u64 = 3;
const RECEIPT: &str = "told-on-cards";
const TASK: &str = "tell-";

/// Whether the task `id` is such a turn. The copies go on telling each other of those that ended,
/// so that one that was away counts them too.
pub(super) fn is_turn(id: &str) -> bool {
    id.starts_with(TASK)
}

pub(super) struct Step {
    pub(super) name: String,
    pub(super) depends_on: Vec<String>,
    pub(super) state: String,
    pub(super) evidence: String,
}

impl Step {
    pub(super) fn settled(&self) -> bool {
        matches!(&*self.state, "delivered" | "dropped")
    }

    pub(super) fn tells(&self) -> bool {
        let more = self.name.strip_prefix(TELL);
        more.is_some_and(|more| {
            more.is_empty()
                || more
                    .strip_prefix('-')
                    .is_some_and(|n| n.parse::<u32>().is_ok())
        })
    }
}

fn cells(row: &str) -> Option<Vec<String>> {
    let row = row.trim().strip_prefix('|')?.replace("\\|", "\0");
    let row = row.strip_suffix('|').unwrap_or(&row);
    let cells = row.split('|').map(|c| c.trim().replace('\0', "|"));
    Some(cells.collect())
}

/// The rows of the card's `## Steps` table. None when one can't be read, as it may be open work.
pub(super) fn steps(card: &str) -> Option<Vec<Step>> {
    let mut rows = card
        .lines()
        .skip_while(|l| l.trim_end() != "## Steps")
        .skip(1)
        .take_while(|l| !l.starts_with("## "))
        .filter_map(cells);
    let heading = rows.next()?;
    let column = |name: &str| heading.iter().position(|c| c.eq_ignore_ascii_case(name));
    let (name, depends_on) = (column("step")?, column("depends on")?);
    let (state, evidence) = (column("state")?, column("evidence")?);
    let plain = |s: &str| s.trim().trim_matches('`').to_string();
    rows.skip(1)
        .map(|row| {
            (row.len() == heading.len()).then(|| Step {
                name: plain(&row[name]),
                depends_on: row[depends_on].split(',').map(plain).collect(),
                state: row[state].to_lowercase(),
                evidence: row[evidence].clone(),
            })
        })
        .collect()
}

/// Whether all that `step` tells about is done: what it depends on or, when it names none of the
/// card's steps, everything else on the card.
fn work_is_done(step: &Step, all: &[Step]) -> bool {
    let named = |s: &&Step| step.depends_on.contains(&s.name);
    match all.iter().any(|s| named(&s)) {
        true => all.iter().filter(named).all(Step::settled),
        false => all.iter().filter(|s| !s.tells()).all(Step::settled),
    }
}

pub(super) fn time(text: &str) -> Option<u64> {
    let text = text.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    parse_iso8601_utc_ms(text)
        .or_else(|_| parse_iso8601_utc_ms(&format!("{text}T00:00Z")))
        .ok()
}

/// The last date the step says it waits for, past or not: right after `Look again by:`, or in a
/// sentence that begins with `Waits for`.
pub(super) fn waits_until(evidence: &str) -> Option<u64> {
    let text = evidence.to_lowercase();
    let after = |mark| text.split(mark).skip(1);
    let looks = after("look again by:").filter_map(|t| t.split_whitespace().next());
    let waits = after("waits for ").filter_map(|t| t.split(". ").next());
    let waits = waits.flat_map(str::split_whitespace);
    looks.chain(waits).filter_map(time).max()
}

/// A step that is only to tell them, with the work it tells about done.
struct Untold {
    card: String,
    step: String,
    key: String,
    finished_ms: u64,
    until: Option<u64>,
}

/// The live cards' finished but untold steps, and the keys of those that were told.
fn read_cards(bundle_root: &Path) -> (Vec<Untold>, Vec<String>) {
    let (mut untold, mut told) = (Vec::new(), Vec::new());
    for (desk, root) in ouro_mind::bundle::desk_roots(bundle_root) {
        for file in super::cards::live_card_files(&root) {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Some(all) = steps(&text) else {
                continue;
            };
            // The same on Windows, as the copies know the turn by it.
            let id = file.parent().and_then(|dir| dir.strip_prefix(&root).ok());
            let id = slashed(id.unwrap_or(&file));
            let card = desk.iter().cloned().chain([id]).collect::<Vec<_>>();
            let card = card.join("/");
            let field = |name| super::cards::card_field(&text, name);
            let open = matches!(&*field("status"), "processing" | "validating");
            for step in all.iter().filter(|s| s.tells()) {
                let key = crate::sha256_hex(format!("{card} {}", step.name).as_bytes());
                let key = key[..12].to_string();
                let until = waits_until(&step.evidence);
                let waits = match &*step.state {
                    "pending" | "in progress" => true,
                    // Without a date it has a question for somebody, or is another card's.
                    "blocked" => until.is_some() && !step.evidence.contains(NOT_HERE),
                    _ => false,
                };
                if step.settled() {
                    told.push(key);
                } else if open && waits && work_is_done(step, &all) {
                    untold.push(Untold {
                        card: card.clone(),
                        step: step.name.clone(),
                        key,
                        finished_ms: time(&field("updated")).unwrap_or_default(),
                        until,
                    });
                }
            }
        }
    }
    (untold, told)
}

/// When this step's next turn is due and which of its turns that is, by the turns it had since it
/// was last told. None while one is under way or nothing is left to try.
fn next_turn(untold: &Untold, had: &[&ScheduledTask]) -> Option<(u64, u64)> {
    let turn = had.len() as u64 + 1;
    let Some(last) = had.last() else {
        let quiet = untold.finished_ms + QUIET_MS;
        return Some((quiet.max(untold.until.unwrap_or_default()), turn));
    };
    if last.enabled && matches!(&*last.status, "active" | "running") {
        return None;
    }
    // One cancelled before it ran was made once it was due.
    let ran = last.last_run_ms.or(last.created_at_ms).unwrap_or_default();
    match untold.until {
        Some(until) if until > ran => Some((until, turn)),
        _ if last.status == "cancelled" || turn > TURNS_LIMIT => None,
        _ => Some((ran + AGAIN_AFTER_MS, turn)),
    }
}

fn prompt(untold: &Untold, turn: u64) -> String {
    let mut prompt = format!(
        "The work on a desk card is done, but its step that is only to tell the person is still \
         open, and nothing else tells them. This turn was started for that: {}\n\n\
         Read the card and its log first, as they are now. If the step is settled by now, stop. \
         Don't do the work again. Find who asked and the chat they asked in, and look there \
         whether they already know. If they do, set the step to `delivered` with what shows it.\n\n\
         If the step or that chat shows that it was handed over there already, don't hand it over \
         again. Look for what came of it. If the chat told them, set the step to `delivered` with \
         what shows it. If it decided they don't need it, set the step to `dropped` with its \
         reason. If it put it off until a time still to come, leave the step `pending` with \
         `Look again by:` and that time. If nothing shows what it did, that chat still has \
         it, so don't send it there again either. Leave the step `pending` and say so on it, but \
         don't give it a new `Look again by:`, or the looks would never end.\n\n\
         Otherwise, if they don't know, tell them there with `send_message`, in your own words: \
         what came of what they asked, and whatever they need to use it. If the card has a \
         `## Keep checking` section, tell them too that you go on checking it until they say \
         stop. If the result says it \
         was sent, set the step to `delivered`, with when and where you told them. If it says the \
         message isn't confirmed, or doesn't show whether it arrived, look in the chat before you \
         settle the step or send it again. If the step says that sending isn't enough, settle it \
         only by what it asks for instead.\n\n\
         If the result says `handed`, they haven't been told yet: that chat decides what to say. \
         Leave the step `pending`, and say on it when you handed it to which chat, with \
         `Look again by:` and a time about an hour from now.\n\n\
         If several people asked, do all of this for each of them and their own chat, and \
         settle the step only once that is settled for all. Set the card to done only when \
         nothing on it is left open.\n\n\
         If the card says another agent tells them, or somebody else is at it now, leave it to \
         them. If it has to wait for something else, say on the step what for, \
         with `Look again by:` and a time such as 2027-01-05T10:00Z: a turn starts then. If you \
         can't find who to tell or how, say on the step what you tried.",
        json!({"card": untold.card, "step": untold.step})
    );
    if turn > 1 {
        prompt.push_str(
            "\n\nAn earlier turn was started for this and the step is still open. Find out why \
             before you try the same again.",
        );
    }
    if turn >= TURNS_LIMIT {
        prompt.push_str(
            " No other turn starts by itself after this one unless the step has a time to look \
             again, so don't leave it open without saying on it what was tried and what is in the \
             way.",
        );
    }
    prompt
}

impl crate::Daemon {
    /// Starts at most one turn a look, so that many such cards at once don't all start together.
    pub(super) fn tell_of_finished_cards(
        &self,
        arc: &ArcStore,
        now_ms: u64,
    ) -> ouro_arc::Result<()> {
        let (untold, told) = read_cards(self.bundle().root());
        if untold.is_empty() && told.is_empty() {
            return Ok(());
        }
        let mut turns: BTreeMap<String, Vec<(u64, ScheduledTask)>> = BTreeMap::new();
        for task in arc.list_scheduled_tasks()? {
            let id = task.id.strip_prefix(TASK).and_then(|id| {
                let (key, n) = id.split_once('-')?;
                Some((key.to_string(), n.parse().ok()?))
            });
            if let Some((key, n)) = id {
                turns.entry(key).or_default().push((n, task));
            }
        }
        for turns in turns.values_mut() {
            turns.sort_by_key(|(n, _)| *n);
        }
        // The first turn that doesn't count as an earlier try for a step that was told and is open
        // again, as for a repeated ask.
        let receipt = arc.migration_receipt(RECEIPT)?.unwrap_or_default();
        let before: BTreeMap<String, u64> = serde_json::from_value(receipt).unwrap_or_default();
        let mut first = before.clone();
        for key in told {
            if let Some((n, _)) = turns.get(&key).and_then(|t| t.last()) {
                first.insert(key, n + 1);
            }
        }
        if first != before {
            arc.put_migration_receipt(RECEIPT, &json!(first))?;
        }

        let due = untold.iter().filter_map(|step| {
            let from = first.get(&step.key).copied().unwrap_or_default();
            let turns = turns.get(&step.key).map_or(&[][..], |t| t);
            let n = turns.last().map_or(0, |(n, _)| n + 1).max(from);
            let had = turns.iter().filter(|(n, _)| *n >= from).map(|(_, t)| t);
            let (due_ms, turn) = next_turn(step, &had.collect::<Vec<_>>())?;
            (due_ms <= now_ms).then_some((due_ms, n, turn, step))
        });
        let Some((due_ms, n, turn, step)) = due.min_by_key(|(due, .., step)| (*due, &step.key))
        else {
            return Ok(());
        };
        // Every copy that finds it gives it the same id and time and no machine of its own, so only
        // the first in line runs it.
        let mut task = arc.wake_task(
            format!("{TASK}{}-{n}", step.key),
            "Tell them what came of a finished card".into(),
            prompt(step, turn),
            Trust::Family.as_str(),
            now_ms,
        );
        task.next_run_ms = Some(due_ms);
        task.machine_id = None;
        arc.create_local_task(&task, None)?;
        self.mark_snapshots_dirty();
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_step_waits_until_the_last_date_it_names() {
        let at = |text| Some(parse_iso8601_utc_ms(text).unwrap());
        for (evidence, until) in [
            (
                "He's away. Look again by: 2027-01-05T10:00Z.",
                at("2027-01-05T10:00Z"),
            ),
            ("Waits for 2027-01-05", at("2027-01-05T00:00Z")),
            (
                "Waits for a/b#1 to merge and `2027-01-05`. Look again by: 2027-01-07T10:00Z",
                at("2027-01-07T10:00Z"),
            ),
            (
                "Look again by: 2027-01-05T10:00Z. Her trip is on 2027-02-01",
                at("2027-01-05T10:00Z"),
            ),
            ("Waits for a/b#1 to merge. Her trip is on 2027-02-01", None),
            ("Waits for a/b#1 to merge", None),
            ("Look again by: 2027-01-05T10:00Z-año", None),
            ("The work was done on 2027-01-05", None),
        ] {
            assert_eq!(waits_until(evidence), until, "{evidence}");
        }
    }

    #[test]
    fn a_turn_cancelled_before_it_ran_ends_its_date() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let step = |until| Untold {
            card: "trips/boat".into(),
            step: TELL.into(),
            key: "a".into(),
            finished_ms: 0,
            until: Some(until),
        };
        let wake = arc.wake_task("tell-a-0".into(), "".into(), "".into(), "family", 1_000);
        arc.create_local_task(&wake, None).unwrap();
        let cancelled = arc.cancel_scheduled_task("tell-a-0").unwrap();
        assert_eq!(next_turn(&step(900), &[&cancelled]), None);
        assert_eq!(next_turn(&step(2_000), &[&cancelled]), Some((2_000, 2)));
    }

    #[test]
    fn only_the_work_it_tells_about_has_to_be_done() {
        let card = |depends_on, other| {
            let card = format!(
                "## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
                 | book | — | — | delivered | a \\| b |\n| pack | — | — | {other} | |\n\
                 | tell-the-person | {depends_on} | — | pending | |\n"
            );
            let steps = steps(&card).unwrap();
            work_is_done(steps.iter().find(|s| s.tells()).unwrap(), &steps)
        };
        assert!(card("—", "dropped"));
        assert!(!card("—", "merged"));
        assert!(card("`book`", "pending"));
        assert!(!card("book, pack", "pending"));
    }

    #[test]
    fn a_table_with_a_row_it_cannot_read_is_left_alone() {
        let card = |row| {
            steps(&format!(
                "## Steps\n| Step | State | Depends on | Evidence |\n|---|---|---|---|\n{row}\n"
            ))
        };
        let read = card("| book | in progress | — ||").unwrap();
        assert_eq!((&*read[0].name, &*read[0].state), ("book", "in progress"));
        assert!(card("| book | in progress |").is_none());
    }
}
