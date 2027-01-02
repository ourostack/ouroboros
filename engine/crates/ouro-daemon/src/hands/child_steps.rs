//! What a sub-agent was asked and how far it got, saved at each of its steps, so that the daemon
//! after a restart goes on with it. Kept beside its record, which every look at the sub-agents
//! reads, and only until it has reported.

use super::child_calls::ChildCalls;
use super::child_registry::ChildRegistry;
use super::{DaemonSubagentRuntime, SUBAGENT_ARC_KIND};
use crate::{prepare_media_compacted_history, resume};
use ouro_arc::HabitOrigin;
use ouro_core::exec::{Answering, Answers};
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::turn::{Cause, TurnConfig};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, SubagentSpec, SystemBlock, Trust, TurnClock, Usage,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, Mutex, PoisonError};

/// How far a sub-agent got.
#[derive(Serialize, Deserialize)]
pub(crate) struct Steps {
    pub spec: SubagentSpec,
    session: String,
    pub lane: String,
    system: Vec<SystemBlock>,
    trust: Trust,
    depth: u32,
    deadline_ms: Option<u64>,
    /// How often its message's calls had been made before those of its last step, so that one of
    /// these tried again has the same key and nothing is ordered twice.
    cause: Option<Cause>,
    /// The turn its model calls and activity are recorded under.
    #[serde(default)]
    turn_id: Option<String>,
    answers: Option<Answers>,
    /// How much of what its job was told the job had read when it started it.
    pub heeds: Option<u64>,
    pub asked: AskedBy,
    pub history: Vec<Message>,
    pub used: Used,
}

/// For whom the turn that started it ran, which limits what its tools write and hand off.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AskedBy {
    pub habit: Option<HabitOrigin>,
    pub friend: Option<String>,
}

/// What a sub-agent has used of what it was given, not counting what its parent handed it.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Used {
    pub steps: u32,
    pub usage: Usage,
}

impl Steps {
    pub fn new(spec: SubagentSpec, cfg: &TurnConfig, asked: AskedBy, heeds: Option<u64>) -> Self {
        Self {
            history: spec.context_slice.clone(),
            spec,
            session: cfg.session_id.clone(),
            lane: cfg.lane.clone(),
            system: cfg.system.clone(),
            trust: cfg.trust,
            depth: cfg.subagent_depth,
            deadline_ms: cfg.deadline_ms,
            cause: cfg.cause.as_deref().and_then(copy),
            turn_id: cfg.turn_id.clone(),
            answers: cfg.message.as_ref().map(|m| m.who().clone()),
            heeds,
            asked,
            used: Used::default(),
        }
    }

    /// Its config again. Its model and how that thinks are what its lane has now (`base`), as for
    /// a turn that goes on.
    pub fn config(&self, base: &TurnConfig) -> TurnConfig {
        let spent = self.used.usage;
        let spent = spent.input_tokens.saturating_add(spent.output_tokens);
        TurnConfig {
            session_id: self.session.clone(),
            system: self.system.clone(),
            trust: self.trust,
            subagent_depth: self.depth,
            deadline_ms: self.deadline_ms,
            step_budget: (self.spec.max_steps).map(|n| n.saturating_sub(self.used.steps)),
            token_budget: self.spec.max_tokens.map(|n| n.saturating_sub(spent)),
            cause: self.cause.as_ref().and_then(copy).map(Arc::new),
            turn_id: self.turn_id.clone(),
            message: (self.answers.clone()).map(|who| Arc::new(Answering::going_on(who))),
            ..base.clone()
        }
    }

    /// Counts the calls of its last step that had ended, `kept`, as [`Self::cause`] leaves them out.
    pub fn count_ended(&self, kept: &[Value], cfg: &TurnConfig) {
        let Some(cause) = &cfg.cause else { return };
        let calls = self.history.last().map(Message::tool_uses);
        for (id, name, input) in calls.into_iter().flatten() {
            if name.starts_with("mcp__") && kept.iter().any(|r| r["tool_use_id"] == *id) {
                cause.remember_call(name, input);
            }
        }
    }
}

fn copy(cause: &Cause) -> Option<Cause> {
    serde_json::from_value(serde_json::to_value(cause).ok()?).ok()
}

/// Counts what a sub-agent uses.
pub(crate) struct Counted<'a> {
    pub inner: &'a dyn ModelExecutor,
    pub used: Arc<Mutex<Used>>,
    /// Its daemon is about to end. The next one goes on from the step that is saved by now.
    pub leaving: CancelToken,
    /// Has the daemon's end not count against one that was told to wait.
    pub let_go: &'a (dyn Fn() + Sync),
}

impl ModelExecutor for Counted<'_> {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let held = || cancel.is_paused() && cancel.must_stop();
        if held() {
            (self.let_go)();
        }
        while (self.leaving.is_cancelled() || held()) && !cancel.is_cancelled() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let stream = self.inner.complete(request, cancel)?;
        let used = Arc::clone(&self.used);
        Ok(Box::new(stream.inspect(move |event| {
            let mut used = used.lock().unwrap_or_else(PoisonError::into_inner);
            match event {
                Ok(ModelEvent::Usage(usage)) => used.usage.add(usage),
                Ok(ModelEvent::Stop(_)) => used.steps = used.steps.saturating_add(1),
                _ => {}
            }
        })))
    }
}

/// Saves a running sub-agent's steps. One that can't be saved costs what a restart then repeats,
/// and not the sub-agent.
pub(crate) struct Saves<'a> {
    pub rt: &'a DaemonSubagentRuntime,
    pub children: &'a ChildRegistry,
    pub id: &'a str,
}

impl Saves<'_> {
    /// Saves `history`, which ends in a whole step or in the calls it is about to make.
    pub fn step(
        &self,
        steps: &mut Steps,
        cfg: &TurnConfig,
        history: &[Message],
        calls: &mut ChildCalls<'_>,
    ) {
        if let Some(calls) = calls.note(history)
            && !self.children.note_calls(self.id, &calls)
        {
            self.failed("subagent_calls_not_saved");
        }
        steps.history = self.small(cfg, history);
        steps.cause = cfg.cause.as_deref().and_then(copy);
        let whole = !history.last().is_some_and(Message::has_tool_use);
        let saved = serde_json::to_value(&*steps).ok();
        if !saved.is_some_and(|steps| self.children.save_steps(self.id, steps, whole)) {
            self.failed("subagent_step_not_saved");
        }
    }

    /// Keeps the `result` of a call that ended while its step goes on.
    pub fn result(&self, cfg: &TurnConfig, result: &ContentBlock) {
        let result = self.small(cfg, &[Message::user(vec![result.clone()])]);
        let result = serde_json::to_value(&result[0].content[0]).ok();
        // Tried again, as for a turn's own calls.
        let keep = |result: Value| {
            let mut tries = std::iter::repeat_n(result, 3);
            tries.any(|result| self.children.keep_result(self.id, result))
        };
        if !result.is_some_and(keep) {
            self.failed("subagent_result_not_kept");
        }
    }

    fn small(&self, cfg: &TurnConfig, history: &[Message]) -> Vec<Message> {
        let (sink, clock) = (self.rt.telemetry.as_ref(), self.rt.clock.as_ref());
        let root = &self.rt.bundle_root;
        prepare_media_compacted_history(root, history, &cfg.session_id, sink, clock).into_owned()
    }

    fn failed(&self, event: &str) {
        let now = self.rt.clock.now_ms();
        self.rt.telemetry.emit(
            TelemetryEvent::new(SUBAGENT_ARC_KIND, event, Level::Warn, now)
                .attr("subagent_id", self.id),
        );
    }
}

/// Where sub-agent `id`'s own messages start in `history`, after what its parent handed it.
pub(crate) fn own(history: &[Message], id: &str) -> usize {
    let opening = |m: &Message| resume::turn_key(m) == Some(id);
    history.iter().position(opening).unwrap_or(history.len())
}

/// The time sub-agent `id`, which goes on, was last given. Steps an earlier version saved don't say,
/// so it gets the time at once.
pub(crate) fn last_clock(history: &[Message], id: &str, steps: &Steps) -> TurnClock {
    let mut own = history[own(history, id)..].iter().rev();
    own.find_map(|m| m.turn_clock.clone())
        .unwrap_or_else(|| TurnClock {
            shown_ms: 0,
            friend_id: steps.asked.friend.clone(),
            approval_id: None,
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    struct NeverAsked;

    impl ModelExecutor for NeverAsked {
        fn complete(&self, _: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
            assert!(c.is_cancelled(), "it was asked");
            Err(ModelError::Cancelled)
        }
    }

    #[test]
    fn a_sub_agent_that_stands_still_as_the_daemon_stops_waits_and_loses_no_try() {
        let (cancel, pause) = (CancelToken::new(), Arc::new(ouro_core::Pause::new(|| true)));
        cancel.heed_pause(&pause);
        pause.pause();
        let (let_go, was_let_go) = channel();
        let (let_go, stop) = (Mutex::new(let_go), cancel.clone());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let counted = Counted {
                    inner: &NeverAsked,
                    used: Arc::default(),
                    leaving: CancelToken::new(),
                    let_go: &|| let_go.lock().unwrap().send(()).unwrap(),
                };
                let asked = counted.complete(&ModelRequest::new("inner", "m", vec![]), &cancel);
                assert!(matches!(asked, Err(ModelError::Cancelled)));
            });
            let told = was_let_go.recv_timeout(std::time::Duration::from_secs(60));
            stop.cancel();
            told.unwrap();
        });
    }
}
