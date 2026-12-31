//! Which parts of a promise each machine has. Every copy says it in its note, and each keeps what
//! the others last said in its own database, where a program without the notes' key can read it:
//! Housesitter shows the owner who has each part of what they asked for.
//!
//! A part is told by its promise's id and its number, never in words.

use super::{Copies, FORGOTTEN, is_home, lock, monitors};
use ouro_arc::{ArcStore, ScheduledTask};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const KIND: &str = "copies_parts";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Part {
    /// `<promise>#<number>`, as in a `Promise-Step:` line.
    step: String,
    /// The task that has it.
    task: String,
    /// It is being worked on, not waited with.
    now: bool,
    #[serde(default)]
    next_ms: Option<u64>,
    #[serde(default)]
    pub(super) created_at_ms: Option<u64>,
}

/// The parts that the live ones of `tasks` have on the machine with this id and name. A task made
/// on another machine is that one's, unless this one runs it now.
pub(super) fn here(
    store: &ArcStore,
    tasks: &[ScheduledTask],
    (id, name): (&str, &str),
    paused: bool,
    now: u64,
) -> Vec<Part> {
    let mut parts = Vec::new();
    for task in tasks {
        let mut steps = monitors::assigned_steps(task).peekable();
        let home = task.machine_id.as_deref();
        let ours = home.is_none_or(|home| is_home(home, id, name));
        if steps.peek().is_none() || !(ours || task.status == "running") {
            continue;
        }
        let watch = monitors::of(store, &task.id);
        let over = watch.as_ref().is_some_and(|m| {
            m.done
                || monitors::deadline(m).is_some_and(|end| now >= end)
                || monitors::kept_by(store, task, m).is_some()
        });
        if over || !monitors::live_on_board(task, watch.as_ref(), paused) {
            continue;
        }
        parts.extend(steps.map(|step| {
            Part {
                step: step.into(),
                task: task.id.clone(),
                now: task.status == "running",
                next_ms: task
                    .next_run_ms
                    .filter(|at| task.status == "active" && *at > now),
                created_at_ms: task.created_at_ms,
            }
        }));
    }
    parts.sort_by(|a, b| (&a.step, &a.task).cmp(&(&b.step, &b.task)));
    parts
}

impl Copies {
    /// Saves which parts each other machine last said it has, and when it was last heard.
    pub(super) fn keep_parts(&self) -> ouro_arc::Result<()> {
        let now = self.clock.now_ms();
        let cancelled = self.cancelled_unheard();
        let said: BTreeMap<String, Option<Value>> = lock(&self.state)
            .peers
            .values()
            .map(|p| {
                let parts: Vec<_> = p
                    .note
                    .parts
                    .iter()
                    .filter(|part| !cancelled.contains(&part.task))
                    .map(
                        |part| json!({"step": part.step, "now": part.now, "next_ms": part.next_ms}),
                    )
                    .collect();
                let body = json!({"name": p.note.name, "heard_ms": p.moved_ms, "parts": parts});
                (p.note.machine.clone(), (!parts.is_empty()).then_some(body))
            })
            .collect();
        let mut kept = BTreeMap::new();
        for row in self.store.list(KIND)? {
            // One not heard since this copy started may only be out of reach.
            let body = said.get(&row.id).map_or(Some(&row.body), Option::as_ref);
            let heard = body.and_then(|b| b["heard_ms"].as_u64());
            if heard.is_none_or(|at| now.saturating_sub(at) >= FORGOTTEN) {
                self.store.delete_record(KIND, &row.id, row.generation)?;
            } else {
                kept.insert(row.id, (row.generation, row.body));
            }
        }
        for (machine, body) in said {
            let Some(body) = body else { continue };
            let heard = body["heard_ms"].as_u64().unwrap_or_default();
            match kept.get(&machine) {
                Some((_, known)) if *known == body => {}
                Some((generation, _)) => {
                    self.store.cas_update(KIND, &machine, *generation, &body)?;
                }
                None if now.saturating_sub(heard) >= FORGOTTEN => {}
                None => {
                    self.store.put_record(KIND, &machine, &body)?;
                }
            }
        }
        Ok(())
    }
}
