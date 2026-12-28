//! `ouro-v2 time-turns`: how long the engine takes to answer a message, without the model. It
//! starts a daemon for an agent it makes in a temporary folder and deletes that when it is done,
//! so no agent's record is touched and no model is paid.

use super::*;

pub(crate) const COMMAND: &str = "time-turns";

/// How many messages one run may send. The agent fixing ourostack/ouroboros#3828 chose it on
/// 2026-12-27, a guess: ten times the 100 that settled the timing the issue tells of, and a typing
/// slip can't leave a machine busy for hours.
pub(crate) const MOST: u64 = 1000;
const USUAL: u64 = 100;

/// How long the daemon's threads get to let go of the folder once it is told to stop. Chosen with
/// [`MOST`], also a guess: they are idle by then.
const LETS_GO: Duration = Duration::from_secs(10);

pub(crate) fn command(p: &Parsed) -> ExecResult {
    let count = flag(p, "count").and_then(|n| n.parse().ok());
    let (out, text) = match run_on_a_throwaway(count.unwrap_or(USUAL)) {
        Ok((times, left)) => told(&times, left),
        Err(problem) => {
            let fix = format!(
                "clear what it names, then run `{TOOL_NAME} {COMMAND}` again; no other agent was used"
            );
            (
                failure(COMMAND, "timing_failed", problem, fix),
                String::new(),
            )
        }
    };
    backup_cli::reply(out, text)
}

/// Milliseconds each of `count` messages took, sent to a throwaway agent's own daemon as
/// `run-turn` sends one, and what is left of that agent when it couldn't be deleted.
fn run_on_a_throwaway(count: u64) -> Result<(Vec<f64>, Option<String>), String> {
    let dir = tempfile::Builder::new()
        .prefix("ouro-time-turns-")
        .tempdir()
        .map_err(|e| format!("a temporary folder couldn't be made: {e}"))?;
    let timed = timed(&dir.path().join("throwaway.ouro"), count);
    let at = dir.path().display().to_string();
    let left = dir.close().err();
    let left = left.map(|e| format!("The throwaway agent in {at} couldn't be deleted: {e}."));
    match (timed, left) {
        (Ok(times), left) => Ok((times, left)),
        (Err(why), Some(left)) => Err(format!("{why}. {left}")),
        (Err(why), None) => Err(why),
    }
}

fn timed(root: &Path, count: u64) -> Result<Vec<f64>, String> {
    let lane = json!({"provider": SYNTHETIC_PROVIDER, "model": "synthetic-1"});
    let agent = json!({"name": "throwaway", "outward": lane, "inner": lane});
    std::fs::create_dir_all(root.join("psyche"))
        .and_then(|()| std::fs::write(root.join("agent.json"), agent.to_string()))
        .and_then(|()| std::fs::write(root.join("psyche/SOUL.md"), "You are here to be timed."))
        .and_then(|()| std::fs::create_dir_all(root.join("state")))
        .and_then(|()| doctor_spoke(root))
        .map_err(|e| format!("the throwaway agent couldn't be written: {e}"))?;
    let daemon = Arc::new(Daemon::open(root).map_err(|e| e.to_string())?);
    let mut server = ControlServer::start(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        None,
        ControlConfig::default(),
    )
    .map_err(|e| e.to_string())?;
    let client = server.client();
    let times = (0..count)
        .map(|n| {
            let took = one(&client, &daemon, n)?;
            doctor_spoke(root).map_err(|e| format!("the throwaway agent couldn't be kept: {e}"))?;
            Ok(took)
        })
        .collect();
    server.shutdown();
    drop(server);
    let asked = Instant::now();
    while Arc::strong_count(&daemon) > 1 && asked.elapsed() < LETS_GO {
        std::thread::sleep(Duration::from_millis(10));
    }
    times
}

/// As if its doctor had just spoken, so a long run doesn't start one beside the timing.
fn doctor_spoke(root: &Path) -> std::io::Result<()> {
    std::fs::write(ouro_daemon::senses::peers::doctor_said(root), "{}")
}

fn one(client: &ControlClient, daemon: &Daemon, n: u64) -> Result<f64, String> {
    let message = "Reply with only: ok";
    let mut req = TurnRequest::new(&format!("time-{n}"), message);
    req.trust = Trust::Own;
    req.inbound_key = Some(format!("{COMMAND}:{n}"));
    let body = json!({"message": message, "lane": LaneName::Outward.as_str(),
        "trust": serve::named(Trust::Own)});
    let began = Instant::now();
    let end = live_turn(client, daemon, &req, body)
        .map_err(|why| format!("message {} failed: {why}", n + 1))?;
    let took = began.elapsed().as_secs_f64() * 1000.0;
    match end["status"].as_str() {
        Some("completed") => Ok(took),
        other => Err(format!(
            "message {} ended as {}",
            n + 1,
            other.unwrap_or("nothing it names")
        )),
    }
}

/// The time `share` of the `sorted` messages came in at or under.
fn within(sorted: &[f64], share: f64) -> f64 {
    let nth = (sorted.len() as f64 * share).ceil() as usize;
    let ms = sorted.get(nth.max(1) - 1).copied().unwrap_or_default();
    (ms * 10.0).round() / 10.0
}

fn told(times: &[f64], left: Option<String>) -> (OutcomeBuilder, String) {
    let mut sorted = times.to_vec();
    sorted.sort_by(f64::total_cmp);
    let [min, p50, p95, max] = [0.0, 0.5, 0.95, 1.0].map(|share| within(&sorted, share));
    let count = sorted.len();
    let gone = left.is_none();
    let ends = left.unwrap_or_else(|| "The throwaway agent is deleted.".into());
    let note = format!(
        "Measured on a new, empty agent with the offline model, so a real reply adds the model's \
         own time and the agent's history. {ends} No other agent was used."
    );
    let text = format!(
        "{count} message(s): half answered within {p50} ms and 95% within {p95} ms (fastest {min}, \
         slowest {max}).\n{note}"
    );
    let mut out = OutcomeBuilder::done(COMMAND, &text);
    out.data = Some(
        json!({"count": count, "min_ms": min, "p50_ms": p50, "p95_ms": p95,
        "max_ms": max, "note": note}),
    );
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(gone),
        how: "every message ended as completed, and the throwaway agent's folder is gone".into(),
    };
    (out, text)
}

/// Adds to a `run-turn` on a real agent that it is in the agent's record, and how to time the
/// engine without that. `by_daemon` when the agent's running daemon took the turn.
pub(crate) fn kept(
    p: &Parsed,
    by_daemon: bool,
    daemon: &Daemon,
    lane: LaneName,
    session: &str,
    out: &mut OutcomeBuilder,
) {
    let agent = &daemon.bundle().agent;
    let offline = agent.lane(lane).provider.as_deref() == Some(SYNTHETIC_PROVIDER);
    let Some(data) = out.data.as_mut().filter(|d| may_have_run(d)) else {
        return;
    };
    if offline {
        return;
    }
    let model = model_used(has(p, "synthetic"), by_daemon);
    let name = &agent.name;
    data["note"] = json!(format!(
        "This turn used {model} and is kept in {name}'s record (session {session}). To time the \
         engine, use `{TOOL_NAME} {COMMAND}`: it makes a throwaway agent and leaves {name} alone."
    ));
    if out.state == OutcomeState::Done {
        out.next.push(next_step(
            format!("{TOOL_NAME} {COMMAND} --json"),
            "time the engine on a throwaway agent",
        ));
    }
}

/// Whether the run may be what reached a model. Otherwise nothing is said of its model: it can be
/// an earlier turn's end that was handed back, or a message that joined another turn. Those that
/// end well took no step here.
fn may_have_run(turn: &Value) -> bool {
    match turn["status"].as_str() {
        Some("duplicate" | "refused" | "abandoned" | "in_progress") => false,
        Some("completed" | "awaiting_approval") => turn["steps"] != 0,
        _ => true,
    }
}

/// Which model took a turn: only a daemon can be on the offline one without being told here.
fn model_used(synthetic: bool, by_daemon: bool) -> &'static str {
    match (synthetic, by_daemon) {
        (true, _) => "the offline model",
        (false, true) => {
            "the model its daemon runs on, the live one unless that was started with `--synthetic`,"
        }
        (false, false) => "the live model",
    }
}

/// The note [`kept`] left, for a person at a terminal. It goes to stderr, because `ouro msg` and
/// scripts take all of `run-turn`'s stdout for the agent's reply.
pub(crate) fn kept_note(out: &OutcomeBuilder) -> String {
    let note = out.data.as_ref().filter(|_| out.action == "run-turn");
    let note = note.and_then(|d| d["note"].as_str());
    note.map_or_else(String::new, |note| format!("{note}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spread_is_read_off_the_sorted_times() {
        let times: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        let (out, text) = told(&times, None);
        let data = out.data.unwrap_or_default();
        let ms = ["min_ms", "p50_ms", "p95_ms", "max_ms"].map(|k| data[k].as_f64());
        assert_eq!(ms, [Some(1.0), Some(50.0), Some(95.0), Some(100.0)]);
        assert!(text.starts_with("100 message(s): half answered within 50 ms"));
        assert_eq!(out.postcondition.holds, Some(true));
        // Timings that were taken are told even when the folder stays.
        let (out, text) = told(
            &times,
            Some("The throwaway agent in /t couldn't be deleted.".into()),
        );
        assert_eq!(out.postcondition.holds, Some(false));
        assert!(text.contains("within 50 ms") && text.contains("in /t couldn't be deleted"));
        assert_eq!((within(&[7.0], 0.0), within(&[7.0], 0.95)), (7.0, 7.0));
    }

    #[test]
    fn a_turn_with_no_daemon_running_is_said_to_use_the_live_model() {
        assert_eq!(model_used(false, false), "the live model");
        assert!(model_used(false, true).starts_with("the model its daemon runs on"));
        assert_eq!(model_used(true, false), "the offline model");
        let ran =
            |status: &str, steps: u32| may_have_run(&json!({"status": status, "steps": steps}));
        assert!(ran("completed", 1) && ran("awaiting_approval", 1) && ran("failed", 0));
        assert!(!ran("completed", 0) && !ran("awaiting_approval", 0));
        assert!(!ran("duplicate", 0) && !ran("refused", 0));
    }
}
