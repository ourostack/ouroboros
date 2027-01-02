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
        let own = reach(effort_taken(&self.provider, model, asked), asked);
        let Some(backup) = backup else {
            return match own {
                Ok(near) => Ok(format!(" on {model}.{near}")),
                Err(Lack { what, instead, .. }) => {
                    Err(format!("{model} {what}, so nothing changed. {instead}"))
                }
            };
        };
        let (provider, name) = backup.split_once('/').unwrap_or(("", backup));
        let theirs = reach(effort_taken(provider, name, asked), asked);
        taken_by_backup(model, own.is_ok(), backup, theirs)
    }
}

/// [`EffortTool::taken`] while `backup` answers in place of `model`, which takes the effort itself
/// if `own_takes_it`.
fn taken_by_backup(
    model: &str,
    own_takes_it: bool,
    backup: &str,
    theirs: Result<String, Lack>,
) -> Result<String, String> {
    match theirs {
        Ok(near) => Ok(format!(
            " on {backup}, which is answering in place of {model}.{near}"
        )),
        // Each step asks the lane's own model first, so the choice counts once that is back.
        Err(Lack { what, there, .. }) if own_takes_it => Ok(format!(
            " only if {model} is back to answer. {backup} is answering in its place now and \
             {what}, so there {there}."
        )),
        Err(Lack { what, instead, .. }) => Err(format!(
            "{backup}, which is answering in place of {model}, {what}, so nothing changed. \
             {instead}"
        )),
    }
}

/// Why a model can't be given an effort.
struct Lack {
    what: String,
    /// What a request that asks for the effort anyway gets.
    there: &'static str,
    instead: String,
}

/// How near a model that `taken` is about comes to `asked`, or what it lacks.
fn reach(taken: Result<String, NoEffort>, asked: Effort) -> Result<String, Lack> {
    let asked_for = asked.as_str();
    match taken {
        Ok(taken) if taken == asked_for => Ok(String::new()),
        Ok(taken) => Ok(format!(" It has no {asked_for}, so it gets {taken}.")),
        Err(NoEffort::NotRead) => Ok(
            " Its levels aren't known yet: it gets the nearest at or below that, if it has any."
                .into(),
        ),
        Err(NoEffort::NoSetting) => Err(Lack {
            what: "has no effort setting".into(),
            there: "it changes nothing",
            instead: "Carry on without it.".into(),
        }),
        Err(NoEffort::NoneSoLow(levels)) => Err(Lack {
            what: format!(
                "has nothing as low as {asked_for} (it takes {})",
                levels.join(", ")
            ),
            there: "it gets its own default",
            instead: "Pick one it takes.".into(),
        }),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Copilot sends no effort to a model whose levels are all above the one asked for.
    #[test]
    fn a_backup_with_nothing_so_low_gets_its_default() {
        let told = |own_takes_it| {
            let levels = vec!["medium".into(), "high".into()];
            let theirs = reach(Err(NoEffort::NoneSoLow(levels)), Effort::Low);
            taken_by_backup("thinker-1", own_takes_it, "copilot/tall-1", theirs)
        };
        assert_eq!(
            told(true).unwrap(),
            " only if thinker-1 is back to answer. copilot/tall-1 is answering in its place now \
             and has nothing as low as low (it takes medium, high), so there it gets its own \
             default."
        );
        assert_eq!(
            told(false).unwrap_err(),
            "copilot/tall-1, which is answering in place of thinker-1, has nothing as low as low \
             (it takes medium, high), so nothing changed. Pick one it takes."
        );
    }
}
