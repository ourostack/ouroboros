//! Which parts of a promise each machine has. Every copy says it in its note, and each keeps what
//! the others last said in its own database, where a program without the notes' key can read it:
//! Housesitter shows the owner who has each part of what they asked for.
//!
//! A part is told by its promise's id and its number, never in words.

use super::{Copies, FORGOTTEN, is_home, lock, monitors, watches};
use ouro_arc::{ArcStore, ScheduledTask};
use serde::{Deserialize, Serialize};
use serde_json::json;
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
    /// When it was made, if it is a watch: a machine declared lost keeps none of its older ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) watch_ms: Option<u64>,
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
                watch_ms: watch.as_ref().map(|_| task.created_at_ms.unwrap_or(now)),
            }
        }));
    }
    parts.sort_by(|a, b| (&a.step, &a.task).cmp(&(&b.step, &b.task)));
    parts
}

impl Copies {
    /// Saves which parts each other machine last said it has, and when it was last heard. One that
    /// has none is saved too, so its newer word stands against what another copy last heard.
    pub(super) fn keep_parts(&self) -> ouro_arc::Result<()> {
        let now = self.clock.now_ms();
        let cancelled = self.cancelled_unheard();
        let heard: Vec<_> = lock(&self.state)
            .peers
            .values()
            .map(|p| (p.note.clone(), p.moved_ms))
            .collect();
        // The last note of a machine that went quiet still has a watch another took over since.
        let taken = watches::taken(&self.store, heard.iter().map(|(note, _)| note))?;
        let said = heard.into_iter().filter_map(|(note, moved_ms)| {
            Some((note.machine, note.name, note.at_ms, moved_ms, note.parts?))
        });
        let mut kept: BTreeMap<_, _> = self
            .store
            .list(KIND)?
            .into_iter()
            .map(|row| (row.id, (row.generation, row.body)))
            .collect();
        for (machine, name, said_ms, moved_ms, parts) in said {
            let known = kept.remove(&machine);
            // After a restart a note's own time stands in for when it came, and its machine's
            // clock may be wrong.
            let heard_ms = known
                .as_ref()
                .filter(|(_, body)| body["said_ms"] == said_ms)
                .and_then(|(_, body)| body["heard_ms"].as_u64())
                .unwrap_or(moved_ms);
            if now.saturating_sub(heard_ms) >= FORGOTTEN {
                if let Some((generation, _)) = known {
                    self.store.delete_record(KIND, &machine, generation)?;
                }
                continue;
            }
            let mut has = Vec::new();
            for part in parts {
                let over = cancelled.contains(&part.task)
                    || self.ended_here(&part.task)?
                    || taken.get(&part.task).is_some_and(|has| *has != machine);
                if !over {
                    has.push(json!({"step": part.step, "now": part.now, "next_ms": part.next_ms}));
                }
            }
            let body =
                json!({"name": name, "said_ms": said_ms, "heard_ms": heard_ms, "parts": has});
            match known {
                Some((_, known)) if known == body => {}
                Some((generation, _)) => {
                    self.store.cas_update(KIND, &machine, generation, &body)?;
                }
                None => {
                    self.store.put_record(KIND, &machine, &body)?;
                }
            }
        }
        // One not heard since this copy started may only be out of reach.
        for (machine, (generation, body)) in kept {
            let heard = body["heard_ms"].as_u64().unwrap_or_default();
            if now.saturating_sub(heard) >= FORGOTTEN {
                self.store.delete_record(KIND, &machine, generation)?;
            }
        }
        Ok(())
    }

    /// Whether this copy knows the task to be over, as when it finished it for a machine that has
    /// gone quiet.
    fn ended_here(&self, task: &str) -> ouro_arc::Result<bool> {
        let known = self.store.get_scheduled_task(task)?;
        // Switched off or cut off here says nothing of the machine that has it.
        Ok(known.is_some_and(|t| {
            matches!(
                t.body.status.as_str(),
                "completed" | "rested" | "failed" | "cancelled"
            )
        }))
    }
}
