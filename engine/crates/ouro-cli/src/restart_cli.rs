//! `ouro-v2 restart`: restarts an agent's daemon and senses under launchd, from inside the
//! agent too.
//!
//! The daemon hands the restart to a launchd job of its own ([`launchd`]), which runs this
//! command again with `--replacing`.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::{ExecResult, Parsed, TOOL_NAME, failure, flag, live_client_for, next_step};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::Daemon;
use ouro_daemon::heart::launchd::{self, Runner};
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the turns running now have to finish before the restart cuts them off.
const TURNS_FINISH: Duration = Duration::from_secs(10 * 60);
/// How long the caller waits to see the new daemon answer.
const COMES_BACK: Duration = Duration::from_secs(60);

/// When the daemon running now started, or 0 with none.
fn started_at(bundle: &Path) -> u64 {
    live_client_for(bundle).map_or(0, |(desc, _)| desc.started_at_ms)
}

/// How many turns the daemon at `bundle` is running.
fn turns_running(bundle: &Path) -> usize {
    live_client_for(bundle)
        .and_then(|(_, client)| client.status().ok())
        .and_then(|status| status["active_turns"].as_array().map(Vec::len))
        .unwrap_or(0)
}

/// Polls `done` until it answers true or `limit` passes; whether it did.
fn wait(limit: Duration, pause: Duration, done: impl Fn() -> bool) -> bool {
    let give_up = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= give_up {
            return false;
        }
        std::thread::sleep(pause);
    }
}

pub(crate) fn run(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let bundle = daemon.bundle().root();
    let agent = daemon.bundle().agent.name.as_str();
    let here = Restart {
        run: &launchd::system,
        started: &|| started_at(bundle),
        turns: &|| turns_running(bundle),
        submit: &|| submit(agent, bundle),
        agents_dir: &launchd::agents_dir(),
        agent,
        bundle,
        pause: Duration::from_secs(1),
        comes_back: COMES_BACK,
    };
    match flag(p, "replacing").and_then(|n| n.parse().ok()) {
        Some(old) => here.reload(old),
        None => here.ask(),
    }
}

/// Starts a restart of `agent`'s daemon and senses and returns once launchd has it, without
/// waiting for the new daemon. The running daemon submits it, since a sandboxed caller can't;
/// with none running, or one too old to know how, this process does.
pub(crate) fn submit(agent: &str, bundle: &Path) -> Result<(), String> {
    if let Some((_, client)) = live_client_for(bundle) {
        match client.action("restart", &json!({})) {
            Err(e) if e.starts_with("HTTP 404") => {}
            Err(e) => return Err(e.trim_start_matches("HTTP 409: ").to_string()),
            Ok(_) => return Ok(()),
        }
    }
    let agents = launchd::agents_dir();
    launchd::submit_restart(&launchd::system, &agents, agent, bundle, started_at(bundle))
}

struct Restart<'a> {
    run: Runner<'a>,
    /// Starts the launchd job that restarts it.
    submit: &'a dyn Fn() -> Result<(), String>,
    /// When the daemon answering now started, or 0 with none.
    started: &'a dyn Fn() -> u64,
    /// How many turns it is running.
    turns: &'a dyn Fn() -> usize,
    agents_dir: &'a Path,
    agent: &'a str,
    bundle: &'a Path,
    pause: Duration,
    comes_back: Duration,
}

impl Restart<'_> {
    /// What the launchd job does to the daemon that started at `old`: lets its turns finish,
    /// reloads its LaunchAgent, and removes itself. launchd runs the job again until then, so it
    /// stays only while no daemon answers.
    fn reload(&self, old: u64) -> ExecResult {
        let mut reloaded = Ok(());
        if (self.started)() <= old {
            let found = launchd::find(self.run, self.agents_dir, self.agent, self.bundle);
            reloaded = found.and_then(|(service, _)| {
                wait(TURNS_FINISH, self.pause, || (self.turns)() == 0);
                service.reload(self.run, self.pause)
            });
        }
        // Also when something else restarted the daemon meanwhile: the senses may still be old.
        if reloaded.is_ok() {
            // Each gets its turn, so one that won't start leaves the others running.
            let senses = launchd::senses(self.run, self.agents_dir, self.bundle);
            let tried = senses.iter().map(|(_, s)| s.reload(self.run, self.pause));
            reloaded = tried.collect::<Vec<_>>().into_iter().collect();
        }
        let out = match &reloaded {
            Ok(()) => {
                let summary = format!("Restarted the daemon and senses of `{}`.", self.agent);
                self.outcome(OutcomeState::Done, summary)
            }
            Err(problem) => self.failed(problem.clone()),
        };
        if reloaded.is_ok() || (self.started)() > 0 {
            // The removal ends this process, so what it prints afterwards is lost.
            self.log(&out);
            let _ = (self.run)("launchctl", &["remove", &launchd::restart_job(self.agent)]);
        }
        out
    }

    fn log(&self, out: &ExecResult) {
        let ExecResult::Outcome { text, .. } = out else {
            return;
        };
        let now = ouro_arc::format_iso8601_utc(SystemClock.now_ms());
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(launchd::restart_log(self.bundle));
        let _ = log.and_then(|mut log| writeln!(log, "{now} {text}"));
    }

    /// Hands the restart to launchd. A running turn may be the caller's own, so with one the
    /// answer comes at once and the restart waits; otherwise this waits for the new daemon.
    fn ask(&self) -> ExecResult {
        let (old, turns) = ((self.started)(), (self.turns)());
        if let Err(problem) = (self.submit)() {
            return self.failed(problem);
        }
        let agent = self.agent;
        if turns > 0 {
            let (them, they) = match turns {
                1 => ("its running turn finishes".to_string(), "that turn is"),
                n => (format!("its {n} running turns finish"), "one of them is"),
            };
            let summary = format!(
                "The daemon for `{agent}` restarts as soon as {them}, or in {} minutes. If {they} yours, end it now; the next one runs on the new daemon.",
                TURNS_FINISH.as_secs() / 60
            );
            return self.outcome(OutcomeState::Queued, summary);
        }
        if wait(self.comes_back, self.pause, || (self.started)() > old) {
            let summary = format!("Restarted the daemon for `{agent}`; the new one is answering.");
            return self.outcome(OutcomeState::Done, summary);
        }
        let summary = format!(
            "The daemon for `{agent}` was told to restart and has not answered in {} seconds. {} says how the restart went.",
            self.comes_back.as_secs(),
            launchd::restart_log(self.bundle).display()
        );
        self.outcome(OutcomeState::Uncertain, summary)
    }

    fn doctor(&self) -> String {
        format!(
            "{TOOL_NAME} doctor --bundle {} --json",
            self.bundle.display()
        )
    }

    fn failed(&self, problem: String) -> ExecResult {
        let root = self.bundle.display();
        let fix = format!(
            "from a terminal of your own, run `{TOOL_NAME} down --bundle {root}`, then start it the way it was started before"
        );
        reply(
            failure("restart", "restart_failed", problem, fix),
            String::new(),
        )
    }

    fn outcome(&self, state: OutcomeState, summary: String) -> ExecResult {
        let mut out = OutcomeBuilder::done("restart", &summary);
        out.target = Some(AxRef {
            kind: "daemon".into(),
            id: self.agent.into(),
            name: None,
        });
        out.postcondition = Postcondition {
            checked: true,
            holds: Some(matches!(state, OutcomeState::Done)),
            how: "asked the daemon when it started, before and after".into(),
        };
        out.state = state;
        out.next = vec![next_step(self.doctor(), "check the new daemon")];
        ExecResult::Outcome {
            text: summary,
            outcome: Box::new(out),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const BUNDLE: &str = "/b/slugger.ouro";
    const JOB: &str = "bot.ouro.v2.slugger.restart";

    /// A Mac whose launchd has slugger's LaunchAgent, and every command it was given.
    struct Mac {
        calls: RefCell<Vec<String>>,
        /// Commands that fail, by prefix, and how many more times.
        fails: RefCell<Vec<(String, u32)>>,
        started: Cell<u64>,
        turns: Cell<usize>,
        /// Set when the job submitted here brings a new daemon up.
        works: bool,
    }

    impl Mac {
        fn new(works: bool) -> Self {
            Self {
                calls: RefCell::default(),
                fails: RefCell::default(),
                started: Cell::new(100),
                turns: Cell::new(0),
                works,
            }
        }

        fn failing(self, prefix: &str, times: u32) -> Self {
            self.fails.borrow_mut().push((prefix.into(), times));
            self
        }

        fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
            let call = format!("{program} {}", args.join(" "));
            self.calls.borrow_mut().push(call.clone());
            for (prefix, left) in self.fails.borrow_mut().iter_mut() {
                if call.starts_with(prefix.as_str()) && *left > 0 {
                    *left -= 1;
                    return Err(format!("`{call}` failed"));
                }
            }
            Ok(match program {
                "id" => "501\n".into(),
                "plutil" if call.contains("daemon.plist") => return Err("no such file".into()),
                "plutil" => json!({"ProgramArguments":
                    ["/x/ouro-v2", "up", "--foreground", "--bundle", BUNDLE]})
                .to_string(),
                "/x/ouro-v2" => r#"{"name": "restart"}"#.into(),
                _ => String::new(),
            })
        }

        fn with<T>(&self, act: impl FnOnce(&Restart<'_>) -> T) -> T {
            act(&Restart {
                run: &|program, args| self.run(program, args),
                started: &|| self.started.get(),
                turns: &|| {
                    let turns = self.turns.get();
                    self.turns.set(turns.saturating_sub(1));
                    turns
                },
                submit: &|| {
                    self.run("submit", &[])?;
                    self.started.set(if self.works { 200 } else { 100 });
                    Ok(())
                },
                agents_dir: Path::new("/agents"),
                agent: "slugger",
                bundle: Path::new(BUNDLE),
                pause: Duration::from_millis(1),
                comes_back: Duration::from_millis(20),
            })
        }

        fn launchctl(&self) -> Vec<String> {
            let calls = self.calls.borrow();
            let launchctl = calls.iter().filter_map(|c| c.strip_prefix("launchctl "));
            launchctl.map(str::to_string).collect()
        }
    }

    fn said(result: &ExecResult) -> (&'static str, String) {
        let ExecResult::Outcome { outcome, text } = result else {
            panic!("restart answers an outcome")
        };
        (outcome.state.as_str(), text.clone())
    }

    #[test]
    fn with_turns_running_it_answers_at_once_so_the_caller_can_finish() {
        let mac = Mac::new(false);
        mac.turns.set(2);
        let (state, text) = said(&mac.with(|here| here.ask()));
        assert_eq!(state, "queued");
        assert!(
            text.contains("its 2 running turns finish, or in 10 minutes"),
            "{text}"
        );
        mac.turns.set(1);
        let (_, text) = said(&mac.with(|here| here.ask()));
        assert!(text.contains("If that turn is yours, end it now"), "{text}");
    }

    #[test]
    fn restart_waits_for_the_new_daemon_and_silence_is_uncertain() {
        let mac = Mac::new(true);
        let (state, text) = said(&mac.with(|here| here.ask()));
        assert_eq!(state, "done", "{text}");
        assert!(text.contains("the new one is answering"), "{text}");
        assert_eq!(*mac.calls.borrow(), ["submit "]);

        let (state, text) = said(&Mac::new(false).with(|here| here.ask()));
        assert_eq!(state, "uncertain");
        assert!(text.contains("/b/slugger.ouro/state/restart.log"), "{text}");

        let mac = Mac::new(true).failing("submit", 1);
        assert_eq!(said(&mac.with(|here| here.ask())).0, "failed");
    }

    #[test]
    fn the_job_waits_for_turns_reloads_the_plist_and_removes_itself() {
        // `find` looks at the job once, then launchd lists it for one look after the bootout.
        let mac = Mac::new(false).failing("launchctl bootstrap", 1);
        mac.turns.set(3);
        let looks = Cell::new(0);
        let run = |program: &str, args: &[&str]| {
            let answer = mac.run(program, args);
            if args.first() == Some(&"print") && looks.replace(looks.get() + 1) == 2 {
                return Err("gone".into());
            }
            answer
        };
        let result = mac.with(|here| Restart { run: &run, ..*here }.reload(100));
        assert_eq!(said(&result).0, "done");
        assert_eq!(mac.turns.get(), 0);
        let target = "gui/501/bot.ouro.v2.slugger";
        let load = "bootstrap gui/501 /agents/bot.ouro.v2.slugger.plist";
        assert_eq!(
            mac.launchctl(),
            [
                format!("print {target}"),
                format!("bootout {target}"),
                format!("print {target}"),
                format!("print {target}"),
                load.to_string(),
                load.to_string(),
                format!("remove {JOB}"),
            ]
        );
    }

    #[test]
    fn the_job_goes_once_a_daemon_answers_and_retries_while_none_does() {
        let mac = Mac::new(false);
        mac.started.set(200);
        assert_eq!(said(&mac.with(|here| here.reload(100))).0, "done");
        assert_eq!(mac.launchctl(), [format!("remove {JOB}")]);

        let removed = |mac: &Mac| mac.launchctl().contains(&format!("remove {JOB}"));
        let mac = Mac::new(false).failing("plutil", 9);
        assert_eq!(said(&mac.with(|here| here.reload(100))).0, "failed");
        assert!(removed(&mac), "the old daemon still runs");

        let mac = Mac::new(false).failing("launchctl print", 9);
        let mac = mac.failing("launchctl bootstrap", launchd::TRIES);
        mac.started.set(0);
        assert_eq!(said(&mac.with(|here| here.reload(100))).0, "failed");
        assert!(!removed(&mac), "launchd runs it again");
    }

    #[test]
    fn senses_reload_even_when_the_daemon_is_already_new() {
        let dir = tempfile::tempdir().unwrap();
        let sense = |label: &str| {
            let socket = format!("{BUNDLE}/state/sense.sock");
            let args = [format!("/x/{label}"), "--sense-socket".into(), socket];
            let text = json!({"Label": label, "ProgramArguments": args}).to_string();
            std::fs::write(dir.path().join(format!("{label}.plist")), text).unwrap();
        };
        sense("sense-mail");
        sense("sense-voice");
        let mac = Mac::new(false).failing("launchctl bootstrap gui/501", launchd::TRIES);
        mac.started.set(200);
        let run = |program: &str, args: &[&str]| match program {
            "plutil" => std::fs::read_to_string(args[4]).map_err(|e| e.to_string()),
            _ => mac.run(program, args),
        };
        let agents_dir = dir.path();
        let result = mac.with(|here| {
            Restart {
                run: &run,
                agents_dir,
                ..*here
            }
            .reload(100)
        });
        assert_eq!(said(&result).0, "failed", "the first sense never loaded");
        let calls = mac.launchctl();
        for label in ["sense-mail", "sense-voice"] {
            let bootout = format!("bootout gui/501/{label}");
            assert!(calls.contains(&bootout), "{calls:?}");
        }
        assert!(!calls.iter().any(|c| c.contains("bootout gui/501/bot.ouro")));
        assert_eq!(calls.last().unwrap(), &format!("remove {JOB}"));
    }

    #[test]
    fn the_log_says_why_a_restart_failed_before_the_job_removes_itself() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let log = dir.path().join("state/restart.log");
        let mac = Mac::new(false);
        let run = |program: &str, args: &[&str]| {
            if args.first() == Some(&"remove") {
                let said = std::fs::read_to_string(&log).unwrap();
                assert!(said.contains("no LaunchAgent in"), "{said}");
            }
            mac.run(program, args)
        };
        let bundle = dir.path();
        let result = mac.with(|here| {
            Restart {
                run: &run,
                bundle,
                ..*here
            }
            .reload(100)
        });
        assert_eq!(said(&result).0, "failed");
        assert_eq!(mac.launchctl().last().unwrap(), &format!("remove {JOB}"));
    }

    #[test]
    fn a_bundle_with_no_daemon_has_nothing_running() {
        assert!(!wait(Duration::ZERO, Duration::ZERO, || false));
        let nowhere = Path::new("/no/such/bundle");
        assert_eq!((started_at(nowhere), turns_running(nowhere)), (0, 0));
        let e = submit("nobody", nowhere).unwrap_err();
        assert!(e.starts_with("no LaunchAgent in"), "{e}");
    }
}
