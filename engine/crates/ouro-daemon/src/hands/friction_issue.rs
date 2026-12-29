//! Only the product identifier and separately written public text reach the pinned Desk filer.

use super::desk;
use crate::nerves::friction;
use ouro_core::ouro_cli::output_fed_until;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub(super) fn product<'a>(component: &'a str, builtins: &[String]) -> &'a str {
    let name = component.strip_prefix("tool:").unwrap_or(component);
    if matches!(
        name,
        "daemon" | "doctor" | "now_board" | "now-board" | "sense-host"
        // These tools wrap the base toolset or are attached only on a particular machine.
        | super::chat_history::NAME | "read_chat" | "rest"
        | "subagent_spawn" | "subagent_wait" | "subagent_cancel"
    ) || name.starts_with("sense:")
        || builtins.iter().any(|tool| tool == name)
    {
        return "ouroboros";
    }
    let name = name
        .strip_prefix("mcp:")
        .or_else(|| name.strip_prefix("mcp__"))
        .or_else(|| name.strip_prefix("skill:"))
        .unwrap_or(name);
    let name = name.split_once(':').map_or(name, |(tool, _)| tool);
    name.split_once("__").map_or(name, |(tool, _)| tool)
}

pub(super) fn local(note: &str) -> Value {
    json!({"result":"not_filed", "note":format!("Nothing filed publicly. {note}")})
}

pub(super) fn file(
    bundle: &Path,
    recorded: &Value,
    desk_home: &impl Fn() -> Option<PathBuf>,
    product: &str,
    title: &str,
    body: &str,
) -> Value {
    let (_filer, previous) = match friction::filing(bundle, recorded) {
        Ok(guard) => guard,
        Err(why) => return local(&format!("Check this offer before retrying: {why}.")),
    };
    let Some(root) = desk_home().as_deref().and_then(desk::pinned_root) else {
        return local("Enable Desk and check its installation on this machine.");
    };
    let request = json!({"product":product, "title":title, "body":body, "previous":previous});
    let mut issue = run(&root, request).unwrap_or_else(|why| {
        json!({"result":"unknown","note":format!("{why} Check the repository before retrying.")})
    });
    if let Some(url) = issue["url"].as_str()
        && issue["result"] != "unknown"
        && let Err(why) = friction::link_issue(bundle, recorded, url)
    {
        issue["link_error"] = json!(format!(
            "Could not save the issue link: {why}. Check the issue before reporting again."
        ));
    }
    issue
}

pub(super) fn check(home: Option<&Path>, url: &str) -> Value {
    home.and_then(desk::pinned_root)
        .ok_or_else(|| "Desk is unavailable.".to_string())
        .and_then(|root| run(&root, json!({"check":url})))
        .unwrap_or_else(|why| json!({"url":url,"claim":"unknown","note":format!("{why} Check the issue for a claim.")}))
}

/// A problem was reported again. Keeps it linked to the issue it was handed to only if that, or
/// the issue it was closed as a duplicate of, is still open.
pub(super) fn returned(bundle: &Path, recorded: &mut Value, home: Option<&Path>) -> Option<Value> {
    let earlier = recorded
        .as_object_mut()?
        .remove("linked_issue")
        .unwrap_or_else(|| recorded["issue_url"].clone());
    let url = earlier.as_str()?;
    let mut issue = home
        .and_then(desk::pinned_root)
        .and_then(|root| run(&root, json!({"returned":url})).ok())
        .unwrap_or_else(|| json!({"claim":"unknown"}));
    match issue["claim"].as_str() {
        Some("closed") => {
            recorded.as_object_mut()?.remove("issue_url");
            let why = friction::unlink_issue(bundle, recorded, url).err()?;
            return Some(
                json!({"note":format!("{url} is closed, but its link could not be removed: {why}.")}),
            );
        }
        Some("claimed" | "unclaimed") => {}
        _ => {
            return Some(json!({"claim":"unknown", "note":format!(
                "Could not check whether {url}, which had this problem before, is still open. Check it before taking this."
            )}));
        }
    }
    issue["result"] = json!("known");
    issue["note"] = json!("The issue that has this problem is still open. No new text sent.");
    if let Err(why) = friction::link_issue(bundle, recorded, issue["url"].as_str()?) {
        issue["link_error"] = json!(format!("Could not save the issue link: {why}."));
    }
    Some(issue)
}

fn run(root: &Path, request: Value) -> Result<Value, String> {
    let mut cmd = Command::new("node");
    cmd.current_dir(root).env_remove("NODE_OPTIONS").args([
        "--input-type=module",
        "--eval",
        include_str!("friction_issue.mjs"),
    ]);
    // Route public problem reports chose this for #3712 on 2026-12-27: Desk allows a minute
    // for account selection and a minute per issue request. Estimate the same budget for reads.
    let deadline = Instant::now() + Duration::from_secs(120);
    let output = output_fed_until(
        &mut cmd,
        Some(request.to_string().into_bytes().into()),
        &|| Instant::now() >= deadline,
    )
    .map_err(|e| format!("Could not run Desk's issue filer: {e}."))?;
    if !output.status.success() {
        return Err(
            "Desk's issue filer stopped. Check Node and the pinned Desk installation.".into(),
        );
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| "Desk did not return an issue receipt.".into())
}
