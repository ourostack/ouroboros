//! What the people of a chat told the agent to hold, and the tool that lets it carry on or stops
//! it. Shown only while something is held.

use crate::TurnRequest;
use crate::hands::tools::child_registry::ChildRegistry;
use ouro_arc::ArcStore;
use ouro_core::{
    CancelToken, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use serde_json::{Value, json};
use std::sync::Arc;

const NAME: &str = "paused_work";

/// What the chat's own turn is called, beside the ids of its sub-agents.
const TURN: &str = "turn";

pub(crate) struct PausedWork {
    session: String,
    /// The chat's busy turn, for the one that answers beside it.
    turn: Option<CancelToken>,
    children: Arc<ChildRegistry>,
}

impl PausedWork {
    pub(crate) fn new(req: &TurnRequest, store: &ArcStore) -> Self {
        let (session, turn) = match req.paused.clone() {
            Some((chat, token)) => (chat, Some(token)),
            None => (req.session.clone(), None),
        };
        Self {
            session,
            turn,
            children: ChildRegistry::for_store(store),
        }
    }

    /// Everything held now, by the name the tool takes, with what it is.
    fn held(&self) -> Vec<(String, String)> {
        let turn = self.turn.iter().filter(|token| token.is_paused());
        let turn = turn.map(|_| (TURN.to_string(), "your own turn in this chat".to_string()));
        let jobs = self.children.paused(&self.session).into_iter();
        turn.chain(jobs.map(|(id, task)| (id, format!("a sub-agent, asked: {}", clip(&task)))))
            .collect()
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
                _ if stop => !asked.is_cancelled() && self.children.cancel(&id, &self.session),
                _ => (self.children).carry_on_unless(&id, &self.session, asked),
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
        let tool = PausedWork::new(&req, &store);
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
