//! A habit cancelled while another copy couldn't confirm it. This copy's notes, which wait on the
//! Git remote, say which habits were cancelled here, so a copy that comes back cancels them too,
//! before the bundle's files reach it. A copy that still has an older habit under the name keeps
//! that one until the files do.

use super::{Copies, FORGOTTEN, MINUTE, Note};
use crate::heart::schedule_tools::{HABIT_STATUS_REVISION, revised_at_ms, writing_habits};
use crate::heart::scheduler::habit_cancelled;
use ouro_arc::{
    ArcError, ArcStore, HABIT_ORIGIN, KIND_HABITS, Record, extract_habit_status,
    sync_bundle_habits_dir,
};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The cancels this copy has carried out. Each counts once, and outlives the habit's file.
const KIND: &str = "habit_cancels";
/// How long a deleted habit's cancel is said when no other habit can be taken for it. Chosen by
/// this module's author on 30 December 2026, as a guess at the longest a machine in use stays off:
/// longer only makes every note larger.
const SAID_FOR: u64 = 90 * 24 * 60 * MINUTE;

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

    fn is_for(&self, habit: &Record) -> bool {
        habit.id == self.id
            && habit.body["frontmatter"][HABIT_ORIGIN].as_str() == self.origin.as_deref()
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

/// Cancels `habit` as another copy asked, and says whether it still ran. Only this copy's record
/// changes: its file may be deleted or replaced by now where it was cancelled, and a change here
/// would then hold up the bundle's sync.
pub(crate) fn cancel_record(
    store: &ArcStore,
    habit: Record,
    revision: &str,
) -> ouro_arc::Result<bool> {
    let ran = !habit_cancelled(extract_habit_status(&habit.body));
    if ran {
        let mut body = habit.body;
        body["status"] = json!("cancelled");
        body["frontmatter"]["status"] = json!("cancelled");
        body["frontmatter"][HABIT_STATUS_REVISION] = json!(revision);
        store.cas_update(KIND_HABITS, &habit.id, habit.generation, &body)?;
    }
    if let Some(cancelled) = store.get_record(KIND_HABITS, &habit.id)? {
        know(store, &cancelled)?;
    }
    Ok(ran)
}

/// Cancels again each habit whose file came back after this copy knew it was cancelled, such as
/// from a copy that changed the file before it heard. Says how many.
pub(crate) fn keep(store: &ArcStore) -> ouro_arc::Result<u64> {
    let _writing = writing_habits();
    let mut kept = 0;
    for known in store.list(KIND)? {
        let Ok(cancel) = serde_json::from_value::<HabitCancel>(known.body) else {
            continue;
        };
        // Without an `id`, what is there now may be a later habit.
        if cancel.names_one_habit()
            && let Some(habit) = store.get_record(KIND_HABITS, &cancel.id)?
            && cancel.is_for(&habit)
            && cancel_record(store, habit, &cancel.revision)?
        {
            kept += 1;
        }
    }
    Ok(kept)
}

/// The cancels of habits still here, and of those deleted since: for less long when a later habit
/// could be taken for the one cancelled.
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
        let Ok(cancel) = serde_json::from_value::<HabitCancel>(known.body) else {
            continue;
        };
        let long = if cancel.names_one_habit() {
            SAID_FOR
        } else {
            FORGOTTEN
        };
        if !habits.iter().any(|h| cancel.is_for(h))
            && revised_at_ms(&cancel.revision).is_some_and(|at| now_ms.saturating_sub(at) < long)
        {
            said.push(cancel);
        }
    }
    Ok(said)
}

impl Copies {
    /// Cancels here each habit that the other copies' `notes` say was cancelled.
    pub(super) fn learn_habit_cancels(&self, notes: &[Note]) -> ouro_arc::Result<()> {
        let mut new: Vec<&HabitCancel> = Vec::new();
        for note in notes.iter().filter(|n| n.machine != self.place.machine) {
            for cancel in &note.habit_cancels {
                if revised_at_ms(&cancel.revision).is_some()
                    && !new.contains(&cancel)
                    && self.store.get_record(KIND, &cancel.key())?.is_none()
                {
                    new.push(cancel);
                }
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        let _writing = writing_habits();
        sync_bundle_habits_dir(&self.place.bundle, &self.store)?;
        let mut all = Ok(());
        for cancel in new {
            // One that fails doesn't keep the rest running.
            all = all.and(self.learn_habit_cancel(cancel));
        }
        all
    }

    fn learn_habit_cancel(&self, cancel: &HabitCancel) -> ouro_arc::Result<()> {
        let habit = self.store.get_record(KIND_HABITS, &cancel.id)?;
        // One this copy doesn't have stays unknown: its file may still arrive.
        let Some(habit) = habit.filter(|h| cancel.is_for(h)) else {
            return Ok(());
        };
        if cancel_record(&self.store, habit, &cancel.revision)? {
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
        cancel.know(&self.store)
    }
}
