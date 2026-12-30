//! What the people of a chat told the agent to hold, and the tool that lets it carry on or stops
//! it. Shown only while something is held.

use crate::TurnRequest;
use crate::hands::tools::child_registry::ChildRegistry;
use crate::heart::{asks, hand_off, monitors};
use crate::proprioception::steering::Steering;
use ouro_arc::ArcStore;
use ouro_core::{
    CancelToken, Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_sense_host::runner::{Hold, RunningJob, cannot_undo};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const NAME: &str = "paused_work";

/// What the chat's own turn is called, beside the ids of its sub-agents.
const TURN: &str = "turn";

/// What works for a chat beside its turns: its sub-agents, and the jobs it handed off, each with
/// the sub-agents of its own.
pub(crate) struct Background {
    store: ArcStore,
    children: Arc<ChildRegistry>,
    steering: Arc<Steering>,
    clock: Arc<dyn Clock>,
}

/// Holding a job changes its record, its turn and its sub-agents, so nothing else may between.
fn one_at_a_time() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The session a handed-off job works in.
fn session_of(job: &str) -> String {
    format!("scheduled:{job}")
}

/// The control handle of the turn that job `id` runs now, if it does.
pub(crate) fn turn_of(steering: &Steering, id: &str) -> Option<CancelToken> {
    let own = steering.own();
    own.get(&session_of(id)).map(|turn| turn.token.clone())
}

/// Holds the turn that starts in `session` on `token` when that is a job told to wait since it was
/// claimed, and ends it when the job was dropped since.
pub(crate) fn begin(store: &ArcStore, session: &str, token: &CancelToken) {
    let Some(id) = hand_off::job_in(session).filter(|id| session_of(id) == session) else {
        return;
    };
    let _one = one_at_a_time();
    if hand_off::of(store, id).is_some_and(|job| job.held) {
        let task = store.get_scheduled_task(id);
        let dropped =
            task.is_ok_and(|task| task.is_none_or(|task| task.body.status == "cancelled"));
        match dropped {
            true => token.cancel(),
            false => token.pause(),
        }
    }
}

impl Background {
    pub(crate) fn new(store: &ArcStore, steering: &Arc<Steering>, clock: &Arc<dyn Clock>) -> Self {
        Self {
            store: store.clone(),
            children: ChildRegistry::for_store(store),
            steering: Arc::clone(steering),
            clock: Arc::clone(clock),
        }
    }

    fn token(&self, id: &str) -> Option<CancelToken> {
        turn_of(&self.steering, id)
    }

    /// The jobs of the chat `session` that are at work, or on hold in it, or have a sub-agent that
    /// is.
    fn jobs(&self, session: &str) -> Vec<(String, hand_off::HandOff)> {
        let alive = |id: &str| {
            let of = session_of(id);
            self.token(id).is_some()
                || !self.children.running(&of).is_empty()
                || !self.children.paused(&of).is_empty()
        };
        hand_off::at_work(&self.store, session, self.clock.now_ms(), alive)
    }

    /// Whether all of it is held, not just a sub-agent it started before it was over.
    fn is_all_held(&self, id: &str, job: &hand_off::HandOff) -> bool {
        job.held || self.token(id).is_some_and(|token| token.is_paused())
    }

    /// Whether any of it is held.
    fn is_held(&self, id: &str, job: &hand_off::HandOff) -> bool {
        self.is_all_held(id, job) || !self.children.paused(&session_of(id)).is_empty()
    }

    /// Whether any of it runs, or is about to.
    fn runs(&self, id: &str, job: &hand_off::HandOff) -> bool {
        !self.is_all_held(id, job)
            && (self.token(id).is_some()
                || !self.children.running(&session_of(id)).is_empty()
                || hand_off::has_work(&self.store, id, self.clock.now_ms()))
    }

    /// What job `id` and its sub-agents do now.
    fn as_running(&self, id: &str, job: &hand_off::HandOff) -> RunningJob {
        let mut calls = self.token(id).map_or(Vec::new(), |token| token.under_way());
        let children = self.children.running(&session_of(id));
        calls.extend(children.into_iter().flat_map(|child| child.calls));
        RunningJob {
            id: id.into(),
            words: job.last_words(),
            task: job.job().into(),
            calls,
            beside: job.beside.clone(),
        }
    }

    /// What works for the chat `session`. A job may work on while a sub-agent of it is held.
    pub(crate) fn running(&self, session: &str) -> Vec<RunningJob> {
        let mut running = self.children.running(session);
        for (id, job) in self.jobs(session) {
            if self.runs(&id, &job) {
                running.push(self.as_running(&id, &job));
            }
        }
        running
    }

    /// Holds what works for the chat `session`, all or just `which`, of `those` when given. Whether
    /// any is held now.
    pub(crate) fn pause(&self, session: &str, which: Hold, those: Option<&[String]>) -> bool {
        let _one = one_at_a_time();
        let mut held = self.children.pause(session, which, those);
        for (id, job) in self.jobs(session) {
            if those.is_some_and(|those| !those.contains(&id)) {
                continue;
            }
            if which == Hold::CannotUndo && !cannot_undo(&self.as_running(&id, &job).calls) {
                continue;
            }
            // What it does now stops first. A turn that starts after this reads the record.
            let turn = self.token(&id);
            if let Some(token) = &turn {
                token.pause();
            }
            let children = self.children.pause(&session_of(&id), Hold::All, None);
            // Nothing holds one with no turn when that can't be saved.
            held |= self.keep(&id, true) || turn.is_some() || children;
        }
        held
    }

    /// Lets what is held for the chat `session` go on.
    pub(crate) fn carry_on(&self, session: &str) {
        let _one = one_at_a_time();
        self.children.carry_on(session);
        for (id, job) in self.jobs(session) {
            if self.is_held(&id, &job) {
                self.let_go(&id);
            }
        }
    }

    fn let_go(&self, id: &str) {
        self.keep(id, false);
        self.children.carry_on(&session_of(id));
        if let Some(token) = self.token(id) {
            token.carry_on();
        }
    }

    /// Whether that could be saved. If not, a job that runs is held, or goes on, until the daemon
    /// restarts.
    fn keep(&self, id: &str, held: bool) -> bool {
        hand_off::hold(&self.store, id, held, self.clock.now_ms()).is_ok()
    }

    /// Has the chat `session` told which of `those` are on hold. Its own sub-agents go on instead,
    /// unless a turn `comes` that still has to decide: the one that answered had read what they
    /// wrote, and let them be. `to` are the `send_message` arguments that reach who wrote.
    pub(crate) fn say_held(&self, session: &str, those: &[String], comes: bool, to: Option<Value>) {
        let _one = one_at_a_time();
        for (id, job) in self.jobs(session) {
            if those.contains(&id) {
                let _ = hand_off::say_held(&self.store, &id);
                let to = job.answer_to.or_else(|| to.clone());
                self.children.tell(session, &session_of(&id), None, to);
            }
        }
        if comes {
            return self.children.tell(session, session, Some(those), to);
        }
        for (id, _) in self.children.paused(session) {
            if those.contains(&id) {
                self.children.hold(&id, session, false);
            }
        }
    }

    /// What is held for the chat `session`: the name of each, and what it is.
    fn paused(&self, session: &str) -> Vec<(String, String)> {
        let children = self.children.paused(session).into_iter();
        let children =
            children.map(|(id, task)| (id, format!("a sub-agent, asked: {}", clip(&task))));
        let jobs = self.jobs(session).into_iter();
        let jobs = jobs.filter(|(id, job)| self.is_held(id, job));
        let jobs = jobs.map(|(id, job)| {
            let what = match self.is_all_held(&id, &job) {
                true => format!("a job you handed off: {}", clip(job.job())),
                false => format!(
                    "only the sub-agents of a job you handed off: {}",
                    clip(job.job())
                ),
            };
            (id, what)
        });
        children.chain(jobs).collect()
    }

    /// Lets `id`, held for `session`, go on, or stops it for good, unless `asked`, the turn that
    /// wants it, was cancelled first.
    fn settle(&self, id: &str, session: &str, stop: bool, asked: &CancelToken) -> bool {
        // Before the other lock, as when a scan runs: it may start a job's turn.
        let _scanning = monitors::scanning();
        let _one = one_at_a_time();
        let jobs = self.jobs(session);
        let job = jobs.iter().find(|(job, _)| job == id);
        match job {
            None if stop => !asked.is_cancelled() && self.children.cancel(id, session),
            None => self.children.carry_on_unless(id, session, asked),
            Some((_, job)) if asked.is_cancelled() || !self.is_held(id, job) => false,
            // One that is over, or works on something new, still has a result to give.
            Some((_, job)) if stop && !self.is_all_held(id, job) => self.end_held(id),
            Some(_) if stop => {
                // Without the note, a yes to its question would still bring it back.
                let cancelled = asks::note_cancel(&self.store, id, session).is_ok()
                    && self.store.cancel_scheduled_task(id).is_ok();
                self.end_held(id) || cancelled
            }
            Some(_) => {
                self.let_go(id);
                true
            }
        }
    }

    /// Ends the turn and the sub-agents of the cancelled job `id` that are held: they would never
    /// read that it was.
    pub(crate) fn end(&self, id: &str) {
        let _one = one_at_a_time();
        self.end_held(id);
    }

    /// Whether there was anything to end.
    fn end_held(&self, id: &str) -> bool {
        let session = session_of(id);
        let children = self.children.paused(&session);
        for (child, _) in &children {
            self.children.cancel(child, &session);
        }
        let turn = self.token(id).filter(CancelToken::is_paused);
        if let Some(token) = &turn {
            token.cancel();
        }
        turn.is_some() || !children.is_empty()
    }
}

pub(crate) struct PausedWork {
    session: String,
    /// The chat's busy turn, for the one that answers beside it.
    turn: Option<CancelToken>,
    background: Background,
}

impl PausedWork {
    pub(crate) fn new(req: &TurnRequest, background: Background) -> Self {
        let (session, turn) = match req.paused.clone() {
            Some((chat, token)) => (chat, Some(token)),
            None => (req.session.clone(), None),
        };
        Self {
            session,
            turn,
            background,
        }
    }

    /// Everything held now, by the name the tool takes, with what it is.
    fn held(&self) -> Vec<(String, String)> {
        let turn = self.turn.iter().filter(|token| token.is_paused());
        let turn = turn.map(|_| (TURN.to_string(), "your own turn in this chat".to_string()));
        turn.chain(self.background.paused(&self.session)).collect()
    }

    /// Does what `asked`, the turn that called the tool, says, unless something newer stopped it.
    fn run(&self, input: &Value, asked: &CancelToken) -> Result<String, String> {
        let stop = match input["do"].as_str() {
            Some("carry_on") => false,
            Some("stop") => true,
            _ => return Err("Set do to carry_on or stop.".into()),
        };
        let named = input["job"].as_str().filter(|job| !job.is_empty());
        let mut held = self.held();
        held.retain(|(id, _)| named.is_none_or(|job| job == id));
        if held.is_empty() {
            return Err(match named {
                Some(job) => format!("Nothing called {job} is paused."),
                None => "Nothing is paused.".into(),
            });
        }
        // The turn comes last: it may be waiting for a sub-agent, and would go on without it.
        let mut done = Vec::new();
        for (id, what) in held.into_iter().rev() {
            let did = match (&self.turn, id == TURN) {
                (Some(token), true) if stop => token.stop_calls_unless(asked),
                (Some(token), true) => token.carry_on_unless(asked),
                _ => (self.background).settle(&id, &self.session, stop, asked),
            };
            if did {
                done.insert(0, (id, what));
            }
        }
        if done.is_empty() {
            return Err(match asked.is_cancelled() {
                true => "They have written again since, and that comes first. Nothing changed.",
                false => "None of it is paused any more. Nothing changed.",
            }
            .into());
        }
        let held = done;
        let ids: Vec<&str> = held.iter().map(|(id, _)| id.as_str()).collect();
        let mut said = match stop {
            true => format!(
                "Stopped: {}. What it had already done stays done.",
                ids.join(", ")
            ),
            false => format!("Carrying on: {}.", ids.join(", ")),
        };
        if stop && ids.contains(&TURN) {
            said += " Your turn there reads what they wrote and decides what is left to do.";
        }
        if stop && ids.iter().any(|id| hand_off::is_of_one(id)) {
            said += " A call that was under way may be cut off or still go through, and you hear \
                     no more of it. To have a job done differently, hand it off again with what \
                     they changed. If a call they approved may have begun, look first at what it \
                     did. Finding nothing yet doesn't mean it won't happen: tell them so if you \
                     can't be sure.";
        }
        let left = list(&self.held());
        if !left.is_empty() {
            said += &format!(" Still paused: {left}.");
        }
        Ok(said)
    }
}

fn clip(task: &str) -> String {
    let flat = task.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(120) {
        Some((at, _)) => format!("{}…", &flat[..at]),
        None => flat,
    }
}

fn list(held: &[(String, String)]) -> String {
    let held = held.iter().map(|(id, what)| format!("{id} ({what})"));
    held.collect::<Vec<_>>().join("; ")
}

impl ToolExecutor for PausedWork {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let held = self.held();
        if held.is_empty() {
            return Vec::new();
        }
        let about = format!(
            "Lets work they told you to hold carry on from where it was, or stops it for good. \
             It stays paused until then. Paused now: {}.",
            list(&held)
        );
        let args = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["do"],
            "properties": {
                "do": {"type": "string", "enum": ["carry_on", "stop"]},
                "job": {"type": "string", "description": "Only this one, by its name above. Left out: all of it."}
            }
        });
        vec![ToolDescriptor::new(NAME, about, args).with_effect(Effect::Write, false)]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        match self.run(&call.input, cancel) {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They wrote "stop" again while the side turn was about to let the work go on.
    #[test]
    fn a_turn_that_was_stopped_changes_nothing_they_paused_since() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        let (busy, asking) = (CancelToken::new(), CancelToken::new());
        busy.pause();
        let mut req = TurnRequest::new("chat-1#side", "stop");
        req.paused = Some(("chat-1".into(), busy.clone()));
        let steering = Arc::new(Steering::new(Default::default(), Default::default()));
        let clock: Arc<dyn Clock> = Arc::new(ouro_core::ManualClock::new(0));
        let tool = PausedWork::new(&req, Background::new(&store, &steering, &clock));
        asking.cancel();
        // As the turn loop does, whose token is a child of the one that was cancelled.
        for what in ["carry_on", "stop"] {
            let said = tool.run(&json!({"do": what}), &asking.child()).unwrap_err();
            assert!(said.contains("written again"), "{said}");
            assert!(busy.is_paused() && busy.went_on() == 0);
        }
        tool.run(&json!({"do": "carry_on"}), &CancelToken::new())
            .unwrap();
        assert!(!busy.is_paused());
    }
}
