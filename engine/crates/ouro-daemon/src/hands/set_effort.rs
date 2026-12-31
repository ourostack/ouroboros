//! `set_effort`: the agent thinks harder, or less, for its next step or the rest of its turn. The
//! turn loop reads the choice from the reply ([`ouro_core::effort::chosen_effort`]).

use ouro_core::effort::{SET_EFFORT, effort_set};
use ouro_core::{Effect, Effort, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use ouro_providers::catalog::{NoEffort, effort_taken};
use serde_json::{Value, json};

/// Answers for the model and effort setting a turn, or a child it starts, runs with.
pub struct EffortTool {
    provider: String,
    model: String,
    usual: Option<Effort>,
}

impl EffortTool {
    pub fn new(provider: Option<&str>, model: &str, usual: Option<Effort>) -> Self {
        Self {
            provider: provider.unwrap_or_default().into(),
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
        let whole_turn = match &call.input["for"] {
            Value::Null => false,
            Value::String(s) if s.is_empty() || s == "step" => false,
            Value::String(s) if s == "turn" => true,
            _ => return ToolOutcome::error("`for` is step or turn."),
        };
        let model = &self.model;
        let nearest = match effort_taken(&self.provider, model, asked) {
            Ok(taken) if taken == asked.as_str() => String::new(),
            Ok(taken) => format!(" It has no {}, so it gets {taken}.", asked.as_str()),
            Err(NoEffort::NotRead) => {
                " Its levels aren't known yet: it gets the nearest at or below that, if it has any."
                    .into()
            }
            Err(NoEffort::NoSetting) => {
                return ToolOutcome::error(format!(
                    "{model} has no effort setting, so nothing changed. Carry on without it."
                ));
            }
            Err(NoEffort::NoneSoLow(levels)) => {
                return ToolOutcome::error(format!(
                    "{model} has nothing as low as {}, so nothing changed. It takes {}.",
                    asked.as_str(),
                    levels.join(", ")
                ));
            }
        };
        let then = if whole_turn {
            let usual = self.usual.map_or("the model's default", Effort::as_str);
            format!("Your next turn starts from {usual}.")
        } else {
            "Then it goes back to what it was.".into()
        };
        ToolOutcome::ok(format!(
            "{} on {model}.{nearest} {then}",
            effort_set(asked, whole_turn)
        ))
    }
}
