//! `set_effort`: the agent thinks harder, or less, for its next step or the rest of its turn. The
//! turn loop reads the choice from the call itself ([`ouro_core::turn::chosen_effort`]).

use ouro_core::turn::SET_EFFORT;
use ouro_core::{Effect, Effort, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use ouro_providers::catalog::effort_taken;
use serde_json::{Value, json};

/// Answers for the model and effort setting a turn, or a child it starts, runs with.
pub struct EffortTool {
    model: String,
    usual: Option<Effort>,
}

impl EffortTool {
    pub fn new(model: &str, usual: Option<Effort>) -> Self {
        Self {
            model: model.into(),
            usual,
        }
    }
}

impl ToolExecutor for EffortTool {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let args = json!({"type":"object","additionalProperties":false,"required":["effort"],
        "properties":{
            "effort":{"type":"string","enum":["low","medium","high","xhigh","max"],"description":"How hard to think. A level the model lacks becomes the nearest one below it."},
            "for":{"type":"string","enum":["step","turn"],"description":"step (the default) is only what you do next; turn is everything until this turn ends."}
        }});
        vec![
            ToolDescriptor::new(
                SET_EFFORT,
                "Choose how hard you think from your next step on. Raise it before a hard decision, a puzzle or something you can't take back; lower it for a run of simple steps. Your next turn starts from your usual setting, and a sub-agent keeps its own.",
                args,
            )
            .with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let Some(asked) = call.input["effort"].as_str().and_then(Effort::parse) else {
            return ToolOutcome::error("`effort` is low, medium, high, xhigh or max.");
        };
        let span = match &call.input["for"] {
            Value::Null => "your next step",
            Value::String(s) if s.is_empty() || s == "step" => "your next step",
            Value::String(s) if s == "turn" => "the rest of this turn",
            _ => return ToolOutcome::error("`for` is step or turn."),
        };
        let Some(taken) = effort_taken(&self.model, asked) else {
            return ToolOutcome::error(format!(
                "{} has no effort setting, so nothing changed. Carry on without it.",
                self.model
            ));
        };
        let nearest = if taken == asked.as_str() {
            String::new()
        } else {
            format!(" ({} has no {})", self.model, asked.as_str())
        };
        let usual = self.usual.map_or("the model's default", Effort::as_str);
        ToolOutcome::ok(format!(
            "Effort is {taken}{nearest} for {span}, then {usual} again."
        ))
    }
}
