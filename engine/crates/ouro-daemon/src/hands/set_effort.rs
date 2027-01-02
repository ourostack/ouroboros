//! `set_effort`: the agent thinks harder, or less, for its next step or the rest of its turn. The
//! turn loop reads the choice from the reply ([`ouro_core::effort::chosen_effort`]).

use ouro_core::effort::{SET_EFFORT, effort_set};
use ouro_core::{
    BackupTeller, Effect, Effort, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_providers::catalog::{NoEffort, effort_taken};
use serde_json::{Value, json};

/// Answers for the model and effort setting a turn, or a child it starts, runs with.
pub struct EffortTool {
    provider: String,
    model: String,
    usual: Option<Effort>,
    /// Knows when a backup answers the turn in the model's place.
    backup: Option<BackupTeller>,
}

impl EffortTool {
    pub fn new(
        provider: Option<&str>,
        model: &str,
        usual: Option<Effort>,
        backup: Option<BackupTeller>,
    ) -> Self {
        Self {
            provider: provider.unwrap_or_default().into(),
            model: model.into(),
            usual,
            backup,
        }
    }

    /// Where `asked` is set, for the model that answers this turn, or why it isn't.
    fn taken(&self, asked: Effort, backup: Option<&str>) -> Result<String, String> {
        let model = &self.model;
        let own = effort_reaches(&self.provider, model, asked);
        let Some(backup) = backup else {
            return match own {
                Ok(near) => Ok(format!(" on {model}.{near}")),
                Err((lacks, instead)) => {
                    Err(format!("{model} {lacks}, so nothing changed. {instead}"))
                }
            };
        };
        let (provider, name) = backup.split_once('/').unwrap_or(("", backup));
        match effort_reaches(provider, name, asked) {
            Ok(near) => Ok(format!(
                " on {backup}, which is answering in place of {model}.{near}"
            )),
            // Each step asks the lane's own model first, so the choice counts once that is back.
            Err((lacks, _)) if own.is_ok() => Ok(format!(
                " only if {model} is back to answer. {backup} is answering in its place now and \
                 {lacks}, so there it changes nothing."
            )),
            Err((lacks, instead)) => Err(format!(
                "{backup}, which is answering in place of {model}, {lacks}, so nothing changed. \
                 {instead}"
            )),
        }
    }
}

/// How near `model` comes to `asked`, or what it lacks and what to do instead.
fn effort_reaches(provider: &str, model: &str, asked: Effort) -> Result<String, (String, String)> {
    let asked_for = asked.as_str();
    match effort_taken(provider, model, asked) {
        Ok(taken) if taken == asked_for => Ok(String::new()),
        Ok(taken) => Ok(format!(" It has no {asked_for}, so it gets {taken}.")),
        Err(NoEffort::NotRead) => Ok(
            " Its levels aren't known yet: it gets the nearest at or below that, if it has any."
                .into(),
        ),
        Err(NoEffort::NoSetting) => Err((
            "has no effort setting".into(),
            "Carry on without it.".into(),
        )),
        Err(NoEffort::NoneSoLow(levels)) => Err((
            format!("has nothing as low as {asked_for}"),
            format!("It takes {}.", levels.join(", ")),
        )),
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

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let Some(asked) = call.input["effort"].as_str().and_then(Effort::parse) else {
            return ToolOutcome::error("`effort` is low, medium, high, xhigh or max.");
        };
        let whole_turn = match &call.input["for"] {
            Value::Null => false,
            Value::String(s) if s.is_empty() || s == "step" => false,
            Value::String(s) if s == "turn" => true,
            _ => return ToolOutcome::error("`for` is step or turn."),
        };
        // A child shares its parent's tool, and only the parent is told who answers it.
        let teller = self.backup.as_ref().filter(|_| ctx.subagent_depth == 0);
        let backup = teller.and_then(|teller| teller.0.answering());
        let taken = match self.taken(asked, backup.as_deref()) {
            Ok(taken) => taken,
            Err(why) => return ToolOutcome::error(why),
        };
        let then = if whole_turn {
            let usual = self.usual.map_or("the model's default", Effort::as_str);
            format!("Your next turn starts from {usual}.")
        } else {
            "Then it goes back to what it was.".into()
        };
        ToolOutcome::ok(format!("{}{taken} {then}", effort_set(asked, whole_turn)))
    }
}
