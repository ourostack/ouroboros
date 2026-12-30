//! A habit cancelled while another copy couldn't confirm it. This copy's notes, which wait on the
//! Git remote, say which habits were cancelled here, so a copy that comes back cancels them too,
//! before the bundle's files reach it. A copy that still has an older habit under the name keeps
//! that one until the files do.

use super::{Copies, FORGOTTEN, Note};
use crate::heart::schedule_tools::{HABIT_STATUS_REVISION, cancel_habit_here, revised_at_ms};
use crate::heart::scheduler::habit_cancelled;
use ouro_arc::{ArcError, ArcStore, HABIT_ORIGIN, KIND_HABITS, Record, extract_habit_status};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The cancels this copy has carried out. Each counts once, and outlives the habit's file.
const KIND: &str = "habit_cancels";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HabitCancel {
    pub id: String,
    /// What `tune_habit` gave the cancel.
    pub revision: String,
    /// The habit's own `habit_origin`, which a new habit under the old name doesn't share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

impl HabitCancel {
    /// The cancel `habit` carries.
    fn of(habit: &Record) -> Option<Self> {
        if !habit_cancelled(extract_habit_status(&habit.body)) {
            return None;
        }
        let field = |key: &str| habit.body["frontmatter"][key].as_str().map(str::to_string);
        Some(Self {
            id: habit.id.clone(),
            revision: field(HABIT_STATUS_REVISION)?,
            origin: field(HABIT_ORIGIN),
        })
    }

    /// Whether no other habit can be taken for the one cancelled. Those written by hand, or
    /// before origins had an `id`, can.
    fn names_one_habit(&self) -> bool {
        let origin = self.origin.as_deref().map(serde_json::from_str::<Value>);
        origin.is_some_and(|o| o.is_ok_and(|o| o["id"].is_string()))
    }

    fn key(&self) -> String {
        format!("{}:{}", self.id, self.revision)
    }

    fn know(&self, store: &ArcStore) -> ouro_arc::Result<()> {
        match store.put_record(KIND, &self.key(), &json!(self)) {
            Ok(_) | Err(ArcError::AlreadyExists { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Remembers that `habit` was cancelled here, if it was.
pub(crate) fn know(store: &ArcStore, habit: &Record) -> ouro_arc::Result<()> {
    HabitCancel::of(habit).map_or(Ok(()), |cancel| cancel.know(store))
}

/// The cancels of habits still here, and of those deleted since. One that could be taken for a
/// later habit's is said only for as long as a copy that is away is waited for.
pub(super) fn said(store: &ArcStore, now_ms: u64) -> ouro_arc::Result<Vec<HabitCancel>> {
    let mut said = Vec::new();
    let habits = store.list(KIND_HABITS)?;
    for habit in &habits {
        if let Some(cancel) = HabitCancel::of(habit) {
            cancel.know(store)?;
            said.push(cancel);
        }
    }
    for known in store.list(KIND)? {
        if let Ok(cancel) = serde_json::from_value::<HabitCancel>(known.body)
            && !habits.iter().any(|h| {
                h.id == cancel.id
                    && h.body["frontmatter"][HABIT_ORIGIN].as_str() == cancel.origin.as_deref()
            })
            && (cancel.names_one_habit()
                || revised_at_ms(&cancel.revision)
                    .is_some_and(|at| now_ms.saturating_sub(at) < FORGOTTEN))
        {
            said.push(cancel);
        }
    }
    Ok(said)
}

impl Copies {
    /// Cancels here each habit that the other copies' `notes` say was cancelled.
    pub(super) fn learn_habit_cancels(&self, notes: &[Note]) -> Result<(), String> {
        let others = notes.iter().filter(|n| n.machine != self.place.machine);
        let mut all = Ok(());
        for cancel in others.flat_map(|n| &n.habit_cancels) {
            // One that fails doesn't keep the rest running.
            all = all.and(self.learn_habit_cancel(cancel));
        }
        all
    }

    fn learn_habit_cancel(&self, cancel: &HabitCancel) -> Result<(), String> {
        let known = self.store.get_record(KIND, &cancel.key());
        if known.map_err(|e| e.to_string())?.is_some() {
            return Ok(());
        }
        let Some(changed) = cancel_habit_here(&self.place.bundle, &self.store, cancel)? else {
            return Ok(());
        };
        cancel.know(&self.store).map_err(|e| e.to_string())?;
        if changed {
            self.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "habit_cancelled_elsewhere",
                    Level::Info,
                    self.clock.now_ms(),
                )
                .attr("habit_id", cancel.id.clone()),
            );
        }
        Ok(())
    }
}
