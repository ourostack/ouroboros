//! Heart: the beat, and only the beat. The scheduler that fires habits and reminders on time,
//! the tools the agent uses to set its own rhythm, the daily look back, and the upkeep that keeps
//! `state/` bounded.

pub(crate) mod asks;
mod asks_to_cards;
pub(crate) mod cards;
mod cares;
pub mod copies;
pub mod daily;
pub(crate) mod family_reviews;
pub(crate) mod fresh_look;
pub mod git;
mod keep_checking;
pub mod launchd;
pub mod monitors;
pub(crate) mod notes;
pub mod progress;
pub(crate) mod refused_sign_in;
pub mod schedule_tools;
pub mod scheduler;
pub mod sign_ins;
pub mod sync_now;
mod untold;
pub mod upkeep;

pub(crate) mod coding_tools;
pub(crate) mod hand_off;
pub(crate) mod looks;

use ouro_arc::ArcError;
use ouro_core::exec::Trust;
use ouro_core::{OsRng, random_hex};

impl crate::Daemon {
    /// Wakes the agent once, now, with `prompt`: a one-shot scheduled task of its own, so it
    /// waits for no chat. Answers the task's id.
    pub(crate) fn wake_agent(&self, title: String, prompt: String) -> crate::Result<String> {
        let id = format!("task-{}-{}", self.clock().now_ms(), random_hex(&OsRng, 4));
        self.wake_agent_as(id.clone(), Trust::Family, title, prompt)?;
        Ok(id)
    }

    /// [`wake_agent`](Self::wake_agent) for something a session of `trust` began: its turn runs
    /// with that trust, never more. Asking again under the same `id` changes nothing.
    pub(crate) fn wake_agent_as(
        &self,
        id: String,
        trust: Trust,
        title: String,
        prompt: String,
    ) -> crate::Result<()> {
        let store = self.arc_store()?;
        let now_ms = self.clock().now_ms();
        let task = store.wake_task(id, title, prompt, trust.as_str(), now_ms);
        match store.create_local_task(&task, None) {
            Err(ArcError::AlreadyExists { .. }) => return Ok(()),
            made => made?,
        };
        self.mark_snapshots_dirty();
        Ok(())
    }
}
