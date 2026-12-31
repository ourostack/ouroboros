//! Heart: the beat, and only the beat. The scheduler that fires habits and reminders on time,
//! the tools the agent uses to set its own rhythm, the promise sweep, and the upkeep that keeps
//! `state/` bounded.

mod asks;
mod cares;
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

pub(crate) mod hand_off;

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
        self.wake_agent_in(None, id, trust, title, prompt)
    }

    /// [`wake_agent_as`](Self::wake_agent_as), in the session `run_in` when there is one.
    pub(crate) fn wake_agent_in(
        &self,
        run_in: Option<String>,
        id: String,
        trust: Trust,
        title: String,
        prompt: String,
    ) -> crate::Result<()> {
        let store = self.arc_store()?;
        let now_ms = self.clock().now_ms();
        let mut task = store.wake_task(id, title, prompt, trust.as_str(), now_ms);
        task.run_in = run_in;
        match store.create_local_task(&task, None) {
            Err(ArcError::AlreadyExists { .. }) => return Ok(()),
            made => made?,
        };
        self.mark_snapshots_dirty();
        Ok(())
    }
}
