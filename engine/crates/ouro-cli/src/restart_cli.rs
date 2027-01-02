//! `ouro-v2 restart`: restarts an agent's daemon and senses, from inside the agent too. A sense whose
//! code and settings are as they were goes on running, so its calls and connections stay open.
//!
//! The daemon hands the restart to a launchd job of its own ([`launchd`]), which runs this
//! command again with `--replacing`. For one run by hand, [`apart`] does the same.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState, Postcondition};
use crate::backup_cli::reply;
use crate::{
    ControlClient, ExecResult, Parsed, TOOL_NAME, contact_descriptor, failure, flag,
    live_client_for, next_step, read_descriptor,
};
use ouro_core::ouro_cli::{agent_word, path_word, shell_word};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::Daemon;
use ouro_daemon::control_api::Startup;
use ouro_daemon::heart::launchd::{self, Runner, Service};
use ouro_mind::{Diagnostic, LaneName, RepairActor, Severity};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How long the new daemon has to answer.
pub(crate) const COMES_BACK: Duration = Duration::from_secs(60);
/// The sense that holds phone calls.
const VOICE: &str = "voice";
/// Rounds of tries at the senses that will not load.
const SENSE_ROUNDS: u32 = 10;
// 3 daemons: ourostack/ouroboros#5962, 2026-12-31, so that one that keeps crashing doesn't hold the
// senses on their old code; guess.
const DAEMONS_WAITED_FOR: u32 = 3;

/// The longest a restart or an update waits for a phone call to end.
// 4 h: Twilio's own limit for a call, https://www.twilio.com/docs/voice/twiml/dial#timelimit, read
// 2027-01-01.
pub(crate) const LONGEST_CALL: Duration = Duration::from_secs(4 * 60 * 60);

/// When the daemon answering now started, or 0 with none.
pub(crate) fn answering_since(bundle: &Path) -> u64 {
    live_client_for(bundle).map_or(0, |(desc, _)| desc.started_at_ms)
}

/// The daemon `bundle` last started, whether or not it answers from here.
fn last_started(bundle: &Path) -> u64 {
    read_descriptor(bundle).map_or(0, |desc| desc.started_at_ms)
}

/// Whether a call failed because nothing listens there. A sandbox that keeps this process from
/// the daemon fails it another way, and also hides whether the daemon's process is alive.
pub(crate) fn nobody_there(error: &str) -> bool {
    // 401: the port now belongs to another agent's daemon.
    error.contains("Connection refused")
        // Windows words it "No connection could be made because the target machine actively
        // refused it. (os error 10061)".
        || error.contains("(os error 10061)")
        || error.starts_with("HTTP 401")
}

/// How many turns the daemon at `bundle` is running, or `None` when it is up and won't say.
pub(crate) fn turns_running(bundle: &Path) -> Option<usize> {
    let Some(desc) = contact_descriptor(bundle) else {
        return Some(0);
    };
    match ControlClient::from_descriptor(&desc).status() {
        Ok(status) => status["active_turns"].as_array().map(Vec::len),
        Err(e) => nobody_there(&e).then_some(0),
    }
}

/// How long a daemon asked to stop has before it is stopped harder.
pub(crate) const STOPS: Duration = Duration::from_secs(20);

/// How long the turns of a daemon that is about to be stopped have to finish the step they are in.
// 20 s: hot swap 2026-12-31, most answers and short commands end within it, and a chat waits no
// longer for its next word than for a slow answer; a guess, and `restart.log` says what it saved.
const STEPS_END: Duration = Duration::from_secs(20);

/// Has the daemon of `bundle` finish the steps its turns are in, so that stopping it cuts off no
/// more than it has to. A daemon from before this says it doesn't know how, and is stopped as it
/// always was.
fn let_go(bundle: &Path) {
    let Some(desc) = read_descriptor(bundle) else {
        return;
    };
    let said = match ControlClient::from_descriptor(&desc).let_go(STEPS_END) {
        Ok(answer) => steps_ended(&answer),
        Err(why) => Some(format!(
            "Any turn still running is cut off, since the daemon could not let it finish a step: {why}"
        )),
    };
    if let Some(said) = said {
        log(bundle, &said);
    }
}

/// The line `restart.log` gets on what [`let_go`] was good for; none when no turn ran.
fn steps_ended(answer: &serde_json::Value) -> Option<String> {
    let still = answer["still"].as_u64()?;
    let ran = answer["ran"].as_u64()?.max(still);
    let seconds = answer["waited_ms"].as_u64()?.div_ceil(1000);
    (ran > 0).then(|| {
        format!(
            "Of {ran} running turns, {} left in time to go on where they were, and {still} were still in a step after {seconds} s and are cut off.",
            ran - still
        )
    })
}

/// Stops every daemon of `bundle` that outlived its LaunchAgent's `bootout`: someone ran them by
/// hand, and one would hold the socket the new daemon needs. The one `daemon.json` names is asked
/// first, so it ends well.
pub(crate) fn stop_leftover(run: Runner<'_>, bundle: &Path, limit: Duration, pause: Duration) {
    let desc = contact_descriptor(bundle);
    let left = || launchd::daemons(run, bundle, desc.as_ref().map(|desc| desc.pid));
    let found = left();
    if found.is_empty() {
        return;
    }
    let named = |pid: &str| desc.as_ref().filter(|desc| desc.pid.to_string() == pid);
    for (pid, _) in &found {
        let _ = match named(pid) {
            Some(desc) => ControlClient::from_descriptor(desc)
                .with_read_timeout(limit)
                .shutdown_for_another()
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

/// The failure of a restart whose daemon is back and none of its senses.
const NONE_BACK: &str = "senses_not_back";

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
pub(crate) fn wait(limit: Duration, pause: Duration, mut done: impl FnMut() -> bool) -> bool {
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
    if let Some(id) = flag(p, "sense") {
        let selected = crate::shortest_name(bundle);
        let check = format!("{TOOL_NAME} doctor {selected} --sense {}", shell_word(id));
        return one_sense(agent, id, check, restart_sense(bundle, id));
    }
    let here = Restart {
        run: &launchd::system,
        old: last_started(bundle),
        started: &|| answering_since(bundle),
        turns: &|| turns_running(bundle),
        submit: &|| submit(agent, bundle, false),
        prepare: &|| crate::prepare_desk(daemon, COMES_BACK),
        let_go: &|| let_go(bundle),
        stop_leftover: &|| stop_leftover(&launchd::system, bundle, STOPS, Duration::from_secs(1)),
        up: &|more| up(bundle, more),
        apart: &|| apart(bundle),
        senses: &|| {
            let live = crate::live_status_for(bundle).status;
            live.map(|status| status["senses"].clone())
        },
        agents_dir: &launchd::agents_dir(),
        agent,
        bundle,
        pause: Duration::from_secs(1),
        comes_back: COMES_BACK,
    };
    match flag(p, "replacing").and_then(|n| n.parse().ok()) {
        Some(old) => here.replace(old),
        None => here.ask(),
    }
}

/// Restarts one sense's launchd job. The running daemon does it, since a sandboxed caller can't;
/// with none running, or one too old to know how, this process does.
fn restart_sense(bundle: &Path, id: &str) -> Result<(), String> {
    if let Some(desc) = contact_descriptor(bundle) {
        match ControlClient::from_descriptor(&desc).ask_sense(id, "restart") {
            Ok(answer) if answer["ok"] == true => return Ok(()),
            Ok(answer) => return Err(answer["error"].as_str().unwrap_or("it failed").into()),
            Err(e) if e.starts_with("HTTP 404") || nobody_there(&e) => {}
            Err(e) => return Err(e),
        }
    }
    launchd::restart_sense(bundle, id).map(drop)
}

fn one_sense(agent: &str, id: &str, check: String, result: Result<(), String>) -> ExecResult {
    if let Err(why) = result {
        return reply(
            failure("restart", "restart_failed", why, format!("run `{check}`")),
            String::new(),
        );
    }
    let summary = format!(
        "Restarting sense-{id} for `{agent}`; the daemon and the other senses keep running."
    );
    let mut out = OutcomeBuilder::done("restart", &summary);
    out.target = Some(AxRef {
        kind: "sense".into(),
        id: id.into(),
        name: Some(agent.into()),
    });
    out.state = OutcomeState::Queued;
    out.postcondition = Postcondition {
        checked: false,
        holds: None,
        how: "its launchd job is being restarted; whether it reconnected has not been checked"
            .into(),
    };
    out.next = vec![next_step(&check, "see that the sense reconnected")];
    reply(out, format!("{summary} `{check}` says whether it is back."))
}

/// Starts a restart of `agent`'s daemon and senses and returns once launchd has it, without
/// waiting for the new daemon. The running daemon submits it, since a sandboxed caller can't;
/// with none running, or one too old to know how, this process does. On an error nothing was
/// stopped. One `for_update` never counts against the turns it cuts off.
pub(crate) fn submit(agent: &str, bundle: &Path, for_update: bool) -> Result<(), String> {
    submit_with(
        bundle,
        |desc| {
            ControlClient::from_descriptor(desc)
                .action("restart", &json!({"update": for_update}))
                .map(drop)
        },
        |old| launchd::submit_restart(&launchd::system, &launchd::agents_dir(), agent, bundle, old),
    )
}

fn submit_with(
    bundle: &Path,
    ask: impl FnOnce(&ouro_daemon::DaemonDescriptor) -> Result<(), String>,
    local: impl FnOnce(u64) -> Result<(), String>,
) -> Result<(), String> {
    let mut unreachable = None;
    let old = if let Some(desc) = contact_descriptor(bundle) {
        match ask(&desc) {
            Ok(()) => return Ok(()),
            Err(e) if e.starts_with("HTTP 404") || nobody_there(&e) => {}
            Err(e) if e.starts_with("HTTP ") => {
                return Err(e.trim_start_matches("HTTP 409: ").to_string());
            }
            // A lost answer may follow a successful submission. A definite
            // refusal above still needs the job, which reloads the senses too.
            Err(_) if last_started(bundle) > desc.started_at_ms => return Ok(()),
            Err(e) => unreachable = Some(e),
        }
        // Use the same launchd job key even if the descriptor has gone.
        desc.started_at_ms
    } else {
        0
    };
    local(old).map_err(|e| {
        match unreachable {
            Some(why) => format!(
                "{e}. The daemon does this when it can be reached, and it could not be: {why}. A shell below Family trust has no network: run this from the owner's chat or terminal"
            ),
            None => e,
        }
    })
}

/// What a sense writes itself, by the flag that names it: a change there is no change of settings.
const ITS_OWN_FILES: &[&str] = &[
    "--state-file",
    "--offset-file",
    "--sent-file",
    "--conversations-file",
];

/// When the file at `path` last changed. One moved into its place can carry an old time of writing.
fn changed(path: &Path) -> Option<SystemTime> {
    let about = path.metadata().ok()?;
    let written = about.modified().ok()?;
    #[cfg(unix)]
    let written = {
        use std::os::unix::fs::MetadataExt;
        let placed = Duration::from_secs(u64::try_from(about.ctime()).ok()?);
        written.max(SystemTime::UNIX_EPOCH + placed)
    };
    Some(written)
}

/// Which source sense `id` is installed from, when neither its launchd job nor a file its command
/// names has changed since its process started; `None` when one has, or that can't be told. It doesn't
/// see a secret changed in the keychain by hand, a peers file that was deleted, or
/// anything but the command edited in a job before its process last started: `restart --sense` is for those.
fn unchanged(run: Runner<'_>, bundle: &Path, id: &str, service: &Service) -> Option<String> {
    let command = service.command(run)?;
    let (loaded, age) = service.running(run)?;
    if loaded != command {
        return None;
    }
    let started = SystemTime::now().checked_sub(age)?;
    let flags = std::iter::once("").chain(command.iter().map(String::as_str));
    let settings = (flags.zip(&command).skip(1))
        .filter(|(flag, _)| !ITS_OWN_FILES.contains(flag))
        .map(|(flag, value)| (flag, Path::new(value)))
        // A named file that has gone stops this below. A socket or a folder is no setting.
        .filter(|(flag, path)| path.is_file() || flag.ends_with("-file"))
        .map(|(_, path)| path)
        .chain([service.plist.as_path()]);
    // sense-a2a finds these two by itself: its peers and relay, and the identity it signs as.
    let found: Vec<PathBuf> = ["state/senses/a2a/peers.json", "a2a/public-identity.json"]
        .map(|file| bundle.join(file))
        .into_iter()
        .filter(|path| id == "a2a" && path.exists())
        .collect();
    for path in settings.chain(found.iter().map(PathBuf::as_path)) {
        // `ps` tells a process's age in whole seconds.
        if changed(path)? > started + Duration::from_secs(2) {
            return None;
        }
    }
    ouro_daemon::installation::sense_code(Path::new(command.first()?), &format!("sense-{id}"))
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
    /// Fetches what the new daemon needs, within a limit.
    prepare: &'a dyn Fn(),
    /// Lets the old daemon's turns finish the step they are in, within a limit.
    let_go: &'a dyn Fn(),
    /// Stops a daemon launchd does not run.
    stop_leftover: &'a dyn Fn(),
    /// Runs a plain `up` with these flags too, which starts the daemon or, with `--check`, says
    /// whether this build runs and can load the agent.
    up: &'a dyn Fn(&[&str]) -> Result<(), String>,
    /// Has [`apart`] do it.
    apart: &'a dyn Fn() -> Result<(), String>,
    /// What the daemon answering now says of its senses.
    senses: &'a dyn Fn() -> Option<Value>,
    agents_dir: &'a Path,
    agent: &'a str,
    bundle: &'a Path,
    pause: Duration,
    comes_back: Duration,
}

/// Runs [`Restart::replace`] in a process that outlives the daemon.
fn apart(bundle: &Path) -> Result<(), String> {
    let (old, bundle) = (last_started(bundle).to_string(), bundle.to_string_lossy());
    let args = ["restart", "--bundle", &bundle, "--replacing", &old];
    let program = std::env::current_exe();
    let started = program
        .and_then(|program| crate::spawn_detached_daemon(&program, &args.map(String::from), None));
    started
        .map(drop)
        .map_err(|e| format!("the restart could not start: {e}"))
}

/// Stops the daemon someone started without launchd, and starts it again. While it is `busy` with
/// a turn, which may be the caller's, a process apart from it does that after this returns.
pub(crate) fn start_again(bundle: &Path, busy: bool) -> Result<(), String> {
    if busy {
        return apart(bundle);
    }
    stop_leftover(&launchd::system, bundle, STOPS, Duration::from_millis(500));
    up(bundle, &[])
}

/// `ouro-v2 restart` for `bundle`, whoever runs its daemon, and waits until the new one answers.
/// Says what it did.
pub(crate) fn restart_and_wait(bundle: &Path) -> Result<String, String> {
    let old = last_started(bundle);
    let program = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    let args = ["restart", "--bundle", &bundle.to_string_lossy()];
    let told = launchd::system(&program.to_string_lossy(), &args);
    if let Err(problem) = &told
        && !may_still_come(problem, Startup::in_progress(bundle))
    {
        return told;
    }
    // With a turn running, `restart` answers before it has stopped the old one, or got its Desk.
    // Without one it gives up after `COMES_BACK`, and a daemon that is only slow still comes.
    let longest = COMES_BACK + STEPS_END + STOPS + COMES_BACK;
    if wait(longest, Duration::from_millis(500), || {
        answering_since(bundle) > old
    }) {
        Ok("restarted the daemon".into())
    } else {
        told.and(Err(
            "the daemon was told to restart and no new one answers yet".into(),
        ))
    }
}

/// Whether a new daemon can still come after `restart` failed with `problem`: not when it stopped
/// nothing or couldn't, nor when the new one ended instead of `starting`.
fn may_still_come(problem: &str, starting: bool) -> bool {
    let over = [
        "nothing was stopped",
        "did not start",
        "from before still runs",
    ];
    starting || !over.iter().any(|end| problem.contains(end))
}

/// Whether any of `here`, the senses with a job on this computer, is connected, by the daemon's
/// `senses`. True too when the agent has none of them on, so there is nothing to wait for.
pub(crate) fn any_back(here: &[String], senses: &Value) -> bool {
    let all = senses["senses"].as_array().into_iter().flatten();
    let mut on = all
        .filter(|s| s["enabled"] == true && here.iter().any(|id| s["id"] == id.as_str()))
        .peekable();
    on.peek().is_none() || on.any(|s| s["connected"] == true)
}

/// Runs this program's `up` for `bundle`, with the flags in `more` too.
fn up(bundle: &Path, more: &[&str]) -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| format!("can't find this program: {e}"))?;
    let (program, bundle) = (program.to_string_lossy(), bundle.to_string_lossy());
    let mut args = vec!["up", "--bundle", &*bundle];
    args.extend(more);
    launchd::system(&program, &args).map(drop)
}

/// Whether `command` is what a plain `up` starts in the background: started again the same way,
/// nothing its starter chose is lost.
pub(crate) fn plain_up(command: &str) -> bool {
    let Some((_, rest)) = command.split_once(" up --foreground --bundle ") else {
        return false;
    };
    let lane = LaneName::Outward.as_str();
    rest.strip_suffix(lane)
        .and_then(|rest| rest.strip_suffix(" --lane "))
        .is_some_and(|path| !path.contains(" --"))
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
    /// Replaces the daemon that started at `old`, whoever runs it.
    fn replace(&self, old: u64) -> ExecResult {
        if launchd::runs_daemon(self.run, self.agents_dir, self.agent, self.bundle).unwrap_or(true)
        {
            return self.reload(old);
        }
        let out = self.start_over(old);
        self.log(&out);
        out
    }

    /// What the launchd job does to the daemon that started at `old`: reloads its LaunchAgent and
    /// its senses', and removes itself once a daemon answers. launchd runs the job again until
    /// then. The new daemon goes on with the turns this cuts off.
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
        let found = launchd::find(self.run, self.agents_dir, self.agent, self.bundle);
        let (service, _) = found.map_err(|e| (format!("nothing was stopped: {e}"), refused()))?;
        // This is the new build, so the Desk it pins may not be here yet. The old daemon serves
        // while it downloads; with none answering, nobody should wait for that.
        if (self.started)() > 0 {
            (self.prepare)();
            let before = (self.started)();
            (self.let_go)();
            // It ended by itself, as when this process was held up for long, and launchd has
            // started the next one: stopping that would cut off the turns it goes on with.
            if (self.started)() > before.max(old) {
                return Ok(service.target());
            }
        }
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

    /// Waits for the new daemon to hear from each of `may`, which come with the code their file has.
    /// Each says what it runs in its first heartbeat, 15 seconds after it connects. Answers those
    /// that go on running. The rest are reloaded as soon as that is clear, and `off` says which
    /// didn't load.
    fn keep(&self, mut may: Vec<(String, Service, String)>, off: &mut Vec<String>) -> Vec<String> {
        let mut kept = Vec::new();
        for _ in 0..DAEMONS_WAITED_FOR {
            let daemon = (self.started)();
            let mut look = || {
                if may.is_empty() {
                    return true;
                }
                let Some(now) = (self.senses)() else {
                    return false;
                };
                let mut left = Vec::new();
                for (id, service, code) in std::mem::take(&mut may) {
                    let all = now["senses"].as_array().into_iter().flatten();
                    let mut here = all.filter(|s| s["id"] == id.as_str() && s["connected"] == true);
                    let health = here.next().map(|s| &s["health"]).filter(|h| h.is_object());
                    let Some(health) = health else {
                        may.push((id, service, code));
                        continue;
                    };
                    let well = health["status"] == "ready" || health["status"] == "running";
                    if well && health["code"] == code.as_str() {
                        kept.push(id);
                    } else {
                        left.push((id, service));
                    }
                }
                off.extend(self.reload_each(left));
                may.is_empty()
            };
            // A slow reload can use the time up, so the others get one more look.
            if !wait(self.comes_back, self.pause, &mut look) {
                look();
            }
            // Another restart meanwhile gives them another daemon to come back to.
            if may.is_empty() || (self.started)() == daemon {
                break;
            }
        }
        off.extend(self.reload_each(may.into_iter().map(|(id, job, _)| (id, job)).collect()));
        kept
    }

    /// Reloads `left`, going back to those that will not load, and says why any is still off.
    fn reload_each(&self, mut left: Vec<(String, Service)>) -> Vec<String> {
        let mut off = Vec::new();
        for _ in 0..SENSE_ROUNDS {
            off.clear();
            left.retain(|(id, service)| {
                if id == VOICE {
                    self.call_ends();
                }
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
        off
    }

    /// Waits until the voice sense says no phone call is on. A call outlives the daemon and not its
    /// sense, and one can have begun since the restart was asked for. A sense that says nothing for
    /// as long as a daemon has to come back is taken to be on none.
    fn call_ends(&self) {
        let began = Instant::now();
        let mut heard = began;
        while heard.elapsed() < self.comes_back && began.elapsed() < LONGEST_CALL {
            let now = (self.senses)().unwrap_or_default();
            let mut all = now["senses"].as_array().into_iter().flatten();
            let voice = all.find(|s| s["id"] == VOICE && s["connected"] == true);
            if let Some(health) = voice.map(|s| &s["health"]).filter(|h| h.is_object()) {
                if health["live"].as_u64().unwrap_or(0) == 0 {
                    return;
                }
                heard = Instant::now();
            }
            std::thread::sleep(self.pause);
        }
    }

    /// Reloads each sense that can't go on running. Those that surely can't don't wait for the
    /// rest, and none waits for the voice sense, which may have a call to finish.
    fn reload_senses(&self) -> ExecResult {
        let all = launchd::senses(self.run, self.agents_dir, self.bundle);
        let here: Vec<String> = all.iter().map(|(id, _)| id.clone()).collect();
        let (voice, others): (Vec<_>, Vec<_>) = all.into_iter().partition(|(id, _)| id == VOICE);
        let (mut off, mut kept) = (Vec::new(), Vec::new());
        for some in [others, voice] {
            kept.extend(self.renew(some, &mut off));
        }
        if !off.is_empty() {
            return self.failed(off.join("; "), load_by_hand());
        }
        // A job that loaded says nothing of whether its sense reached the new daemon.
        let back = || (self.senses)().is_some_and(|now| any_back(&here, &now));
        if !here.is_empty() && !wait(self.comes_back, self.pause, back) {
            let out = failure(
                "restart",
                NONE_BACK,
                format!(
                    "the daemon was restarted, and none of its senses here has connected to it: sense-{}",
                    here.join(", sense-")
                ),
                format!(
                    "run `{TOOL_NAME} doctor --fix --bundle {}`",
                    path_word(self.bundle)
                ),
            );
            return reply(out, String::new());
        }
        let summary = if kept.is_empty() {
            format!("Restarted the daemon and senses of `{}`.", self.agent)
        } else {
            let kept: Vec<String> = kept.iter().map(|id| format!("sense-{id}")).collect();
            format!(
                "Restarted the daemon of `{}`. Kept running, with their code and settings unchanged: {}. `{TOOL_NAME} restart --agent {} --sense <name>` restarts one anyway.",
                self.agent,
                kept.join(", "),
                agent_word(self.bundle)
            )
        };
        self.outcome(OutcomeState::Done, summary)
    }

    /// Reloads those of `some` that can't go on running, and answers the rest. `off` gets why any
    /// didn't load.
    fn renew(&self, some: Vec<(String, Service)>, off: &mut Vec<String>) -> Vec<String> {
        let (mut may, mut left) = (Vec::new(), Vec::new());
        for (id, service) in some {
            match unchanged(self.run, self.bundle, &id, &service) {
                Some(code) => may.push((id, service, code)),
                None => left.push((id, service)),
            }
        }
        off.extend(self.reload_each(left));
        self.keep(may, off)
    }

    fn log(&self, out: &ExecResult) {
        let ExecResult::Outcome { text, outcome } = out else {
            return;
        };
        // The daemon itself is back, and doctor says how each sense is by itself.
        let failure = outcome.error.as_ref().filter(|e| e.code != NONE_BACK);
        let failed = failure.map_or("", |_| FAILED);
        log(self.bundle, &format!("{failed}{text}"));
    }

    /// Hands the restart to launchd. A running turn may be the caller's own, which the restart cuts
    /// off, so with one the answer comes at once; otherwise this waits for the new daemon.
    fn ask(&self) -> ExecResult {
        let (old, turns) = (self.old, (self.turns)());
        if !launchd::runs_daemon(self.run, self.agents_dir, self.agent, self.bundle).unwrap_or(true)
        {
            return self.by_hand(old, turns);
        }
        if let Err(problem) = (self.submit)() {
            return self.failed(format!("nothing was stopped: {problem}"), refused());
        }
        let agent = self.agent;
        if turns != Some(0) {
            return self.goes_on(&format!(
                "Each turn it is running, yours too if this is one, gets up to {} seconds to finish the answer or the call it is in the middle of, and the new daemon goes on with each from its last saved step.",
                STEPS_END.as_secs()
            ));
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

    /// What a restart answers when a turn it replaces may be the caller's own.
    fn goes_on(&self, turns: &str) -> ExecResult {
        let summary = format!("The daemon for `{}` is restarting. {turns}", self.agent);
        self.outcome(OutcomeState::Queued, summary)
    }

    /// Restarts a daemon no LaunchAgent runs, as `up` starts a new agent's. While it runs a turn,
    /// which may be the caller's, a process apart from it does that. One started with settings of
    /// its own, such as another service manager's, is left alone.
    fn by_hand(&self, old: u64, turns: Option<usize>) -> ExecResult {
        let agent = agent_word(self.bundle);
        let again = format!("`ouro stop --agent {agent}`, then `ouro up --agent {agent}`");
        let left = |why: &str, fix: String| self.failed(format!("nothing was stopped: {why}"), fix);
        let running = launchd::daemons(self.run, self.bundle, None);
        if running.is_empty() && (self.started)() == 0 {
            return left(
                "it is not running",
                format!("start it with `ouro up --agent {agent}`"),
            );
        }
        if !matches!(&running[..], [(_, command)] if plain_up(command)) {
            return left(
                "no LaunchAgent runs it, and it does not look like one a plain `ouro up` started",
                format!("restart it with what started it; if that was a person, {again}"),
            );
        }
        if let Err(problem) = (self.up)(&["--check"]) {
            return left(&problem, refused());
        }
        if turns != Some(0) {
            return match (self.apart)() {
                Ok(()) => self.goes_on("That cuts off the turns it is running, yours too if this is one, and the new daemon goes on with each from its last saved step."),
                Err(problem) => left(&problem, format!("from a terminal: {again}")),
            };
        }
        self.start_over(old)
    }

    /// Stops the daemon that started at `old` and starts another, unless one has already.
    fn start_over(&self, old: u64) -> ExecResult {
        let agent = agent_word(self.bundle);
        let again = format!("`ouro stop --agent {agent}`, then `ouro up --agent {agent}`");
        // The old daemon serves while what the new one needs downloads, and another restart may
        // replace it meanwhile.
        (self.prepare)();
        if (self.started)() > old {
            return self.reload_senses();
        }
        (self.stop_leftover)();
        if let Err(problem) = (self.up)(&[]) {
            return self.failed(
                format!("it was stopped, and the new one did not start: {problem}"),
                format!("put that right, then `ouro up --agent {agent}`"),
            );
        }
        if (self.started)() > old {
            return self.reload_senses();
        }
        self.failed(
            format!(
                "the daemon from before still runs; {} says why",
                launchd::restart_log(self.bundle).display()
            ),
            format!("from a terminal: {again}"),
        )
    }

    fn doctor(&self) -> String {
        format!(
            "{TOOL_NAME} doctor --bundle {} --json",
            path_word(self.bundle)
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
        /// Set when the job submitted here, or `up`, brings a new daemon up.
        works: bool,
        /// The daemon's command line when no LaunchAgent runs it; empty once it is stopped.
        by_hand: Option<String>,
    }

    impl Mac {
        fn new(works: bool) -> Self {
            Self {
                calls: RefCell::default(),
                fails: RefCell::default(),
                started: Cell::new(100),
                turns: Cell::new(Some(0)),
                works,
                by_hand: None,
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
                "plutil" if self.by_hand.is_some() => return Err("no such file".into()),
                "ps" if args.contains(&"-axww") => match self.by_hand.as_deref() {
                    None | Some("") => String::new(),
                    Some(_) => "  7 /x/ouro-v2\n  8 /bin/zsh\n".into(),
                },
                "ps" => format!("7 {}\n", self.by_hand.as_deref().unwrap_or_default()),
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
                turns: &|| self.turns.get(),
                submit: &|| {
                    self.run("submit", &[])?;
                    self.started.set(if self.works { 200 } else { 100 });
                    Ok(())
                },
                prepare: &|| self.calls.borrow_mut().push("launchctl (desk)".into()),
                let_go: &|| self.calls.borrow_mut().push("launchctl (steps end)".into()),
                stop_leftover: &|| self.calls.borrow_mut().push("launchctl (leftover)".into()),
                up: &|more| {
                    self.run("up", more)?;
                    if more.is_empty() {
                        self.started.set(if self.works { 200 } else { 100 });
                    }
                    Ok(())
                },
                apart: &|| self.run("apart", &[]).map(drop),
                senses: &|| {
                    let on = |id| json!({"id": id, "enabled": true, "connected": true});
                    Some(json!({"senses": [on("mail"), on("voice")]}))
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
    fn one_sense_missing_a_name_never_suggests_restarting_everything() {
        let args = ["restart", "--agent", "sample", "--sense", "--json"];
        let result = crate::run(&args.map(String::from), &mut std::io::empty());
        assert_eq!(result.exit, crate::ax::EXIT_USAGE);
        let out: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
        let error = &out["error"];
        for suggestion in [
            &error["fix"],
            &error["repair"]["action"],
            &error["valid"][0],
        ] {
            assert!(
                suggestion.as_str().unwrap().contains("--sense <name>"),
                "{out}"
            );
        }
    }

    #[test]
    fn one_sense_cannot_be_combined_with_replacing_the_daemon() {
        let args = [
            "restart",
            "--sense",
            "mail",
            "--replacing",
            "100",
            "--agent",
            "sample",
        ];
        let result = crate::run(&args.map(String::from), &mut std::io::empty());
        assert_eq!(result.exit, crate::ax::EXIT_USAGE);
        assert!(
            result.stderr.contains("leave out `--replacing`"),
            "{result:?}"
        );
    }

    #[test]
    fn one_sense_reports_the_request_not_a_daemon_restart_or_a_reconnection() {
        let check = "ouro-v2 doctor --agent slugger --sense mail";
        let one = |result| one_sense("slugger", "mail", check.into(), result);
        let ExecResult::Outcome { outcome, text } = one(Ok(())) else {
            panic!("expected a restart receipt")
        };
        assert_eq!(outcome.state.as_str(), "queued");
        assert_eq!(outcome.target.as_ref().unwrap().id, "mail");
        assert!(!outcome.postcondition.checked);
        assert_eq!(outcome.next[0].command, check);
        assert!(text.contains(check) && text.contains("keep running"));
        let refusal = one(Err("not loaded".into()));
        let (state, text) = said(&refusal);
        assert_eq!(state, "failed");
        assert!(text.contains("not loaded") && text.contains(check));
    }

    #[test]
    fn with_turns_running_it_answers_at_once_and_says_they_go_on() {
        let mac = Mac::new(false);
        mac.turns.set(Some(2));
        let (state, text) = said(&mac.with(|here| here.ask()));
        assert_eq!(state, "queued");
        assert!(text.contains("goes on with each"), "{text}");
        mac.turns.set(None);
        let result = mac.with(|here| here.ask());
        assert_eq!(
            said(&result).0,
            "queued",
            "a daemon that won't say may be running the caller"
        );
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
        assert_eq!(mac.calls.borrow().last().unwrap(), "submit ");

        let (state, text) = said(&Mac::new(false).with(|here| here.ask()));
        assert_eq!(state, "uncertain");
        assert!(text.contains("/b/slugger.ouro/state/restart.log"), "{text}");

        let mac = Mac::new(true).failing("submit", 1);
        assert_eq!(said(&mac.with(|here| here.ask())).0, "failed");
    }

    /// Slugger's daemon, started without launchd as `/x/ouro-v2 up <args>`.
    fn by_hand(works: bool, args: &str) -> Mac {
        let mut mac = Mac::new(works);
        mac.by_hand = Some(format!("/x/ouro-v2 up {args}"));
        mac
    }

    #[test]
    fn a_daemon_a_plain_up_started_is_stopped_and_started_again() {
        let plain = format!("--foreground --bundle {BUNDLE} --lane outward");
        let mac = by_hand(true, &plain);
        assert_eq!(said(&mac.with(|here| here.ask())).0, "done");
        let calls = mac.calls.borrow();
        let acts = calls.iter().filter(|c| c.contains('(') || *c == "up ");
        assert_eq!(
            acts.collect::<Vec<_>>(),
            ["launchctl (desk)", "launchctl (leftover)", "up "]
        );
        assert!(!calls.contains(&"submit ".to_string()));

        let mac = by_hand(true, &plain).failing("up", 1);
        let why = problem(&mac.with(|here| here.replace(100)));
        assert!(why.contains("did not start: `up ` failed"), "{why}");
        assert!(why.ends_with("`ouro up --agent slugger`"), "{why}");

        let why = problem(&by_hand(false, &plain).with(|here| here.ask()));
        assert!(why.contains("from before still runs"), "{why}");
    }

    #[test]
    fn a_daemon_run_by_hand_is_replaced_from_outside_it_while_it_runs_a_turn() {
        let plain = format!("--foreground --bundle {BUNDLE} --lane outward");
        for turns in [Some(1), None] {
            let mac = by_hand(true, &plain);
            mac.turns.set(turns);
            let (state, text) = said(&mac.with(|here| here.ask()));
            assert_eq!(state, "queued");
            assert!(text.contains("goes on with each"), "{text}");
            let stopped = |mac: &Mac| {
                let calls = mac.calls.borrow();
                calls.iter().any(|c| c.contains("leftover"))
            };
            assert!(mac.calls.borrow().contains(&"apart ".to_string()));
            assert!(!stopped(&mac), "the caller may be inside it");

            assert_eq!(said(&mac.with(|here| here.replace(100))).0, "done");
            assert!(stopped(&mac));
            mac.calls.borrow_mut().clear();
            assert_eq!(said(&mac.with(|here| here.replace(100))).0, "done");
            assert!(!stopped(&mac), "a new one already answers");
        }
    }

    #[test]
    fn a_daemon_that_would_not_come_back_the_same_is_left_running() {
        let plain = format!("--foreground --bundle {BUNDLE} --lane outward");
        let left = |mac: &Mac| {
            let why = problem(&mac.with(|here| here.ask()));
            assert!(why.starts_with("nothing was stopped: "), "{why}");
            assert!(!mac.calls.borrow().iter().any(|c| c.contains("leftover")));
            why
        };
        let mac = by_hand(true, &plain).failing("apart", 1);
        mac.turns.set(Some(1));
        assert!(left(&mac).contains("`apart ` failed"));
        for turns in [Some(0), Some(1)] {
            let mac = by_hand(true, &plain).failing("up --check", 1);
            mac.turns.set(turns);
            assert!(left(&mac).contains("`up --check` failed"));
        }
        for own in [
            format!("--foreground --bundle {BUNDLE}"),
            format!("--foreground --bundle {BUNDLE} --lane inner"),
            format!("{plain} --allow-env"),
            format!("--foreground --bundle {BUNDLE} --addr 127.0.0.1:1 --lane outward"),
        ] {
            assert!(left(&by_hand(true, &own)).contains("it with what started it"));
        }
        let mut mac = Mac::new(true);
        mac.by_hand = Some(String::new());
        assert!(
            left(&mac).contains("what started it"),
            "it answers, and `ps` shows none"
        );
        mac.started.set(0);
        assert!(left(&mac).contains("start it with `ouro up --agent slugger`"));
    }

    fn problem(result: &ExecResult) -> String {
        let ExecResult::Outcome { outcome, .. } = result else {
            panic!("restart answers an outcome")
        };
        let error = outcome.error.as_ref().unwrap();
        format!("{} Fix: {}", error.problem, error.fix.as_ref().unwrap())
    }

    #[test]
    fn the_job_reloads_the_plist_whatever_turns_run_and_removes_itself() {
        let mac = Mac::new(false).failing("launchctl bootstrap", 1);
        mac.turns.set(Some(3));
        let loaded = Cell::new(true);
        let run = |program: &str, args: &[&str]| {
            let answer = mac.run(program, args)?;
            match args[0] {
                "bootout" => {
                    assert_eq!(mac.turns.get(), Some(3), "it never waits for a turn");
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
                "(desk)".to_string(),
                "(steps end)".to_string(),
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
    fn a_daemon_that_ended_by_itself_while_its_steps_finished_is_not_stopped_again() {
        let mac = Mac::new(false);
        let let_go = || mac.started.set(200);
        let result = mac.with(|here| {
            Restart {
                let_go: &let_go,
                ..*here
            }
            .reload(100)
        });
        assert_eq!(said(&result).0, "done");
        let calls = mac.launchctl();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("bootout gui/501/bot.ouro.v2.slugger")),
            "{calls:?}"
        );
    }

    #[test]
    fn the_log_says_how_many_steps_a_restart_cut_off() {
        let said =
            |ran, still| steps_ended(&json!({"ran": ran, "still": still, "waited_ms": 4100}));
        assert_eq!(said(0, 0), None);
        let line = said(25, 3).unwrap();
        assert!(line.starts_with(
            "Of 25 running turns, 22 left in time to go on where they were, and 3 were"
        ));
        // The line that says how the restart went comes after it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        log(dir.path(), &line);
        assert!(last_failure(dir.path()).is_none());
    }

    #[test]
    fn with_no_daemon_answering_the_new_one_starts_before_any_download() {
        let mac = Mac::new(false);
        mac.started.set(0);
        mac.with(|here| here.reload(100));
        let calls = mac.launchctl();
        assert!(
            calls.iter().any(|c| c.starts_with("bootstrap")),
            "{calls:?}"
        );
        assert!(!calls.contains(&"(desk)".to_string()), "{calls:?}");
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
    fn the_voice_sense_reloads_last_and_only_once_its_call_is_over() {
        let dir = tempfile::tempdir().unwrap();
        for label in ["sense-voice", "sense-zulip"] {
            let socket = format!("{BUNDLE}/state/sense.sock");
            let args = [format!("/x/{label}"), "--sense-socket".into(), socket];
            let text = json!({"Label": label, "ProgramArguments": args}).to_string();
            std::fs::write(dir.path().join(format!("{label}.plist")), text).unwrap();
        }
        let mac = Mac::new(false);
        mac.started.set(200);
        let run = |program: &str, args: &[&str]| match program {
            "plutil" => std::fs::read_to_string(args[4]).map_err(|e| e.to_string()),
            _ => mac.run(program, args),
        };
        // Not back yet, back and not heard from, on a call, away in the middle of it, and done.
        let voice = |connected: bool, health: Value| {
            Some(json!({"senses": [{"id": "voice", "connected": connected, "health": health}]}))
        };
        let looks = RefCell::new(vec![
            voice(true, json!({"live": 0})),
            voice(true, json!({"live": 1})),
            None,
            voice(false, json!({"live": 0})),
            voice(true, json!({"live": 1})),
            voice(true, Value::Null),
            None,
        ]);
        let senses = || {
            let next = looks.borrow_mut().pop();
            let call = next.as_ref().map_or("(back?)", |_| "(look)");
            mac.calls.borrow_mut().push(format!("launchctl {call}"));
            next.unwrap_or_else(|| voice(true, json!({"live": 0})))
        };
        let result = mac.with(|here| {
            Restart {
                run: &run,
                agents_dir: dir.path(),
                senses: &senses,
                comes_back: Duration::from_secs(60),
                ..*here
            }
            .reload(100)
        });
        assert_eq!(said(&result).0, "done");
        assert!(looks.borrow().is_empty(), "{looks:?}");
        let calls = mac.launchctl();
        let at = |call: &str| calls.iter().position(|c| c == call).unwrap();
        let (first, last) = (
            at("(look)"),
            calls.iter().rposition(|c| c == "(look)").unwrap(),
        );
        assert!(at("bootout gui/501/sense-zulip") < first, "{calls:?}");
        let voice = at("bootout gui/501/sense-voice");
        assert!(last < voice && voice < at("(back?)"), "{calls:?}");
    }

    /// Restarts beside sense-mail, whose installed code is `aa` and whose process is `age` old by
    /// `ps`, with the daemon saying `now` of it. Its files are made here, so an older process has
    /// seen one of them change. `odd` says what else is wrong. Whether it was reloaded, and the result.
    fn beside(now: Value, age: &str, odd: &str) -> (bool, String) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        // The sense writes one itself, and every update the other: neither is a setting.
        for (name, text) in [
            ("threads.json", "written by the sense"),
            ("sense-mail", "\x1eouro-v2-code:sense-mail:aa\x1e"),
        ] {
            std::fs::write(at(name), text).unwrap();
            let file = std::fs::File::options().write(true).open(at(name)).unwrap();
            let later = SystemTime::now() + Duration::from_secs(3_600);
            file.set_modified(later).unwrap();
        }
        if odd != "no token" {
            std::fs::write(at("token"), "t").unwrap();
            // As `cp -p` leaves one that was put in place just now.
            let file = std::fs::File::options()
                .write(true)
                .open(at("token"))
                .unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }
        let args = [
            at("sense-mail"),
            "--sense-socket".into(),
            format!("{BUNDLE}/state/sense.sock"),
            "--token-file".into(),
            at("token"),
            "--state-file".into(),
            at("threads.json"),
        ];
        std::fs::create_dir(at("jobs")).unwrap();
        let job = json!({"Label": "mail", "ProgramArguments": args}).to_string();
        std::fs::write(at("jobs/mail.plist"), job).unwrap();
        let args_of_job = args;
        let mac = Mac::new(false);
        mac.started.set(200);
        let run = |program: &str, args: &[&str]| match (program, args) {
            ("plutil", [_, _, _, _, file]) if file.ends_with(".plist") => {
                std::fs::read_to_string(file).map_err(|e| e.to_string())
            }
            ("launchctl", ["print", _]) => {
                mac.run(program, args)?;
                let mut loaded = args_of_job.to_vec();
                if odd == "loaded before an edit" {
                    loaded.truncate(5);
                }
                let loaded = loaded.join("\n\t\t");
                Ok(format!(
                    "\tstate = running\n\n\targuments = {{\n\t\t{loaded}\n\t}}\n\n\tpid = 42\n"
                ))
            }
            ("ps", [_, "etime=", _, "42"]) => Ok(format!("   {age}\n")),
            _ => mac.run(program, args),
        };
        let senses = || Some(json!({"senses": [now]}));
        let started = || {
            if odd == "the daemon keeps crashing" {
                mac.started.set(mac.started.get() + 1);
            }
            mac.started.get()
        };
        let result = mac.with(|here| {
            Restart {
                started: &started,
                run: &run,
                agents_dir: &dir.path().join("jobs"),
                senses: &senses,
                ..*here
            }
            .reload_senses()
        });
        // Its daemon is back either way, so doctor leaves the restart out and looks at the sense.
        std::fs::create_dir(dir.path().join("state")).unwrap();
        mac.with(|here| {
            let bundle = dir.path();
            let logged = Restart { bundle, ..*here };
            logged.log(&result);
            assert!(last_failure(bundle).is_none());
            logged.log(&here.failed("it broke".into(), "mend it".into()));
            assert!(last_failure(bundle).is_some());
        });
        let reloaded = mac.launchctl().iter().any(|c| c.starts_with("bootstrap"));
        (reloaded, said(&result).1)
    }

    #[test]
    fn a_sense_goes_on_running_only_when_its_code_and_settings_are_the_same() {
        let sense = |connected: bool, health: Value| json!({"id": "mail", "enabled": true, "connected": connected, "health": health});
        let same = || sense(true, json!({"status": "ready", "code": "aa"}));
        let (reloaded, says) = beside(same(), "00:00", "");
        assert!(!reloaded, "{says}");
        assert!(says.contains("unchanged: sense-mail. "), "{says}");
        for (why, now, age, odd) in [
            (
                "other code",
                sense(true, json!({"status": "ready", "code": "bb"})),
                "00:00",
                "",
            ),
            (
                "a sense too old to say",
                sense(true, json!({"status": "ready"})),
                "00:00",
                "",
            ),
            (
                "not well",
                sense(true, json!({"status": "error", "code": "aa"})),
                "00:00",
                "",
            ),
            (
                "never back",
                sense(false, json!({"status": "ready", "code": "aa"})),
                "00:00",
                "",
            ),
            (
                "connected, and silent",
                sense(true, Value::Null),
                "00:00",
                "",
            ),
            ("a setting changed since", same(), "01:02:03", ""),
            ("the same, days ago", same(), "02-01:02:03", ""),
            ("a setting is gone", same(), "00:00", "no token"),
            (
                "its job was edited before it last started",
                same(),
                "00:00",
                "loaded before an edit",
            ),
            (
                "no daemon stays up",
                sense(false, Value::Null),
                "00:00",
                "the daemon keeps crashing",
            ),
            ("`ps` says something else", same(), "a while", ""),
        ] {
            let back = now["connected"] == true;
            let (reloaded, says) = beside(now, age, odd);
            assert!(reloaded, "{why}: {says}");
            if back {
                assert_eq!(
                    says, "Restarted the daemon and senses of `slugger`.",
                    "{why}"
                );
            } else {
                assert!(
                    says.contains("none of its senses here has connected to it: sense-mail"),
                    "{why}: {says}"
                );
            }
        }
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
        let e = submit("nobody", nowhere, true).unwrap_err();
        assert!(e.starts_with("no LaunchAgent in"), "{e}");
        assert!(!e.contains("Family trust"), "{e}");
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
            process_start_token: None,
            sense_socket: None,
            sense_socket_id: None,
        };
        ouro_daemon::write_descriptor(dir.path(), &desc).unwrap();
        dir
    }

    #[test]
    fn a_daemon_that_answers_while_it_still_starts_is_asked_to_stop_and_not_ended() {
        // This process is the one starting, so a signal would end this test.
        let dir = described("127.0.0.1:1");
        let _starting = Startup::begin(dir.path()).unwrap();
        assert!(Startup::in_progress(dir.path()));
        assert_eq!(crate::end_starting(dir.path()), Ok(None));
    }

    #[test]
    fn a_failed_restart_is_waited_for_only_while_a_daemon_can_still_come() {
        let slow = "the daemon was told to restart and has not answered in 60 seconds";
        let ended = "it was stopped, and the new one did not start: no such model";
        assert!(may_still_come(slow, false));
        assert!(may_still_come(ended, true), "`up` gave up on a slow one");
        assert!(!may_still_come(ended, false));
        assert!(!may_still_come("nothing was stopped: no login", false));
        assert!(!may_still_come(
            "the daemon from before still runs; the log says why",
            false
        ));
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
                Some(&"pid=,command=") => args[2]
                    .split(',')
                    .map(|pid| format!("{pid} /x/ouro-v2 up --bundle {bundle}\n"))
                    .collect(),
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
    fn with_nothing_left_over_one_look_is_enough() {
        let dir = tempfile::tempdir().unwrap();
        let looks = Cell::new(0);
        // A command line of this agent's, and no daemon.
        let run = |program: &str, args: &[&str]| {
            assert_eq!(program, "ps");
            looks.set(looks.get() + 1);
            Ok(match args[0] {
                "-axww" => (10..60).map(|pid| format!("{pid} /x/ouro-v2\n")).collect(),
                _ => (10..60)
                    .map(|pid| format!("{pid} /x/ouro-v2 restart --bundle /b/me.ouro\n"))
                    .collect(),
            })
        };
        stop_leftover(
            &run,
            dir.path(),
            Duration::from_secs(9),
            Duration::from_secs(9),
        );
        assert_eq!(looks.get(), 2, "one `ps` for the names, one for the rest");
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
        let e = submit("nobody", dir.path(), true).unwrap_err();
        assert!(e.contains("Family trust"), "{e}");
    }

    #[test]
    fn a_lost_restart_reply_does_not_restart_the_replacement() {
        let dir = described("127.0.0.1:1");
        let bundle = dir.path();
        let result = submit_with(
            bundle,
            |desc| {
                let mut replacement = desc.clone();
                replacement.started_at_ms += 1;
                ouro_daemon::write_descriptor(bundle, &replacement).unwrap();
                Err("could not read the daemon's reply: unexpected EOF".into())
            },
            |_| panic!("the replacement must not be restarted"),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_refused_restart_still_submits_the_original_job_to_reload_senses() {
        for refusal in [
            "HTTP 404: no route",
            "HTTP 401: denied",
            "Connection refused",
        ] {
            let dir = described("127.0.0.1:1");
            let bundle = dir.path();
            let submitted = Cell::new(None);
            let result = submit_with(
                bundle,
                |desc| {
                    let mut replacement = desc.clone();
                    replacement.started_at_ms += 1;
                    ouro_daemon::write_descriptor(bundle, &replacement).unwrap();
                    Err(refusal.into())
                },
                |old| {
                    submitted.set(Some(old));
                    Ok(())
                },
            );
            assert_eq!(result, Ok(()));
            assert_eq!(submitted.get(), Some(7), "{refusal}");
        }
    }

    #[test]
    fn a_local_restart_uses_the_same_job_while_the_descriptor_is_gone() {
        let dir = described("127.0.0.1:1");
        let bundle = dir.path();
        let result = submit_with(
            bundle,
            |desc| {
                ouro_daemon::remove_descriptor(bundle, desc.pid);
                Err("the connection closed".into())
            },
            |old| {
                assert_eq!(old, 7);
                Err("local restart unavailable".into())
            },
        );
        assert!(result.unwrap_err().contains("local restart unavailable"));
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
        assert_eq!(submit("nobody", dir.path(), true), Ok(()));
        let e = submit("nobody", dir.path(), true).unwrap_err();
        assert!(e.contains("it said no") && !e.contains("HTTP"), "{e}");
        for _ in [404, 401] {
            let e = submit("nobody", dir.path(), true).unwrap_err();
            assert!(e.starts_with("no LaunchAgent in"), "{e}");
        }
        answers.join().unwrap();
    }
}
