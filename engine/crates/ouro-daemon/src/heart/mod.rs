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

use ouro_arc::{ArcError, ArcStore, Source};
use ouro_core::exec::Trust;
use ouro_core::{OsRng, random_hex};

/// Where a wake about the session `about` comes from.
pub(crate) fn wake_source(store: &ArcStore, about: &str, now_ms: u64) -> Source {
    // Which chat of which machine that is can't be told here, and no chat here has that name.
    if about.ends_with(copies::calls::ABROAD) {
        return Source::default();
    }
    // A helper or a side turn is part of the chat it was started from.
    let chat = about.split("/sub-").next().unwrap_or_default();
    let chat = chat
        .strip_suffix(ouro_core::waiting::BESIDE)
        .unwrap_or(chat);
    (store.source_for_session(chat, Some(now_ms))).unwrap_or_default()
}

impl crate::Daemon {
    /// Wakes the agent once, now, with `prompt`: a one-shot scheduled task of its own, so it
    /// waits for no chat. `about` is the session it is about, or empty. Answers the task's id.
    pub(crate) fn wake_agent(
        &self,
        about: &str,
        title: String,
        prompt: String,
    ) -> crate::Result<String> {
        let id = format!("task-{}-{}", self.clock().now_ms(), random_hex(&OsRng, 4));
        self.wake_agent_as(id.clone(), about, Trust::Family, title, prompt)?;
        Ok(id)
    }

    /// [`wake_agent`](Self::wake_agent) for something a session of `trust` began: its turn runs
    /// with that trust, never more. Asking again under the same `id` changes nothing.
    pub(crate) fn wake_agent_as(
        &self,
        id: String,
        about: &str,
        trust: Trust,
        title: String,
        prompt: String,
    ) -> crate::Result<()> {
        let store = self.arc_store()?;
        let now_ms = self.clock().now_ms();
        let task = store.wake_task(id, title, prompt, trust.as_str(), now_ms);
        let source = wake_source(&store, about, now_ms);
        match store.create_local_task(&task, Some(&source)) {
            Err(ArcError::AlreadyExists { .. }) => return Ok(()),
            made => made?,
        };
        self.mark_snapshots_dirty();
        Ok(())
    }
}
