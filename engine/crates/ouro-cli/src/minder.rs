//! `ouro-v2 mind`: one look at an agent's daemon from outside it, which the job [`keep`] writes
//! runs every minute. launchd and systemd only start a daemon again once it exits, so one that
//! runs and doesn't answer, or answers while its timers stand still, stays that way. Three
//! minutes of that and the minder stops it and starts it again; when one build freezes twice in
//! ten minutes it goes back to the older build before ([`previous`]) first. A daemon that isn't
//! running is left alone: someone stopped it, or what runs it starts it again. So is one that
//! nothing would start again, and one whose process can't be shown to be this agent's.
//!
//! A daemon starved of processor time or memory is as silent as a frozen one, so a silent look
//! also reads what the daemon writes of its own progress ([`progress`]). One whose loops still
//! turn, and that answered somebody and minded its timers in the last five minutes, is slow: the
//! count starts again at that look. Stillness, or a record that can't be read, adds up to a stop,
//! and one that moves and answers nobody for those five minutes is stopped at once.

use crate::ax::{OutcomeBuilder, Postcondition};
use crate::backup_cli::reply;
use crate::undo::{self, Undo};
use crate::{ExecResult, TOOL_NAME, failure, previous, read_descriptor, restart_cli};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::ControlClient;
use ouro_daemon::heart::launchd::{self, Runner, Service};
use ouro_daemon::heart::progress;
use ouro_daemon::installation::Record;
use ouro_daemon::interruptions;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

// 3 looks a minute apart: ourostack/ouroboros#3802 ("Three bad answers"), Ari 12-26; a guess.
const LOOKS: u32 = 3;
// 3 min: this lane for #3802 12-26, so looks more than two missed minutes apart (a Mac asleep)
// start the count again; a guess.
const GAP_MS: u64 = 3 * 60_000;
// 45 s: ourostack/ouroboros#3802 (the review of 12-27), so looks typed one after another count
// once, and the job's, a minute apart, all count.
const SPACED_MS: u64 = 45_000;
// 5 min: this lane for #3802 12-26, ten of the scheduler's 30-second rounds
// (DEFAULT_SCHEDULER_TICK), so a slow round is never a stop; a guess, not measured. Also how long
// a daemon that moves may answer nobody (ourostack/ouroboros#5106): the look before asked it a
// question a minute or so ago, and a starved one gets to it late.
const STUCK_MS: u64 = 5 * 60_000;
// 10 min: ourostack/ouroboros#3802 ("freezes twice in ten minutes"), Ari 12-26.
const AGAIN_MS: u64 = 10 * 60_000;
/// How long each look waits for an answer, unless `--wait` says.
// 30 s: this lane for #3802 12-26, ControlClient::DEFAULT_READ_TIMEOUT, which a Mac with load
// averages over 100 needed (#3529); a guess.
pub(crate) const WAIT: Duration = Duration::from_secs(30);

/// What the minder remembers between looks, in `state/minder.json`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    /// When the daemon found frozen last started; 0 when it was well.
    pub daemon: u64,
    /// Frozen looks in a row.
    pub silent: u32,
    /// When the first of those was.
    #[serde(default)]
    pub since_ms: u64,
    /// Looks since it last answered that found it slow. Each starts `silent` again, at 1.
    #[serde(default)]
    pub slow: u32,
    pub looked_ms: u64,
    /// How far its record of its progress had come at the last silent look counted.
    #[serde(default)]
    pub moves: Option<u64>,
    /// The build the daemon last said it runs.
    pub commit: String,
    /// When it was frozen and restarted, and on which build, for ten minutes.
    pub froze: Vec<(u64, String)>,
    /// The daemon it stopped, until a new one answers.
    #[serde(default)]
    pub owed: Option<Owed>,
}

/// A daemon the minder stopped, and what starts it again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Owed {
    pub started: u64,
    pub starter: Starter,
    /// The minder is clearing a systemd start limit and hasn't had its start request accepted.
    #[serde(default)]
    pub start_pending: bool,
}

/// One look at the daemon. `started` is 0 when none runs.
#[derive(Default)]
pub(crate) struct Look {
    pub started: u64,
    /// When the one that runs no more started, while `daemon.json` still names it. `down` takes
    /// that file away.
    pub gone: u64,
    pub commit: Option<String>,
    pub ticked_ago: Option<u64>,
    /// Why it didn't answer.
    pub silent: Option<String>,
    /// What it last wrote of its progress, when it didn't answer.
    pub progress: Option<Progress>,
}

/// The daemon's record of its progress. The times are from when it was written, so a record that
/// can't be written any more never passes for a daemon that answers nobody.
pub(crate) struct Progress {
    pub moves: u64,
    /// How long before the look's end it was written.
    pub written_ago: u64,
    /// `None` when the clock was set back in between.
    pub answered_before: Option<u64>,
    /// 0 when it has no timers.
    pub ticked_before: Option<u64>,
}

/// What a silent daemon's record shows of it.
#[derive(Clone, Copy, PartialEq)]
enum Shows {
    Moves,
    /// Nothing moves, its timers stand still, or there is no record.
    Still,
    /// It moves, and has answered nobody for [`STUCK_MS`].
    Mute,
}

fn shows(progress: Option<&Progress>, before: Option<u64>) -> (Shows, String) {
    let Some(now) = progress else {
        return (Shows::Still, "it left no record of its progress".into());
    };
    let record = format!("its record of {} s ago", now.written_ago / 1000);
    let moved = before.map(|before| now.moves.abs_diff(before));
    if moved == Some(0) {
        let why = format!("{record} shows no move since the look before");
        return (Shows::Still, why);
    }
    let long = |ago: Option<u64>| ago.is_none_or(|ms| ms > STUCK_MS);
    if long(now.answered_before) {
        let since = now
            .answered_before
            .map_or("since the clock was set back".into(), |ms| {
                format!("for {} s", ms / 1000)
            });
        let why = format!("it had answered nobody {since}, by {record}");
        return (Shows::Mute, why);
    }
    if long(now.ticked_before) {
        let why = match now.ticked_before {
            Some(ms) => format!("its timers had last moved {} s before {record}", ms / 1000),
            None => format!("its timers hadn't moved since the clock was set back, by {record}"),
        };
        return (Shows::Still, why);
    }
    let moved = moved.map_or(String::new(), |times| {
        format!("moved on {times} times since the look before, and ")
    });
    let answered = now.answered_before.unwrap_or_default() / 1000;
    let why = format!("it {moved}last answered {answered} s ago, by {record}");
    (Shows::Moves, why)
}

/// What starts a daemon again once it is stopped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Starter {
    Launchd,
    /// A plain `up`, which this program runs.
    Up,
    /// Older records didn't say which systemd manager owns the unit. Only wait for those.
    Unit(String),
    Systemd {
        unit: String,
        user: bool,
    },
}

/// The process to stop, known to be this agent's daemon, and what starts it again.
#[derive(Debug, PartialEq)]
pub(crate) struct Frozen {
    pub pid: u32,
    pub starter: Starter,
}

/// What one look did.
#[derive(Debug, PartialEq)]
pub(crate) struct Did {
    pub said: String,
    /// It is frozen, and stays so or is down.
    pub failed: bool,
}

pub(crate) trait Host {
    fn now_ms(&self) -> u64;
    fn look(&self) -> Look;
    fn state(&self) -> State;
    fn save(&self, state: &State) -> Result<(), String>;
    /// The process of the daemon that started at `started`, or why it must not be stopped.
    fn frozen(&self, started: u64) -> Result<Frozen, String>;
    /// Puts back the older build before `commit`, when `commit` is the one installed.
    fn go_back(&self, commit: &str) -> Result<String, String>;
    /// Stops the daemon that started at `started`, frozen since `since`, and leaves `why` for the
    /// next one to tell the agent.
    fn stop(&self, started: u64, pid: u32, since: u64, why: &str) -> Result<(), String>;
    /// Starts it again, and waits until the new one answers.
    fn start(&self, owed: &Owed) -> Result<(), String>;
}

/// One look: what the minder did, or `None` when the daemon is well or not running.
pub(crate) fn pass(host: &dyn Host) -> Option<Did> {
    let (now, mut state, look) = (host.now_ms(), host.state(), host.look());
    let did = |said, failed| Some(Did { said, failed });
    // One stopped while it waits for a disk or the network can take a while to go.
    let going = look.silent.is_some().then_some(look.started);
    if let Some(owed) = state.owed.take_if(|owed| Some(owed.started) != going)
        && owed.started == look.gone
    {
        // It was stopped here, and not by anyone who wants it to stay so.
        let said = "stopped while frozen, and not back since";
        return match host.start(&owed) {
            Ok(()) => {
                state.froze.push((now, state.commit.clone()));
                let kept = host.save(&state).err();
                let kept = kept.map_or(String::new(), |why| format!(", but {why}"));
                did(format!("{said}; a new daemon answers now{kept}"), false)
            }
            Err(why) => did(format!("{said}: {why}"), true),
        };
    }
    state.commit = look.commit.unwrap_or(state.commit);
    let stuck = look.ticked_ago.filter(|ago| *ago > STUCK_MS);
    let stuck = stuck.map(|ago| format!("its timers last moved {} s ago", ago / 1000));
    let silent = look.silent.is_some();
    let why = look.silent.or(stuck).filter(|_| look.started > 0);
    let started = why.as_ref().map_or(0, |_| look.started);
    // `None` when the clock was set back since.
    let since = now.checked_sub(state.looked_ms);
    if started != state.daemon || since.is_none_or(|ms| ms > GAP_MS) {
        (state.silent, state.slow) = (0, 0);
    } else if let (Some(why), Some(ms)) = (&why, since.filter(|ms| *ms < SPACED_MS))
        && state.silent > 0
    {
        let (look, s) = (state.silent, ms / 1000);
        return did(
            format!("frozen, and not counted {s} s after look {look} of {LOOKS}: {why}"),
            false,
        );
    }
    (state.daemon, state.looked_ms) = (started, now);
    let Some(why) = why else {
        // Nothing is lost with it: the next frozen look starts a count either way.
        let _ = host.save(&state);
        return None;
    };
    let cause = why.clone();
    let (mut why, mut slow, mut stop) = (why, false, false);
    state.silent += 1;
    if silent {
        let before = state.moves.filter(|_| state.silent > 1);
        let (shows, by) = shows(look.progress.as_ref(), before);
        // The first silent look has nothing before it to compare with, so it counts either way.
        slow = shows == Shows::Moves && before.is_some();
        // The slow looks before it had no answer either, so it has had its three.
        if shows == Shows::Mute && state.slow + state.silent >= LOOKS {
            stop = true;
        }
        why = format!("{why}; {by}");
        state.moves = look.progress.map(|now| now.moves);
    }
    if slow {
        // The next look that finds it frozen is the first one that does.
        (state.silent, state.slow, state.since_ms) = (1, state.slow + 1, 0);
    } else if state.silent == 1 || state.since_ms == 0 {
        // 0 when an older minder counted the looks before this one, too.
        state.since_ms = now;
    }
    if state.silent < LOOKS && !stop {
        let said = if slow {
            format!("slow, not frozen, so this is look 1 of {LOOKS} again: {why}")
        } else {
            format!("frozen at look {} of {LOOKS}: {why}", state.silent)
        };
        return match host.save(&state) {
            Ok(()) => did(said, false),
            Err(e) => did(format!("{said}; it won't be restarted, because {e}"), true),
        };
    }
    let said = match (state.slow, state.silent - 1) {
        (0, _) => format!("frozen for {LOOKS} looks ({why})"),
        (slow, frozen) => {
            let looks = if frozen == 1 { "look" } else { "looks" };
            let ones = if slow == 1 { "one" } else { "ones" };
            format!("frozen for {frozen} {looks} after {slow} slow {ones} ({why})")
        }
    };
    (state.silent, state.slow) = (0, 0);
    match bring_back(host, now, started, &cause, &mut state) {
        Ok(done) => did(format!("{said}; {done}"), false),
        Err(why) => did(format!("{said}; {why}"), true),
    }
}

/// Stops the frozen daemon that started at `started` and has it started again, on the release
/// before when this one froze already.
fn bring_back(
    host: &dyn Host,
    now: u64,
    started: u64,
    why: &str,
    state: &mut State,
) -> Result<String, String> {
    let kept = |state: &State| {
        host.save(state)
            .map_err(|why| format!("nothing was stopped: {why}"))
    };
    // Before anything changes: every agent on this install shares the build that would go back.
    let frozen = match host.frozen(started) {
        Ok(frozen) => frozen,
        Err(why) => {
            kept(state)?;
            return Err(format!("nothing was stopped: {why}"));
        }
    };
    let owed = Owed {
        started,
        starter: frozen.starter,
        start_pending: false,
    };
    state
        .froze
        .retain(|(at, _)| now.saturating_sub(*at) < AGAIN_MS);
    // Before it is stopped, so a minder that is cut off itself still brings it back.
    let previous = state.owed.replace(owed.clone());
    kept(state)?;
    let commit = state.commit.clone();
    let mut said = String::new();
    if !commit.is_empty() && state.froze.iter().any(|(_, c)| *c == commit) {
        said = match host.go_back(&commit) {
            Ok(done) => format!("it froze twice in ten minutes on this build, so {done}; "),
            Err(why) => format!("it froze twice in ten minutes, and stays on it: {why}; "),
        };
    }
    let pid = frozen.pid;
    if let Err(why) = host.stop(started, pid, state.since_ms, why) {
        // A second kill can miss a process that finally exited after the first one.
        let failure = format!("{said}it could not be stopped: {why}");
        if state.owed != previous {
            state.owed = previous;
            host.save(state).map_err(|e| format!("{failure}; {e}"))?;
        }
        return Err(failure);
    }
    if let Err(why) = host.start(&owed) {
        return Err(format!(
            "{said}process {pid} was stopped, and {why}; the next look goes on with it"
        ));
    }
    state.owed = None;
    state.froze.push((now, commit));
    let kept = host.save(state).err();
    let kept = kept.map_or(String::new(), |why| format!(", but {why}"));
    Ok(format!(
        "{said}stopped process {pid} and a new daemon answers{kept}"
    ))
}

pub(crate) fn now_ms() -> u64 {
    SystemClock.now_ms()
}

/// `ouro-v2 mind --bundle <b>`. The job's log gets a line only when there is something to say.
pub(crate) fn command(bundle: &Path, wait: Option<&str>) -> ExecResult {
    // It finds a daemon's process with `ps` and stops it with `kill`.
    if !cfg!(unix) {
        let what = format!("`{TOOL_NAME} mind` works only on macOS and Linux; nothing was checked");
        let fix = format!(
            "`{TOOL_NAME} status --bundle {}` says whether the daemon answers",
            ouro_core::ouro_cli::path_word(bundle)
        );
        return reply(
            failure("mind", "unsupported_target", what, fix),
            String::new(),
        );
    }
    let wait = wait.and_then(|w| w.parse().ok());
    let here = Here::new(bundle, wait.map_or(WAIT, Duration::from_secs));
    let undid = undo::pass(bundle, &now_ms, &|undo| here.start_after(undo));
    let when = ouro_arc::format_iso8601_utc(here.now_ms());
    let mut did = pass(&here);
    if let Some(undid) = undid {
        let also = did.as_ref().map(|did| format!("; {}", did.said));
        let said = format!("{}{}", undid.said, also.unwrap_or_default());
        if let Some(fix) = undid.fix {
            let out = failure("mind", "undo_failed", format!("{when} {said}"), fix);
            return reply(out, String::new());
        }
        let failed = did.is_some_and(|did| did.failed);
        did = Some(Did { said, failed });
    }
    match did {
        Some(Did { said, failed: true }) => {
            let fix = format!(
                "`{TOOL_NAME} status --bundle {0}` says whether it runs; stop it with what started it, then `{TOOL_NAME} up --bundle {0}`",
                ouro_core::ouro_cli::path_word(bundle)
            );
            let out = failure("mind", "restart_failed", format!("{when} {said}"), fix);
            reply(out, String::new())
        }
        did => {
            let did = did.map(|did| did.said);
            let mut out = OutcomeBuilder::done("mind", did.as_deref().unwrap_or("Nothing to do."));
            out.postcondition = Postcondition {
                checked: true,
                holds: Some(true),
                how:
                    "looked at GET /v1/health, the daemon's record of its progress and its process"
                        .into(),
            };
            out.data = Some(json!({"did": did}));
            let text = did.map_or(String::new(), |did| format!("{when} {did}\n"));
            ExecResult::Exact {
                outcome: Box::new(out),
                text,
            }
        }
    }
}

struct Here<'a> {
    bundle: &'a Path,
    exe: PathBuf,
    wait: Duration,
    now: &'a dyn Fn() -> u64,
    run: Runner<'a>,
    agents: PathBuf,
    pause: Duration,
    comes_back: Duration,
}

impl<'a> Here<'a> {
    fn new(bundle: &'a Path, wait: Duration) -> Self {
        Self {
            bundle,
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from(TOOL_NAME)),
            wait,
            now: &now_ms,
            run: &launchd::system,
            agents: launchd::agents_dir(),
            pause: Duration::from_millis(250),
            comes_back: restart_cli::COMES_BACK,
        }
    }
}

impl Here<'_> {
    fn progress(&self, started: u64) -> Option<Progress> {
        let written = progress::read(self.bundle, started)?;
        // The look's wait is over by now, and an answer may have come during it.
        let (now, at) = (self.now_ms(), written.written_ms);
        Some(Progress {
            moves: written.moves,
            written_ago: now.saturating_sub(at),
            answered_before: at.checked_sub(written.answered_ms),
            ticked_before: match written.ticked_ms {
                0 => Some(0),
                ticked => at.checked_sub(ticked),
            },
        })
    }

    fn systemctl(&self, user: bool, unit: &str, args: &[&str]) -> Result<String, String> {
        let scope = if user { "--user" } else { "--system" };
        let mut command = vec![scope, "--no-ask-password"];
        command.extend_from_slice(args);
        command.extend(["--", unit]);
        (self.run)("systemctl", &command)
    }

    /// Has the daemon that ran before the change `undo` put back run without that change: starts
    /// it when none runs, and restarts one that started while the change was in place. Says what
    /// it had to do.
    fn start_after(&self, undo: &Undo) -> Result<Option<&'static str>, String> {
        let look = self.look();
        // Not after an undo that failed: the change may still be there.
        let read_it = undo.undone() && (undo.armed_ms + 1..undo.began).contains(&look.started);
        let Some(starter) = &undo.starter else {
            return Ok(None);
        };
        if look.started > 0 && !read_it {
            return Ok(None);
        }
        let verb = if read_it { "restart" } else { "start" };
        let by_systemd = if let Starter::Systemd { unit, user } = starter {
            // systemd gives up on one that keeps failing, as the change can have made it do.
            let _ = self.systemctl(*user, unit, &["reset-failed"]);
            Some(self.systemctl(*user, unit, &["--no-block", verb]))
        } else {
            None
        };
        if !read_it {
            let owed = Owed {
                started: look.gone.max(undo.daemon),
                starter: starter.clone(),
                start_pending: false,
            };
            // systemd may still start it by itself, so what it refused counts only when none answers.
            self.start_as(&owed, &undo.agent)
                .map_err(|why| by_systemd.and_then(Result::err).unwrap_or(why))?;
            return Ok(Some("the daemon had stopped, and a new one answers now"));
        }
        let asked = by_systemd.unwrap_or_else(|| {
            let bundle = self.bundle.to_string_lossy();
            (self.run)(
                &self.exe.to_string_lossy(),
                &["restart", "--bundle", &bundle],
            )
        });
        let back = || restart_cli::answering_since(self.bundle) > look.started;
        if restart_cli::wait(self.comes_back, self.pause, back) {
            return Ok(Some(
                "the daemon had started with the change, so it was restarted, and a new one answers now",
            ));
        }
        Err(asked.err().unwrap_or_else(|| {
            format!(
                "it was told to restart, and no new one has answered in {} s",
                self.comes_back.as_secs()
            )
        }))
    }

    /// Starts `agent`'s daemon with what started the one before, and waits until it answers.
    fn start_as(&self, owed: &Owed, agent: &str) -> Result<(), String> {
        let (run, bundle) = (self.run, self.bundle);
        let who = match &owed.starter {
            Starter::Launchd => {
                let started = launchd::start(run, &self.agents, agent, bundle, self.pause)
                    .map_err(|e| format!("launchd didn't start it again: {e}"))?;
                started.ok_or("no LaunchAgent runs it any more")?;
                "launchd".to_owned()
            }
            Starter::Up => {
                let bundle = bundle.to_string_lossy();
                run(&self.exe.to_string_lossy(), &["up", "--bundle", &bundle])
                    .map_err(|e| format!("the new one didn't start: {e}"))?;
                format!("`{TOOL_NAME} up`")
            }
            Starter::Unit(unit) | Starter::Systemd { unit, .. } => format!("systemd ({unit})"),
        };
        let back = || restart_cli::answering_since(bundle) > owed.started;
        if restart_cli::wait(self.comes_back, self.pause, back) {
            return Ok(());
        }
        Err(format!(
            "the one {who} starts hasn't answered in {} s",
            self.comes_back.as_secs()
        ))
    }

    /// The systemd unit whose main process is `pid`, when systemd starts that again after a kill.
    fn unit(&self, pid: &str) -> Option<Starter> {
        let groups = (self.run)("cat", &[&format!("/proc/{pid}/cgroup")]).ok()?;
        let group = groups.lines().find_map(|l| l.strip_prefix("0::"))?;
        let unit = group
            .rsplit('/')
            .next()
            .filter(|u| u.ends_with(".service"))?;
        let user = group.contains("/user@");
        let shown = self
            .systemctl(user, unit, &["show", "-p", "MainPID", "-p", "Restart"])
            .ok()?;
        let value = |key: &str| {
            let mut lines = shown.lines().filter_map(|l| l.split_once('='));
            lines
                .find(|(k, _)| *k == key)
                .map(|(_, value)| value.trim())
        };
        // A daemon some other service's program started, such as cron, is in that one's group.
        let again = ["always", "on-failure", "on-abnormal", "on-abort"];
        (value("MainPID")? == pid && again.contains(&value("Restart")?)).then(|| Starter::Systemd {
            unit: unit.to_owned(),
            user,
        })
    }

    /// Leave an ordinary restart to systemd. Only a failed unit that hit its start limit needs help.
    fn start_limited(&self, user: bool, unit: &str, owed: &Owed) -> Result<(), String> {
        let still_owed =
            || read_descriptor(self.bundle).is_some_and(|d| d.started_at_ms == owed.started);
        let shown = self.systemctl(
            user,
            unit,
            &["show", "-p", "MainPID", "-p", "ActiveState", "-p", "Result"],
        )?;
        let has = |field: &str| shown.lines().any(|line| line == field);
        let limited = has("ActiveState=failed") && has("Result=start-limit-hit");
        let retry = owed.start_pending && has("ActiveState=inactive");
        if !has("MainPID=0") || !(limited || retry) || !still_owed() {
            return Ok(());
        }
        let mut state = self.state();
        if state.owed.as_ref() != Some(owed) {
            return Err("the pending restart changed while checking systemd".into());
        }
        let mut pending = |start_pending| {
            state.owed = Some(Owed {
                start_pending,
                ..owed.clone()
            });
            self.save(&state)
        };
        if limited {
            // reset-failed leaves an inactive unit, indistinguishable from one stopped on purpose.
            pending(true)?;
            self.systemctl(user, unit, &["reset-failed"])?;
        }
        if still_owed() {
            self.systemctl(user, unit, &["--no-block", "start"])?;
            pending(false)?;
        }
        Ok(())
    }
}

impl Host for Here<'_> {
    fn now_ms(&self) -> u64 {
        (self.now)()
    }

    fn look(&self) -> Look {
        let Some(desc) = crate::contact_descriptor(self.bundle) else {
            return Look::default();
        };
        let started = desc.started_at_ms;
        let gone = Look {
            gone: started,
            ..Look::default()
        };
        let client = ControlClient::from_descriptor(&desc).with_read_timeout(self.wait);
        match client.get("/v1/health") {
            // The port is another daemon's by now.
            Ok((401, _)) => gone,
            // Any answer is a daemon that runs: one with too many callers says 503.
            Ok((_, health)) => Look {
                started,
                commit: health["engine"]["commit"].as_str().map(str::to_string),
                ticked_ago: health["scheduler_tick_ms_ago"].as_u64(),
                ..Look::default()
            },
            // So is a connection it closed. A frozen one says nothing until the time is up.
            Err(why) if crate::still_runs(&desc) => Look {
                started,
                progress: self.progress(started),
                silent: why.contains("timed out").then_some(why),
                ..Look::default()
            },
            Err(_) => gone,
        }
    }

    fn state(&self) -> State {
        let text = std::fs::read_to_string(self.bundle.join("state/minder.json"));
        serde_json::from_str(&text.unwrap_or_default()).unwrap_or_default()
    }

    fn save(&self, state: &State) -> Result<(), String> {
        let (path, new) = ("state/minder.json", "state/minder.json.new");
        let (path, new) = (self.bundle.join(path), self.bundle.join(new));
        std::fs::write(&new, json!(state).to_string())
            .and_then(|()| std::fs::rename(&new, &path))
            .map_err(|e| format!("{} can't be written: {e}", path.display()))
    }

    fn frozen(&self, started: u64) -> Result<Frozen, String> {
        let desc = read_descriptor(self.bundle).filter(|d| d.started_at_ms == started);
        let desc = desc.ok_or("another daemon has taken its place")?;
        let pid = desc.pid.to_string();
        let ours = launchd::daemons(self.run, self.bundle, Some(desc.pid));
        let Some((_, command)) = ours.into_iter().find(|(p, _)| *p == pid) else {
            return Err(format!("process {pid} isn't its `{TOOL_NAME} up`"));
        };
        let by_launchd = launchd::starts(self.run, &self.agents, &desc.agent, self.bundle);
        let starter = if by_launchd == Ok(true) {
            Starter::Launchd
        } else if let Some(starter) = self.unit(&pid) {
            starter
        } else if restart_cli::plain_up(&command) {
            Starter::Up
        } else {
            let why = by_launchd
                .err()
                .map_or(String::new(), |e| format!(" ({e})"));
            return Err(format!(
                "nothing would start `{command}` again{why}, so restart it with what started it"
            ));
        };
        Ok(Frozen {
            pid: desc.pid,
            starter,
        })
    }

    fn go_back(&self, commit: &str) -> Result<String, String> {
        if Record::read(&self.exe).is_none_or(|build| build.commit != commit) {
            return Err(format!("it isn't the build at {}", self.exe.display()));
        }
        let dir = self.exe.parent().unwrap_or(Path::new("."));
        // Going back swaps the two builds, so without this the next time would return to this one.
        previous::kept_is_older(dir)?;
        let (out, text) = previous::go_back(dir, self.now_ms(), Some(self.bundle));
        out.error.map_or(Ok(text.clone()), |_| Err(text))
    }

    fn stop(&self, started: u64, pid: u32, since: u64, why: &str) -> Result<(), String> {
        let desc = read_descriptor(self.bundle).filter(|d| d.started_at_ms == started);
        let desc = desc.ok_or("another daemon has taken its place")?;
        // Bringing it back matters more than saying why: trouble with the note goes to the log.
        let trouble = |e: std::io::Error| {
            let _ = writeln!(std::io::stderr(), "can't note why process {pid} stops: {e}");
        };
        let wrote = interruptions::note_frozen(self.bundle, pid, since, why)
            .map_err(trouble)
            .unwrap_or(false);
        // Frozen, it can't stop itself; turns go on from their last saved step.
        if let Err(why) = (self.run)("kill", &["-KILL", &pid.to_string()]) {
            // An earlier kill's note stays: that one worked, and this process was only slow to go.
            if wrote {
                let _ = interruptions::forget_frozen(self.bundle).map_err(trouble);
            }
            return Err(why);
        }
        let gone = || crate::nobody_listens(&desc.addr);
        let limit = Duration::from_secs(10).min(self.comes_back);
        restart_cli::wait(limit, self.pause, gone);
        Ok(())
    }

    fn start(&self, owed: &Owed) -> Result<(), String> {
        let agent = read_descriptor(self.bundle).map(|desc| desc.agent);
        let agent = agent.ok_or("someone has taken it down meanwhile")?;
        if let Starter::Systemd { unit, user } = &owed.starter {
            self.start_limited(*user, unit, owed)?;
        }
        self.start_as(owed, &agent)
    }
}

/// The daemon that runs now: when it started, and what would start it again, or why nothing would.
pub(crate) type Running = (u64, Result<Starter, String>);

/// Has the minder look at the agent at `bundle`, which an undo needs before the change is made.
/// Returns the agent's name, the daemon that runs now, and what whoever sets the undo should know
/// of the minder.
pub(crate) fn for_undo(bundle: &Path) -> Result<(String, Option<Running>, String), String> {
    let agent = ouro_mind::Bundle::load(bundle).map_err(|e| e.to_string())?;
    let agent = agent.agent.name;
    let home = crate::user_home_dir().ok_or("this user has no home folder")?;
    let exe = std::env::current_exe().map_err(|e| format!("{TOOL_NAME} can't be found: {e}"))?;
    // As for `up`: a throwaway agent gets no job.
    let folders = crate::agent_folders(crate::env_agent_home().as_deref(), Some(&home));
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let lives = bundle.parent().map(real);
    if !folders.iter().any(|folder| Some(real(folder)) == lives) {
        let folders: Vec<String> = folders.iter().map(|f| f.display().to_string()).collect();
        return Err(format!(
            "nothing would run it, since only an agent kept in {} is looked at every minute",
            folders.join(" or ")
        ));
    }
    let mac = cfg!(target_os = "macos");
    let run = &launchd::system;
    let mut note = keep(run, &home, &agent, bundle, &exe, mac)
        .map_err(|why| format!("nothing would run it: {why}"))?
        .map_or(String::new(), |said| {
            format!(" Its job was missing or ran another copy, so it was put in place: {said}.")
        });
    if !mac {
        // One that is enabled can still be stopped.
        let timer = format!("ouro-v2-minder-{agent}.timer");
        run("systemctl", &["--user", "start", &timer])
            .map_err(|why| format!("nothing would run it: {why}"))?;
        note.push_str(only_logged_in(run));
    }
    let here = Here::new(bundle, WAIT);
    let started = here.look().started;
    let running = (started > 0).then(|| (started, here.frozen(started).map(|f| f.starter)));
    Ok((agent, running, note))
}

/// The warning a change needs on Linux when this user's timers end with their login.
fn only_logged_in(run: Runner<'_>) -> &'static str {
    let lingers = run("id", &["-u"])
        .and_then(|id| run("loginctl", &["show-user", id.trim(), "--property=Linger"]));
    if lingers.is_ok_and(|said| said.trim() == "Linger=yes") {
        return "";
    }
    " But this machine runs it only while you are logged in: if the change could end your login, such as one to the network, run `loginctl enable-linger` first."
}

/// What `up` says of the minder of the agent at `bundle`, after writing its job when it is missing.
/// `up` asks only for an agent kept where agents live, never a throwaway or synthetic one.
pub(crate) fn for_up(bundle: &Path, agent: &str) -> String {
    if !crate::startup::valid_name(agent) {
        return " No startup jobs: use an agent name with letters, digits, spaces, dots, dashes or underscores.".into();
    }
    let (Some(home), Ok(exe)) = (crate::user_home_dir(), std::env::current_exe()) else {
        return String::new();
    };
    let mac = cfg!(target_os = "macos");
    let kept = (mac || cfg!(target_os = "linux"))
        .then(|| keep(&launchd::system, &home, agent, bundle, &exe, mac));
    match kept {
        Some(Ok(Some(said))) => format!(" {said}."),
        Some(Err(why)) => format!(" Nothing will restart it if it freezes: {why}."),
        _ => String::new(),
    }
}

/// Refuses to take a job from another agent of the same name, such as the real one a test copied.
/// One whose bundle is gone has no use for it.
fn not_anothers(job: &str, theirs: Option<PathBuf>, bundle: &Path) -> Result<(), String> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    match theirs {
        Some(theirs) if theirs.join("agent.json").exists() && real(&theirs) != real(bundle) => {
            Err(format!(
                "{job} minds another agent of this name, at {}",
                theirs.display()
            ))
        }
        _ => Ok(()),
    }
}

struct MinderJobLock(std::fs::File);

impl Drop for MinderJobLock {
    fn drop(&mut self) {
        // A fork can retain a copy of the description after this scope ends.
        let _ = self.0.unlock();
    }
}

/// Writes and loads the job that runs `mind` for `bundle` every minute: a LaunchAgent on a Mac,
/// a systemd user timer elsewhere. `Ok(None)` when it was in place already.
pub(crate) fn keep(
    run: Runner<'_>,
    home: &Path,
    agent: &str,
    bundle: &Path,
    exe: &Path,
    mac: bool,
) -> Result<Option<String>, String> {
    let io = |path: &Path, e: std::io::Error| format!("can't write {}: {e}", path.display());
    let said = "a minder looks at it every minute and restarts it if it freezes";
    // The detached child and its caller can both see a live daemon before either loads the job.
    let path = bundle.join("state/minder-job.lock");
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| io(&path, e))?;
    lock.lock()
        .map_err(|e| format!("can't lock {}: {e}", path.display()))?;
    let _lock = MinderJobLock(lock);
    #[cfg(all(test, unix))]
    tests::copy_job_lock(&_lock.0);
    if mac {
        let label = format!("{}.minder", launchd::label_for(agent));
        let plist = home.join(format!("Library/LaunchAgents/{label}.plist"));
        let (path, log) = (plist.to_string_lossy(), bundle.join("state/minder.log"));
        let args = json!([exe, "mind", "--bundle", bundle]);
        let service = Service::new(run, &label, plist.clone())?;
        let now = run("plutil", &["-convert", "json", "-o", "-", &path]).ok();
        let same = now.and_then(|text| launchd::plist_arguments(&text));
        let theirs = same.as_ref().and_then(|args| {
            let at = args.iter().position(|a| a == "--bundle")?;
            args.get(at + 1).map(PathBuf::from)
        });
        let exists = plist.try_exists().map_err(|e| io(&plist, e))?;
        if exists
            && (theirs.is_none()
                || !same
                    .as_ref()
                    .is_some_and(|a| a.get(1).is_some_and(|arg| arg == "mind")))
        {
            return Err(format!("{} is not a minder job", plist.display()));
        }
        not_anothers(&label, theirs, bundle)?;
        if same.is_some_and(|same| json!(same) == args) && service.loaded(run) {
            return Ok(None);
        }
        let job = json!({"Label": label, "ProgramArguments": args, "StartInterval": 60,
            "RunAtLoad": true, "StandardOutPath": log, "StandardErrorPath": log});
        crate::startup::write_job(&plist, &job.to_string(), Some(run), exists)?;
        service.reload(run, Duration::from_millis(200))?;
        return Ok(Some(format!("{said} ({label})")));
    }
    let name = format!("ouro-v2-minder-{}", crate::startup::unit_agent(agent));
    let units = home.join(".config/systemd/user");
    // systemd stops all a job started when the job ends, and `mind` may have started the daemon.
    let service = format!(
        "[Unit]\nDescription=Restarts {agent}'s ouro-v2 daemon when it freezes\n\n[Service]\nType=oneshot\nKillMode=process\nExecStart=\"{}\" mind --bundle \"{}\"\n",
        crate::startup::unit_path(exe)?,
        crate::startup::unit_path(bundle)?
    );
    let timer = format!(
        "[Unit]\nDescription=Looks at {agent}'s ouro-v2 daemon every minute\n\n[Timer]\nOnBootSec=1min\nOnUnitActiveSec=1min\n\n[Install]\nWantedBy=timers.target\n"
    );
    let files = [
        (format!("{name}.service"), service),
        (format!("{name}.timer"), timer),
    ];
    for (file, _) in &files {
        crate::startup::check_available(run, file, &units.join(file))?;
    }
    let service = units.join(&files[0].0);
    let exists = service.try_exists().map_err(|e| io(&service, e))?;
    if exists {
        let text = std::fs::read_to_string(&service).map_err(|e| e.to_string())?;
        let theirs = text
            .split_once(" mind --bundle \"")
            .and_then(|(_, rest)| rest.strip_suffix("\"\n"))
            .ok_or_else(|| format!("{} is not a minder job", service.display()))?;
        if theirs != crate::startup::unit_path(bundle)? {
            not_anothers(&format!("{name}.timer"), Some(theirs.into()), bundle)?;
        }
    }
    let timer_file = units.join(&files[1].0);
    if timer_file.try_exists().map_err(|e| e.to_string())?
        && std::fs::read_to_string(&timer_file).map_err(|e| e.to_string())? != files[1].1
    {
        return Err(format!("{} has different settings", timer_file.display()));
    }
    let written = |(file, text): &(String, String)| {
        std::fs::read_to_string(units.join(file)).is_ok_and(|now| now == *text)
    };
    let timer = format!("{name}.timer");
    if files.iter().all(written)
        && run("systemctl", &["--user", "is-enabled", &timer]).is_ok()
        && run("systemctl", &["--user", "is-active", &timer]).is_ok()
    {
        return Ok(None);
    }
    for (file, text) in files.iter().filter(|f| !written(f)) {
        let path = units.join(file);
        crate::startup::write_job(&path, text, None, exists && path == service)?;
    }
    run("systemctl", &["--user", "daemon-reload"])?;
    for (file, _) in &files {
        crate::startup::check_unit(run, file, &units.join(file))?;
    }
    run("systemctl", &["--user", "enable", "--now", &timer])?;
    Ok(Some(format!("{said} ({timer})")))
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static JOB_LOCK_COPY: RefCell<Option<std::sync::mpsc::Sender<std::fs::File>>> =
            const { RefCell::new(None) };
    }

    pub(super) fn copy_job_lock(file: &std::fs::File) {
        JOB_LOCK_COPY.with_borrow(|sender| {
            if let Some(sender) = sender {
                sender.send(file.try_clone().unwrap()).unwrap();
            }
        });
    }

    #[test]
    fn minder_job_lock_releases_with_a_copied_file_retained() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bundle) = (dir.path().join("home"), dir.path().join("me.ouro"));
        std::fs::create_dir_all(bundle.join("state")).unwrap();
        let path = bundle.join("state/minder-job.lock");
        let (sender, receiver) = std::sync::mpsc::channel();
        struct ResetCopy;
        impl Drop for ResetCopy {
            fn drop(&mut self) {
                JOB_LOCK_COPY.with_borrow_mut(|sender| *sender = None);
            }
        }
        JOB_LOCK_COPY.with_borrow_mut(|slot| *slot = Some(sender));
        let reset = ResetCopy;
        let copy = RefCell::new(None);
        let calls = Cell::new(0);
        let systemd = |_: &str, args: &[&str]| {
            calls.set(calls.get() + 1);
            if copy.borrow().is_none() {
                *copy.borrow_mut() = Some(receiver.try_recv().unwrap());
            }
            let observer = std::fs::File::open(&path).unwrap();
            assert!(matches!(
                observer.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            Ok(fragment(&home, args))
        };
        assert!(
            keep(
                &systemd,
                &home,
                "me",
                &bundle,
                Path::new("/opt/ouro-v2"),
                false,
            )
            .unwrap()
            .is_some()
        );
        drop(reset);
        assert!(calls.get() > 0);
        let copy = copy.into_inner().unwrap();
        let successor = std::fs::File::open(&path).unwrap();
        successor.try_lock().unwrap();
        drop(copy);
        let observer = std::fs::File::open(&path).unwrap();
        assert!(matches!(
            observer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        successor.unlock().unwrap();
        observer.try_lock().unwrap();
        observer.unlock().unwrap();
    }

    /// A daemon that answers as told, a minute between looks, and what was done to it.
    #[derive(Default)]
    struct World {
        now: Cell<u64>,
        looks: RefCell<Vec<Look>>,
        state: RefCell<State>,
        did: RefCell<Vec<String>>,
        /// What each stop was told to leave behind.
        told: RefCell<Vec<(u64, String)>>,
    }

    impl World {
        fn see(&self, looks: Vec<Look>) -> Vec<Option<String>> {
            *self.looks.borrow_mut() = looks.into_iter().rev().collect();
            let mut said = Vec::new();
            while !self.looks.borrow().is_empty() {
                self.now.set(self.now.get() + 60_000);
                said.push(pass(self).map(|did| did.said));
            }
            said
        }
    }

    impl Host for World {
        fn now_ms(&self) -> u64 {
            self.now.get()
        }
        fn look(&self) -> Look {
            self.looks.borrow_mut().pop().unwrap()
        }
        fn state(&self) -> State {
            self.state.borrow().clone()
        }
        fn save(&self, state: &State) -> Result<(), String> {
            *self.state.borrow_mut() = state.clone();
            Ok(())
        }
        fn go_back(&self, commit: &str) -> Result<String, String> {
            self.did.borrow_mut().push(format!("go back from {commit}"));
            Ok("went back".into())
        }
        fn frozen(&self, _: u64) -> Result<Frozen, String> {
            Ok(Frozen {
                pid: 1,
                starter: Starter::Up,
            })
        }
        fn stop(&self, started: u64, _: u32, since: u64, why: &str) -> Result<(), String> {
            self.did.borrow_mut().push(format!("restart {started}"));
            self.told.borrow_mut().push((since, why.into()));
            Ok(())
        }
        fn start(&self, _: &Owed) -> Result<(), String> {
            Ok(())
        }
    }

    fn silent(started: u64) -> Look {
        let silent = Some("timed out".into());
        Look {
            started,
            silent,
            ..Look::default()
        }
    }

    fn answers(started: u64, ticked_ago: Option<u64>) -> Look {
        Look {
            started,
            commit: Some("abc".into()),
            ticked_ago,
            ..Look::default()
        }
    }

    #[test]
    fn a_daemon_is_said_to_be_frozen_only_since_the_first_look_that_found_it_so() {
        let moved = |moves| Look {
            progress: Some(Progress {
                moves,
                written_ago: 0,
                answered_before: Some(1000),
                ticked_before: Some(1000),
            }),
            ..silent(7)
        };
        let world = World::default();
        // The second look finds it slow, and from the third on it doesn't move.
        let said = world.see(vec![moved(1), moved(2), moved(2), moved(2)]);
        assert!(said[1].as_deref().unwrap().starts_with("slow, not frozen"));
        assert_eq!(*world.told.borrow(), [(180_000, "timed out".to_owned())]);
    }

    #[test]
    fn three_silent_minutes_restart_the_daemon_once() {
        let world = World::default();
        let said = world.see(vec![silent(7), silent(7), silent(7), silent(7)]);
        assert_eq!(*world.did.borrow(), ["restart 7"]);
        assert_eq!(*world.told.borrow(), [(60_000, "timed out".to_owned())]);
        let first = "frozen at look 1 of 3: timed out; it left no record of its progress";
        assert_eq!(said[0].as_deref(), Some(first));
        let restart = said[2].as_deref().unwrap();
        assert_eq!(
            restart,
            "frozen for 3 looks (timed out; it left no record of its progress); stopped process 1 and a new daemon answers"
        );
        assert_eq!(said[3].as_deref(), Some(first));
    }

    #[test]
    fn a_daemon_whose_timers_stopped_counts_as_frozen() {
        let world = World::default();
        let stuck = || answers(7, Some(STUCK_MS + 1));
        let said = world.see(vec![stuck(), stuck(), stuck()]);
        assert_eq!(*world.did.borrow(), ["restart 7"]);
        assert!(
            said[0]
                .as_deref()
                .unwrap()
                .contains("its timers last moved 300 s ago")
        );
    }

    #[test]
    fn a_busy_daemon_is_left_alone() {
        let world = World::default();
        // Slow enough to miss a look now and then, and timers late but moving: a long build.
        let busy = answers(7, Some(STUCK_MS));
        let said = world.see(vec![silent(7), silent(7), busy, silent(7), silent(7)]);
        assert!(world.did.borrow().is_empty(), "{said:?}");
        // Looks far apart, as on a Mac asleep, are not one silent stretch.
        let world = World::default();
        world.see(vec![silent(7), silent(7)]);
        world.now.set(world.now.get() + GAP_MS);
        world.see(vec![silent(7)]);
        assert!(world.did.borrow().is_empty());
    }

    #[test]
    fn a_version_that_freezes_twice_in_ten_minutes_is_put_back() {
        let world = World::default();
        let frozen = |started| {
            vec![
                answers(started, Some(0)),
                silent(started),
                silent(started),
                silent(started),
            ]
        };
        world.see(frozen(1));
        world.see(frozen(2));
        assert_eq!(
            *world.did.borrow(),
            ["restart 1", "go back from abc", "restart 2"]
        );
        // Ten minutes on, the same build freezing again is only restarted.
        world.now.set(world.now.get() + AGAIN_MS);
        world.see(frozen(3));
        assert_eq!(world.did.borrow().last().unwrap(), "restart 3");
        assert_eq!(world.did.borrow().len(), 4);
    }

    #[test]
    pub(crate) fn minder_compatibility_keeps_the_build_that_can_read_saved_work() {
        use crate::schema_compatibility::fixture as data;

        struct Disk<'a> {
            world: World,
            dir: &'a Path,
        }
        impl Host for Disk<'_> {
            fn now_ms(&self) -> u64 {
                self.world.now_ms()
            }
            fn look(&self) -> Look {
                let mut look = self.world.look();
                look.commit = Some(Record::read(&data::main(self.dir)).unwrap().commit);
                look
            }
            fn state(&self) -> State {
                self.world.state()
            }
            fn save(&self, state: &State) -> Result<(), String> {
                self.world.save(state)
            }
            fn frozen(&self, started: u64) -> Result<Frozen, String> {
                self.world.frozen(started)
            }
            fn go_back(&self, _: &str) -> Result<String, String> {
                previous::kept_is_older(self.dir)?;
                let (out, text) = previous::go_back(self.dir, self.now_ms(), None);
                out.error.map_or(Ok(text.clone()), |_| Err(text))
            }
            fn stop(&self, started: u64, pid: u32, since: u64, why: &str) -> Result<(), String> {
                self.world.stop(started, pid, since, why)
            }
            fn start(&self, owed: &Owed) -> Result<(), String> {
                self.world.start(owed)
            }
        }
        for migrated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = data::prepare(dir.path(), migrated);
            let host = Disk {
                world: World::default(),
                dir: dir.path(),
            };
            let mut last = String::new();
            for started in [1, 2] {
                for _ in 0..LOOKS {
                    host.world.now.set(host.world.now.get() + 60_000);
                    host.world.looks.borrow_mut().push(silent(started));
                    last = pass(&host).unwrap().said;
                }
            }
            let actual = Record::read(&data::main(dir.path())).unwrap();
            if migrated {
                assert_eq!(actual.tag.as_deref(), Some(data::NEW));
                assert!(last.contains("stays on it"), "{last}");
                assert!(crate::schema_compatibility::refused(&last), "{last}");
                data::assert_readable(&db, ouro_arc::SCHEMA_VERSION);
            } else {
                assert_eq!(actual.tag.as_deref(), Some(data::OLD));
                data::assert_readable(&db, ouro_arc::SCHEMA_VERSION - 1);
            }
        }
    }

    #[test]
    fn a_daemon_stopped_on_purpose_stays_stopped() {
        let world = World::default();
        let said = world.see(vec![
            silent(7),
            silent(7),
            Look::default(),
            Look::default(),
            silent(9),
            Look::default(),
        ]);
        assert!(world.did.borrow().is_empty());
        assert_eq!(said[2], None);
        assert_eq!(world.state().silent, 0);
    }

    /// An agent whose daemon is a socket of this test's, looked at by the real [`Here`]. Only
    /// `ps`, `kill`, `launchctl` and the like are stood in for, by `run`.
    struct Agent {
        dir: tempfile::TempDir,
        /// Taken when the daemon is killed.
        listener: RefCell<Option<std::net::TcpListener>>,
        now: Cell<u64>,
        ran: RefCell<Vec<String>>,
        /// The daemon's command line, or none when its pid is another program's by now.
        command: Option<&'static str>,
        /// What `ouro-v2 up` answers.
        up: Result<(), &'static str>,
        /// The systemd unit the daemon runs in, its `Restart=`, and whether it is the daemon's own.
        unit: Option<(&'static str, &'static str, bool)>,
        user_unit: bool,
        after_kill: &'static str,
        /// Whether a LaunchAgent runs it.
        launchd: bool,
        /// Whether `up` starts one that answers.
        revive: Cell<bool>,
        /// Whether it is still there after a kill, as one waiting for a disk is.
        lingers: Cell<bool>,
        gone_at_kill: bool,
    }

    const WELL: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    const PLAIN: &str = "/opt/ouro-v2 up --foreground --bundle BUNDLE --lane outward";

    impl Agent {
        fn new(command: Option<&'static str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("me.ouro/state")).unwrap();
            std::fs::create_dir_all(dir.path().join("bin")).unwrap();
            let agent = Self {
                dir,
                listener: RefCell::default(),
                now: Cell::new(1_700_000_000_000),
                ran: RefCell::default(),
                command,
                up: Ok(()),
                unit: None,
                user_unit: true,
                after_kill: "ActiveState=activating\nResult=signal\nMainPID=0\n",
                launchd: false,
                revive: Cell::new(false),
                lingers: Cell::new(false),
                gone_at_kill: false,
            };
            agent.start(7);
            agent
        }

        fn bundle(&self) -> PathBuf {
            self.dir.path().join("me.ouro")
        }

        fn bin(&self) -> PathBuf {
            self.dir.path().join("bin")
        }

        fn stop(&self) {
            let mut desc = read_descriptor(&self.bundle()).unwrap();
            // Like restart_cli's fixtures, use a refused endpoint outside the ephemeral pool.
            desc.addr = "127.0.0.1:1".into();
            ouro_daemon::write_descriptor(&self.bundle(), &desc).unwrap();
            self.listener.borrow_mut().take();
        }

        /// Starts a daemon that listens and never answers.
        fn start(&self, started: u64) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let desc = ouro_daemon::DaemonDescriptor {
                // One that is alive for the length of the test.
                pid: std::process::id(),
                addr: listener.local_addr().unwrap().to_string(),
                token: "t".into(),
                agent: "me".into(),
                started_at_ms: started,
                process_start_token: None,
                sense_socket: None,
                sense_socket_id: None,
            };
            ouro_daemon::write_descriptor(&self.bundle(), &desc).unwrap();
            *self.listener.borrow_mut() = Some(listener);
        }

        fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
            let pid = std::process::id();
            let bundle = self.bundle();
            let command = self
                .command
                .map(|c| c.replace("BUNDLE", &bundle.to_string_lossy()));
            match (program, args) {
                ("ps", ["-axww", ..]) => Ok(command.map_or(String::new(), |c| {
                    format!("{pid} {}\n", c.split(' ').next().unwrap())
                })),
                ("ps", _) => Ok(format!("{pid} {}\n", command.unwrap())),
                ("cat", _) => self.unit.map_or(Err("no /proc".into()), |(unit, ..)| {
                    let slice = if self.user_unit {
                        "user.slice/user@501.service/app.slice"
                    } else {
                        "system.slice"
                    };
                    Ok(format!("0::/{slice}/{unit}\n"))
                }),
                ("systemctl", _) => {
                    let (unit, restart, own) = self.unit.unwrap();
                    assert_eq!(args.contains(&"--user"), self.user_unit);
                    assert_eq!(args.last(), Some(&unit));
                    if !args.contains(&"show") {
                        if args.contains(&"reset-failed") {
                            self.ran.borrow_mut().push("reset-failed".into());
                        } else {
                            let verb = args[args.len() - 3];
                            assert!(["start", "restart"].contains(&verb), "{args:?}");
                            self.ran.borrow_mut().push(verb.into());
                            self.start(8);
                            self.answer(WELL);
                        }
                        return Ok(String::new());
                    }
                    if self.listener.borrow().is_none() {
                        return Ok(format!("Restart={restart}\n{}", self.after_kill));
                    }
                    let main = if own { pid } else { 1 };
                    Ok(format!("Restart={restart}\nMainPID={main}\n"))
                }
                ("id", _) => Ok("501".into()),
                ("plutil", [.., path]) if self.launchd && path.ends_with("v2.me.plist") => {
                    let args = ["/opt/ouro-v2", "up", "--bundle", &bundle.to_string_lossy()];
                    Ok(json!({"ProgramArguments": args}).to_string())
                }
                ("launchctl", ["print", _]) if self.launchd => Ok(String::new()),
                ("launchctl", ["kickstart", _]) if self.launchd => {
                    self.ran.borrow_mut().push("kickstart".into());
                    self.start(8);
                    self.answer(WELL);
                    Ok(String::new())
                }
                ("kill", _) => {
                    if !self.lingers.get() {
                        self.stop();
                    }
                    self.ran
                        .borrow_mut()
                        .push(format!("{program} {}", args.join(" ")));
                    if self.gone_at_kill {
                        return Err("no such process".into());
                    }
                    Ok(String::new())
                }
                (_, ["restart", ..]) => {
                    self.ran.borrow_mut().push("restart".into());
                    self.start(self.now.get() + 1);
                    self.answer(WELL);
                    Ok(String::new())
                }
                (_, ["up", ..]) => {
                    self.ran.borrow_mut().push("up".into());
                    if self.revive.get() {
                        self.start(8);
                        self.answer(WELL);
                    }
                    self.up.map(|()| String::new()).map_err(Into::into)
                }
                _ => Err("none here".into()),
            }
        }

        /// One look, a minute after the last.
        fn look(&self) -> Option<Did> {
            self.now.set(self.now.get() + 60_000);
            self.look_now()
        }

        fn look_now(&self) -> Option<Did> {
            self.look_with(&|program, args| self.run(program, args))
        }

        fn look_with(&self, run: Runner<'_>) -> Option<Did> {
            self.here(run, |here| pass(here))
        }

        fn here<T>(&self, run: Runner<'_>, act: impl FnOnce(&Here<'_>) -> T) -> T {
            act(&Here {
                bundle: &self.bundle(),
                exe: self
                    .bin()
                    .join(format!("ouro-v2{}", std::env::consts::EXE_SUFFIX)),
                wait: Duration::from_millis(100),
                now: &|| self.now.get(),
                run,
                agents: self.dir.path().join("LaunchAgents"),
                pause: Duration::from_millis(1),
                comes_back: Duration::from_millis(50),
            })
        }

        fn state(&self) -> State {
            let text = std::fs::read_to_string(self.bundle().join("state/minder.json")).unwrap();
            serde_json::from_str(&text).unwrap()
        }

        /// What the daemon started at `started` last wrote of itself, by the next look: how often it
        /// had moved, and how many seconds ago it answered and its timers went round.
        fn wrote(&self, started: u64, moves: u64, answered_s: i64, ticked_s: i64) {
            let at = |s: i64| (self.now.get() + 60_000).saturating_add_signed(-s * 1000);
            let record = json!({"started_at_ms": started, "moves": moves,
                "answered_ms": at(answered_s), "ticked_ms": at(ticked_s), "written_ms": at(0)});
            let path = self.bundle().join("state/progress.json");
            std::fs::write(path, record.to_string()).unwrap();
        }

        /// It froze once already on the build tagged `tag`, a minute ago.
        fn froze_on(&self, tag: &str) {
            let commit = previous::fixture::commit(tag);
            let state = State {
                commit: commit.clone(),
                froze: vec![(self.now.get(), commit)],
                ..State::default()
            };
            let path = self.bundle().join("state/minder.json");
            std::fs::write(path, json!(state).to_string()).unwrap();
        }

        /// Answers every connection with `reply`, for as long as the test runs.
        fn answer(&self, reply: &'static str) {
            use std::io::{Read, Write};
            let listener = self.listener.borrow_mut().take().unwrap();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let _ = stream.read(&mut [0; 4096]);
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
        }
    }

    #[test]
    fn after_an_undo_the_daemon_runs_without_the_change() {
        let systemd = |user| Starter::Systemd {
            unit: "me.service".into(),
            user,
        };
        for (starter, starts, restarts) in [
            (Starter::Up, &["up"][..], &["restart"][..]),
            (Starter::Launchd, &["kickstart"], &["restart"]),
            // The limit the change can have used up is cleared first.
            (
                systemd(true),
                &["reset-failed", "start"],
                &["reset-failed", "restart"],
            ),
            (
                systemd(false),
                &["reset-failed", "start"],
                &["reset-failed", "restart"],
            ),
        ] {
            let agent = || {
                let mut agent = Agent::new(Some(PLAIN));
                agent.launchd = starter == Starter::Launchd;
                if let Starter::Systemd { user, .. } = starter {
                    agent.unit = Some(("me.service", "always", true));
                    agent.user_unit = user;
                }
                agent.revive.set(true);
                agent
            };
            let after = |agent: &Agent, armed, began| {
                let undo = Undo::ran("me", 7, starter.clone(), armed, began);
                agent
                    .here(&|program, args| agent.run(program, args), |here| {
                        here.start_after(&undo)
                    })
                    .unwrap()
            };
            let dead = agent();
            dead.listener.borrow_mut().take();
            let said = after(&dead, 10, 20).unwrap();
            assert!(said.contains("had stopped"), "{said}");
            assert_eq!(*dead.ran.borrow(), starts);

            // One that started before the change never read it; one that started since the undo ran
            // read what that put back.
            for (armed, began, did) in [(8, 20, &[][..]), (1, 6, &[]), (1, 20, restarts)] {
                let runs = agent();
                runs.answer(WELL);
                let said = after(&runs, armed, began);
                assert_eq!(said.is_some(), !did.is_empty(), "{said:?}");
                assert_eq!(*runs.ran.borrow(), did);
            }
        }
    }

    #[test]
    fn a_login_that_ends_the_minder_is_warned_of() {
        let says = |linger: &'static str| {
            only_logged_in(&move |program, _| match program {
                "id" => Ok("501\n".into()),
                _ => Ok(linger.into()),
            })
        };
        assert_eq!(says("Linger=yes\n"), "");
        assert!(says("Linger=no\n").contains("loginctl enable-linger"));
        assert!(only_logged_in(&|_, _| Err("no logind".into())).contains("enable-linger"));
    }

    #[test]
    fn a_daemon_that_answers_at_all_is_not_frozen() {
        // Too many callers, then a connection it closed without a word.
        for reply in [
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            "",
        ] {
            let agent = Agent::new(Some(PLAIN));
            agent.answer(reply);
            for _ in 0..4 {
                assert_eq!(agent.look(), None, "{reply:?}");
            }
            assert!(agent.ran.borrow().is_empty());
        }
    }

    #[test]
    fn a_starved_daemon_that_still_gets_somewhere_is_left_running() {
        let agent = Agent::new(Some(PLAIN));
        previous::fixture::install(&agent.bin(), "v2-alpha.47");
        previous::fixture::install(&agent.bin(), "v2-alpha.48");
        // One more freeze would put the older build back.
        agent.froze_on("v2-alpha.48");
        agent.wrote(7, 10, 40, 40);
        agent.look();
        for look in 1..8 {
            // It misses one look in two, and answers each question after its asker gave up.
            agent.wrote(7, 10 + look / 2, 90, 200);
            agent.look();
        }
        assert!(agent.ran.borrow().is_empty(), "{:?}", agent.ran.borrow());
        assert_eq!(previous::fixture::tag(&agent.bin()), "v2-alpha.48");
        agent.wrote(7, 20, 90, 100);
        let slow = agent.look().unwrap();
        assert_eq!(
            slow.said,
            "slow, not frozen, so this is look 1 of 3 again: timed out (per read); it moved on 7 \
             times since the look before, and last answered 90 s ago, by its record of 0 s ago"
        );
        assert!(!slow.failed);
        // Then it freezes, and is stopped on the second look without a move.
        assert_eq!(
            agent.look().unwrap().said,
            "frozen at look 2 of 3: timed out (per read); its record of 60 s ago shows no move \
             since the look before"
        );
        let stopped = agent.look().unwrap().said;
        assert!(
            stopped.starts_with("frozen for 2 looks after 4 slow ones (timed out")
                && stopped.contains("its record of 120 s ago shows no move"),
            "{stopped}"
        );
        assert!(agent.ran.borrow()[0].starts_with("kill"));
    }

    #[test]
    fn a_daemon_that_moves_without_answering_or_minding_its_timers_is_stopped_in_time() {
        // Its loops turn, as beside a deadlock or a busy loop, and one of the two is stuck. One
        // that answers nobody has left as many looks without an answer by then.
        for (mute, last, says) in [
            (true, 5, "it had answered nobody for 301 s"),
            (false, 6, "its timers had last moved 361 s before"),
        ] {
            let agent = Agent::new(Some(PLAIN));
            let mut said = String::new();
            for look in 1..=last {
                assert!(agent.ran.borrow().is_empty(), "stopped before look {look}");
                let ago = look * 60 + 1;
                let (answered, ticked) = if mute { (ago, 1) } else { (1, ago) };
                agent.wrote(7, u64::try_from(look).unwrap(), answered, ticked);
                said = agent.look().unwrap().said;
            }
            assert!(agent.ran.borrow()[0].starts_with("kill"), "{said}");
            let frozen = if mute { "1 look" } else { "2 looks" };
            assert!(
                said.starts_with(&format!("frozen for {frozen} after 3 slow ones"))
                    && said.contains(says),
                "{said}"
            );
        }
    }

    #[test]
    fn a_record_that_is_not_written_any_more_is_not_called_silence_towards_callers() {
        let agent = Agent::new(Some(PLAIN));
        agent.wrote(7, 1, 1, 1);
        for look in 1..=3 {
            assert!(agent.ran.borrow().is_empty());
            let said = agent.look().unwrap().said;
            let ago = format!("its record of {} s ago", (look - 1) * 60);
            assert!(said.contains(&ago), "{said}");
            assert!(!said.contains("answered nobody"), "{said}");
        }
        assert!(agent.ran.borrow()[0].starts_with("kill"));
    }

    /// What a daemon leaves behind by each look.
    type Leaves<'a> = &'a dyn Fn(&Agent, u64);

    #[test]
    fn a_record_that_shows_no_progress_never_puts_off_the_stop() {
        let none = |_: &Agent, _: u64| ();
        let garbled = |agent: &Agent, _: u64| {
            std::fs::write(agent.bundle().join("state/progress.json"), "{\"moves\":").unwrap();
        };
        // Left by the daemon before it, and one with times still to come.
        let anothers = |agent: &Agent, look: u64| agent.wrote(6, look, 1, 1);
        let ahead = |agent: &Agent, look: u64| agent.wrote(7, look, -3600, 1);
        let records: [(Leaves<'_>, &str); 4] = [
            (&none, "no record of its progress"),
            (&garbled, "no record of its progress"),
            (&anothers, "no record of its progress"),
            (&ahead, "it had answered nobody"),
        ];
        for (write, says) in records {
            let agent = Agent::new(Some(PLAIN));
            for look in 1..=3 {
                assert!(agent.ran.borrow().is_empty());
                write(&agent, look);
                let said = agent.look().unwrap().said;
                assert!(look == 1 || said.contains(says), "{said}");
            }
            assert!(agent.ran.borrow()[0].starts_with("kill"), "{says}");
        }
    }

    #[test]
    fn a_process_that_is_not_its_daemon_puts_no_build_back() {
        let agent = Agent::new(None);
        previous::fixture::install(&agent.bin(), "v2-alpha.47");
        previous::fixture::install(&agent.bin(), "v2-alpha.48");
        agent.froze_on("v2-alpha.48");
        let before = agent.state().froze;
        agent.look();
        agent.look();
        let third = agent.look().unwrap();
        assert!(third.failed, "{third:?}");
        assert!(
            third.said.contains("nothing was stopped: process"),
            "{third:?}"
        );
        assert!(agent.ran.borrow().is_empty());
        assert_eq!(previous::fixture::tag(&agent.bin()), "v2-alpha.48");
        assert_eq!(agent.state().froze, before, "it counts as no freeze");
    }

    #[test]
    fn it_goes_back_once_and_never_to_the_newer_build() {
        let agent = Agent::new(Some(PLAIN));
        previous::fixture::install(&agent.bin(), "v2-alpha.47");
        previous::fixture::install(&agent.bin(), "v2-alpha.48");
        agent.froze_on("v2-alpha.48");
        let third = || {
            agent.look();
            agent.look();
            agent.look().unwrap().said
        };
        let said = third();
        assert!(
            said.contains("went from v2-alpha.48 to v2-alpha.47"),
            "{said}"
        );
        assert_eq!(previous::fixture::tag(&agent.bin()), "v2-alpha.47");
        // The older one freezes twice as well.
        agent.start(8);
        agent.froze_on("v2-alpha.47");
        let said = third();
        assert!(said.contains("stays on it: v2-alpha.48"), "{said}");
        assert_eq!(previous::fixture::tag(&agent.bin()), "v2-alpha.47");
        assert!(previous::hold(&agent.bin(), agent.now.get()).is_some());
    }

    #[test]
    fn looks_seconds_apart_count_once() {
        let agent = Agent::new(Some(PLAIN));
        let first = agent.look().unwrap().said;
        assert!(first.starts_with("frozen at look 1 of 3"), "{first}");
        for _ in 0..4 {
            agent.now.set(agent.now.get() + 5_000);
            let said = agent.look_now().unwrap().said;
            assert!(said.contains("not counted"), "{said}");
        }
        // 60 s after the first, whatever was typed meanwhile.
        agent.now.set(agent.now.get() + 40_000);
        let second = agent.look_now().unwrap().said;
        assert!(second.starts_with("frozen at look 2 of 3"), "{second}");
        assert!(agent.ran.borrow().is_empty());
        // A clock set back starts the count again.
        agent.now.set(agent.now.get() - 3_600_000);
        let said = agent.look_now().unwrap().said;
        assert!(said.starts_with("frozen at look 1 of 3"), "{said}");
    }

    #[test]
    fn a_daemon_nothing_would_start_again_is_left_running() {
        let own = "/opt/ouro-v2 up --foreground --bundle BUNDLE --lane outward --addr 127.0.0.1:9";
        let mut agent = Agent::new(Some(own));
        // Its own service, which starts it once only; then another program's, which wouldn't notice.
        for unit in [
            ("me.service", "no", true),
            ("cron.service", "always", false),
        ] {
            agent.unit = Some(unit);
            agent.look();
            agent.look();
            let third = agent.look().unwrap();
            assert!(third.failed, "{third:?}");
            assert!(third.said.contains("nothing would start"), "{third:?}");
            assert!(agent.ran.borrow().is_empty());
        }
    }

    #[test]
    fn a_daemon_its_own_systemd_service_runs_is_left_to_systemd() {
        // Even one with a plain `up`'s command: a second daemon would race systemd's.
        let mut agent = Agent::new(Some(PLAIN));
        agent.unit = Some(("me.service", "always", true));
        agent.look();
        agent.look();
        let third = agent.look().unwrap();
        assert!(
            third.said.contains("the one systemd (me.service) starts"),
            "{third:?}"
        );
        let ran = agent.ran.borrow();
        assert!(ran.len() == 1 && ran[0].starts_with("kill"), "{ran:?}");
    }

    #[test]
    fn the_minder_restarts_only_the_rate_limited_service_in_its_own_manager() {
        for user in [true, false] {
            let mut agent = Agent::new(Some(PLAIN));
            agent.unit = Some(("me.service", "always", true));
            agent.user_unit = user;
            agent.look();
            agent.look();
            assert!(agent.look().unwrap().failed);
            assert_eq!(
                agent.ran.borrow().len(),
                1,
                "let systemd finish its restart"
            );
            agent.after_kill = "ActiveState=failed\nResult=start-limit-hit\nMainPID=0\n";
            let retry = agent.look().unwrap();
            assert!(!retry.failed, "{retry:?}");
            assert_eq!(agent.ran.borrow()[1..], ["reset-failed", "start"]);
            assert_eq!(agent.state().owed, None);
            assert_eq!(agent.state().froze.len(), 1);
            assert_eq!(agent.look(), None);
        }
    }

    #[test]
    fn a_stopped_fixture_refuses_connections_when_its_old_address_is_still_in_use() {
        let agent = Agent::new(Some(PLAIN));
        // Keep the old port occupied deterministically, without racing a competing bind.
        let borrowed = agent.listener.borrow_mut().take().unwrap();
        let old_addr = borrowed.local_addr().unwrap().to_string();
        agent.run("kill", &[]).unwrap();
        let desc = read_descriptor(&agent.bundle()).unwrap();
        assert_ne!(desc.addr, old_addr);
        assert!(!crate::nobody_listens(&old_addr));
        assert!(crate::nobody_listens(&desc.addr));
    }

    #[test]
    fn a_service_reset_before_a_failed_start_is_tried_again() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.unit = Some(("me.service", "always", true));
        agent.look();
        agent.look();
        assert!(agent.look().unwrap().failed);
        agent.after_kill = "ActiveState=failed\nResult=start-limit-hit\nMainPID=0\n";
        let at_reset = RefCell::new(None);
        let failed = agent
            .look_with(&|program, args| {
                if args.contains(&"reset-failed") {
                    at_reset.replace(Some(agent.state()));
                }
                if args.contains(&"start") {
                    return Err("manager unavailable".into());
                }
                agent.run(program, args)
            })
            .unwrap();
        assert!(failed.failed && failed.said.contains("manager unavailable"));
        // Losing the minder just after reset-failed must leave the same retry as a refused start.
        assert_eq!(at_reset.into_inner(), Some(agent.state()));
        agent.after_kill = "ActiveState=inactive\nResult=success\nMainPID=0\n";
        let retry = agent.look().unwrap();
        assert!(!retry.failed, "{retry:?}");
        assert_eq!(agent.ran.borrow()[1..], ["reset-failed", "start"]);
        assert_eq!(agent.state().owed, None);
    }

    #[test]
    fn the_minder_does_not_start_a_service_stopped_on_purpose() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.unit = Some(("me.service", "always", true));
        agent.after_kill = "ActiveState=inactive\nResult=success\nMainPID=0\n";
        agent.look();
        agent.look();
        assert!(agent.look().unwrap().failed);
        agent.after_kill = "ActiveState=failed\nResult=start-limit-hit\nMainPID=0\n";
        let refused = agent
            .look_with(&|program, args| {
                if args.contains(&"reset-failed") {
                    return Err("access denied".into());
                }
                agent.run(program, args)
            })
            .unwrap();
        assert!(refused.failed && refused.said.contains("access denied"));
        assert!(agent.state().owed.is_some());
        // `down` runs between clearing the limit and asking systemd to start.
        agent.look_with(&|program, args| {
            if args.contains(&"reset-failed") {
                ouro_daemon::remove_descriptor(&agent.bundle(), std::process::id());
            }
            agent.run(program, args)
        });
        assert_eq!(agent.look(), None);
        assert_eq!(agent.ran.borrow()[1..], ["reset-failed"]);
        assert_eq!(agent.state().owed, None);
    }

    #[test]
    fn a_daemon_launchd_runs_is_started_by_launchd() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.launchd = true;
        agent.look();
        agent.look();
        let third = agent.look().unwrap();
        assert!(
            !third.failed && third.said.contains("a new daemon answers"),
            "{third:?}"
        );
        assert_eq!(agent.ran.borrow()[1..], ["kickstart"]);
        assert_eq!(agent.state().froze.len(), 1);
        assert_eq!(agent.state().owed, None);
    }

    #[test]
    fn a_restart_that_failed_says_so_and_is_tried_until_it_works() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.up = Err("bad build");
        agent.look();
        agent.look();
        for _ in 0..3 {
            let said = agent.look().unwrap();
            assert!(said.failed, "{said:?}");
            assert!(
                said.said.contains("the new one didn't start: bad build"),
                "{said:?}"
            );
            assert!(agent.state().froze.is_empty(), "it counts as no freeze yet");
        }
        assert_eq!(agent.ran.borrow()[1..], ["up", "up", "up"], "one kill only");
        agent.up = Ok(());
        // `up` starts one that answers.
        agent.revive.set(true);
        let said = agent.look().unwrap();
        assert!(
            !said.failed && said.said.contains("a new daemon answers now"),
            "{said:?}"
        );
        assert_eq!(agent.state().froze.len(), 1);
        assert_eq!(agent.look(), None);
    }

    #[test]
    fn a_daemon_slow_to_die_is_still_brought_back() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.up = Err("one still runs");
        agent.lingers.set(true);
        agent.look();
        agent.look();
        assert!(agent.look().unwrap().failed);
        // It holds its port for one more look, and then it is gone.
        let said = agent.look().unwrap().said;
        assert!(said.starts_with("frozen at look 1 of 3"), "{said}");
        agent.stop();
        agent.up = Ok(());
        agent.revive.set(true);
        let said = agent.look().unwrap();
        assert!(
            !said.failed && said.said.contains("a new daemon answers now"),
            "{said:?}"
        );
    }

    #[test]
    fn the_minder_keeps_trying_when_a_slow_daemon_exits_during_the_second_kill() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.up = Err("one still runs");
        agent.lingers.set(true);
        let state = agent.bundle().join("state");
        let run = json!({"id": 1, "pid": std::process::id(), "started_at_ms": 7});
        let record = json!({"active": run, "last": null, "seen_panic": null});
        std::fs::write(state.join("daemon-run.json"), record.to_string()).unwrap();
        // Left by a minder that died before it killed anything; the daemon has run on since.
        let stale = json!({"run": 1, "since_ms": 1, "stopped_at_ms": 1, "why": "old"});
        std::fs::write(state.join("daemon-frozen.json"), stale.to_string()).unwrap();
        std::fs::write(state.join("daemon-running.lock"), "").unwrap();
        let note = || std::fs::read_to_string(state.join("daemon-frozen.json")).unwrap();
        let first_frozen = agent.now.get() + 60_000;
        for _ in 0..3 {
            agent.look();
        }
        let first = note();
        let noted: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(noted["since_ms"], first_frozen);
        agent.look();
        agent.look();
        agent.lingers.set(false);
        agent.gone_at_kill = true;
        let second = agent.look().unwrap();
        assert!(second.failed && second.said.contains("no such process"));
        assert_eq!(note(), first, "the first kill's note is what happened");
        agent.up = Ok(());
        agent.revive.set(true);
        let retry = agent.look().expect("still owes the first restart");
        assert!(!retry.failed, "{retry:?}");
        assert_eq!(agent.state().froze.len(), 1);
        assert_eq!(agent.state().owed, None);
    }

    #[test]
    fn a_daemon_taken_down_after_a_failed_restart_stays_down() {
        let mut agent = Agent::new(Some(PLAIN));
        agent.up = Err("bad build");
        for _ in 0..3 {
            agent.look();
        }
        let ran = agent.ran.borrow().len();
        // As `down` does.
        ouro_daemon::remove_descriptor(&agent.bundle(), std::process::id());
        assert_eq!(agent.look(), None);
        assert_eq!(agent.ran.borrow().len(), ran);
        assert_eq!(agent.state().owed, None);
    }

    #[test]
    fn nothing_is_stopped_when_the_minder_cannot_remember_it() {
        let agent = Agent::new(Some(PLAIN));
        agent.look();
        agent.look();
        // The next write fails, as on a full disk.
        std::fs::create_dir(agent.bundle().join("state/minder.json.new")).unwrap();
        let third = agent.look().unwrap();
        assert!(
            third.failed && third.said.contains("can't be written"),
            "{third:?}"
        );
        assert!(agent.ran.borrow().is_empty());
    }

    #[test]
    fn a_job_that_minds_another_agent_of_the_same_name_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bundle = |at: &str| {
            let bundle = dir.path().join(at).join("me.ouro");
            std::fs::create_dir_all(bundle.join("state")).unwrap();
            std::fs::write(bundle.join("agent.json"), "{}").unwrap();
            bundle
        };
        let (real, copy) = (bundle("real"), bundle("copy"));
        let exe = Path::new("/opt/ouro/ouro-v2");
        let on_mac = mac(&home);
        let on_linux =
            |_: &str, args: &[&str]| -> Result<String, String> { Ok(fragment(&home, args)) };
        let hosts: [(Runner<'_>, bool, &str); 2] = [
            (
                &on_mac,
                true,
                "Library/LaunchAgents/bot.ouro.v2.me.minder.plist",
            ),
            (
                &on_linux,
                false,
                ".config/systemd/user/ouro-v2-minder-me.service",
            ),
        ];
        for (run, mac, job) in hosts {
            keep(run, &home, "me", &real, exe, mac).unwrap();
            let before = std::fs::read_to_string(home.join(job)).unwrap();
            let refused = keep(run, &home, "me", &copy, exe, mac).unwrap_err();
            assert!(
                refused.contains("minds another agent of this name"),
                "{refused}"
            );
            assert_eq!(std::fs::read_to_string(home.join(job)).unwrap(), before);
        }
        // Once the other agent is gone, its job is free.
        std::fs::remove_dir_all(&real).unwrap();
        for (run, mac, _) in hosts {
            assert!(keep(run, &home, "me", &copy, exe, mac).unwrap().is_some());
        }
    }

    /// launchd, which loads a job once it is bootstrapped.
    fn mac(home: &Path) -> impl Fn(&str, &[&str]) -> Result<String, String> {
        let plist = home.join("Library/LaunchAgents/bot.ouro.v2.me.minder.plist");
        move |program: &str, args: &[&str]| -> Result<String, String> {
            match (program, args) {
                ("id", _) => Ok("501".into()),
                ("plutil", ["-convert", "json", ..]) => {
                    let text = std::fs::read_to_string(&plist).map_err(|e| e.to_string())?;
                    let job: serde_json::Value = serde_json::from_str(&text).unwrap();
                    Ok(job.to_string())
                }
                ("plutil", ["-convert", "xml1", "-o", to, from]) => std::fs::copy(from, to)
                    .map(|_| String::new())
                    .map_err(|e| e.to_string()),
                ("launchctl", ["print", target]) if target.ends_with(".minder") => {
                    std::fs::metadata(home_marker(&plist))
                        .map(|_| String::new())
                        .map_err(|e| e.to_string())
                }
                ("launchctl", ["bootstrap", ..]) => std::fs::write(home_marker(&plist), "")
                    .map(|_| String::new())
                    .map_err(|e| e.to_string()),
                ("launchctl", ["bootout", ..]) => Err("not loaded".into()),
                _ => Ok(String::new()),
            }
        }
    }

    fn home_marker(plist: &Path) -> PathBuf {
        plist.with_extension("loaded")
    }

    fn fragment(home: &Path, args: &[&str]) -> String {
        if let ["--user", "show", "--property=FragmentPath", "--value", name] = args {
            let path = home.join(".config/systemd/user").join(name);
            if path.exists() {
                return path.display().to_string();
            }
        }
        String::new()
    }

    #[test]
    fn a_minder_never_shadows_a_service_from_another_directory() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let bundle = home.join("me.ouro");
        std::fs::create_dir_all(bundle.join("state")).unwrap();
        for unit in ["ouro-v2-minder-me.service", "ouro-v2-minder-me.timer"] {
            let run = |_: &str, args: &[&str]| {
                Ok(if args.last() == Some(&unit) {
                    format!("/etc/systemd/user/{unit}")
                } else {
                    String::new()
                })
            };
            let why =
                keep(&run, home, "me", &bundle, Path::new("/opt/ouro-v2"), false).unwrap_err();
            assert!(why.contains(unit), "{why}");
            assert!(!home.join(".config/systemd/user").exists());
        }
        let offline = |_: &str, _: &[&str]| Err("no user manager".to_string());
        let why = keep(
            &offline,
            home,
            "me",
            &bundle,
            Path::new("/opt/ouro-v2"),
            false,
        )
        .unwrap_err();
        assert!(why.contains("no user manager"), "{why}");
        assert!(!home.join(".config/systemd/user").exists());
    }

    #[test]
    fn up_writes_the_minders_job_once() {
        let dir = tempfile::tempdir().unwrap();
        let (home, bundle) = (dir.path().join("home"), dir.path().join("me.ouro"));
        std::fs::create_dir_all(bundle.join("state")).unwrap();
        let exe = Path::new("/opt/ouro/ouro-v2");
        let run = mac(&home);
        let first = keep(&run, &home, "me", &bundle, exe, true).unwrap();
        assert!(first.unwrap().ends_with("(bot.ouro.v2.me.minder)"));
        let plist = home.join("Library/LaunchAgents/bot.ouro.v2.me.minder.plist");
        let job: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&plist).unwrap()).unwrap();
        assert_eq!(job["StartInterval"], 60);
        assert_eq!(
            job["ProgramArguments"],
            json!([exe, "mind", "--bundle", bundle])
        );
        assert_eq!(keep(&run, &home, "me", &bundle, exe, true), Ok(None));

        let systemd = RefCell::new(Vec::new());
        let run = |program: &str, args: &[&str]| {
            systemd
                .borrow_mut()
                .push(format!("{program} {}", args.join(" ")));
            let enabled = systemd.borrow().iter().any(|c| c.contains("enable --now"));
            match args {
                [_, "is-enabled", _] if !enabled => Err("disabled".into()),
                _ => Ok(fragment(&home, args)),
            }
        };
        let first = keep(&run, &home, "me", &bundle, exe, false).unwrap();
        assert!(first.unwrap().ends_with("(ouro-v2-minder-me.timer)"));
        let units = home.join(".config/systemd/user");
        let service = std::fs::read_to_string(units.join("ouro-v2-minder-me.service")).unwrap();
        assert!(
            service.contains("ExecStart=\"/opt/ouro/ouro-v2\" mind --bundle"),
            "{service}"
        );
        // Without it systemd stops the daemon `mind` started as soon as `mind` ends.
        assert!(service.contains("\nKillMode=process\n"), "{service}");
        let timer = std::fs::read_to_string(units.join("ouro-v2-minder-me.timer")).unwrap();
        assert!(timer.contains("OnUnitActiveSec=1min"), "{timer}");
        assert_eq!(keep(&run, &home, "me", &bundle, exe, false), Ok(None));
        let calls = systemd
            .borrow()
            .iter()
            .filter(|c| c.contains("enable --now"))
            .count();
        assert_eq!(calls, 1);
    }
}
