//! `ouro-v2 cancel`: stops the turn running in one session and says whether it ended.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::{ExecResult, Parsed, TOOL_NAME, daemon_for, failure, flag, next_step};
use ouro_daemon::{ControlClient, Daemon};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long a stopped turn is watched: most end at once, one in a tool call when that answers.
const WATCH: Duration = Duration::from_secs(3);

pub(crate) fn run(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let root = daemon.bundle().root();
    let session = flag(p, "session").unwrap_or_default();
    let doctor = format!(
        "{TOOL_NAME} doctor --bundle {} --json",
        ouro_core::ouro_cli::path_word(root)
    );
    let live = match daemon_for(p, root) {
        Ok(live) => live,
        Err(silent) => return *silent,
    };
    let Some((_, client)) = live else {
        let agent = &daemon.bundle().agent.name;
        let summary = format!("`{agent}` has no daemon running, so no turn is running in it.");
        return done(session, summary, false);
    };
    let answer = match client.cancel_turn(session) {
        Ok(answer) => answer,
        Err(e) => return failed("control_api_error", e, format!("run `{doctor}`")),
    };
    let session = answer["session"].as_str().unwrap_or(session);
    let summary = answer["summary"].as_str().unwrap_or_default().to_string();
    if answer["cancelled"] != json!(true) {
        if answer["finished"] == json!(true) {
            return done(session, summary, false);
        }
        return match running(&client, session, &Value::Null) {
            Ok(false) => done(session, summary, false),
            // A sense's turn is running, and an older daemon cannot stop it.
            Ok(true) => {
                let fix = "write in that chat to steer it, or let it finish".to_string();
                failed("turn_not_stopped", summary, fix)
            }
            Err(e) => failed("control_api_error", e, format!("run `{doctor}`")),
        };
    }
    let give_up = Instant::now() + WATCH;
    let stopped = &answer["stopped"];
    let mut still = running(&client, session, stopped);
    while still == Ok(true) && Instant::now() < give_up {
        std::thread::sleep(Duration::from_millis(50));
        still = running(&client, session, stopped);
    }
    // Unknown is not ended.
    if still != Ok(false) {
        let mut out = outcome(session, &summary, true, false);
        out.state = OutcomeState::Queued;
        out.next = vec![next_step(doctor, "see whether it has ended")];
        return ExecResult::Outcome {
            text: summary,
            outcome: Box::new(out),
        };
    }
    let kept = match answer["waiting"].as_u64() {
        None | Some(0) => String::new(),
        Some(1) => " The message waiting behind it is answered next.".into(),
        Some(n) => format!(" The {n} messages waiting behind it are answered next."),
    };
    let summary = format!(
        "Stopped the turn in session `{session}`. The daemon is still running, and the steps the turn finished are saved.{kept}"
    );
    let mut out = outcome(session, &summary, true, true);
    if let (Some(data), Some(n)) = (&mut out.data, answer["waiting"].as_u64()) {
        data["waiting"] = json!(n);
    }
    ExecResult::Outcome {
        outcome: Box::new(out),
        text: summary,
    }
}

/// Whether the turn `stopped` runs in `session` now: one queued behind it may have its place. An
/// older daemon doesn't say which it stopped, so there any turn counts.
fn running(client: &ControlClient, session: &str, stopped: &Value) -> Result<bool, String> {
    let status = client.status()?;
    let turns = status["active_turns"]
        .as_array()
        .ok_or("the daemon's reply doesn't list its running turns")?;
    let it = |t: &Value| {
        ["transport", "conversation_id", "started_ms"]
            .iter()
            .all(|name| stopped.is_null() || t[name] == stopped[name])
    };
    Ok(turns.iter().any(|t| t["session_id"] == session && it(t)))
}

fn failed(code: &str, problem: String, fix: String) -> ExecResult {
    reply(failure("cancel", code, problem, fix), String::new())
}

fn done(session: &str, summary: String, cancelled: bool) -> ExecResult {
    ExecResult::Outcome {
        outcome: Box::new(outcome(session, &summary, cancelled, true)),
        text: summary,
    }
}

fn outcome(session: &str, summary: &str, cancelled: bool, ended: bool) -> OutcomeBuilder {
    let mut out = OutcomeBuilder::done("cancel", summary);
    out.target = Some(AxRef {
        kind: "conversation".into(),
        id: session.into(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(ended),
        how: "read the daemon's running turns after the stop".into(),
    };
    out.data = Some(json!({"session": session, "cancelled": cancelled, "ended": ended}));
    out
}
