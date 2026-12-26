//! Heart: the beat, and only the beat. The scheduler that fires habits and reminders on time,
//! the tools the agent uses to set its own rhythm, the promise sweep, and the upkeep that keeps
//! `state/` bounded.

pub mod copies;
pub mod git;
pub mod launchd;
pub mod monitors;
pub(crate) mod notes;
pub mod obligations;
pub(crate) mod refused_sign_in;
pub mod schedule_tools;
pub mod scheduler;
pub mod sign_ins;
pub mod upkeep;

use ouro_core::{OsRng, random_hex};

impl crate::Daemon {
    /// Wakes the agent once, now, with `prompt`: a one-shot scheduled task of its own, so it
    /// waits for no chat. Answers the task's id.
    pub(crate) fn wake_agent(&self, title: String, prompt: String) -> crate::Result<String> {
        let now_ms = self.clock().now_ms();
        let id = format!("task-{now_ms}-{}", random_hex(&OsRng, 4));
        let store = self.arc_store()?;
        store.create_scheduled_task(&store.wake_task(
            id.clone(),
            title,
            prompt,
            "family",
            now_ms,
        ))?;
        self.mark_snapshots_dirty();
        Ok(id)
    }
}
