//! The throwaway agent `up --synthetic` makes for somebody who has none yet, so ouro-v2 can be
//! tried with no account and no key (ourostack/ouroboros#4343).

use super::{EXIT_DONE, OutcomeBuilder, SYNTHETIC_PROVIDER, TOOL_NAME, next_step};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(crate) const NAME: &str = "tryout";

/// Makes the agent in `folder`. A `tryout.ouro` already there is somebody's: it is left alone.
pub(crate) fn make(folder: &Path) -> std::io::Result<PathBuf> {
    let root = folder.join(format!("{NAME}.ouro"));
    std::fs::create_dir_all(folder)?;
    std::fs::create_dir(&root)?;
    if let Err(why) = fill(&root) {
        // Left half made, it would be taken for somebody's on the next try.
        let _ = std::fs::remove_dir_all(&root);
        return Err(why);
    }
    Ok(root)
}

fn fill(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir(root.join("psyche"))?;
    let lane = json!({"provider": SYNTHETIC_PROVIDER, "model": "synthetic-1"});
    let agent = json!({
        "name": NAME,
        "enabled": true,
        "outward": lane,
        "inner": lane,
        "senses": {"cli": {"enabled": true}},
    });
    let write = |file: &str, text: &str| std::fs::write(root.join(file), text);
    write(".gitignore", "state/\n")?;
    write(
        "psyche/SOUL.md",
        "I'm here so somebody can try ouro-v2. There is no AI behind me.\n",
    )?;
    write(
        "bundle-meta.json",
        &format!("{:#}\n", json!({"engine": "rust-v2"})),
    )?;
    // Last, so a copy that stopped halfway is never taken for an agent that can run.
    write("agent.json", &format!("{agent:#}\n"))
}

/// Whether the agent whose agent.json is `agent` answers with the stand-in model.
pub(crate) fn has_no_model(agent: &Value) -> bool {
    ["outward", "humanFacing"]
        .iter()
        .find_map(|lane| agent[lane]["provider"].as_str())
        == Some(SYNTHETIC_PROVIDER)
}

/// What was made and what to expect of it.
pub(crate) fn about(root: &Path) -> String {
    format!(
        "{}  Talk to it:       {TOOL_NAME} chat --agent {NAME}\n  \
         Make a real one:  npx ouro.bot@latest hatch\n{}",
        made(root),
        removing()
    )
}

fn made(root: &Path) -> String {
    format!(
        "No agent here runs on {TOOL_NAME} yet, so this made one to try: `{NAME}`, in {}\n\
         There is no AI behind it. It repeats back what you write, so it shows how {TOOL_NAME} runs, not what an agent is like.\n",
        root.display()
    )
}

fn removing() -> String {
    format!("  Remove it:        {TOOL_NAME} down --agent {NAME}, then delete that folder")
}

/// Adds [`about`] to the answer of the `up` that starts it.
pub(crate) fn explain(root: &Path, out: &mut OutcomeBuilder, text: &mut String) {
    if out.exit_code() != EXIT_DONE {
        *text = format!("{}{}\n{text}", made(root), removing());
        if let Some(error) = &mut out.error {
            error.problem = format!(
                "made `{NAME}`, an agent to try, in {}, but it didn't start: {}",
                root.display(),
                error.problem
            );
        }
        return;
    }
    *text = format!("{}\n{text}", about(root));
    out.summary = format!(
        "Made `{NAME}`, an agent with no AI behind it that repeats back what it is told, and started it."
    );
    if let Some(data) = &mut out.data {
        data["made"] = json!({"agent": NAME, "bundle": root, "repeats_what_it_is_told": true});
    }
    out.next = vec![
        next_step(format!("{TOOL_NAME} chat --agent {NAME}"), "talk to it"),
        next_step(
            "npx ouro.bot@latest hatch",
            "make an agent with a real model",
        ),
        next_step(
            format!("{TOOL_NAME} down --agent {NAME} --json"),
            "stop it; delete its folder afterwards to remove it",
        ),
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tryout_that_did_not_start_offers_no_chat() {
        let mut out = super::super::failure("up", "x", "no answer".into(), "try again".into());
        let mut text = String::from("up: no answer");
        explain(Path::new("/a/tryout.ouro"), &mut out, &mut text);
        assert!(!text.contains(" chat "), "{text}");
        assert!(text.contains("Remove it:"), "{text}");
        assert!(text.ends_with("up: no answer"), "{text}");
        let problem = out.error.unwrap().problem;
        assert!(
            problem.ends_with("but it didn't start: no answer"),
            "{problem}"
        );
        assert!(out.next.is_empty());
    }
}
