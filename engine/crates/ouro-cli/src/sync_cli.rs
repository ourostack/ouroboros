//! `ouro-v2 sync`: brings the bundle level with its git remote once, now, and says what it did.

use crate::ax::{AxRef, OutcomeBuilder, Postcondition};
use crate::backup_cli::reply;
use crate::sync::{Tried, settings, size, sync_once, warnings_now};
use crate::{ExecResult, TOOL_NAME, failure};
use ouro_core::ouro_cli::agent_word;
use ouro_daemon::Daemon;
use ouro_daemon::heart::sync_now;
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// How long to wait while another process syncs the bundle.
// 60 s: the agent session building #3238 2026-12-31, `ouro sync` already waits that long (CLI_SYNC_LOCK_WAIT_MS); guess, not measured
const PATIENCE: Duration = Duration::from_secs(60);

pub(crate) fn run(daemon: &Daemon) -> ExecResult {
    run_for(daemon, PATIENCE)
}

fn run_for(daemon: &Daemon, patience: Duration) -> ExecResult {
    let (root, agent) = (daemon.bundle().root(), &daemon.bundle().agent.name);
    let Some(to) = settings(root) else {
        return failed(
            "sync_off",
            format!("sync is off for `{agent}`, so nothing was pushed"),
            "to turn it on, set `\"sync\": {\"enabled\": true}` in the bundle's agent.json".into(),
        );
    };
    let place = format!("{}/{}", to.remote, to.branch);
    let pushed = match sync_once(root, &to, &AtomicBool::new(false), Some(patience)) {
        Tried::Ran {
            problem: None,
            pushed,
        } => pushed,
        Tried::Ran {
            problem: Some(why), ..
        } => {
            return failed(
                "sync_failed",
                format!("the bundle isn't level with {place}: {why}"),
                "fix what it says in the bundle's git repository, then run this again; a running daemon also tries again within 3 minutes".into(),
            );
        }
        Tried::Busy | Tried::Stopped => {
            let now = sync_now::says(root).map(|now| format!(": {now}"));
            return failed(
                "sync_busy",
                format!(
                    "another sync of this bundle was still going after {} s, so this one did nothing{}",
                    patience.as_secs(),
                    now.unwrap_or_default()
                ),
                format!(
                    "let it finish, then run this again for what changed since; `{TOOL_NAME} doctor --agent {}` says how it goes",
                    agent_word(root)
                ),
            );
        }
    };
    let (warnings, fix) = warnings_now(root, &pushed);
    let summary = match pushed["commits"].as_u64() {
        Some(n) => format!(
            "Pushed {n} commit{} ({}) to {place}{warnings}.",
            if n == 1 { "" } else { "s" },
            size(&pushed["bytes"])
        ),
        None => format!("Level with {place}; there was nothing to push{warnings}."),
    };
    let text = match &fix {
        Some(fix) => format!("{summary}\nTo fix it: {fix}."),
        None => summary.clone(),
    };
    let mut out = OutcomeBuilder::done("sync", summary);
    out.target = Some(AxRef {
        kind: "bundle".into(),
        id: root.display().to_string(),
        name: Some(agent.clone()),
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: format!("fetched {place} and compared it with the bundle's own branch"),
    };
    out.data = Some(json!({"place": place, "pushed": pushed, "fix": fix}));
    reply(out, text)
}

fn failed(code: &str, problem: String, fix: String) -> ExecResult {
    reply(failure("sync", code, problem, fix), String::new())
}
