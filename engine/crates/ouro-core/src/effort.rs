//! The agent's own reasoning effort, which it sets while it works.
//!
//! A change starts with the turn's next model call and ends with the turn, so the next one starts
//! at the lane's level again. The level was picked for this problem: carried on, a forgotten `max`
//! would bill every later message and habit, and a forgotten `low` would blunt the next hard one.
//!
//! The turn loop applies a change when it reads the call's result, in call order, so several in
//! one batch end at the last. A resumed turn finds its level by reading its saved steps the same
//! way ([`EffortDial::follow`]).

use crate::{
    ContentBlock, Effort, Message, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use serde_json::{Value, json};
use std::sync::{Mutex, PoisonError};

/// The tool the agent sets its effort with.
pub const SET_REASONING_EFFORT: &str = "set_reasoning_effort";

/// One turn's reasoning effort: where it started, what the model offers and what is set now.
#[derive(Debug)]
pub struct EffortDial {
    start: Option<Effort>,
    levels: Vec<Effort>,
    set: Mutex<Option<Effort>>,
}

impl EffortDial {
    /// A dial over the `levels` the model lists, starting at the lane's own level (`None` when it
    /// names none). `None` when the model lists no levels: there is nothing to set.
    pub fn new(start: Option<Effort>, levels: Vec<Effort>) -> Option<Self> {
        let levels: Vec<Effort> = Effort::ALL
            .into_iter()
            .filter(|level| levels.contains(level))
            .collect();
        if levels.is_empty() {
            return None;
        }
        // A level the model lacks is sent as the nearest one below it.
        let start = start.and_then(|want| levels.iter().rev().find(|l| **l <= want).copied());
        Some(Self {
            start,
            levels,
            set: Mutex::new(None),
        })
    }

    /// The level the agent set in this turn, if it set one.
    pub fn chosen(&self) -> Option<Effort> {
        *self.set.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes up every change that `turn`'s messages show went through.
    pub fn follow(&self, turn: &[Message]) {
        for pair in turn.windows(2) {
            for (id, name, input) in pair[0].tool_uses() {
                let went_through = pair[1].content.iter().any(|b| {
                    matches!(b, ContentBlock::ToolResult { tool_use_id, is_error: false, .. }
                        if tool_use_id == id)
                });
                if name == SET_REASONING_EFFORT
                    && went_through
                    && let Some(level) = self.offered(input)
                {
                    *self.set.lock().unwrap_or_else(PoisonError::into_inner) = Some(level);
                }
            }
        }
    }

    /// The turn-context line that tells the agent its level.
    pub fn line(&self) -> String {
        format!(
            "reasoning_effort: {} (you can set {} with {SET_REASONING_EFFORT})",
            name(self.now()),
            self.names()
        )
    }

    fn now(&self) -> Option<Effort> {
        self.chosen().or(self.start)
    }

    fn names(&self) -> String {
        let names: Vec<&str> = self.levels.iter().map(|l| l.as_str()).collect();
        names.join(", ")
    }

    fn offered(&self, input: &Value) -> Option<Effort> {
        let level = input.get("level")?.as_str()?;
        self.levels.iter().find(|l| l.as_str() == level).copied()
    }
}

fn name(level: Option<Effort>) -> &'static str {
    level.map_or("the model's default", Effort::as_str)
}

impl ToolExecutor for EffortDial {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let levels: Vec<&str> = self.levels.iter().map(|l| l.as_str()).collect();
        vec![ToolDescriptor::new(
            SET_REASONING_EFFORT,
            "Set how hard you think from your next step until this turn ends. Raise it before a \
             hard problem (a tricky bug, a design choice, a plan with many parts); lower it for \
             routine steps. Higher levels are slower and cost more. Your current level is in the \
             turn context. If this turn falls back to a model without that level, it uses the \
             nearest one below.",
            json!({
                "type": "object",
                "properties": {"level": {"type": "string", "enum": levels}},
                "required": ["level"],
                "additionalProperties": false,
            }),
        )]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let now = self.now();
        let Some(level) = self.offered(&call.input) else {
            return ToolOutcome::error(format!(
                "Nothing changed: reasoning effort stays at {}. Call {SET_REASONING_EFFORT} with \
                 level set to one of: {}.",
                name(now),
                self.names()
            ));
        };
        if now == Some(level) {
            return ToolOutcome::ok(format!(
                "Reasoning effort is already {}; nothing changed.",
                level.as_str()
            ));
        }
        ToolOutcome::ok(format!(
            "Reasoning effort: {} from your next step until this turn ends (was {}). The next turn \
             starts at {}.",
            level.as_str(),
            name(now),
            name(self.start)
        ))
    }
}
