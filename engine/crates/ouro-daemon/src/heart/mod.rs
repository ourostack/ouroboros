//! Heart: the beat, and only the beat. The scheduler that fires habits and reminders on time,
//! the tools the agent uses to set its own rhythm, the daily look back, and the upkeep that keeps
//! `state/` bounded.

pub(crate) mod asks;
mod asks_to_cards;
pub(crate) mod backup_model;
pub(crate) mod cards;
mod cares;
pub mod copies;
pub mod daily;
pub(crate) mod family_reviews;
pub(crate) mod fresh_look;
pub mod git;
pub(crate) mod habit_pause;
pub(crate) mod keep_checking;
pub mod launchd;
mod left;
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

pub(crate) use left::{Starters, work_home};
use ouro_arc::{ArcError, ArcStore, Source};
use ouro_core::exec::Trust;
use ouro_core::{OsRng, random_hex};

/// Whether `session` is, or is a sub-agent of, a turn the daemon began by itself for a card's step
/// or a handed-off job's news. What it has for a chat goes in that chat. The daemon's other turns
/// write there themselves: some are there because the chat's own turn said nothing.
pub(crate) fn began_by_itself(session: &str) -> bool {
    let session = copies::from_abroad(session).unwrap_or(session);
    hand_off::job_in(session).is_some_and(|id| {
        left::is_turn(id)
            || untold::is_turn(id)
            || id.strip_prefix("wake-").is_some_and(hand_off::is_job)
    })
}

/// Where a wake about the session `about` comes from.
pub(crate) fn wake_source(store: &ArcStore, about: &str, now_ms: u64) -> Source {
    // Which chat of which machine that is can't be told here, and no chat here has that name.
    if copies::is_abroad(about) {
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
        self.wake_agent_in(None, id, about, trust, title, prompt)
    }

    /// [`wake_agent_as`](Self::wake_agent_as), in the session `run_in` when there is one.
    pub(crate) fn wake_agent_in(
        &self,
        run_in: Option<String>,
        id: String,
        about: &str,
        trust: Trust,
        title: String,
        prompt: String,
    ) -> crate::Result<()> {
        let store = self.arc_store()?;
        let now_ms = self.clock().now_ms();
        let mut task = store.wake_task(id, title, prompt, trust.as_str(), now_ms);
        task.run_in = run_in;
        self.wake_agent_for(about, &task)
    }

    /// [`wake_agent_as`](Self::wake_agent_as) for a `task` already put together.
    pub(crate) fn wake_agent_for(
        &self,
        about: &str,
        task: &ouro_arc::ScheduledTask,
    ) -> crate::Result<()> {
        let store = self.arc_store()?;
        let source = wake_source(&store, about, self.clock().now_ms());
        match store.create_local_task(task, Some(&source)) {
            Err(ArcError::AlreadyExists { .. }) => return Ok(()),
            made => made?,
        };
        self.mark_snapshots_dirty();
        Ok(())
    }
}
