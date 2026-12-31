//! `up --test-copy`: a copy to try startup and shutdown with, which can reach no one.

use crate::copy_inventory::{Start, belongs_to};
use crate::{
    ExecResult, OutcomeBuilder, Parsed, Startup, TOOL_NAME, early_end, failure, flag, has, refused,
};
use ouro_daemon::heart::launchd;
use ouro_daemon::{ControlClient, ControlServer, Daemon};
use serde_json::json;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MARK: &str = "state/test-copy";

pub(crate) fn is_marked(root: &Path) -> io::Result<bool> {
    match root.join(MARK).try_exists() {
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(false),
        marked => marked,
    }
}

/// Marks the bundle at `root`, unless a real copy has run there.
pub(crate) fn mark(root: &Path) -> io::Result<()> {
    not_yet_real(root)?;
    if !is_marked(root)? {
        fs::File::create_new(root.join(MARK))?;
    }
    Ok(())
}

/// What a real agent leaves in its folder and a clone doesn't bring: v2's store, which every build
/// has kept, and v1's conversations. A test copy's own store comes after its mark.
const USED: [&str; 2] = ["state/ouro.db", "state/sessions"];

fn not_yet_real(root: &Path) -> io::Result<()> {
    let root = root.canonicalize()?;
    let mut real = Start::was_real(&root)? || root.join("state/copies.git").try_exists()?;
    if !real && !is_marked(&root)? {
        for used in USED {
            real |= root.join(used).try_exists()?;
        }
    }
    if real {
        return Err(io::Error::other("an agent has already used this folder"));
    }
    Ok(())
}

fn refusal(command: &str, problem: impl Into<String>, fix: &str) -> ExecResult {
    refused(Box::new(failure(
        command,
        "test_copy",
        problem.into(),
        fix.into(),
    )))
}

const FRESH: &str =
    "clone the bundle to a new folder, then `ouro-v2 up --test-copy --bundle <that-clone>`";

/// Why this command may not run on the bundle at `root`: it is a test copy, and the command could
/// do its work or reach someone.
pub(crate) fn not_allowed(p: &Parsed, root: &Path) -> Option<ExecResult> {
    match is_marked(root) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            return Some(refused(Box::new(failure(
                &p.command,
                "inventory_error",
                format!("can't check whether this is a test copy: {e}"),
                "check access to the bundle's state folder".into(),
            ))));
        }
    }
    let allowed = match p.command.as_str() {
        "status" | "bundle inspect" => true,
        "down" => !has(p, "confirm-gone"),
        "up" => has(p, "test-copy"),
        "doctor" => !["probe", "sense", "fix", "tell"].iter().any(|f| has(p, f)),
        _ => false,
    };
    (!allowed).then(|| {
        refusal(
            &p.command,
            "this is a test copy, which does no work and reaches no one",
            "use `ouro-v2 status`, `doctor` or `down` with its `--bundle <path>`, or start it again with `ouro-v2 up --test-copy --bundle <path>`",
        )
    })
}

/// Why `up --test-copy` can't start one here.
pub(crate) fn cannot_start(p: &Parsed, root: &Path, agent: &str) -> Option<ExecResult> {
    let real = [
        "credential-file",
        "credential-stdin",
        "allow-env",
        "sense-socket",
    ];
    if !has(p, "bundle") || real.iter().any(|f| has(p, f)) {
        return Some(refusal(
            "up",
            "a test copy needs its own `--bundle` and takes no credentials or sense socket",
            FRESH,
        ));
    }
    if let Err(e) = not_yet_real(root) {
        return Some(refusal("up", e.to_string(), FRESH));
    }
    let by_launchd = launchd::runs_daemon(&launchd::system, &launchd::agents_dir(), agent, root);
    (!matches!(by_launchd, Ok(false))).then(|| {
        refusal(
            "up",
            "can't confirm that launchd leaves this bundle alone",
            FRESH,
        )
    })
}

/// Runs the test daemon until it is stopped.
pub(crate) fn serve(p: &Parsed, daemon: Daemon, starting: Startup) -> ExecResult {
    let mut running = match Start::register(&daemon, true) {
        Ok(running) => Some(running),
        Err(e) => {
            return refused(Box::new(failure(
                "up",
                "inventory_error",
                format!("could not register this test copy: {e}"),
                format!("check `~/.ouro-cli/copies` and the bundle's state folder, or {FRESH}"),
            )));
        }
    };
    ouro_daemon::watch_for_stop();
    let daemon = Arc::new(daemon);
    let addr = flag(p, "addr").unwrap_or("127.0.0.1:0").to_string();
    let server = match ControlServer::start_test_copy(Arc::clone(&daemon), addr) {
        Ok(server) => server,
        Err(e) => {
            return refused(Box::new(crate::daemon_error_outcome(
                "up",
                &e,
                "agent-runnable",
                "check the test bundle's state folder and use a loopback `--addr`",
            )));
        }
    };
    early_end::clear(daemon.bundle().root());
    drop(starting);
    while !server.is_stopped() {
        std::thread::sleep(Duration::from_millis(50));
        ouro_daemon::stop_if_told(|| drop(running.take()));
        if let Some(running) = running.as_mut() {
            running.pulse(&daemon);
        }
    }
    drop(server);
    drop(running);
    let agent = &daemon.bundle().agent.name;
    let mut out = OutcomeBuilder::done("up", format!("Test copy of `{agent}` stopped cleanly."));
    out.data = Some(json!({"agent": agent, "stopped": true, "test_copy": true}));
    ExecResult::Outcome {
        text: format!("test copy of {agent} stopped"),
        outcome: Box::new(out),
    }
}

/// Whether the daemon of a marked bundle may be a real one: the mark is no proof of what a daemon
/// that already ran does.
pub(crate) fn unconfirmed(root: &Path) -> bool {
    let Some(desc) = ouro_daemon::read_descriptor(root) else {
        return false;
    };
    // A copied record names the original's daemon, which is not this folder's.
    #[cfg(windows)]
    if !desc.may_contact(root) {
        return false;
    }
    let client = ControlClient::from_descriptor(&desc).with_read_timeout(crate::SOON);
    match client.health() {
        Ok(health) => health["test_copy"] != true || !belongs_to(root, &desc, &health),
        Err(_) => crate::still_runs(&desc),
    }
}

pub(crate) const UNCONFIRMED: &str =
    "marked as a test copy, but its daemon hasn't confirmed that. It may reach people";

pub(crate) fn unconfirmed_fix(root: &Path) -> String {
    format!(
        "`{TOOL_NAME} down --bundle {}`",
        ouro_core::ouro_cli::shell_word(&root.to_string_lossy())
    )
}
