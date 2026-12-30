//! A habit cancelled while another copy couldn't confirm it. This copy's notes, which wait on the
//! Git remote, say which habits were cancelled here, so a copy that comes back cancels them too,
//! whether or not the bundle's files have reached it.

use super::{Copies, Note};
use crate::heart::schedule_tools::{HABIT_STATUS_REVISION, cancel_habit_here};
use crate::heart::scheduler::habit_cancelled;
use ouro_arc::{ArcError, ArcStore, KIND_HABITS, extract_habit_status};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde_json::json;
use std::collections::BTreeMap;

/// The cancels this copy has carried out. Each counts once, so a new habit under an old name
/// isn't cancelled by what a copy that was away still says of the old one.
const KIND: &str = "habit_cancels";

fn key(id: &str, revision: &str) -> String {
    format!("{id}:{revision}")
}

fn know(store: &ArcStore, id: &str, revision: &str) -> ouro_arc::Result<()> {
    match store.put_record(KIND, &key(id, revision), &json!({})) {
        Ok(_) | Err(ArcError::AlreadyExists { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The habits cancelled here, each with the revision `tune_habit` gave it.
pub(super) fn said(store: &ArcStore) -> ouro_arc::Result<BTreeMap<String, String>> {
    let mut said = BTreeMap::new();
    for habit in store.list(KIND_HABITS)? {
        let revision = habit.body["frontmatter"][HABIT_STATUS_REVISION].as_str();
        if let Some(revision) = revision
            && habit_cancelled(extract_habit_status(&habit.body))
        {
            know(store, &habit.id, revision)?;
            said.insert(habit.id, revision.to_string());
        }
    }
    Ok(said)
}

impl Copies {
    /// Cancels here each habit that the other copies' `notes` say was cancelled.
    pub(super) fn learn_habit_cancels(&self, notes: &[Note]) -> Result<(), String> {
        let others = notes.iter().filter(|n| n.machine != self.place.machine);
        let mut all = Ok(());
        for (id, revision) in others.flat_map(|n| &n.habit_cancels) {
            // One that fails doesn't keep the rest running.
            all = all.and(self.learn_habit_cancel(id, revision));
        }
        all
    }

    fn learn_habit_cancel(&self, id: &str, revision: &str) -> Result<(), String> {
        let known = self.store.get_record(KIND, &key(id, revision));
        if known.map_err(|e| e.to_string())?.is_some() {
            return Ok(());
        }
        let Some(changed) = cancel_habit_here(&self.place.bundle, &self.store, id, revision)?
        else {
            return Ok(());
        };
        know(&self.store, id, revision).map_err(|e| e.to_string())?;
        if changed {
            self.log.emit(
                TelemetryEvent::new(
                    "copies",
                    "habit_cancelled_elsewhere",
                    Level::Info,
                    self.clock.now_ms(),
                )
                .attr("habit_id", id),
            );
        }
        Ok(())
    }
}
