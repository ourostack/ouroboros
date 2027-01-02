//! Only the product identifier and separately written public text reach the pinned Desk filer.

use super::desk;
use crate::Daemon;
use crate::nerves::friction;
use ouro_core::ouro_cli::output_fed_until;
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often to look for a filing whose wait is over (#3712, 2026-12-31, a guess). A look reads
/// only this bundle's own reports.
const LOOK: Duration = Duration::from_secs(60);
/// The first wait when GitHub doesn't say how long. Its guide asks for at least a minute, then
/// longer each time.
const FIRST_WAIT_MS: u64 = 60_000;
/// The waits stop growing here (#3712, 2026-12-31, a guess): the blocks seen lasted about half an
/// hour, and a report is tried for as long as it is open.
const LONGEST_WAIT_MS: u64 = 60 * 60_000;
/// How long a try may still be running after a restart: the filer's own 120 s, and a little.
const TRY_MS: u64 = 130_000;
/// How far this machine's clock may run ahead of GitHub's (#3712, 2026-12-31, a guess).
const CLOCK_SLACK_MS: u64 = 5 * 60_000;

pub(super) fn product<'a>(component: &'a str, builtins: &[String]) -> &'a str {
    let name = component.strip_prefix("tool:").unwrap_or(component);
    if matches!(
        name,
        "daemon" | "doctor" | "now_board" | "now-board" | "sense-host"
        // These tools wrap the base toolset or are attached only on a particular machine.
        | super::chat_history::NAME | "read_chat" | "rest"
        | "first_look" | "subagent_spawn" | "subagent_wait" | "subagent_cancel"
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
    now_ms: &impl Fn() -> u64,
    text: Option<Text<'_>>,
) -> Value {
    let (_filer, previous) = match friction::filing(bundle, recorded) {
        Ok(guard) => guard,
        Err(why) => return local(&format!("Check this offer before retrying: {why}.")),
    };
    let kept = friction::kept_filing(bundle, recorded);
    let started = now_ms();
    if let Some(kept) = &kept
        && kept["next_ms"].as_u64().is_some_and(|at| at > started)
    {
        return waiting(kept);
    }
    let Some(root) = desk_home().as_deref().and_then(desk::pinned_root) else {
        return kept.as_ref().map_or_else(
            || local("Enable Desk and check its installation on this machine."),
            waiting,
        );
    };
    // The first text stays: a try whose answer was lost can only be found again by its title.
    let new = |t: Text<'_>| json!({"product":t.product, "title":t.title, "body":t.body, "first_ms":started, "tries":0});
    let Some(mut filing) = kept.clone().or_else(|| text.map(new)) else {
        return local("Its filing ended before this try.");
    };
    filing["next_ms"] = json!(started.saturating_add(TRY_MS));
    let mut request = json!({"product":filing["product"], "title":filing["title"],
        "body":filing["body"], "previous":&previous});
    if kept.is_some() {
        let since = filing["first_ms"].as_u64().unwrap_or(started);
        request["since"] = json!(since.saturating_sub(CLOCK_SLACK_MS));
    }
    // Kept before it goes out, so a restart in the middle doesn't lose it.
    if let Err(why) = friction::keep_filing(bundle, recorded, Some(&filing)) {
        return local(&format!("Could not keep its text to try again: {why}."));
    }
    let mut issue =
        run(&root, request).unwrap_or_else(|why| json!({"result":"unknown", "note":why}));
    let mut take = |key: &str| issue.as_object_mut().and_then(|fields| fields.remove(key));
    let (refused, limited) = (take("final").is_some(), take("limited").is_some());
    let wait = take("wait_ms").and_then(|ms| ms.as_u64());
    if take("prior_closed").is_some()
        && issue["url"].is_null()
        && let Some(url) = &previous
        && let Err(why) = friction::unlink_issue(bundle, recorded, url, || {})
    {
        issue["link_error"] = json!(format!("Could not remove the closed {url}: {why}."));
    }
    let linked = issue["url"].is_string() && issue["result"] != "unknown";
    if refused {
        if let Err(why) = friction::keep_filing(bundle, recorded, None) {
            issue["link_error"] = json!(format!("Could not drop its kept text: {why}."));
        }
    } else if !linked {
        let tries = filing["tries"].as_u64().unwrap_or(0);
        let grown = (FIRST_WAIT_MS << tries.min(10)).min(LONGEST_WAIT_MS);
        let next = now_ms().saturating_add(wait.unwrap_or(grown));
        filing["tries"] = json!(tries.saturating_add(1));
        filing["why"] = issue["note"].clone();
        filing["next_ms"] = json!(next);
        if let Err(why) = friction::keep_filing(bundle, recorded, Some(&filing)) {
            issue["link_error"] = json!(format!("Could not keep its text to try again: {why}."));
            return issue;
        }
        // The limit is on the whole account, so the others wait as long.
        if limited {
            friction::hold_filings(bundle, recorded, next);
        }
        // One whose issue couldn't be read still has that issue.
        return if issue["url"].is_string() {
            issue
        } else {
            waiting(&filing)
        };
    }
    if let Some(url) = issue["url"].as_str()
        && issue["result"] != "unknown"
        && let Err(why) = friction::link_issue(bundle, recorded, url, || {})
    {
        issue["link_error"] = json!(format!(
            "Could not save the issue link: {why}. Check the issue before reporting again."
        ));
    }
    issue
}

/// The product and public words of one report.
pub(super) struct Text<'a> {
    pub product: &'a str,
    pub title: &'a str,
    pub body: &'a str,
}

/// What to say of a filing with no link yet.
fn waiting(filing: &Value) -> Value {
    let next = ouro_arc::format_iso8601_utc(filing["next_ms"].as_u64().unwrap_or(0));
    let why = filing["why"]
        .as_str()
        .unwrap_or("The first try hasn't ended.");
    json!({"result":"waiting", "note":format!(
        "Not known to be filed yet, so nobody in the repository is known to have it. {why} The public title and body are kept, and the daemon files them by itself: next try after {next}. Don't file it yourself."
    )})
}

/// The same for a report that has one kept.
pub(super) fn pending(bundle: &Path, recorded: &Value) -> Option<Value> {
    friction::kept_filing(bundle, recorded).map(|filing| waiting(&filing))
}

/// Files what GitHub refused earlier, once its wait is over, for as long as the daemon runs.
pub(crate) fn spawn(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let _ = std::thread::Builder::new()
        .name("ouro-friction-filer".into())
        .spawn(move || {
            while !crate::senses::events::wait_stopped(&stop, LOOK) {
                file_due(&daemon);
            }
        });
}

/// One look: each report of this machine whose wait is over gets one try.
pub(super) fn file_due(daemon: &Daemon) {
    let Some(machine) = daemon.ensure_state().ok().and_then(|s| s.arc.machine()) else {
        return;
    };
    let clock = daemon.clock();
    let now_ms = || clock.now_ms();
    let bundle = daemon.bundle();
    let desk = || daemon.desk_home().filter(|_| daemon.bundle().agent.desk);
    for recorded in friction::filings_due(bundle.root(), &machine, now_ms()) {
        let issue = file(bundle.root(), &recorded, &desk, &now_ms, None);
        if issue["result"] == "waiting" {
            continue;
        }
        let result = issue["result"].as_str().unwrap_or("unknown");
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("friction", "filed_later", Level::Info, now_ms())
                .attr(
                    "fingerprint",
                    recorded["fingerprint"].as_str().unwrap_or(""),
                )
                .attr("result", result)
                .attr("issue", issue["url"].as_str().unwrap_or("")),
        );
    }
}

pub(crate) fn check(home: Option<&Path>, url: &str) -> Value {
    home.and_then(desk::pinned_root)
        .ok_or_else(|| "Desk is unavailable.".to_string())
        .and_then(|root| run(&root, json!({"check":url})))
        .unwrap_or_else(|why| json!({"url":url,"claim":"unknown","note":format!("{why} Check the issue for a claim.")}))
}

/// A problem was reported again. Keeps it linked to the issue it was handed to only if that, or
/// the issue it was closed as a duplicate of, is still open.
pub(super) fn returned(
    bundle: &Path,
    recorded: &mut Value,
    home: Option<&Path>,
    on_changed: impl FnOnce(),
) -> Option<Value> {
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
            let why = friction::unlink_issue(bundle, recorded, url, on_changed).err()?;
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
    if let Err(why) = friction::link_issue(bundle, recorded, issue["url"].as_str()?, on_changed) {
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
