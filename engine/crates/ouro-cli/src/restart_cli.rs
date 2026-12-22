//! `ouro-v2 restart`: restarts an agent's daemon and senses under launchd, from inside the
//! agent too.
//!
//! The daemon hands the restart to a launchd job of its own ([`launchd`]), which runs this
//! command again with `--replacing`.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::{
    ControlClient, ExecResult, Parsed, TOOL_NAME, failure, flag, live_client_for, next_step,
    read_descriptor,
};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::Daemon;
use ouro_daemon::heart::launchd::{self, Runner};
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the turns running now have to finish before the restart cuts them off.
const TURNS_FINISH: Duration = Duration::from_secs(10 * 60);
/// How long the new daemon has to answer.
const COMES_BACK: Duration = Duration::from_secs(60);
/// Rounds of tries at the senses that will not load.
const SENSE_ROUNDS: u32 = 10;

/// When the daemon answering now started, or 0 with none.
fn answering_since(bundle: &Path) -> u64 {
    live_client_for(bundle).map_or(0, |(desc, _)| desc.started_at_ms)
}

/// The daemon `bundle` last started, whether or not it answers from here.
fn last_started(bundle: &Path) -> u64 {
    read_descriptor(bundle).map_or(0, |desc| desc.started_at_ms)
}

/// Whether a call failed because nothing listens there. A sandbox that keeps this process from
/// the daemon fails it another way, and also hides whether the daemon's process is alive.
fn nobody_there(error: &str) -> bool {
    // 401: the port now belongs to another agent's daemon.
    error.contains("Connection refused") || error.starts_with("HTTP 401")
}

/// How many turns the daemon at `bundle` is running, or `None` when it is up and won't say.
fn turns_running(bundle: &Path) -> Option<usize> {
    let Some(desc) = read_descriptor(bundle) else {
        return Some(0);
    };
    match ControlClient::from_descriptor(&desc).status() {
        Ok(status) => status["active_turns"].as_array().map(Vec::len),
        Err(e) => nobody_there(&e).then_some(0),
    }
}

/// How long a daemon asked to stop has before it is stopped harder.
const STOPS: Duration = Duration::from_secs(20);

/// Stops every daemon of `bundle` that outlived its LaunchAgent's `bootout`: someone ran them by
/// hand, and one would hold the socket the new daemon needs. The one `daemon.json` names is asked
/// first, so it ends well.
fn stop_leftover(run: Runner<'_>, bundle: &Path, limit: Duration, pause: Duration) {
    let desc = read_descriptor(bundle);
    let left = || launchd::daemons(run, bundle, desc.as_ref().map(|desc| desc.pid));
    let found = left();
    let named = |pid: &str| desc.as_ref().filter(|desc| desc.pid.to_string() == pid);
    for (pid, _) in &found {
        let _ = match named(pid) {
            Some(desc) => ControlClient::from_descriptor(desc)
                .with_read_timeout(limit)
                .shutdown()
                .map(drop),
            None => run("kill", &["-TERM", pid]).map(drop),
        };
    }
    for signal in ["-TERM", "-KILL"] {
        if wait(limit, pause, || left().is_empty()) {
            break;
        }
        for (pid, _) in left() {
            let _ = run("kill", &[signal, &pid]);
        }
    }
    wait(limit, pause, || left().is_empty());
    let left = left();
    for daemon in found {
        let did = if left.contains(&daemon) {
            "Could not stop"
        } else {
            "Stopped"
        };
        let (pid, command) = daemon;
        log(
            bundle,
            &format!("{did} daemon {pid}, which launchd did not run: {command}"),
        );
    }
}

/// Adds a line to the bundle's restart log.
fn log(bundle: &Path, text: &str) {
    let now = ouro_arc::format_iso8601_utc(SystemClock.now_ms());
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(launchd::restart_log(bundle));
    let _ = log.and_then(|mut log| writeln!(log, "{now} {}", text.replace('\n', " ")));
}

/// Starts the line of a restart that failed.
const FAILED: &str = "Failed: ";

/// What went wrong with the last restart, unless a daemon that started since answers. It is an
/// error while none answers. With the daemon from before the restart still up it is a warning,
/// since the agent works, on what it was started with.
pub(crate) fn last_failure(bundle: &Path) -> Option<Diagnostic> {
    let log = std::fs::read_to_string(launchd::restart_log(bundle)).ok()?;
    // Its job's own output is in there too, with no time, and the daemons it stopped.
    let (at, when, said) = log.lines().rev().find_map(|line| {
        let (when, said) = line.split_once(' ')?;
        if said.starts_with("Stopped ") || said.starts_with("Could not stop ") {
            return None;
        }
        Some((ouro_arc::parse_iso8601_utc_ms(when).ok()?, when, said))
    })?;
    let said = said.strip_prefix(FAILED)?;
    let severity = match answering_since(bundle) {
        0 => Severity::Error,
        started if started > at => return None,
        _ => Severity::Warning,
    };
    let (problem, fix) = said
        .rsplit_once(" Fix: ")
        .unwrap_or((said, "restart again"));
    Some(Diagnostic::new(
        severity,
        "restart_failed",
        format!("The last restart failed at {when}: {problem}"),
        RepairActor::AgentRunnable,
        fix,
    ))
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
        old: last_started(bundle),
        started: &|| answering_since(bundle),
        turns: &|| turns_running(bundle),
        submit: &|| submit(agent, bundle),
        stop_leftover: &|| stop_leftover(&launchd::system, bundle, STOPS, Duration::from_secs(1)),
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
/// with none running, or one too old to know how, this process does. On an error nothing was
/// stopped.
pub(crate) fn submit(agent: &str, bundle: &Path) -> Result<(), String> {
    let mut unreachable = None;
    if let Some(desc) = read_descriptor(bundle) {
        match ControlClient::from_descriptor(&desc).action("restart", &json!({})) {
            Ok(_) => return Ok(()),
            Err(e) if e.starts_with("HTTP 404") || nobody_there(&e) => {}
            Err(e) if e.starts_with("HTTP ") => {
                return Err(e.trim_start_matches("HTTP 409: ").to_string());
            }
            Err(e) => unreachable = Some(e),
        }
    }
    let (run, agents) = (&launchd::system, launchd::agents_dir());
    let old = last_started(bundle);
    launchd::submit_restart(run, &agents, agent, bundle, old).map_err(|e| {
        match unreachable {
            Some(why) => format!(
                "{e}. The daemon does this when it can be reached, and it could not be: {why}. An agent's own shell reaches it with `\"familyNetwork\": \"loopback\"` under `shell` in agent.json"
            ),
            None => e,
        }
    })
}

struct Restart<'a> {
    run: Runner<'a>,
    /// Starts the launchd job that restarts it.
    submit: &'a dyn Fn() -> Result<(), String>,
    /// When the daemon to replace started, or 0 with none.
    old: u64,
    /// When the daemon answering now started, or 0 with none.
    started: &'a dyn Fn() -> u64,
    /// How many turns it is running, or `None` when it is up and won't say.
    turns: &'a dyn Fn() -> Option<usize>,
    /// Stops a daemon launchd does not run.
    stop_leftover: &'a dyn Fn(),
    agents_dir: &'a Path,
    agent: &'a str,
    bundle: &'a Path,
    pause: Duration,
    comes_back: Duration,
}

/// The next step when nothing was stopped.
fn refused() -> String {
    format!(
        "put that right, then restart again; `{TOOL_NAME} update` replaces a build that won't start"
    )
}

/// The next step when a job was stopped and will not load.
fn load_by_hand() -> String {
    "run that `launchctl` command in a terminal once the cause it gives is gone, then restart again"
        .into()
}

impl Restart<'_> {
    /// What the launchd job does to the daemon that started at `old`: lets its turns finish,
    /// reloads its LaunchAgent and its senses', and removes itself once a daemon answers. launchd
    /// runs the job again until then.
    fn reload(&self, old: u64) -> ExecResult {
        let answers = || (self.started)() > old;
        let out = match self.reload_daemon(old) {
            Ok(target) => {
                let dark = || {
                    let problem = "launchd has loaded the daemon, and it does not answer";
                    let fix = format!(
                        "read its last exit code and the log it writes in `launchctl print {target}`; the restart goes on until it answers"
                    );
                    self.failed(problem.into(), fix)
                };
                if !wait(self.comes_back, self.pause, answers) {
                    self.log(&dark());
                    // It may only be slow, and another reload would cut it off.
                    wait(self.comes_back * 10, self.pause, answers);
                }
                if answers() {
                    self.reload_senses()
                } else {
                    dark()
                }
            }
            Err((problem, fix)) => self.failed(problem, fix),
        };
        // The removal ends this process, so what it prints afterwards is lost.
        self.log(&out);
        if (self.started)() > 0 {
            let job = launchd::restart_job(self.agent, old);
            let _ = (self.run)("launchctl", &["remove", &job]);
        }
        out
    }

    /// Reloads the daemon, unless a new one answers already. Answers with its launchd target.
    fn reload_daemon(&self, old: u64) -> Result<String, (String, String)> {
        if (self.started)() > old {
            return Ok(String::new());
        }
        wait(TURNS_FINISH, self.pause, || (self.turns)() == Some(0));
        // Settings may have changed while it waited, so the last look is now.
        let found = launchd::find(self.run, self.agents_dir, self.agent, self.bundle);
        let (service, _) = found.map_err(|e| (format!("nothing was stopped: {e}"), refused()))?;
        let gone = service.unload(self.run, self.pause);
        // With the job still loaded, launchd may run a daemon of its own, and starts it again.
        if gone {
            (self.stop_leftover)();
        }
        match service.load(self.run, self.pause, gone) {
            Ok(()) => Ok(service.target()),
            Err(e) if gone => Err((e, load_by_hand())),
            Err(e) => Err((
                format!(
                    "launchd did not let go of the daemon's LaunchAgent, so it still runs the old plist: {e}"
                ),
                refused(),
            )),
        }
    }

    /// Reloads each sense, going back to those that will not load.
    fn reload_senses(&self) -> ExecResult {
        let mut left = launchd::senses(self.run, self.agents_dir, self.bundle);
        let mut off = Vec::new();
        for _ in 0..SENSE_ROUNDS {
            off.clear();
            left.retain(|(id, service)| {
                let tried = service.reload(self.run, self.pause);
                let failed = tried.is_err();
                off.extend(
                    tried
                        .err()
                        .map(|e| format!("sense-{id} did not reload: {e}")),
                );
                failed
            });
            if left.is_empty() {
                break;
            }
        }
        if !off.is_empty() {
            return self.failed(off.join("; "), load_by_hand());
        }
        let summary = format!("Restarted the daemon and senses of `{}`.", self.agent);
        self.outcome(OutcomeState::Done, summary)
    }

    fn log(&self, out: &ExecResult) {
        let ExecResult::Outcome { text, outcome } = out else {
            return;
        };
        let failed = outcome.error.as_ref().map_or("", |_| FAILED);
        log(self.bundle, &format!("{failed}{text}"));
    }

    /// Hands the restart to launchd. A running turn may be the caller's own, so with one the
    /// answer comes at once and the restart waits; otherwise this waits for the new daemon.
    fn ask(&self) -> ExecResult {
        let (old, turns) = (self.old, (self.turns)());
        if let Err(problem) = (self.submit)() {
            return self.failed(format!("nothing was stopped: {problem}"), refused());
        }
        let agent = self.agent;
        if turns != Some(0) {
            let (them, they) = match turns {
                None => (
                    "any turn it is running finishes".to_string(),
                    "that turn is",
                ),
                Some(1) => ("its running turn finishes".to_string(), "that turn is"),
                Some(n) => (format!("its {n} running turns finish"), "one of them is"),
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

    fn failed(&self, problem: String, fix: String) -> ExecResult {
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
            checked: state != OutcomeState::Queued,
            holds: (state != OutcomeState::Queued).then_some(state == OutcomeState::Done),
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

// Unix only: the paths and programs here are a Mac's.
#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const BUNDLE: &str = "/b/slugger.ouro";
    const JOB: &str = "bot.ouro.v2.slugger.restart.100";

    /// A Mac whose launchd has slugger's LaunchAgent, and every command it was given.
    struct Mac {
        calls: RefCell<Vec<String>>,
        /// Commands that fail, by prefix, and how many more times.
        fails: RefCell<Vec<(String, u32)>>,
        started: Cell<u64>,
        turns: Cell<Option<usize>>,
        /// Set when the job submitted here brings a new daemon up.
        works: bool,
    }

    impl Mac {
        fn new(works: bool) -> Self {
            Self {
                calls: RefCell::default(),
                fails: RefCell::default(),
                started: Cell::new(100),
                turns: Cell::new(Some(0)),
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
                _ => String::new(),
            })
        }

        fn with<T>(&self, act: impl FnOnce(&Restart<'_>) -> T) -> T {
            act(&Restart {
                run: &|program, args| self.run(program, args),
                old: 100,
                started: &|| self.started.get(),
                turns: &|| {
                    let turns = self.turns.get();
                    self.turns.set(turns.map(|n| n.saturating_sub(1)));
                    turns
                },
                submit: &|| {
                    self.run("submit", &[])?;
                    self.started.set(if self.works { 200 } else { 100 });
                    Ok(())
                },
                stop_leftover: &|| self.calls.borrow_mut().push("launchctl (leftover)".into()),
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
        mac.turns.set(Some(2));
        let (state, text) = said(&mac.with(|here| here.ask()));
        assert_eq!(state, "queued");
        assert!(
            text.contains("its 2 running turns finish, or in 10 minutes"),
            "{text}"
        );
        mac.turns.set(Some(1));
        let (_, text) = said(&mac.with(|here| here.ask()));
        assert!(text.contains("If that turn is yours, end it now"), "{text}");
        mac.turns.set(None);
        let result = mac.with(|here| here.ask());
        let (state, text) = said(&result);
        assert_eq!(
            state, "queued",
            "a daemon that won't say may be running the caller"
        );
        assert!(text.contains("any turn it is running finishes"), "{text}");
        let ExecResult::Outcome { outcome, .. } = result else {
            return;
        };
        assert!(!outcome.postcondition.checked);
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

    fn problem(result: &ExecResult) -> String {
        let ExecResult::Outcome { outcome, .. } = result else {
            panic!("restart answers an outcome")
        };
        let error = outcome.error.as_ref().unwrap();
        format!("{} Fix: {}", error.problem, error.fix.as_ref().unwrap())
    }

    #[test]
    fn the_job_waits_for_turns_reloads_the_plist_and_removes_itself() {
        let mac = Mac::new(false).failing("launchctl bootstrap", 1);
        mac.turns.set(Some(3));
        let loaded = Cell::new(true);
        let run = |program: &str, args: &[&str]| {
            let answer = mac.run(program, args)?;
            match args[0] {
                "bootout" => {
                    assert_eq!(
                        mac.turns.get(),
                        Some(0),
                        "it waits before it stops anything"
                    );
                    loaded.set(false);
                }
                "bootstrap" => {
                    loaded.set(true);
                    mac.started.set(200);
                }
                "print" if !loaded.get() => return Err("gone".into()),
                _ => {}
            }
            Ok(answer)
        };
        let result = mac.with(|here| Restart { run: &run, ..*here }.reload(100));
        assert_eq!(said(&result).0, "done");
        let target = "gui/501/bot.ouro.v2.slugger";
        let load = "bootstrap gui/501 /agents/bot.ouro.v2.slugger.plist";
        assert_eq!(
            mac.launchctl(),
            [
                format!("print {target}"),
                "print gui/501".to_string(),
                "print-disabled gui/501".to_string(),
                format!("bootout {target}"),
                format!("print {target}"),
                "(leftover)".to_string(),
                load.to_string(),
                format!("print {target}"),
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

        let mac = Mac::new(false).failing("launchctl print gui/501/", u32::MAX);
        let mac = mac.failing("launchctl bootstrap", launchd::TRIES);
        mac.started.set(0);
        let why = problem(&mac.with(|here| here.reload(100)));
        assert!(why.contains("launchctl bootstrap gui/501"), "{why}");
        assert!(!removed(&mac), "launchd runs it again");
    }

    #[test]
    fn a_daemon_that_loads_and_never_answers_keeps_the_job_and_turns_doctor_red() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        let bundle = dir.path();
        assert!(last_failure(bundle).is_none(), "nothing was restarted yet");
        let mac = Mac::new(false);
        mac.started.set(0);
        let gone = Cell::new(false);
        let run = |program: &str, args: &[&str]| {
            let answer = mac.run(program, args)?;
            match args[0] {
                "-convert" => {
                    let args = ["/x/ouro-v2", "up", "--bundle", &bundle.to_string_lossy()];
                    return Ok(json!({"ProgramArguments": args}).to_string());
                }
                "bootout" => gone.set(true),
                "print" if gone.get() => return Err("gone".into()),
                _ => {}
            }
            Ok(answer)
        };
        let reload = || {
            mac.with(|here| {
                Restart {
                    run: &run,
                    bundle,
                    ..*here
                }
                .reload(100)
            })
        };
        let why = problem(&reload());
        assert!(why.contains("does not answer"), "{why}");
        assert!(
            why.contains("`launchctl print gui/501/bot.ouro.v2.slugger`"),
            "{why}"
        );
        assert!(!mac.launchctl().contains(&format!("remove {JOB}")));

        let found = json!(last_failure(bundle).unwrap());
        assert_eq!(found["code"], "restart_failed");
        assert!(
            found["message"]
                .as_str()
                .unwrap()
                .contains("does not answer")
        );
        assert!(
            found["repair"]
                .as_str()
                .unwrap()
                .starts_with("read its last exit code")
        );

        gone.set(false);
        mac.started.set(200);
        assert_eq!(said(&reload()).0, "done");
        assert!(mac.launchctl().contains(&format!("remove {JOB}")));
        assert!(last_failure(bundle).is_none(), "it came back");
    }

    #[test]
    fn a_failed_restart_is_over_once_a_later_daemon_answers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        log(dir.path(), &format!("{FAILED}it broke"));
        // What the job itself printed has no time in front.
        let path = launchd::restart_log(dir.path());
        let logged = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{logged}ouro-v2: restart: it broke\n")).unwrap();
        log(
            dir.path(),
            "Stopped daemon 9, which launchd did not run: ouro-v2 up",
        );
        let found = json!(last_failure(dir.path()).unwrap());
        assert_eq!(found["severity"], "error", "no daemon answers");
        assert_eq!(found["repair"], "restart again");

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let mut desc = read_descriptor(described("127.0.0.1:1").path()).unwrap();
        desc.addr = server.server_addr().to_string();
        ouro_daemon::write_descriptor(dir.path(), &desc).unwrap();
        let daemon = std::thread::spawn(move || {
            for request in server.incoming_requests().take(2) {
                request
                    .respond(tiny_http::Response::from_string("{\"ok\":true}"))
                    .unwrap();
            }
        });
        let found = json!(last_failure(dir.path()).unwrap());
        assert_eq!(found["severity"], "warning", "the old daemon still works");
        desc.started_at_ms = u64::MAX;
        ouro_daemon::write_descriptor(dir.path(), &desc).unwrap();
        assert!(last_failure(dir.path()).is_none());
        daemon.join().unwrap();
    }

    #[test]
    fn a_job_launchd_will_not_let_go_of_is_left_running_and_said_to_be_on_the_old_plist() {
        let mac = Mac::new(false).failing("launchctl bootstrap", u32::MAX);
        let why = problem(&mac.with(|here| here.reload(100)));
        assert!(why.contains("still runs the old plist"), "{why}");
        assert!(!mac.launchctl().contains(&"(leftover)".to_string()));
    }

    /// Reloads two senses beside a daemon that is already new, with `fails` tries at
    /// sense-mail's plist failing.
    fn reload_senses(fails: u32) -> (ExecResult, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        for label in ["sense-mail", "sense-voice"] {
            let socket = format!("{BUNDLE}/state/sense.sock");
            let args = [format!("/x/{label}"), "--sense-socket".into(), socket];
            let text = json!({"Label": label, "ProgramArguments": args}).to_string();
            std::fs::write(dir.path().join(format!("{label}.plist")), text).unwrap();
        }
        let agents_dir = dir.path();
        let mail = agents_dir.join("sense-mail.plist");
        let load = format!("launchctl bootstrap gui/501 {}", mail.display());
        let mac = Mac::new(false).failing(&load, fails);
        mac.started.set(200);
        let run = |program: &str, args: &[&str]| match program {
            "plutil" => std::fs::read_to_string(args[4]).map_err(|e| e.to_string()),
            _ => mac.run(program, args),
        };
        let result = mac.with(|here| {
            Restart {
                run: &run,
                agents_dir,
                ..*here
            }
            .reload(100)
        });
        (result, mac.launchctl())
    }

    #[test]
    fn senses_reload_even_when_the_daemon_is_already_new() {
        let (result, calls) = reload_senses(launchd::TRIES);
        assert_eq!(
            said(&result).0,
            "done",
            "it goes back to a sense that failed"
        );
        for label in ["sense-mail", "sense-voice"] {
            let bootout = format!("bootout gui/501/{label}");
            assert!(calls.contains(&bootout), "{calls:?}");
        }
        assert!(!calls.iter().any(|c| c.contains("bootout gui/501/bot.ouro")));
    }

    #[test]
    fn a_sense_left_off_is_named_with_the_command_that_loads_it() {
        let (result, calls) = reload_senses(u32::MAX);
        let why = problem(&result);
        assert!(why.starts_with("sense-mail did not reload: "), "{why}");
        assert!(why.contains("sense-mail.plist"), "{why}");
        assert!(!why.contains("sense-voice"), "{why}");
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
    fn a_daemon_that_would_not_start_again_is_not_stopped() {
        let mac = Mac::new(false).failing("/x/ouro-v2 up", 1);
        let why = problem(&mac.with(|here| here.reload(100)));
        assert!(why.starts_with("nothing was stopped: "), "{why}");
        assert!(why.contains("ouro-v2 update"), "{why}");
        assert!(!mac.launchctl().iter().any(|c| c.starts_with("bootout")));
    }

    #[test]
    fn a_bundle_with_no_daemon_has_nothing_running() {
        assert!(!wait(Duration::ZERO, Duration::ZERO, || false));
        let nowhere = Path::new("/no/such/bundle");
        assert_eq!((answering_since(nowhere), last_started(nowhere)), (0, 0));
        assert_eq!(turns_running(nowhere), Some(0));
        let e = submit("nobody", nowhere).unwrap_err();
        assert!(e.starts_with("no LaunchAgent in"), "{e}");
        assert!(!e.contains("familyNetwork"), "{e}");
    }

    /// A bundle whose daemon was last at `addr`.
    fn described(addr: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let desc = ouro_daemon::DaemonDescriptor {
            pid: std::process::id(),
            addr: addr.into(),
            token: "t".into(),
            agent: "nobody".into(),
            started_at_ms: 7,
            sense_socket: None,
        };
        ouro_daemon::write_descriptor(dir.path(), &desc).unwrap();
        dir
    }

    #[test]
    fn daemons_run_by_hand_are_asked_to_stop_and_then_made_to() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = described(&server.server_addr().to_string());
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        let asked = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            assert_eq!(request.url(), "/v1/actions/shutdown");
            request.respond(tiny_http::Response::empty(200)).unwrap();
        });
        // The one `daemon.json` names hangs, 9 goes when told and nothing stops 10.
        let me = std::process::id().to_string();
        let (up, killed) = (
            RefCell::new(vec![me.clone(), "9".into(), "10".into()]),
            RefCell::new(Vec::new()),
        );
        let bundle = dir.path().display().to_string();
        let run = |program: &str, args: &[&str]| {
            if program == "kill" {
                killed.borrow_mut().push(args.join(" "));
                if args[1] == "9" || (args[0] == "-KILL" && args[1] != "10") {
                    up.borrow_mut().retain(|pid| pid != args[1]);
                }
                return Ok(String::new());
            }
            Ok(match args.last() {
                Some(&"command=") => format!("/x/ouro-v2 up --bundle {bundle}\n"),
                _ => up
                    .borrow()
                    .iter()
                    .map(|pid| format!("{pid} /x/ouro-v2\n"))
                    .collect(),
            })
        };
        let limit = Duration::from_millis(200);
        stop_leftover(&run, dir.path(), limit, Duration::from_millis(5));
        asked.join().unwrap();
        let expected = [
            "-TERM 9".to_string(),
            "-TERM 10".into(),
            format!("-TERM {me}"),
            "-TERM 10".into(),
            format!("-KILL {me}"),
            "-KILL 10".into(),
        ];
        assert_eq!(*killed.borrow(), expected, "`daemon.json`'s is asked first");
        let log = std::fs::read_to_string(launchd::restart_log(dir.path())).unwrap();
        for line in [
            format!("Stopped daemon {me}, "),
            "Stopped daemon 9, ".into(),
            "Could not stop daemon 10, ".into(),
        ] {
            assert!(log.contains(&line), "{log}");
        }
    }

    #[test]
    fn a_daemon_that_cannot_be_reached_is_still_running_and_the_error_says_how_to_reach_it() {
        // Port 99999 can't be called at all, as when a sandbox forbids it; port 1 refuses.
        assert_eq!(turns_running(described("127.0.0.1:1").path()), Some(0));
        let dir = described("127.0.0.1:99999");
        assert_eq!(
            (answering_since(dir.path()), last_started(dir.path())),
            (0, 7)
        );
        assert_eq!(turns_running(dir.path()), None);
        let e = submit("nobody", dir.path()).unwrap_err();
        assert!(e.contains("\"familyNetwork\": \"loopback\""), "{e}");
    }

    #[test]
    fn the_running_daemon_is_asked_first_and_one_too_old_to_know_how_is_passed_over() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let dir = described(&server.server_addr().to_string());
        let answers = std::thread::spawn(move || {
            for code in [200, 409, 404, 401] {
                let request = server.recv().unwrap();
                assert_eq!(request.url(), "/v1/actions/restart");
                let body = json!({"error": {"code": "x", "message": "it said no"}}).to_string();
                let reply = tiny_http::Response::from_string(body).with_status_code(code);
                request.respond(reply).unwrap();
            }
        });
        assert_eq!(submit("nobody", dir.path()), Ok(()));
        let e = submit("nobody", dir.path()).unwrap_err();
        assert!(e.contains("it said no") && !e.contains("HTTP"), "{e}");
        for _ in [404, 401] {
            let e = submit("nobody", dir.path()).unwrap_err();
            assert!(e.starts_with("no LaunchAgent in"), "{e}");
        }
        answers.join().unwrap();
    }
}
