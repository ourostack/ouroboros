//! `ouro-v2 update --at-lull`: the launchd job a daemon starts once an hour while its agent's
//! `autoUpdate` is on ([`ouro_daemon::heart::launchd::submit_update`]). It installs a newer
//! `v2-*` release through the same [`updater::run_update`] as `ouro-v2 update`, and only at a
//! lull for ordinary releases: no turn running in any agent this install starts and no person messaging them for
//! [`QUIET_MS`]. After waiting [`FALLBACK_MS`] for a lull it installs at its next check, busy or
//! not. A verified priority fix takes that path at the next check, without the daily wait.
//! The new daemon goes on with the turns the restart cuts off. An agent on its way back from
//! a restart holds it either way, for up to [`BACK_LOOKS`]. Then it restarts each agent the old
//! build ran, checks the new build answers and that every doctor line that was green still is, and
//! puts the old binaries back when not.
//!
//! Before any of that the job keeps v1's `ouro` up to date where nothing else does
//! ([`crate::ouro_update`]).
//!
//! A release marked bad on GitHub ([`crate::bad_release`]) is passed over, and an install that is on
//! one goes back to the newest good one at its next check, without waiting for a lull.
//!
//! [`line`] is doctor's `update` line: what this install does, and red after a rollback.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState};
use crate::bad_release::BadRelease;
use crate::doctor_report::Line;
use crate::previous::{self, Hold};
use crate::{ExecResult, TOOL_NAME, failure, updater};
use ouro_core::{Clock, SystemClock};
use ouro_daemon::ControlClient;
use ouro_daemon::heart::launchd;
use ouro_daemon::installation::Record;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

// 15 min: coordinating session for #2979 12-22, the issue's unnamed N, long enough for a
// conversation to have paused and short enough for a lull most hours; guess, not measured.
pub(crate) const QUIET_MS: u64 = 15 * 60 * 1000;
// 24 h: Ari 12-22 in #2979 ("If none comes within 24h"), so a busy agent still updates daily;
// documented in the issue.
pub(crate) const FALLBACK_MS: u64 = 24 * 60 * 60 * 1000;
// 1 min: coordinating session for #2979 12-22, fine next to the 15-minute window; guess, not
// measured.
const LOOK_EVERY: Duration = Duration::from_secs(60);
// 60 looks: coordinating session for #2979 12-22, one hour, when the daemon starts the job
// again; derived from the hourly start.
const LOOKS: u32 = 60;
// 12 min: coordinating session for #2979 12-22, the restart job's own 11-minute wait for a
// daemon plus a minute for its senses; derived from restart_cli's COMES_BACK.
const SETTLE_LOOKS: u32 = 72;
// 10 s between checks of a restarted agent: coordinating session for #2979 12-22, so 72 of them
// make the 12 minutes above; guess, not measured.
const SETTLE_EVERY: Duration = Duration::from_secs(10);
// 12 looks, a minute apart: worker for #4279 12-28, the same 12 minutes SETTLE_LOOKS gives a
// restarted agent; derived from it. After that the update goes ahead, since a newer build may be
// what a daemon that can't start needs, and the agent is checked once the others are.
const BACK_LOOKS: u32 = 12;

/// One agent this install starts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Agent {
    pub name: String,
    pub root: PathBuf,
    /// `autoUpdate` in its agent.json; off when the bundle can't be read.
    pub auto_update: bool,
}

/// What an agent's daemon says now.
pub(crate) enum Live {
    /// No daemon runs, as when it is stopped or restarting: the next start runs whatever is
    /// installed.
    Down,
    /// Its `GET /v1/status`.
    Up(Value),
    /// One runs and could not be asked, so it may be busy.
    Unsure(String),
}

/// What one run of the job did.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Done {
    /// This agent's `autoUpdate` is off, which holds the binaries every agent here shares.
    Held(String),
    /// Someone went back to an older build.
    OnHold(Hold),
    UpToDate,
    /// The newest release is one that was put back; a newer one installs.
    KnownBad(String),
    /// No lull came while it looked; the daemon starts the job again within the hour.
    Waiting(String),
    /// Nothing was changed.
    Failed(String),
    Installed {
        tag: String,
        /// The agents it saw running the new build.
        checked: Vec<String>,
        /// The rest: stopped, or never back from a restart.
        unchecked: Vec<String>,
    },
    /// Off a release that is marked bad, with the agents seen on the older build and the rest.
    WentBack {
        back: WentBack,
        checked: Vec<String>,
        unchecked: Vec<String>,
    },
    RolledBack {
        tag: String,
        why: String,
    },
    /// The old build was put back and could not be seen running.
    Stuck {
        tag: String,
        from: String,
        why: String,
    },
}

/// The update that failed, for doctor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Failure {
    pub tag: String,
    /// The build it was put back to.
    pub from: String,
    pub at_ms: u64,
    pub why: String,
    pub rolled_back: bool,
    pub agents: Vec<String>,
    /// The failed release's commit; empty when a build before this field wrote it.
    #[serde(default)]
    pub commit: String,
}

/// A release the job has installed and is moving the agents onto.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Restarting {
    pub tag: String,
    pub commit: String,
    /// The commit of the build it replaced, which agents run until their restart.
    pub from: String,
    pub at_ms: u64,
    /// The job's process. The record means nothing once launchd's job is another, or none.
    pub pid: u32,
    /// `tag` is the build from before the update, which the job has put back.
    #[serde(default)]
    pub back: bool,
}

/// The release this machine's job is moving agents onto now.
pub(crate) fn restarting_now(home: Option<&Path>) -> Option<Restarting> {
    restarting(read_state(home), &ouro_daemon::heart::launchd::system)
}

/// The release the job is moving agents onto, by its own record in `state` and launchd's.
pub(crate) fn restarting(
    state: State,
    run: ouro_daemon::heart::launchd::Runner<'_>,
) -> Option<Restarting> {
    let now = state.restarting?;
    (launchd::update_pid(run) == Some(now.pid)).then_some(now)
}

/// A step back from a release that is marked bad.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct WentBack {
    pub bad: BadRelease,
    pub to: String,
}

/// A look for a release that got no answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct NoAnswer {
    pub at_ms: u64,
    pub why: String,
}

/// What the job keeps between runs, in `~/.ouro-cli/auto-update.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    #[serde(default)]
    pub restarting: Option<Restarting>,
    /// The newest release waiting for a lull.
    pub candidate: Option<String>,
    /// When the wait began, even if a newer release has since replaced the first.
    pub seen_ms: u64,
    pub failed: Option<Failure>,
    /// The other releases that failed here.
    #[serde(default)]
    pub failed_before: Vec<String>,
    /// What held the candidate at the last check.
    pub held: Option<String>,
    /// When that check was.
    #[serde(default)]
    pub looked_ms: u64,
    /// The release marked bad that this install is on, or else the newest one it passes over.
    #[serde(default)]
    pub marked: Option<BadRelease>,
    /// Kept until the mark is gone or another release is installed.
    #[serde(default)]
    pub went_back: Option<WentBack>,
    /// Set when the last look couldn't read the releases or a mark.
    #[serde(default)]
    pub no_answer: Option<NoAnswer>,
}

impl State {
    /// Whether the wait for a lull is over at `now`, so turns and messages no longer hold it.
    fn overdue(&self, now: u64) -> bool {
        now.saturating_sub(self.seen_ms) >= FALLBACK_MS
    }

    /// Every release that failed here, none of which is tried again.
    fn all_failed(&self) -> Vec<String> {
        let last = self.failed.as_ref().map(|f| f.tag.clone());
        self.failed_before.iter().cloned().chain(last).collect()
    }
}

/// The machine the job runs on; tests stand in a fake one.
pub(crate) trait Host {
    fn now_ms(&self) -> u64;
    fn pause(&self, time: Duration);
    /// Every agent whose LaunchAgent starts this install.
    fn agents(&self) -> Vec<Agent>;
    fn live(&self, agent: &Agent) -> Live;
    /// The newest release not marked bad, when it is newer than what is installed. From a build
    /// that is marked bad it is the newest one not in `failed`, whichever way that lies, and on
    /// `hold` one before it if there is any. On hold nothing else is left.
    fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String>;
    /// The marked releases the last [`Host::newer`] or [`Host::install`] met: what is installed,
    /// and newer ones.
    fn marked(&self) -> Vec<BadRelease> {
        Vec::new()
    }
    /// Whether release `tag` isn't marked bad any more. False when that couldn't be read.
    fn unmarked(&self, _tag: &str) -> bool {
        false
    }
    /// `tag`'s commit, when a change it adds after the commit `base` is a priority fix. Unknown
    /// metadata keeps the ordinary lull and daily fallback, and says why.
    fn priority(&self, _base: &str, _tag: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// The installed build: its release tag (or its commit) and its commit.
    fn installed(&self) -> Option<(String, String)>;
    /// Why updates wait, when someone went back to an older build.
    fn on_hold(&self) -> Option<Hold>;
    /// Installs the release [`Host::newer`] names, when there still is one, and returns its tag. With
    /// a `priority` tag and commit it installs only that build. The build it replaces is kept for
    /// [`Host::put_back`].
    fn install(
        &self,
        hold: bool,
        failed: &[String],
        priority: Option<(&str, &str)>,
    ) -> Result<Option<String>, String>;
    fn put_back(&self) -> Result<(), String>;
    /// Restarts `agent`'s daemon and senses, and returns once a new daemon answers.
    fn restart(&self, agent: &Agent) -> Result<(), String>;
    /// Whether launchd is to leave `agent` stopped, as after `ouro-v2 down`. Someone may still have
    /// started it by hand since.
    fn stopped(&self, agent: &Agent) -> bool;
    /// Whether a restart of `agent` is under way: its daemon is about to go, gone, or back with
    /// the job still to reload its senses.
    fn restarting(&self, agent: &Agent) -> bool;
    /// Whether `agent`'s daemon and its senses all run `commit`.
    fn runs(&self, agent: &Agent, commit: &str) -> bool;
    /// Doctor's lines for `agent`, by area and whether each is green, from the installed build.
    fn lines(&self, agent: &Agent) -> Option<Vec<(String, bool)>>;
    fn state(&self) -> State;
    fn save(&self, state: &State);
}

/// How many turns `status` says are running, when it says.
fn turns(status: &Value) -> Option<usize> {
    status["active_turns"].as_array().map(Vec::len)
}

/// The agents that run and those still not back after [`BACK_LOOKS`], when all can update now; or
/// everything that holds them. Once the wait is `overdue`, only an agent that doesn't answer or is
/// on its way back holds it. `back` counts the looks in a row that found each agent on its way
/// back.
fn at_lull(
    host: &dyn Host,
    agents: &[Agent],
    overdue: bool,
    back: &mut BTreeMap<String, u32>,
) -> Result<(Vec<Agent>, Vec<Agent>), String> {
    let now = host.now_ms();
    let mut holds = Vec::new();
    let (mut running, mut late) = (Vec::new(), Vec::new());
    for agent in agents {
        let name = &agent.name;
        let live = host.live(agent);
        let coming_back = match live {
            Live::Down => !host.stopped(agent),
            Live::Up(_) => host.restarting(agent),
            Live::Unsure(_) => false,
        };
        if coming_back {
            let looks = back.entry(name.clone()).or_default();
            *looks += 1;
            if *looks <= BACK_LOOKS {
                holds.push(format!("{name} is restarting or not answering yet"));
                continue;
            }
        } else if !matches!(live, Live::Unsure(_)) {
            back.remove(name);
        }
        let status = match live {
            Live::Down => {
                if coming_back {
                    late.push(agent.clone());
                }
                continue;
            }
            Live::Up(status) => status,
            Live::Unsure(why) => {
                holds.push(format!("{name} did not answer: {why}"));
                continue;
            }
        };
        running.push(agent.clone());
        match turns(&status) {
            Some(n) if n == 0 || overdue => {}
            Some(n) => holds.push(format!("{name} is running {n} turn(s)")),
            None => holds.push(format!("{name} does not say what it runs")),
        }
        if overdue {
            continue;
        }
        match status.get("last_inbound_ms").map(Value::as_u64) {
            Some(None) => {}
            Some(Some(at)) if now.saturating_sub(at) >= QUIET_MS => {}
            Some(Some(at)) => {
                let ago = now.saturating_sub(at) / 60_000;
                holds.push(format!("a person messaged {name} {ago} min ago"));
            }
            None => holds.push(format!(
                "{name} does not say when a person last messaged it"
            )),
        }
    }
    if holds.is_empty() {
        Ok((running, late))
    } else {
        Err(holds.join("; "))
    }
}

/// The areas of `lines` that are green, each with no red line.
fn green(lines: &[(String, bool)]) -> BTreeSet<String> {
    let red: BTreeSet<&String> = lines.iter().filter(|(_, ok)| !ok).map(|(a, _)| a).collect();
    lines
        .iter()
        .filter(|(area, _)| !red.contains(area))
        .map(|(area, _)| area.clone())
        .collect()
}

/// Why [`restart_onto`] stopped, and how many agents it had restarted by then (counting the
/// one it stopped at when it restarted that one).
#[derive(Debug)]
struct Halt {
    restarted: usize,
    why: String,
    /// The agent kept running a turn, so it was left alone: nothing says the build is bad.
    busy: bool,
}

/// Restarts each of `agents` onto `commit`, once none runs a turn unless it may `cut` turns off,
/// and waits until it runs that build with every area of `before` still green. Answers the names of
/// those it saw do so, which leaves out any that someone stopped.
/// An `earlier` build may not have an area yet.
fn restart_onto(
    host: &dyn Host,
    agents: &[(Agent, BTreeSet<String>)],
    commit: &str,
    cut: bool,
    earlier: bool,
) -> Result<Vec<String>, Halt> {
    let mut checked = Vec::new();
    for (done, (agent, before)) in agents.iter().enumerate() {
        match restart_one(host, agent, before, commit, cut, earlier) {
            Ok(true) => checked.push(agent.name.clone()),
            Ok(false) => {}
            Err(halt) => {
                return Err(Halt {
                    restarted: done + halt.restarted,
                    ..halt
                });
            }
        }
    }
    Ok(checked)
}

/// [`restart_onto`] for one agent: whether it was seen running `commit`, or was stopped. A daemon
/// that another restart started just before the binaries changed runs the build before, which says
/// nothing about `commit`, so it is restarted once more.
fn restart_one(
    host: &dyn Host,
    agent: &Agent,
    before: &BTreeSet<String>,
    commit: &str,
    cut: bool,
    earlier: bool,
) -> Result<bool, Halt> {
    // One started by hand runs the old build, so it is restarted and checked like any other.
    let stopped = || host.stopped(agent) && matches!(host.live(agent), Live::Down);
    let halt = |restarted, why| Halt {
        restarted,
        why,
        busy: false,
    };
    // Unless what is installed changed again since.
    let on_another = || {
        host.installed().is_some_and(|(_, now)| now == commit)
            && matches!(host.live(agent), Live::Up(status)
                if status["engine"]["commit"].as_str().is_some_and(|on| on != commit))
    };
    let mut why = String::new();
    'restart: for again in [false, true] {
        let mut idle = cut;
        for _ in 0..LOOKS {
            if idle {
                break;
            }
            idle = match host.live(agent) {
                Live::Down => true,
                Live::Up(status) => turns(&status) == Some(0),
                Live::Unsure(_) => false,
            };
            if !idle {
                host.pause(LOOK_EVERY);
            }
        }
        if !idle {
            return Err(Halt {
                busy: true,
                ..halt(0, format!("{} kept running a turn for an hour", agent.name))
            });
        }
        if stopped() {
            return Ok(false);
        }
        if let Err(e) = host.restart(agent) {
            if stopped() {
                return Ok(false);
            }
            // A failed restart may have stopped the daemon, so it counts as restarted.
            return Err(halt(1, format!("{} did not restart: {e}", agent.name)));
        }
        for look in 0..SETTLE_LOOKS {
            if look > 0 {
                host.pause(SETTLE_EVERY);
            }
            if !host.runs(agent, commit) {
                if !again && on_another() {
                    continue 'restart;
                }
                let build = commit.get(..12).unwrap_or(commit);
                why = format!("{} does not run build {build}", agent.name);
                continue;
            }
            let now = host.lines(agent);
            let lost: Vec<&String> = match &now {
                Some(lines) => {
                    let green = green(lines);
                    let known = |area: &String| !earlier || lines.iter().any(|(a, _)| a == area);
                    let lost = before.iter().filter(|a| !green.contains(*a) && known(a));
                    lost.collect()
                }
                None => before.iter().collect(),
            };
            if lost.is_empty() {
                return Ok(true);
            }
            let lost: Vec<&str> = lost.iter().map(|a| a.as_str()).collect();
            why = format!(
                "doctor's {} line(s) for {} turned red",
                lost.join(", "),
                agent.name
            );
        }
        break;
    }
    if stopped() {
        Ok(false)
    } else {
        Err(halt(1, why))
    }
}

/// Whether `agent` is down, or it or a sense of it says it runs another build than `commit`;
/// `None` when it never answers.
fn needs(host: &dyn Host, agent: &Agent, commit: &str) -> Option<bool> {
    for look in 0..SETTLE_LOOKS {
        if look > 0 {
            host.pause(SETTLE_EVERY);
        }
        match host.live(agent) {
            Live::Down => return Some(true),
            Live::Up(status) => {
                let on = status["engine"]["commit"].as_str();
                let senses = crate::doctor_build::behind(&status, commit);
                return Some(on.is_some_and(|on| on != commit) || !senses.is_empty());
            }
            Live::Unsure(_) => {}
        }
    }
    None
}

/// One run of the job: [`update`], keeping for doctor why a release still waits.
pub(crate) fn run(host: &dyn Host) -> Done {
    let done = update(host);
    let mut state = host.state();
    if state.candidate.is_some()
        && matches!(done, Done::Held(_) | Done::Waiting(_) | Done::Failed(_))
    {
        if !matches!(done, Done::Waiting(_)) || state.held.is_none() {
            state.held = Some(said(&done).0);
        }
        state.looked_ms = host.now_ms();
        host.save(&state);
    }
    done
}

/// Finds a newer release, waits up to an hour for a lull, installs it, restarts every agent here
/// and checks them, and puts the old build back when one fails.
fn update(host: &dyn Host) -> Done {
    // On hold it still leaves a build that is marked bad. One that someone installed by name stays.
    let hold = host.on_hold();
    let new_hold = || host.on_hold().filter(|now| Some(now) != hold.as_ref());
    let held = |agents: &[Agent]| {
        let off = agents.iter().find(|a| !a.auto_update);
        off.map(|a| Done::Held(a.name.clone()))
            .or_else(|| new_hold().map(Done::OnHold))
    };
    let none = || Done::Failed("no agent's LaunchAgent starts this install".into());
    let agents = host.agents();
    if let Some(done) = held(&agents) {
        return done;
    }
    if let Some(hold) = hold.clone().filter(|hold| hold.named.is_some()) {
        return Done::OnHold(hold);
    }
    if agents.is_empty() {
        return none();
    }
    let mut state = host.state();
    let end_wait = |mut state: State, done| {
        if state.candidate.take().is_some() {
            state.held = None;
            state.looked_ms = 0;
            host.save(&state);
        }
        done
    };
    let up_to_date = |state| end_wait(state, Done::UpToDate);
    let mark = |here: Option<&String>| {
        let marked = host.marked();
        let ours = marked.iter().find(|bad| Some(&bad.tag) == here);
        ours.or(marked.first()).cloned()
    };
    let here = host.installed().map(|(tag, _)| tag);
    let failed = state.all_failed();
    // Nor does the job install the release someone went back from.
    let from = hold.as_ref().map(|hold| hold.from.clone());
    let skip: Vec<String> = failed.iter().cloned().chain(from).collect();
    let found = host.newer(hold.is_some(), &skip);
    if found.is_ok() {
        let old = state.clone();
        state.no_answer = None;
        state.marked = mark(here.as_ref());
        // With a newer good release out, the look doesn't come to the mark it went back for.
        state.went_back = state
            .went_back
            .filter(|back| here.as_ref() == Some(&back.to) && !host.unmarked(&back.bad.tag));
        if state != old {
            host.save(&state);
        }
    }
    let tag = match found {
        Ok(Some(tag)) => tag,
        Ok(None) => {
            return match &hold {
                Some(hold) => Done::OnHold(hold.clone()),
                None => up_to_date(state),
            };
        }
        Err(e) => {
            state.no_answer = Some(NoAnswer {
                at_ms: host.now_ms(),
                why: e.clone(),
            });
            host.save(&state);
            return Done::Failed(format!("could not look for a release: {e}"));
        }
    };
    if failed.contains(&tag) {
        // The one that waited may have been marked since.
        return end_wait(state, Done::KnownBad(tag));
    }
    if state.candidate.as_deref() != Some(tag.as_str()) {
        // One installed by hand since the last look has ended its wait.
        let ended = state.candidate.as_deref().is_none_or(|old| {
            host.installed()
                .is_some_and(|(build, _)| !updater::is_newer(&build, old))
        });
        if ended {
            state.seen_ms = host.now_ms();
        }
        state.candidate = Some(tag.clone());
        host.save(&state);
    }
    // A marked build is left without waiting for a lull: each message it takes may be the next one
    // it loses.
    let leaving = state
        .marked
        .as_ref()
        .is_some_and(|bad| Some(&bad.tag) == here.as_ref());
    let priority = match host.installed() {
        // Nothing to ask: it doesn't wait for a lull anyway.
        _ if leaving => Ok(None),
        Some((installed, commit)) => {
            // One that failed here had these fixes, so only later ones are a reason to hurry.
            let failed = state.failed.as_ref();
            let base = failed
                .filter(|failed| updater::is_newer(&installed, &failed.tag))
                .map_or(commit, |failed| failed.commit.clone());
            if base.is_empty() {
                Err("which commit the failed update was built from is not known".into())
            } else {
                host.priority(&base, &tag)
            }
        }
        None => Err("the installed build could not be read".into()),
    };
    let urgent = priority.as_ref().ok().and_then(|commit| commit.clone());
    let urgent = urgent.map(|commit| (tag.clone(), commit));
    let hurry = leaving || urgent.is_some();
    let mut look = 0;
    let mut back = BTreeMap::new();
    let (names, (running, late)) = loop {
        let agents = host.agents();
        if let Some(done) = held(&agents) {
            return done;
        }
        if agents.is_empty() {
            return none();
        }
        let why = match at_lull(
            host,
            &agents,
            hurry || state.overdue(host.now_ms()),
            &mut back,
        ) {
            Ok(found) => {
                let names: Vec<String> = agents.into_iter().map(|a| a.name).collect();
                break (names, found);
            }
            Err(why) => why,
        };
        let why = match &priority {
            Err(error) => format!("{why}; priority not verified: {error}"),
            _ => why,
        };
        state.held = Some(why.clone());
        state.looked_ms = host.now_ms();
        host.save(&state);
        if look + 1 >= LOOKS {
            return Done::Waiting(format!("{tag} waits for a lull: {why}"));
        }
        look += 1;
        host.pause(LOOK_EVERY);
    };
    let cut = hurry || state.overdue(host.now_ms());
    // Those that answered at the lull, without asking again: one that has begun to restart since
    // is checked like the rest.
    let running: Vec<(Agent, BTreeSet<String>)> = running
        .into_iter()
        .map(|a| {
            let mut before = host.lines(&a).map(|l| green(&l)).unwrap_or_default();
            // `ouro` is another program: how it does says nothing about this build.
            before.remove(crate::ouro_update::AREA);
            // So does a download this Mac waits for.
            before.remove("tools");
            // And a permission or an app these two need.
            before.remove("whereabouts");
            before.remove("read_chat");
            // And BlueBubbles, which updates itself.
            before.remove(crate::doctor_bluebubbles::AREA);
            // And this job's own line, which turns red to say that it went back.
            before.remove("update");
            // And a turn the restart cuts off for good.
            if cut {
                before.remove("work");
            }
            // This one goes when macOS clears its crash reports away.
            before.remove(crate::launchd_check::MACOS_KILLS);
            (a, before)
        })
        .collect();
    let Some((from, from_commit)) = host.installed() else {
        return Done::Failed("the installed build could not be read".into());
    };
    // Someone may have gone back to an older build, or installed another, since the lull or during
    // the download, so both look again.
    if let Some(hold) = new_hold() {
        return Done::OnHold(hold);
    }
    let pinned = urgent.as_ref().map(|(tag, commit)| (&**tag, &**commit));
    let installed = host.install(hold.is_some(), &skip, pinned);
    // The build it leaves, or the one that waited, may have been marked during the wait.
    state.marked = mark(Some(&from));
    let tag = match installed {
        Ok(Some(tag)) => tag,
        Ok(None) => return up_to_date(state),
        Err(e) => {
            return new_hold().map_or_else(
                || Done::Failed(format!("could not install {tag}: {e}")),
                Done::OnHold,
            );
        }
    };
    // If it is put back for now, this is the one that waits.
    state.candidate = Some(tag.clone());
    let build = host.installed();
    if let Some((_, commit)) = &build {
        state.restarting = Some(Restarting {
            tag: tag.clone(),
            commit: commit.clone(),
            from: from_commit.clone(),
            at_ms: host.now_ms(),
            pid: std::process::id(),
            back: false,
        });
        host.save(&state);
    }
    let earlier = updater::is_newer(&tag, &from);
    let checked = match &build {
        Some((_, commit)) => restart_onto(host, &running, commit, cut, earlier),
        None => Err(Halt {
            restarted: 0,
            why: format!("{tag} was installed and its build could not be read"),
            busy: false,
        }),
    };
    let halt = match checked {
        Ok(mut checked) => {
            let left = state
                .marked
                .clone()
                .filter(|bad| earlier && bad.tag == from);
            let went_back = left.map(|bad| WentBack {
                bad,
                to: tag.clone(),
            });
            // One that failed here is still not tried again, nor an older one if a mark sends this
            // Mac back. The build it leaves has worked here since.
            let mut failed_before = state.all_failed();
            let newer = |f: &Failure| f.tag != from && updater::is_newer(&tag, &f.tag);
            let failed = state.failed.filter(newer);
            let last = failed.as_ref().map(|f| &f.tag);
            failed_before.retain(|one| *one != tag && *one != from && Some(one) != last);
            state = State {
                restarting: state.restarting,
                marked: state.marked,
                went_back: went_back.clone(),
                failed,
                failed_before,
                ..State::default()
            };
            host.save(&state);
            // One that didn't run before says nothing against this build when it doesn't now, so
            // it never puts the build back.
            for agent in late {
                let commit = build.as_ref().map_or("", |(_, commit)| commit);
                checked.extend(
                    restart_onto(host, &[(agent, BTreeSet::new())], commit, cut, earlier)
                        .unwrap_or_default(),
                );
            }
            state.restarting = None;
            host.save(&state);
            let mut unchecked = names;
            unchecked.retain(|name| !checked.contains(name));
            if let Some(back) = went_back {
                return Done::WentBack {
                    back,
                    checked,
                    unchecked,
                };
            }
            return Done::Installed {
                tag,
                checked,
                unchecked,
            };
        }
        Err(halt) => halt,
    };
    if let (Some((_, ours)), Some((other, theirs))) = (&build, host.installed())
        && *ours != theirs
    {
        return Done::Waiting(format!(
            "{other} was installed over {tag} while the job checked it, so the job left it there"
        ));
    }
    let mut left = Vec::new();
    let back = host
        .put_back()
        .and_then(|()| match host.installed() {
            Some((_, commit)) if commit == from_commit => Ok(()),
            _ => Err(format!("{from} is not what is installed")),
        })
        .and_then(|()| {
            state.restarting = Some(Restarting {
                tag: from.clone(),
                commit: from_commit.clone(),
                from: build.as_ref().map_or_else(String::new, |b| b.1.clone()),
                at_ms: host.now_ms(),
                pid: std::process::id(),
                back: true,
            });
            host.save(&state);
            // A build that failed is not left running until its turns end.
            let cut = cut || !halt.busy;
            let ran = running.iter().map(|(agent, _)| (agent, false));
            let all = ran.chain(late.iter().map(|agent| (agent, true)));
            for (at, (agent, late)) in all.enumerate() {
                // The rest still run the old build, unless a restart of their own put them on the
                // new one. One that never answers may hang because of a build that failed; else it
                // may be at work on the old one.
                if at >= halt.restarted {
                    match needs(host, agent, &from_commit) {
                        Some(true) => {}
                        Some(false) => continue,
                        None if !halt.busy => {}
                        None => {
                            left.push(format!("{} didn't say which build it runs", agent.name));
                            continue;
                        }
                    }
                }
                let down = || matches!(host.live(agent), Live::Down);
                let was_down = down();
                let one = [(agent.clone(), BTreeSet::new())];
                match restart_onto(host, &one, &from_commit, cut, true) {
                    Err(halt) if halt.busy => {
                        left.push(format!("{}, so it was left on {tag}", halt.why));
                    }
                    // The new build may have been what started a late one, and nothing says that
                    // build failed.
                    Err(why) if late && halt.busy => left.push(why.why),
                    // A late one that still doesn't start is as it was before.
                    Err(halt) if !(late && was_down && down()) => return Err(halt.why),
                    _ => {}
                }
            }
            Ok(())
        });
    state.restarting = None;
    let why = [vec![halt.why], left].concat().join("; ");
    if halt.busy && back.is_ok() {
        // The build was never judged: it is tried again at the next lull.
        let why = format!("{tag} was put back for now: {why}");
        state.held = Some(why.clone());
        host.save(&state);
        return Done::Waiting(why);
    }
    let failed = Failure {
        tag: tag.clone(),
        from: from.clone(),
        at_ms: host.now_ms(),
        why: match &back {
            Ok(()) => why.clone(),
            Err(e) => format!("{why}; putting {from} back: {e}"),
        },
        rolled_back: back.is_ok(),
        agents: running
            .iter()
            .map(|(a, _)| a)
            .chain(&late)
            .map(|a| a.name.clone())
            .collect(),
        commit: build.map_or_else(String::new, |(_, commit)| commit),
    };
    state = State {
        seen_ms: state.seen_ms,
        failed: Some(failed.clone()),
        failed_before: failed_before(state.all_failed(), &tag),
        marked: state.marked,
        went_back: state.went_back,
        ..State::default()
    };
    host.save(&state);
    match back {
        Ok(()) => Done::RolledBack { tag, why },
        Err(_) => Done::Stuck {
            tag,
            from,
            why: failed.why,
        },
    }
}

/// The releases that failed here before `tag` did.
fn failed_before(mut all: Vec<String>, tag: &str) -> Vec<String> {
    all.retain(|one| one != tag);
    all
}

/// Why the last look for a release got no answer, for doctor and `status`.
pub(crate) fn no_answer(state: &State) -> Option<String> {
    state.no_answer.as_ref().map(|no| {
        let at = ouro_arc::format_iso8601_utc(no.at_ms);
        format!(
            "at {at} it couldn't check for a newer release or a bad-release mark, so nothing changed: {}",
            no.why
        )
    })
}

/// The commands that put `from` back by hand, unless it is what is `installed`, and restart each
/// agent.
fn recovery(failed: &Failure, installed: Option<&str>) -> String {
    let mut steps = Vec::new();
    if installed != Some(failed.from.as_str()) || failed.agents.is_empty() {
        steps.push(format!("`{TOOL_NAME} update --version {}`", failed.from));
    }
    steps.extend(
        failed
            .agents
            .iter()
            .map(|a| format!("`{TOOL_NAME} restart --agent {a}`")),
    );
    steps.join(", then ")
}

/// What held the release that waits at the last check.
fn last_check(state: &State) -> String {
    let at = ouro_arc::format_iso8601_utc(state.looked_ms);
    state.held.as_ref().map_or_else(String::new, |why| {
        format!(". At the last check, {at}: {why}")
    })
}

/// Which release waits, since when, what held it at the last check, and when turns and messages
/// stop holding it. Nothing once a build as new is installed, whoever installed it.
fn waiting(installed: Option<&str>, state: &State) -> Option<String> {
    let tag = state.candidate.as_deref()?;
    if !updater::is_newer(installed?, tag) {
        return None;
    }
    let at = ouro_arc::format_iso8601_utc;
    let held = last_check(state);
    Some(format!(
        "{tag} has waited to install since {}{held}. From {}, running turns and messages no longer hold it; `{TOOL_NAME} update` installs it now",
        at(state.seen_ms),
        at(state.seen_ms + FALLBACK_MS)
    ))
}

/// Doctor's `update` line for an agent whose `autoUpdate` is `on`, on an install whose build is
/// `installed` (its tag) and is on `hold` when someone went back to it, from what the job kept in
/// `state`.
pub(crate) fn line(on: bool, installed: Option<&str>, state: &State, hold: Option<&Hold>) -> Line {
    let green = |says: &str| Line::green("update", says.to_string());
    if !cfg!(target_os = "macos") {
        return green(&format!(
            "updates only by hand here, since automatic updates run under macOS launchd: run `{TOOL_NAME} update`"
        ));
    }
    let no_answer = no_answer(state);
    let also = no_answer
        .as_ref()
        .map_or_else(String::new, |no| format!(". {no}"));
    let went_back = state
        .went_back
        .as_ref()
        .filter(|back| on && installed == Some(back.to.as_str()));
    let here = state
        .marked
        .as_ref()
        .filter(|bad| installed == Some(bad.tag.as_str()));
    // On a marked build a failed step off it is what matters, whatever holds newer ones, unless
    // someone has installed that build by name since.
    let stuck = on
        && here.is_some()
        && hold.is_none_or(|hold| hold.named.is_none())
        && state
            .failed
            .as_ref()
            .is_some_and(|f| installed == Some(f.from.as_str()));
    let leaving = here.map(|bad| {
            // By hand it would install one that failed here again.
            let now = if state.all_failed().is_empty() {
                format!("; `{TOOL_NAME} update` installs the newest good one now")
            } else {
                String::new()
            };
            // Unless the line also names a newer release that waits, which says this itself.
            let named = hold.is_none() && !stuck && waiting(installed, state).is_some();
            let held = if named || state.candidate.is_none() {
                String::new()
            } else {
                last_check(state)
            };
            format!("{bad}, so at its hourly check this install leaves it for a good release that hasn't failed here, as soon as there is one{now}{held}")
        });
    if let Some(hold) = hold.filter(|_| on && went_back.is_none() && !stuck) {
        let leaving = leaving
            .filter(|_| hold.named.is_none())
            .map_or_else(String::new, |says| format!(". {says}"));
        return green(&format!("{}{leaving}{also}", hold.why()));
    }
    // A rollback is news while its build is installed; one it could not check, until another
    // build is.
    if let Some(failed) = &state.failed
        && (installed == Some(failed.from.as_str())
            || (!failed.rolled_back && installed == Some(failed.tag.as_str())))
    {
        let when = ouro_arc::format_iso8601_utc(failed.at_ms);
        let (says, fix) = if failed.rolled_back {
            (
                format!(
                    "the automatic update to {} failed at {when} ({}), so {} was put back",
                    failed.tag, failed.why, failed.from
                ),
                format!(
                    "{}; `{TOOL_NAME} update --version {}` tries this one again",
                    if stuck {
                        "each good release gets one try, at the hourly check"
                    } else {
                        "a newer release installs at the next lull"
                    },
                    failed.tag
                ),
            )
        } else {
            (
                format!(
                    "the automatic update to {} failed at {when}, and {} could not be seen running again: {}",
                    failed.tag, failed.from, failed.why
                ),
                format!("run {}{}", recovery(failed, installed), {
                    let marked = state.marked.as_ref();
                    if installed != Some(failed.from.as_str())
                        && marked.is_some_and(|bad| bad.tag == failed.from)
                    {
                        "; that release is marked bad, and installed by name it stays for 7 days"
                    } else {
                        ""
                    }
                }),
            )
        };
        let next = leaving
            .filter(|_| stuck)
            .or_else(|| waiting(installed, state))
            .map_or_else(String::new, |next| format!(". {next}"));
        return Line {
            area: "update".into(),
            ok: false,
            says: says + &next + &also,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            problem: Some(format!("{} failed", failed.tag)),
            ..Line::default()
        };
    }
    if !on {
        return green("`autoUpdate` is off in agent.json, so this install updates only by hand");
    }
    if let Some(WentBack { bad, to }) = went_back {
        let next = hold.map_or_else(
            || "a newer release installs at the next lull".into(),
            Hold::says,
        );
        return Line {
            area: "update".into(),
            ok: false,
            says: format!("{bad}, so {to} was put back{also}"),
            fix: Some(format!(
                "{next}; `{TOOL_NAME} update --version {}` installs {} anyway",
                bad.tag, bad.tag
            )),
            actor: Some("agent-runnable".into()),
            ..Line::default()
        };
    }
    let marked = state
        .marked
        .as_ref()
        .map(|bad| leaving.unwrap_or_else(|| format!("{bad}, so it isn't installed here")));
    // Whoever installs another build by hand leaves an old mark here until the next look.
    let marked = marked.filter(|_| {
        let bad = state.marked.as_ref().map(|bad| bad.tag.as_str());
        installed.is_some_and(|at| bad.is_some_and(|bad| !updater::is_newer(bad, at)))
    });
    let next = waiting(installed, state)
        .unwrap_or_else(|| "installs a newer release by itself at a lull".into());
    let mut says = vec![next];
    says.extend(marked.into_iter().chain(no_answer));
    green(&says.join(". "))
}

/// Where the job keeps its state, beside the other machine-wide `ouro-v2` files.
fn state_dir() -> Option<PathBuf> {
    crate::user_home_dir().map(|home| home.join(".ouro-cli"))
}

/// What the job last kept in `home`, or nothing.
pub(crate) fn read_state(home: Option<&Path>) -> State {
    home.and_then(|home| std::fs::read_to_string(home.join(".ouro-cli/auto-update.json")).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// This Mac, with the install the job's own program is in.
struct Mac {
    dir: PathBuf,
    /// The bundle of the agent whose daemon started the job, which may live outside
    /// `~/AgentBundles`.
    starter: Option<PathBuf>,
    state: PathBuf,
    target: updater::ReleaseTarget,
    marked: RefCell<Vec<BadRelease>>,
    github: Box<dyn updater::ReleaseTransport>,
}

impl Mac {
    fn main_binary(&self) -> PathBuf {
        self.dir.join(self.target.main_binary_name())
    }

    fn update(
        &self,
        check_only: bool,
        hold: bool,
        failed: &[String],
        pinned: Option<(&str, &str)>,
    ) -> Result<updater::UpdateResult, String> {
        let options = updater::UpdateOptions {
            current_version: crate::cli_version().to_string(),
            repo: updater::DEFAULT_REPO.to_string(),
            requested_version: None,
            check_only,
            older: hold,
            failed: failed.to_vec(),
            install_dir: Some(self.dir.clone()),
            target: self.target,
        };
        updater::run_pinned_update(&options, self.github.as_ref(), pinned)
    }
}

impl Host for Mac {
    fn now_ms(&self) -> u64 {
        SystemClock.now_ms()
    }

    fn pause(&self, time: Duration) {
        std::thread::sleep(time);
    }

    fn agents(&self) -> Vec<Agent> {
        let home = crate::env_agent_home()
            .or_else(|| crate::user_home_dir().map(|h| h.join("AgentBundles")));
        let starter_home = self
            .starter
            .as_ref()
            .and_then(|b| b.parent())
            .map(Path::to_path_buf);
        let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
        for folder in [home, starter_home].into_iter().flatten() {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                roots.insert(entry.path());
            }
        }
        let here = self.dir.canonicalize().unwrap_or_else(|_| self.dir.clone());
        let mut found = Vec::new();
        for root in roots {
            if !root.join("agent.json").is_file() {
                continue;
            }
            let bundle = ouro_mind::Bundle::load(&root).ok();
            let stem = root.file_stem().map(|s| s.to_string_lossy().into_owned());
            let Some(name) = bundle.as_ref().map(|b| b.agent.name.clone()).or(stem) else {
                continue;
            };
            let plist = launchd::agents_dir().join(format!("{}.plist", launchd::label_for(&name)));
            let path = plist.to_string_lossy();
            let args = launchd::system("plutil", &["-convert", "json", "-o", "-", &path])
                .ok()
                .and_then(|text| launchd::plist_arguments(&text))
                .unwrap_or_default();
            let program_dir = args
                .first()
                .and_then(|p| Path::new(p).parent())
                .map(|d| d.canonicalize().unwrap_or_else(|_| d.to_path_buf()));
            if launchd::runs_this_agent(&args, &root) && program_dir.as_ref() == Some(&here) {
                found.push(Agent {
                    name,
                    auto_update: bundle.is_some_and(|b| b.agent.auto_update),
                    root,
                });
            }
        }
        found
    }

    fn live(&self, agent: &Agent) -> Live {
        let Some(desc) = crate::read_descriptor(&agent.root) else {
            return Live::Down;
        };
        match ControlClient::from_descriptor(&desc).status() {
            Ok(status) => Live::Up(status),
            Err(e) if crate::restart_cli::nobody_there(&e) => Live::Down,
            Err(e) => Live::Unsure(e),
        }
    }

    fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
        match self.update(true, hold, failed, None)? {
            updater::UpdateResult::NoneGood { marked, .. } => {
                *self.marked.borrow_mut() = marked;
                Ok(None)
            }
            updater::UpdateResult::Check(rep) => {
                *self.marked.borrow_mut() = rep.marked;
                Ok(rep.update_available.then_some(rep.latest_version))
            }
            _ => Ok(None),
        }
    }

    fn marked(&self) -> Vec<BadRelease> {
        self.marked.borrow().clone()
    }

    fn unmarked(&self, tag: &str) -> bool {
        updater::unmarked(&*self.github, updater::DEFAULT_REPO, tag)
    }

    fn priority(&self, base: &str, tag: &str) -> Result<Option<String>, String> {
        updater::priority::released(base, tag)
    }

    fn installed(&self) -> Option<(String, String)> {
        let record = Record::read(&self.main_binary()).filter(|r| !r.commit.is_empty())?;
        let name = record.tag.clone().unwrap_or_else(|| record.commit.clone());
        Some((name, record.commit))
    }

    fn on_hold(&self) -> Option<Hold> {
        previous::hold(&self.dir, self.now_ms())
    }

    fn install(
        &self,
        hold: bool,
        failed: &[String],
        priority: Option<(&str, &str)>,
    ) -> Result<Option<String>, String> {
        match self.update(false, hold, failed, priority)? {
            updater::UpdateResult::Installed(rep) => {
                // Where builds before this one kept the replaced build.
                let _ = std::fs::remove_dir_all(self.state.join("auto-update-previous"));
                *self.marked.borrow_mut() = rep.marked;
                Ok(Some(rep.latest_version))
            }
            updater::UpdateResult::UpToDate(updater::CheckReport { marked, .. })
            | updater::UpdateResult::NoneGood { marked, .. } => {
                *self.marked.borrow_mut() = marked;
                Ok(None)
            }
            // Only a first install unpacks the release beside it, and this one is installed.
            updater::UpdateResult::Check(_) | updater::UpdateResult::InstalledUnpacked(_) => {
                Ok(None)
            }
        }
    }

    fn put_back(&self) -> Result<(), String> {
        // Not the failed build: `ouro-v2 rollback` would go to it.
        previous::put_back(&self.dir, false)
    }

    fn restart(&self, agent: &Agent) -> Result<(), String> {
        let old = crate::read_descriptor(&agent.root).map_or(0, |d| d.started_at_ms);
        crate::restart_cli::submit(&agent.name, &agent.root)?;
        for _ in 0..SETTLE_LOOKS {
            if crate::restart_cli::answering_since(&agent.root) > old {
                return Ok(());
            }
            if self.stopped(agent) {
                break;
            }
            self.pause(SETTLE_EVERY);
        }
        Err("no new daemon answered".into())
    }

    fn stopped(&self, agent: &Agent) -> bool {
        let agents_dir = launchd::agents_dir();
        launchd::stopped(&launchd::system, &agents_dir, &agent.name, &agent.root)
    }

    fn restarting(&self, agent: &Agent) -> bool {
        launchd::restarting(&launchd::system, &agent.name)
    }

    fn runs(&self, agent: &Agent, commit: &str) -> bool {
        let Some((_, client)) = crate::live_client_for(&agent.root) else {
            return false;
        };
        let Ok(status) = crate::live_status(&client) else {
            return false;
        };
        status["engine"]["commit"] == commit
            && crate::doctor_build::behind(&status, commit).is_empty()
    }

    fn lines(&self, agent: &Agent) -> Option<Vec<(String, bool)>> {
        let root = agent.root.to_string_lossy();
        let out = std::process::Command::new(self.main_binary())
            .args(["doctor", "--bundle", &root, "--json"])
            .output()
            .ok()?;
        let report: Value = serde_json::from_slice(&out.stdout).ok()?;
        let lines = report["data"]["lines"].as_array()?;
        Some(
            lines
                .iter()
                .filter_map(|l| Some((l["area"].as_str()?.to_string(), l["ok"] == true)))
                .collect(),
        )
    }

    fn state(&self) -> State {
        std::fs::read_to_string(self.state.join("auto-update.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, state: &State) {
        // Renamed into place, since a file cut short would start the wait again.
        let path = self.state.join("auto-update.json");
        let part = self.state.join("auto-update.json.part");
        let _ = std::fs::create_dir_all(&self.state);
        let Ok(text) = serde_json::to_vec_pretty(state) else {
            return;
        };
        let _ = std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path));
    }
}

/// Which agents a run saw on the build it installed, for its log line.
fn seen(checked: &[String], unchecked: &[String]) -> String {
    let mut text = String::new();
    if !checked.is_empty() {
        text += &format!("; seen running it: {}", checked.join(", "));
    }
    if !unchecked.is_empty() {
        text += &format!("; not seen running it: {}", unchecked.join(", "));
    }
    text
}

/// What a run says, and whether it failed.
fn said(done: &Done) -> (String, bool) {
    match done {
        Done::Held(agent) => (
            format!(
                "`autoUpdate` is off for {agent}, which shares this install, so nothing was installed"
            ),
            false,
        ),
        Done::OnHold(hold) => (hold.why(), false),
        Done::UpToDate => ("already up to date".into(), false),
        Done::KnownBad(tag) => (
            format!("{tag} was put back after it failed, so it waits for a newer release"),
            false,
        ),
        Done::Waiting(why) => (why.clone(), false),
        Done::Failed(why) => (why.clone(), true),
        Done::Installed {
            tag,
            checked,
            unchecked,
        } => (
            format!("installed {tag}{}", seen(checked, unchecked)),
            false,
        ),
        Done::WentBack {
            back: WentBack { bad, to },
            checked,
            unchecked,
        } => {
            let seen = seen(checked, unchecked);
            (format!("{bad}, so {to} was put back{seen}"), false)
        }
        Done::RolledBack { tag, why } => (
            format!("{tag} failed ({why}), so the build before it was put back"),
            true,
        ),
        Done::Stuck { tag, from, why } => (
            format!("{tag} failed, and {from} could not be seen running again: {why}"),
            true,
        ),
    }
}

/// `ouro-v2 update --at-lull`. launchd runs one job per label, so only its job does the work, and
/// a run by hand asks for that job. The job is removed once it ends, and the daemon starts it
/// again within the hour.
pub(crate) fn command(starter: Option<&str>) -> ExecResult {
    let (out, text) = match job(starter.map(PathBuf::from)) {
        Ok(done) => {
            let (text, failed) = said(&done);
            let out = if failed {
                failure(
                    "update",
                    "update_failed",
                    text.clone(),
                    format!("`{TOOL_NAME} doctor` says what to do next"),
                )
            } else {
                let mut out = OutcomeBuilder::done("update", &text);
                if matches!(done, Done::Waiting(_)) {
                    out.state = OutcomeState::Queued;
                }
                if let Done::Installed { tag, .. }
                | Done::WentBack {
                    back: WentBack { to: tag, .. },
                    ..
                } = &done
                {
                    out.target = Some(AxRef {
                        kind: "release".into(),
                        id: tag.clone(),
                        name: None,
                    });
                }
                out
            };
            (out, text)
        }
        Err(why) => (
            failure(
                "update",
                "update_failed",
                why.clone(),
                format!("run `{TOOL_NAME} update` by hand"),
            ),
            why,
        ),
    };
    crate::backup_cli::reply(out, text)
}

/// Runs the job once, and removes it from launchd however it ends, since launchd runs a
/// submitted job again each time it exits. Run by hand, it only asks launchd for the job.
fn job(starter: Option<PathBuf>) -> Result<Done, String> {
    if !cfg!(target_os = "macos") {
        return Err("automatic updates run under macOS launchd".into());
    }
    let mac = Mac {
        dir: updater::default_install_dir()?,
        starter,
        state: state_dir().ok_or("no home folder to keep the update's state in")?,
        target: updater::current_target()?,
        marked: RefCell::default(),
        github: Box::new(updater::HttpsReleaseTransport::new(crate::cli_version())),
    };
    // launchd names the job a process runs in XPC_SERVICE_NAME.
    if std::env::var("XPC_SERVICE_NAME").is_ok_and(|job| job == launchd::UPDATE_JOB) {
        let log = |text: &str| {
            let now = ouro_arc::format_iso8601_utc(SystemClock.now_ms());
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "{now} {text}");
            let _ = stdout.flush();
        };
        // First, since it needs no lull and the run below may wait an hour for one.
        if let Some(home) = crate::user_home_dir()
            && let Some(did) =
                crate::ouro_update::run(&home, &mac.agents(), &launchd::system, mac.now_ms())
        {
            log(&format!("ouro: {did}"));
        }
        let done = run(&mac);
        log(&said(&done).0);
        // Ends this process, which is why everything is said first.
        let _ = launchd::system("launchctl", &["remove", launchd::UPDATE_JOB]);
        return Ok(done);
    }
    let agents = mac.agents();
    let agent = agents
        .iter()
        .find(|a| mac.starter.as_ref() == Some(&a.root))
        .or(agents.first())
        .ok_or("no agent's LaunchAgent starts this install")?;
    ask(&launchd::system, &launchd::agents_dir(), agent)
}

/// Asks launchd for the job, for `agent`.
fn ask(run: launchd::Runner<'_>, agents_dir: &Path, agent: &Agent) -> Result<Done, String> {
    let started = launchd::submit_update(run, agents_dir, &agent.name, &agent.root)?;
    Ok(Done::Waiting(if started {
        let log = launchd::update_log(&agent.root);
        format!(
            "started the update job, which waits for a lull; {} says what it did",
            log.display()
        )
    } else {
        "the update job is already under way".into()
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const OLD: &str = "v2-alpha.47";
    const NEW: &str = "v2-alpha.48";
    const NEWER: &str = "v2-alpha.49";
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;

    /// `tag` installed, and checked on the one agent.
    fn onto(tag: &str) -> Done {
        Done::Installed {
            tag: tag.into(),
            checked: vec!["slugger".into()],
            unchecked: Vec::new(),
        }
    }

    /// A test world: one agent on one install, a release, and every step it was asked for.
    struct World {
        now: Cell<u64>,
        auto_update: Cell<bool>,
        turns: RefCell<Vec<usize>>,
        last_inbound: Cell<Option<u64>>,
        release: Option<&'static str>,
        priority: Result<bool, String>,
        /// The build that already has that priority fix.
        fixed_in: Option<&'static str>,
        /// Why GitHub can't be read.
        offline: Option<&'static str>,
        marked: Vec<BadRelease>,
        /// The marked ones once the job has paused, when someone marks more meanwhile.
        marked_later: Option<Vec<BadRelease>>,
        paused: Cell<bool>,
        /// The marks the last look or install met.
        met: RefCell<Vec<BadRelease>>,
        installed: RefCell<&'static str>,
        /// A build someone installs by hand at the job's first pause.
        by_hand: Cell<Option<&'static str>>,
        /// Whether the new build comes up running and green.
        good: bool,
        /// The good release before the installed one, for when the machine may only go back.
        before: Option<&'static str>,
        /// Builds that turn red, `good` or not.
        fails: Vec<&'static str>,
        /// The build the last install replaced.
        kept: Cell<&'static str>,
        /// Doctor areas only the new build has.
        new_area: bool,
        /// Whether a restart may cut a running turn off.
        may_cut: bool,
        /// Whether a second agent starts a turn once the new build is installed, and the first
        /// one when the old build is back.
        busy_neighbour: bool,
        /// What happens once the old build is back, instead of that second agent being idle: it is
        /// "silent" until restarted, or "on the new build" with a turn that doesn't end, or its
        /// "sense" is on that build; or the "first" agent has a turn that doesn't end; or the
        /// "twin" doesn't start on the old build.
        then: Option<&'static str>,
        /// What macOS has killed at each look at the new build, until launchd starts it again:
        /// the "daemon", or the "senses" only.
        killed: RefCell<Vec<&'static str>>,
        /// When someone runs `ouro-v2 down`: before the restart, or during it; or "by hand", before
        /// it and then `up --foreground`.
        down: Option<&'static str>,
        stopped: Cell<bool>,
        /// When a restart someone else started brings the daemon back.
        back_at: Cell<u64>,
        /// When that restart's job is done, after its daemon is back.
        job_done_at: Cell<u64>,
        /// Whether someone else starts a restart right after the job next finds none under way.
        goes: Cell<bool>,
        /// The build of a daemon that restart starts just before the install, which the job's own
        /// next restart finds answering.
        earlier: Cell<Option<&'static str>>,
        /// The build the daemon runs, when it isn't the installed one.
        behind: Cell<Option<&'static str>>,
        /// Whether no build's daemon starts.
        dead: bool,
        /// When a second agent's daemon is back, with one there.
        twin_at: Cell<Option<u64>>,
        /// The build that daemon runs.
        twin_on: Cell<&'static str>,
        state: RefCell<State>,
        hold: RefCell<Option<Hold>>,
        hold_during_checks: RefCell<Option<Hold>>,
        steps: RefCell<Vec<String>>,
    }

    impl World {
        fn new(good: bool) -> Self {
            Self {
                now: Cell::new(100 * FALLBACK_MS),
                auto_update: Cell::new(true),
                turns: RefCell::new(vec![0]),
                last_inbound: Cell::new(None),
                release: Some(NEW),
                priority: Ok(false),
                fixed_in: None,
                offline: None,
                marked: Vec::new(),
                marked_later: None,
                paused: Cell::new(false),
                met: RefCell::default(),
                installed: RefCell::new(OLD),
                by_hand: Cell::new(None),
                good,
                before: None,
                fails: Vec::new(),
                kept: Cell::new(OLD),
                new_area: false,
                may_cut: false,
                busy_neighbour: false,
                then: None,
                killed: RefCell::default(),
                down: None,
                stopped: Cell::new(false),
                back_at: Cell::new(0),
                job_done_at: Cell::new(0),
                goes: Cell::new(false),
                earlier: Cell::new(None),
                behind: Cell::new(None),
                dead: false,
                twin_at: Cell::new(None),
                twin_on: Cell::new(OLD),
                state: RefCell::default(),
                hold: RefCell::default(),
                hold_during_checks: RefCell::default(),
                steps: RefCell::default(),
            }
        }

        /// The commit `agent`'s daemon runs.
        fn on(&self, agent: &Agent) -> String {
            let build = if agent.name == "twin" {
                self.twin_on.get()
            } else {
                self.behind.get().unwrap_or(*self.installed.borrow())
            };
            format!("commit-of-{build}")
        }

        fn step(&self, step: &str) {
            self.steps.borrow_mut().push(step.into());
        }

        fn marks(&self) -> &[BadRelease] {
            let later = self.marked_later.as_ref().filter(|_| self.paused.get());
            later.unwrap_or(&self.marked)
        }

        fn on_a_marked_build(&self) -> bool {
            let here = *self.installed.borrow();
            self.marks().iter().any(|bad| bad.tag == here)
        }

        fn pick(&self, hold: bool, failed: &[String]) -> Option<&'static str> {
            if !self.on_a_marked_build() {
                return self.release.filter(|_| !hold);
            }
            let (first, second) = if hold {
                (self.before, self.release)
            } else {
                (self.release, self.before)
            };
            let good = |tag: &&str| !failed.iter().any(|one| one == tag) && self.unmarked(tag);
            first.filter(good).or(second.filter(good))
        }

        /// Keeps the marks a look meets on its way down to the newest good release.
        fn meet(&self, hold: bool, failed: &[String]) {
            let newest = if self.on_a_marked_build() {
                self.pick(hold, failed)
            } else {
                self.release.filter(|tag| self.unmarked(tag))
            };
            let here = *self.installed.borrow();
            let mut met = self.marks().to_vec();
            met.retain(|bad| {
                bad.tag == here || newest.is_none_or(|good| updater::is_newer(good, &bad.tag))
            });
            *self.met.borrow_mut() = met;
        }

        fn agent(&self) -> Agent {
            Agent {
                name: "slugger".into(),
                root: PathBuf::from("/b/slugger.ouro"),
                auto_update: self.auto_update.get(),
            }
        }
    }

    impl Host for World {
        fn now_ms(&self) -> u64 {
            self.now.get()
        }
        fn pause(&self, time: Duration) {
            let ms = u64::try_from(time.as_millis()).unwrap();
            self.now.set(self.now.get() + ms);
            self.paused.set(true);
            if let Some(build) = self.by_hand.take() {
                *self.installed.borrow_mut() = build;
            }
            // Each pause moves to the next turn count the test scripted, and stays on the last.
            let mut turns = self.turns.borrow_mut();
            if turns.len() > 1 {
                turns.remove(0);
            }
        }
        fn agents(&self) -> Vec<Agent> {
            let other = |name: &str| Agent {
                name: name.into(),
                ..self.agent()
            };
            let twin = self.twin_at.get().map(|_| other("twin"));
            let neighbour = self.busy_neighbour.then(|| other("neighbour"));
            let others = twin.into_iter().chain(neighbour);
            [self.agent()].into_iter().chain(others).collect()
        }
        fn live(&self, agent: &Agent) -> Live {
            if agent.name == "neighbour" {
                let undone = self.steps.borrow().iter().any(|s| s == "put back");
                let then = self.then.filter(|_| undone);
                if then == Some("silent") {
                    return Live::Unsure("timed out".into());
                }
                let stays = then == Some("on the new build");
                let turns = usize::from(*self.installed.borrow() != self.kept.get() || stays);
                let commit = |new| format!("commit-of-{}", if new { NEW } else { self.kept.get() });
                return Live::Up(json!({"active_turns": vec![json!({}); turns],
                    "last_inbound_ms": null, "engine": {"commit": commit(stays)},
                    "installed_engine": {"commit": self.installed().unwrap().1},
                    "senses": {"senses": [{"id": "teams", "connected": true,
                        "health": {"commit": commit(then == Some("sense"))}}]}}));
            }
            let twin_at = self.twin_at.get().filter(|_| agent.name == "twin");
            if twin_at.is_some_and(|at| self.now.get() < at) {
                return Live::Down;
            }
            if self.stopped.get() && self.down != Some("by hand")
                || self.now.get() < self.back_at.get()
            {
                return Live::Down;
            }
            let mut status = json!({"active_turns": vec![json!({}); self.turns.borrow()[0]]});
            status["last_inbound_ms"] = json!(self.last_inbound.get());
            status["engine"] = json!({"commit": self.on(agent)});
            Live::Up(status)
        }
        fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
            match self.offline {
                Some(why) => Err(why.into()),
                None => {
                    self.meet(hold, failed);
                    Ok(self.pick(hold, failed).map(str::to_string))
                }
            }
        }
        fn marked(&self) -> Vec<BadRelease> {
            self.met.borrow().clone()
        }
        fn unmarked(&self, tag: &str) -> bool {
            !self.marks().iter().any(|bad| bad.tag == tag)
        }
        fn priority(&self, base: &str, _: &str) -> Result<Option<String>, String> {
            assert!(!self.on_a_marked_build(), "it leaves that one anyway");
            if self
                .fixed_in
                .is_some_and(|build| base == format!("commit-of-{build}"))
            {
                return Ok(None);
            }
            self.priority
                .clone()
                .map(|urgent| urgent.then(|| format!("commit-of-{}", self.release.unwrap())))
        }
        fn installed(&self) -> Option<(String, String)> {
            let tag = *self.installed.borrow();
            Some((tag.into(), format!("commit-of-{tag}")))
        }
        fn on_hold(&self) -> Option<Hold> {
            self.hold.borrow().clone()
        }
        fn install(
            &self,
            hold: bool,
            failed: &[String],
            priority: Option<(&str, &str)>,
        ) -> Result<Option<String>, String> {
            let idle = self.turns.borrow()[0] == 0;
            assert!(idle || self.may_cut, "installed during a running turn");
            self.meet(hold, failed);
            let release = self.pick(hold, failed).unwrap();
            if let Some((tag, commit)) = priority {
                assert_eq!(tag, release);
                assert_eq!(commit, format!("commit-of-{release}"));
            }
            let here = *self.installed.borrow();
            if !self.on_a_marked_build() && !updater::is_newer(here, release) {
                return Ok(None);
            }
            self.kept.set(here);
            self.step(&format!("install {release}"));
            *self.installed.borrow_mut() = release;
            self.twin_at.set(self.twin_at.get().map(|_| 0));
            self.twin_on.set(release);
            self.stopped
                .set(matches!(self.down, Some("before" | "by hand")));
            Ok(Some(release.into()))
        }
        fn put_back(&self) -> Result<(), String> {
            self.step("put back");
            *self.installed.borrow_mut() = self.kept.get();
            if self.busy_neighbour {
                let ends = self.then != Some("first");
                *self.turns.borrow_mut() = if ends { vec![1, 1, 0] } else { vec![1] };
            }
            Ok(())
        }
        fn restart(&self, agent: &Agent) -> Result<(), String> {
            let idle = self.turns.borrow()[0] == 0;
            assert!(idle || self.may_cut, "restarted during a running turn");
            let tag = *self.installed.borrow();
            // What doctor reads while the job waits to restart this one.
            let now = self.state().restarting.map(|r| (r.commit, r.back));
            let back = tag == self.kept.get();
            assert_eq!(now, Some((format!("commit-of-{tag}"), back)));
            self.step(&format!("restart onto {tag}"));
            if self.down == Some("during") {
                self.stopped.set(true);
                return Err("no new daemon answered".into());
            }
            if self.dead {
                return Err("no new daemon answered".into());
            }
            if agent.name == "twin" && tag == OLD && self.then == Some("twin") {
                self.twin_at.set(Some(u64::MAX));
                return Err("no new daemon answered".into());
            }
            self.stopped.set(false);
            self.back_at.set(0);
            if agent.name == "twin" {
                self.twin_on.set(tag);
            } else {
                self.behind.set(self.earlier.take());
            }
            Ok(())
        }
        fn stopped(&self, _: &Agent) -> bool {
            self.stopped.get()
        }
        fn restarting(&self, _: &Agent) -> bool {
            let under_way = self.now.get() < self.back_at.get().max(self.job_done_at.get());
            if self.goes.take() {
                self.back_at.set(self.now.get() + 5 * MIN);
            }
            under_way
        }
        fn runs(&self, agent: &Agent, commit: &str) -> bool {
            let mut killed = self.killed.borrow_mut();
            if *self.installed.borrow() != OLD && killed.first() == Some(&"daemon") {
                killed.remove(0);
                return false;
            }
            commit == self.on(agent)
        }
        fn lines(&self, _: &Agent) -> Option<Vec<(String, bool)>> {
            if let Some(hold) = self.hold_during_checks.take() {
                *self.hold.borrow_mut() = Some(hold);
            }
            let here = *self.installed.borrow();
            let new = here != OLD;
            let bad = (new && !self.good) || self.fails.contains(&here);
            let mut killed = self.killed.borrow_mut();
            let senses_down = new && killed.first() == Some(&"senses");
            if senses_down {
                killed.remove(0);
            }
            let mut lines = vec![
                ("lanes".into(), !bad),
                ("teams".into(), !senses_down),
                ("copies".into(), false),
                // BlueBubbles updated itself at the same moment, which is no fault of the build.
                (crate::doctor_bluebubbles::AREA.into(), !new),
            ];
            if !new {
                lines.push((crate::launchd_check::MACOS_KILLS.into(), true));
            }
            // The real line, as doctor says it once the job is done with this build.
            let state = self.state();
            let gone_back = state.marked.is_some_and(|bad| bad.tag != here);
            lines.push(("update".into(), !gone_back));
            if self.new_area && new {
                lines.push(("new".into(), true));
            }
            Some(lines)
        }
        fn state(&self) -> State {
            self.state.borrow().clone()
        }
        fn save(&self, state: &State) {
            *self.state.borrow_mut() = state.clone();
        }
    }

    #[test]
    fn going_back_while_the_job_checks_the_agents_stops_it() {
        let world = World::new(true);
        let hold = Hold {
            from: NEW.into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        *world.hold_during_checks.borrow_mut() = Some(hold.clone());
        assert_eq!(run(&world), Done::OnHold(hold));
        assert!(world.steps.borrow().is_empty());
    }

    #[test]
    fn a_build_someone_went_back_to_stays_until_the_hold_ends() {
        let world = World::new(true);
        let hold = Hold {
            from: NEW.into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        *world.hold.borrow_mut() = Some(hold.clone());
        let done = run(&world);
        assert_eq!(done, Done::OnHold(hold.clone()));
        assert!(world.steps.borrow().is_empty());
        let (text, bad) = said(&done);
        assert!(!bad);
        assert!(text.contains("wait until 2023-11-14T22:13:20"), "{text}");
        assert!(text.contains("`ouro-v2 update`"), "{text}");

        if cfg!(target_os = "macos") {
            let doctor = line(true, Some(OLD), &State::default(), Some(&hold));
            assert!(doctor.ok);
            assert!(
                doctor.says.contains("wait until 2023-11-14"),
                "{}",
                doctor.says
            );
        }

        *world.hold.borrow_mut() = None;
        run(&world);
        assert_eq!(*world.installed.borrow(), NEW);
    }

    fn bad(tag: &str, works_on: &str) -> BadRelease {
        BadRelease {
            tag: tag.into(),
            works_on: works_on.into(),
            case: "a message sent during a restart is lost".into(),
        }
    }

    #[test]
    fn a_step_back_from_a_release_marked_during_the_wait_says_so() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        *world.turns.borrow_mut() = vec![1, 0];
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked_later = Some(vec![bad(NEWER, OLD), bad(NEW, OLD)]);
        let done = run(&world);
        let Done::WentBack { back, .. } = &done else {
            panic!("{done:?}")
        };
        assert_eq!((&*back.bad.tag, &*back.to), (NEW, OLD));
        assert_eq!(world.state().went_back.as_ref(), Some(back));
    }

    #[test]
    fn a_step_back_put_off_for_now_is_what_waits() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        *world.turns.borrow_mut() = vec![1, 0];
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked_later = Some(vec![bad(NEWER, OLD), bad(NEW, OLD)]);
        world.busy_neighbour = true;
        world.kept.set(NEW);
        let done = run(&world);
        assert!(
            matches!(&done, Done::Waiting(why) if why.contains("put back for now")),
            "{done:?}"
        );
        assert_eq!(world.state().candidate.as_deref(), Some(OLD));
        if cfg!(target_os = "macos") {
            let says = line(true, Some(NEW), &world.state(), None).says;
            assert!(
                says.contains("v2-alpha.47 was put back for now: neighbour"),
                "{says}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn doctor_says_once_what_keeps_an_install_on_a_marked_build() {
        let why = "slugger does not answer";
        let waits = State {
            candidate: Some(NEWER.into()),
            held: Some(why.into()),
            marked: Some(bad(NEW, OLD)),
            ..State::default()
        };
        let stuck = State {
            failed: Some(Failure {
                tag: OLD.into(),
                from: NEW.into(),
                at_ms: 0,
                why: "it failed".into(),
                rolled_back: true,
                agents: vec!["slugger".into()],
                commit: String::new(),
            }),
            ..waits.clone()
        };
        let hold = Hold {
            from: NEWER.into(),
            until_ms: 1,
            named: None,
        };
        for (state, hold) in [(&waits, None), (&waits, Some(&hold)), (&stuck, None)] {
            let says = line(true, Some(NEW), state, hold).says;
            assert_eq!(says.matches(why).count(), 1, "{says}");
        }
    }

    #[test]
    fn an_install_keeps_the_marks_it_met() {
        use crate::previous::fixture::{build, install};
        use updater::tests::{BAD, github};
        let target = updater::current_target().unwrap();
        let dir = tempfile::tempdir().unwrap();
        install(dir.path(), "v2-2.0.7");
        let releases = [
            ("v2-2.0.7", BAD, build("v2-2.0.7")),
            ("v2-2.0.6", "", build("v2-2.0.6")),
        ];
        let mac = Mac {
            dir: dir.path().to_owned(),
            starter: None,
            state: dir.path().join("kept"),
            target,
            marked: RefCell::default(),
            github: Box::new(github(target, &releases)),
        };
        assert_eq!(mac.install(false, &[], None), Ok(Some("v2-2.0.6".into())));
        let marked: Vec<String> = mac.marked().into_iter().map(|bad| bad.tag).collect();
        assert_eq!(marked, ["v2-2.0.7"]);
        assert!(!mac.unmarked("v2-2.0.7") && mac.unmarked("v2-2.0.6"));
    }

    #[test]
    fn a_release_marked_while_it_waited_no_longer_waits() {
        let world = World::new(true);
        world.save(&State {
            candidate: Some(NEWER.into()),
            held: Some("slugger is running 1 turn(s)".into()),
            failed: Some(Failure {
                tag: NEW.into(),
                from: OLD.into(),
                at_ms: 0,
                why: "slugger did not restart".into(),
                rolled_back: true,
                agents: vec!["slugger".into()],
                commit: String::new(),
            }),
            ..State::default()
        });
        assert_eq!(run(&world), Done::KnownBad(NEW.into()));
        let state = world.state();
        assert!(state.candidate.is_none() && state.held.is_none());
        assert!(state.failed.is_some());
    }

    #[test]
    fn a_machine_already_on_a_marked_release_goes_back() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        // It failed here once, and worked when someone installed it by hand.
        world.state.borrow_mut().failed = Some(Failure {
            tag: NEW.into(),
            from: OLD.into(),
            rolled_back: true,
            ..Failure::default()
        });
        // Doctor says so before the job has gone back.
        if cfg!(target_os = "macos") {
            let state = State {
                marked: Some(bad(NEW, OLD)),
                ..State::default()
            };
            let says = line(true, Some(NEW), &state, None).says;
            assert!(says.contains("v2-alpha.48 is marked bad"), "{says}");
            assert!(says.contains("leaves it for a good release"), "{says}");
        }
        // It doesn't wait for the turn to end or the chat to go quiet.
        *world.turns.borrow_mut() = vec![1];
        world.may_cut = true;
        world.last_inbound.set(Some(world.now.get()));
        let now = world.now.get();
        let done = run(&world);
        assert_eq!(world.now.get(), now, "it waited");
        assert!(matches!(&done, Done::WentBack { back, .. } if back.to == OLD));
        assert_eq!(
            *world.steps.borrow(),
            ["install v2-alpha.47", "restart onto v2-alpha.47"]
        );
        let (text, failed) = said(&done);
        assert!(!failed);
        assert!(text.contains("a message sent during a restart"), "{text}");
        assert!(
            text.ends_with("v2-alpha.47 was put back; seen running it: slugger"),
            "{text}"
        );

        // The agent is told, until the mark is gone or another release is installed.
        world.release = None;
        assert_eq!(run(&world), Done::UpToDate);
        let told = |world: &World| line(true, Some(OLD), &world.state(), None);
        if cfg!(target_os = "macos") {
            let red = told(&world);
            assert!(!red.ok);
            assert!(
                red.says.contains("so v2-alpha.47 was put back"),
                "{}",
                red.says
            );
            assert!(red.fix.unwrap().contains("update --version v2-alpha.48"));
        }
        // The fault turned out to be in the release before too, so the mark came off.
        world.marked.clear();
        world.release = Some(NEW);
        *world.turns.borrow_mut() = vec![0];
        world.last_inbound.set(None);
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.state(), State::default());
        assert!(told(&world).ok);
    }

    #[test]
    fn a_mark_moves_a_machine_on_from_a_release_with_a_newer_one_out_without_a_lull() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(NEWER);
        world.marked = vec![bad(NEW, OLD)];
        *world.turns.borrow_mut() = vec![1];
        world.may_cut = true;
        let now = world.now.get();
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now, "it waited");
        assert_eq!(world.state().went_back, None);
    }

    #[test]
    fn going_back_is_not_undone_by_a_doctor_line_the_older_build_lacks() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        world.new_area = true;
        assert!(matches!(run(&world), Done::WentBack { .. }));
        assert_eq!(*world.installed.borrow(), OLD);
    }

    #[test]
    fn a_machine_on_hold_leaves_a_marked_release_for_an_older_one_and_stays_on_hold() {
        let hold = |named: Option<&str>| Hold {
            from: NEWER.into(),
            until_ms: 1_700_000_000_000,
            named: named.map(str::to_owned),
        };
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        // One that someone installed by name stays.
        *world.hold.borrow_mut() = Some(hold(Some(NEW)));
        assert_eq!(run(&world), Done::OnHold(hold(Some(NEW))));

        *world.hold.borrow_mut() = Some(hold(None));
        assert!(matches!(run(&world), Done::WentBack { back, .. } if back.to == OLD));
        assert_eq!(run(&world), Done::OnHold(hold(None)));
        assert_eq!(*world.installed.borrow(), OLD);
        if cfg!(target_os = "macos") {
            let line = line(true, Some(OLD), &world.state(), Some(&hold(None)));
            assert!(!line.ok);
            assert!(line.fix.unwrap().contains("automatic updates wait until"));
        }
    }

    #[test]
    fn a_newer_release_that_failed_here_does_not_keep_a_machine_on_a_marked_one() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        world.state.borrow_mut().failed = Some(Failure {
            tag: NEWER.into(),
            from: NEW.into(),
            rolled_back: true,
            ..Failure::default()
        });
        assert!(matches!(run(&world), Done::WentBack { back, .. } if back.to == OLD));
        // It still isn't tried again, and the agent is still told.
        assert_eq!(run(&world), Done::KnownBad(NEWER.into()));
        assert!(world.state().went_back.is_some());
        assert_eq!(*world.installed.borrow(), OLD);
    }

    #[test]
    fn the_release_someone_went_back_from_is_not_put_back_when_the_older_one_is_marked() {
        let hold = Hold {
            from: NEWER.into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        world.fails = vec![OLD];
        *world.hold.borrow_mut() = Some(hold.clone());
        assert!(matches!(run(&world), Done::RolledBack { tag, .. } if tag == OLD));
        world.steps.borrow_mut().clear();
        assert_eq!(run(&world), Done::OnHold(hold.clone()));
        assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);

        if cfg!(target_os = "macos") {
            // `update` by hand would install the one that failed again.
            let says = line(true, Some(NEW), &world.state(), Some(&hold)).says;
            assert!(!says.contains("installs the newest good one now"), "{says}");
            // Installed by name since, it stays, so nothing failed is left to repair.
            let named = Hold {
                named: Some(NEW.into()),
                ..hold
            };
            let line = line(true, Some(NEW), &world.state(), Some(&named));
            assert!(line.ok, "{}", line.says);
            assert!(!line.says.contains("hourly check"), "{}", line.says);
        }
        // With the old build in place already, only the agents are left to restart.
        let failed = Failure {
            from: NEW.into(),
            agents: vec!["twin".into()],
            ..Failure::default()
        };
        assert_eq!(
            recovery(&failed, Some(NEW)),
            "`ouro-v2 restart --agent twin`"
        );
        assert!(recovery(&failed, Some(OLD)).contains("update --version v2-alpha.48"));
    }

    #[test]
    fn each_good_release_gets_one_try_from_a_marked_one_on_hold_or_not() {
        let hold = Hold {
            from: "a build from source".into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        for on_hold in [true, false] {
            let mut world = World::new(true);
            *world.installed.borrow_mut() = NEW;
            world.release = Some(NEWER);
            world.before = Some(OLD);
            world.marked = vec![bad(NEW, OLD)];
            let order = if on_hold { [OLD, NEWER] } else { [NEWER, OLD] };
            world.fails = order.to_vec();
            *world.hold.borrow_mut() = on_hold.then(|| hold.clone());
            for tag in order {
                let done = run(&world);
                assert!(
                    matches!(&done, Done::RolledBack { tag: t, .. } if t == tag),
                    "{done:?}"
                );
                assert_eq!(*world.installed.borrow(), NEW);
                if cfg!(target_os = "macos") {
                    let line = line(true, Some(NEW), &world.state(), world.on_hold().as_ref());
                    assert!(!line.ok, "{}", line.says);
                    assert!(line.says.contains(&format!("update to {tag} failed")));
                    assert!(line.says.contains("v2-alpha.48 is marked bad"));
                }
            }
            // Both have failed here, so neither is tried again.
            world.steps.borrow_mut().clear();
            run(&world);
            run(&world);
            assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);
            // The next release is.
            world.release = Some("v2-alpha.50");
            assert_eq!(run(&world), onto("v2-alpha.50"));
            // Nor are they once that one is marked too.
            world.marked.push(bad("v2-alpha.50", OLD));
            world.steps.borrow_mut().clear();
            run(&world);
            assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);
        }
    }

    #[test]
    fn a_marked_release_is_passed_over_and_doctor_says_why() {
        let mut world = World::new(true);
        world.release = None;
        world.marked = vec![bad(NEW, OLD)];
        assert_eq!(run(&world), Done::UpToDate);
        assert!(world.steps.borrow().is_empty());
        if !cfg!(target_os = "macos") {
            return;
        }
        let says = |tag| line(true, Some(tag), &world.state(), None).says;
        assert!(
            says(OLD).contains("v2-alpha.48 is marked bad"),
            "{}",
            says(OLD)
        );
        assert!(says(OLD).contains("so it isn't installed here"));
        // Someone installed a newer one by hand since.
        assert!(!says(NEWER).contains("marked bad"));
    }

    #[test]
    fn a_look_that_gets_no_answer_changes_nothing_and_doctor_says_so() {
        let mut world = World::new(true);
        world.offline = Some("no route to host");
        assert!(matches!(run(&world), Done::Failed(_)));
        assert!(world.steps.borrow().is_empty());
        let doctor = |world: &World| line(true, Some(OLD), &world.state(), None);
        if cfg!(target_os = "macos") {
            let line = doctor(&world);
            assert!(line.ok);
            assert!(line.says.contains("couldn't check"), "{}", line.says);
            assert!(line.says.contains("no route to host"), "{}", line.says);
        }
        world.offline = None;
        assert_eq!(run(&world), onto(NEW));
        assert!(!doctor(&world).says.contains("couldn't check"));
    }

    #[test]
    fn a_release_waits_out_the_quiet_window_then_installs() {
        let world = World::new(true);
        let now = world.now.get();
        world.last_inbound.set(Some(now - 5 * MIN));
        // It looks for an hour; ten minutes in, the quiet window has passed.
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), now + 10 * MIN);
        assert_eq!(
            *world.steps.borrow(),
            ["install v2-alpha.48", "restart onto v2-alpha.48"]
        );
        assert_eq!(world.state(), State::default());
    }

    /// What a daemon says of the traffic in its own journal, with a message every two minutes.
    #[test]
    fn agents_and_coding_sessions_never_hold_a_release_and_a_person_does() {
        for (person_ago, waits) in [(None, 0), (Some(20), 0), (Some(5), 10)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("slugger.ouro");
            std::fs::create_dir_all(&root).unwrap();
            let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
            let agent = json!({"name": "slugger", "outward": lane, "inner": lane});
            std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
            let world = World::new(true);
            let now = world.now.get();
            let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
            let said = |transport, ago: u64| {
                let event = ouro_arc::InboundEvent {
                    transport,
                    idempotency_key: &format!("{transport}:{ago}"),
                    payload: &json!({}),
                };
                store.record_inbound(&event, now - ago * MIN).unwrap();
            };
            for ago in (0..15).rev() {
                if let Some(at) = person_ago.filter(|at| at / 2 == ago) {
                    said("imessage", at);
                }
                said(["a2a", "mcp", "cli"][ago as usize % 3], 2 * ago);
            }
            let status = ouro_daemon::Daemon::open(&root).unwrap().status().unwrap();
            world.last_inbound.set(status["last_inbound_ms"].as_u64());
            assert_eq!(run(&world), onto(NEW));
            assert_eq!(world.now.get(), now + waits * MIN, "{person_ago:?}");
        }
    }

    /// The new build installed with the one agent not running.
    fn unchecked() -> Done {
        Done::Installed {
            tag: NEW.into(),
            checked: Vec::new(),
            unchecked: vec!["slugger".into()],
        }
    }

    #[test]
    fn an_agent_stopped_during_the_update_stays_stopped_and_the_release_stays() {
        for (down, steps) in [("before", 1), ("during", 2)] {
            let mut world = World::new(true);
            world.down = Some(down);
            let done = run(&world);
            assert_eq!(done, unchecked(), "{down}");
            assert_eq!(world.steps.borrow().len(), steps, "{down}");
            let said = said(&done).0;
            let says = "installed v2-alpha.48; not seen running it: slugger";
            assert_eq!(said, says, "{down}");
        }
    }

    #[test]
    fn an_agent_that_is_restarting_is_waited_for_and_then_checked() {
        let checked = ["install v2-alpha.48", "restart onto v2-alpha.48"];
        let undone = ["put back", "restart onto v2-alpha.47"];
        for good in [true, false] {
            let world = World::new(good);
            let start = world.now.get();
            world.back_at.set(start + 5 * MIN);
            let done = run(&world);
            let steps = world.steps.borrow();
            if good {
                assert_eq!(done, onto(NEW));
                let says = "installed v2-alpha.48; seen running it: slugger";
                assert_eq!(said(&done).0, says);
                assert_eq!(*steps, checked, "{done:?}");
                assert_eq!(world.now.get(), start + 5 * MIN);
            } else {
                assert_eq!(*steps, [checked, undone].concat(), "{done:?}");
                assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
            }
        }
    }

    #[test]
    fn a_restart_holds_the_update_until_its_job_is_done() {
        let world = World::new(true);
        let start = world.now.get();
        world.job_done_at.set(start + 3 * MIN);
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), start + 3 * MIN);
    }

    #[test]
    fn an_agent_that_starts_restarting_after_the_lull_is_still_checked() {
        for good in [true, false] {
            let world = World::new(good);
            world.goes.set(true);
            let done = run(&world);
            assert_eq!(done == onto(NEW), good, "{done:?}");
            assert_eq!(world.steps.borrow()[1], "restart onto v2-alpha.48");
        }
    }

    #[test]
    fn an_agent_not_back_in_twelve_minutes_gets_the_update_and_is_checked_after_it() {
        for dead in [false, true] {
            let mut world = World::new(true);
            world.dead = dead;
            let start = world.now.get();
            world.back_at.set(u64::MAX);
            let done = run(&world);
            assert_eq!(done, if dead { unchecked() } else { onto(NEW) });
            // One that never starts doesn't put the build back.
            let steps = ["install v2-alpha.48", "restart onto v2-alpha.48"];
            assert_eq!(*world.steps.borrow(), steps);
            assert_eq!(world.now.get(), start + 12 * MIN);
        }

        // One stopped on purpose holds nothing.
        let world = World::new(true);
        world.stopped.set(true);
        let start = world.now.get();
        assert_eq!(run(&world), unchecked());
        assert_eq!(world.now.get(), start);
    }

    #[test]
    fn a_daemon_started_just_before_the_install_is_restarted_once_more() {
        let again = [
            "install v2-alpha.48",
            "restart onto v2-alpha.48",
            "restart onto v2-alpha.48",
        ];
        for back_at in [0, u64::MAX] {
            let world = World::new(true);
            world.back_at.set(back_at);
            world.earlier.set(Some(OLD));
            assert_eq!(run(&world), onto(NEW), "{back_at}");
            assert_eq!(*world.steps.borrow(), again, "{back_at}");
        }
    }

    #[test]
    fn a_rollback_takes_along_an_agent_that_came_back_on_the_bad_build() {
        // Not back in time for the install, or gone and back during it.
        for twin_at in [u64::MAX, 0] {
            let world = World::new(false);
            world.twin_at.set(Some(twin_at));
            let done = run(&world);
            assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
            let steps = [
                "install v2-alpha.48",
                "restart onto v2-alpha.48",
                "put back",
                "restart onto v2-alpha.47",
                "restart onto v2-alpha.47",
            ];
            assert_eq!(*world.steps.borrow(), steps, "{twin_at}");
            assert_eq!(world.twin_on.get(), OLD);
            assert_eq!(world.state().failed.unwrap().agents, ["slugger", "twin"]);
        }
    }

    #[test]
    fn nothing_installs_while_messages_keep_coming_or_a_turn_runs() {
        let world = World::new(true);
        world
            .last_inbound
            .set(Some(world.now.get() + 2 * FALLBACK_MS));
        let Done::Waiting(why) = run(&world) else {
            panic!("a busy agent holds the update")
        };
        assert!(why.contains("a person messaged slugger"), "{why}");
        assert!(world.steps.borrow().is_empty());
        assert_eq!(world.state().candidate.as_deref(), Some(NEW));

        let world = World::new(true);
        *world.turns.borrow_mut() = vec![1];
        world.last_inbound.set(Some(world.now.get() + 57 * MIN));
        let Done::Waiting(why) = run(&world) else {
            panic!("a running turn holds the update")
        };
        let both = "slugger is running 1 turn(s); a person messaged slugger 2 min ago";
        assert!(why.ends_with(both), "{why}");
        assert!(world.steps.borrow().is_empty());
    }

    #[test]
    fn a_newer_build_someone_installs_meanwhile_stays() {
        // While the job waits for a turn to end.
        let world = World::new(true);
        *world.turns.borrow_mut() = vec![1, 0];
        world.by_hand.set(Some(NEWER));
        assert_eq!(run(&world), Done::UpToDate);
        assert!(world.steps.borrow().is_empty());
        assert_eq!(
            world.state(),
            State {
                seen_ms: world.state().seen_ms,
                ..State::default()
            }
        );

        // While it checks the build it installed, which would have been put back.
        let world = World::new(false);
        world.by_hand.set(Some(NEWER));
        let Done::Waiting(why) = run(&world) else {
            panic!("the job leaves a build it didn't install")
        };
        assert!(
            why.contains("v2-alpha.49 was installed over v2-alpha.48"),
            "{why}"
        );
        assert_eq!(*world.installed.borrow(), NEWER);
        assert!(world.state().failed.is_none());
    }

    #[test]
    fn a_newer_release_keeps_the_original_wait_across_runs() {
        let mut world = World::new(true);
        let start = world.now.get();
        *world.turns.borrow_mut() = vec![1];
        assert!(matches!(run(&world), Done::Waiting(_)));

        world.now.set(start + 23 * HOUR);
        world.release = Some(NEWER);
        assert!(matches!(run(&world), Done::Waiting(_)));
        assert_eq!(world.state().candidate.as_deref(), Some(NEWER));

        let check = start + 25 * HOUR;
        world.now.set(check);
        world.last_inbound.set(Some(check));
        *world.turns.borrow_mut() = vec![0];
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), check, "the first safe check was enough");
    }

    #[test]
    fn a_replacement_can_install_at_exactly_one_day() {
        let mut world = World::new(true);
        let now = world.now.get();
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: now - 24 * HOUR + MIN,
            ..State::default()
        });
        world.release = Some(NEWER);
        world.last_inbound.set(Some(now));
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now + MIN);
    }

    #[test]
    fn finding_no_update_ends_the_wait() {
        let mut world = World::new(true);
        let now = world.now.get();
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: now - 24 * HOUR,
            ..State::default()
        });
        world.release = None;
        assert_eq!(run(&world), Done::UpToDate);

        world.release = Some(NEWER);
        world.last_inbound.set(Some(now));
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now + 15 * MIN);
    }

    /// An agent with a turn running at every check, and a release it first saw `ago` ms ago.
    fn never_idle(good: bool, ago: u64) -> World {
        let mut world = World::new(good);
        *world.turns.borrow_mut() = vec![1];
        world.may_cut = ago >= FALLBACK_MS - HOUR;
        world.last_inbound.set(Some(world.now.get()));
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: world.now.get() - ago,
            ..State::default()
        });
        world
    }

    #[test]
    fn an_agent_that_is_never_idle_gets_the_release_once_the_day_is_over() {
        let world = never_idle(true, FALLBACK_MS - 2 * MIN);
        let now = world.now.get();
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), now + 2 * MIN, "not before the day is over");
        assert_eq!(
            *world.steps.borrow(),
            ["install v2-alpha.48", "restart onto v2-alpha.48"]
        );
        assert_eq!(world.state(), State::default());
    }

    #[test]
    fn priority_reaches_a_busy_agent_at_the_next_check_and_restarts_only_once() {
        let mut world = never_idle(true, 0);
        world.priority = Ok(true);
        world.may_cut = true;
        let now = world.now.get();
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), now, "no lull or fallback wait");
        assert_eq!(run(&world), Done::UpToDate);
        assert_eq!(
            *world.steps.borrow(),
            ["install v2-alpha.48", "restart onto v2-alpha.48"]
        );
    }

    #[test]
    fn ordinary_and_unverified_priority_still_wait_then_use_the_daily_fallback() {
        for priority in [Ok(false), Err("metadata unavailable".into())] {
            let mut world = never_idle(true, 0);
            world.priority = priority.clone();
            let done = run(&world);
            assert!(matches!(done, Done::Waiting(_)), "{done:?}");
            assert!(world.steps.borrow().is_empty());
            if priority.is_err() {
                assert!(
                    world
                        .state()
                        .held
                        .unwrap()
                        .contains("priority not verified: metadata unavailable")
                );
            }
            world.now.set(world.state().seen_ms + FALLBACK_MS);
            world.may_cut = true;
            assert_eq!(run(&world), onto(NEW));
        }
    }

    #[test]
    fn a_priority_release_that_was_put_back_does_not_hurry_the_releases_after_it() {
        let mut world = never_idle(false, 0);
        world.priority = Ok(true);
        world.may_cut = true;
        assert!(matches!(run(&world), Done::RolledBack { .. }));
        world.steps.borrow_mut().clear();

        world.release = Some(NEWER);
        world.good = true;
        world.fixed_in = Some(NEW);
        let done = run(&world);
        assert!(matches!(done, Done::Waiting(_)), "{done:?}");
        assert!(world.steps.borrow().is_empty());

        // A build before this one didn't keep the failed release's commit.
        let kept = world.state();
        let mut old = serde_json::to_value(&kept).unwrap();
        old["failed"].as_object_mut().unwrap().remove("commit");
        world.save(&serde_json::from_value(old).unwrap());
        let done = run(&world);
        assert!(matches!(done, Done::Waiting(_)), "{done:?}");

        // One with a priority fix of its own still hurries.
        world.save(&kept);
        world.fixed_in = None;
        assert_eq!(run(&world), onto(NEWER));
    }

    #[test]
    fn a_marked_build_is_left_at_once_without_asking_about_priority() {
        let mut world = never_idle(true, 0);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        world.may_cut = true;
        let now = world.now.get();
        let done = run(&world);
        assert!(matches!(done, Done::WentBack { .. }), "{done:?}");
        assert_eq!(world.now.get(), now, "no wait");
        let state = world.state();
        assert_eq!(state.restarting, None);
        assert_eq!(state.went_back.map(|back| back.bad.tag), Some(NEW.into()));
    }

    #[test]
    fn a_fix_that_failed_here_does_not_hurry_a_later_release_after_a_step_back() {
        let mut world = never_idle(true, 0);
        world.priority = Ok(true);
        world.fixed_in = Some(NEWER);
        world.release = Some("v2-alpha.50");
        // It failed on NEW, which was then marked bad and left for OLD.
        world.state.borrow_mut().failed = Some(Failure {
            tag: NEWER.into(),
            from: NEW.into(),
            commit: format!("commit-of-{NEWER}"),
            ..Failure::default()
        });
        let done = run(&world);
        assert!(matches!(done, Done::Waiting(_)), "{done:?}");
        assert!(world.steps.borrow().is_empty());
    }

    #[test]
    fn priority_does_not_override_disabled_updates_or_a_restart_in_progress() {
        let mut world = never_idle(true, 0);
        world.priority = Ok(true);
        world.may_cut = true;
        world.auto_update.set(false);
        assert!(matches!(run(&world), Done::Held(_)));
        assert!(world.steps.borrow().is_empty());
        world.auto_update.set(true);
        let back = world.now.get() + 5 * MIN;
        world.back_at.set(back);
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), back);
    }

    #[test]
    fn a_restart_under_way_holds_the_release_after_the_day_too() {
        let world = never_idle(true, FALLBACK_MS);
        let back = world.now.get() + 5 * MIN;
        world.back_at.set(back);
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), back, "not before the agent is back");
        assert_eq!(
            *world.steps.borrow(),
            ["install v2-alpha.48", "restart onto v2-alpha.48"]
        );
    }

    #[test]
    fn a_bad_build_on_an_agent_that_is_never_idle_is_put_back_at_once() {
        let world = never_idle(false, FALLBACK_MS);
        let now = world.now.get();
        assert!(matches!(run(&world), Done::RolledBack { .. }));
        assert_eq!(world.steps.borrow().len(), 4);
        assert_eq!(world.steps.borrow()[3], "restart onto v2-alpha.47");
        let settling = u64::from(SETTLE_LOOKS) * 10_000;
        assert!(
            world.now.get() - now <= settling,
            "nothing waited for the turn"
        );
    }

    #[test]
    fn a_release_installed_by_hand_ends_its_wait() {
        let mut world = never_idle(true, 3 * FALLBACK_MS);
        world.may_cut = false;
        world.installed = RefCell::new(NEW);
        world.release = Some(NEWER);
        assert!(matches!(run(&world), Done::Waiting(_)));
        assert!(world.now.get() - world.state().seen_ms <= HOUR);
    }

    /// The first agent runs the new build when the second turns out busy, and has a turn of its
    /// own by the time it is put back. No build failed, so that turn ends first.
    #[test]
    fn a_release_put_back_for_a_busy_agent_cuts_no_turn_of_another() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        let Done::Waiting(why) = run(&world) else {
            panic!("a busy agent puts the release back")
        };
        assert!(why.contains("neighbour kept running a turn"), "{why}");
        assert_eq!(
            *world.steps.borrow(),
            [
                "install v2-alpha.48",
                "restart onto v2-alpha.48",
                "put back",
                "restart onto v2-alpha.47"
            ]
        );
    }

    #[test]
    fn a_busy_agent_that_cannot_be_put_back_does_not_make_the_release_a_failed_one() {
        for (then, says, steps) in [
            ("silent", "neighbour didn't say which build it runs", 4),
            ("on the new build", "hour, so it was left on v2-alpha.48", 4),
            (
                "first",
                "slugger kept running a turn for an hour, so it was",
                3,
            ),
        ] {
            let mut world = World::new(true);
            world.busy_neighbour = true;
            world.then = Some(then);
            let done = run(&world);
            let Done::Waiting(why) = &done else {
                panic!("{then}: {done:?}")
            };
            assert!(why.contains(says), "{why}");
            assert!(world.state().failed.is_none(), "{then}");
            assert_eq!(world.steps.borrow().len(), steps, "{then}");
        }
    }

    #[test]
    fn a_release_that_revived_an_agent_is_not_failed_because_another_was_busy() {
        for (good, may_cut) in [(true, false), (false, true)] {
            let mut world = World::new(good);
            world.busy_neighbour = true;
            world.may_cut = may_cut;
            world.twin_at.set(Some(u64::MAX));
            world.then = Some("twin");
            let done = run(&world);
            assert_eq!(*world.installed.borrow(), OLD);
            let failed = world.state().failed;
            if good {
                let Done::Waiting(why) = done else {
                    panic!("nobody judged the build: {done:?}")
                };
                assert!(why.contains("no new daemon answered"), "{why}");
                assert!(failed.is_none(), "{failed:?}");
            } else {
                assert!(matches!(done, Done::Stuck { .. }), "{done:?}");
                assert!(failed.is_some());
            }
        }
    }

    #[test]
    fn a_rollback_restarts_an_agent_that_hangs_or_has_a_sense_on_the_failed_build() {
        for (then, restarts) in [("silent", 3), ("sense", 3), ("idle", 2)] {
            let mut world = World::new(false);
            world.busy_neighbour = true;
            world.may_cut = true;
            world.then = Some(then);
            let done = run(&world);
            assert!(matches!(done, Done::RolledBack { .. }), "{then}: {done:?}");
            let steps = world.steps.borrow();
            let count = steps.iter().filter(|s| s.starts_with("restart")).count();
            assert_eq!(count, restarts, "{then}");
        }
    }

    #[test]
    fn doctor_names_the_next_release_after_one_was_put_back() {
        let mut world = World::new(false);
        run(&world);
        world.release = Some(NEWER);
        *world.turns.borrow_mut() = vec![1];
        assert!(matches!(run(&world), Done::Waiting(_)));
        if cfg!(target_os = "macos") {
            let red = line(true, Some(OLD), &world.state(), None);
            assert!(!red.ok);
            assert!(red.says.contains("v2-alpha.48 failed"), "{}", red.says);
            let next = "v2-alpha.49 has waited to install since";
            assert!(red.says.contains(next), "{}", red.says);
        }
    }

    #[test]
    fn doctor_names_the_release_that_waits_and_what_held_it() {
        let world = never_idle(true, HOUR);
        assert!(matches!(run(&world), Done::Waiting(_)));
        let state = world.state();
        assert_eq!(state.looked_ms, world.now.get());
        if !cfg!(target_os = "macos") {
            return;
        }
        let says = line(true, Some(OLD), &state, None).says;
        let at = ouro_arc::format_iso8601_utc;
        for part in [
            format!("{NEW} has waited to install since {}", at(state.seen_ms)),
            format!("At the last check, {}", at(state.looked_ms)),
            "slugger is running 1 turn(s)".into(),
            format!("From {}", at(state.seen_ms + FALLBACK_MS)),
        ] {
            assert!(says.contains(&part), "{part}: {says}");
        }
        // Someone installed it by hand, and the job hasn't looked since.
        let says = line(true, Some(NEW), &state, None).says;
        assert!(says.contains("at a lull"), "{says}");

        world.auto_update.set(false);
        assert!(matches!(run(&world), Done::Held(_)));
        let says = line(true, Some(OLD), &world.state(), None).says;
        assert!(says.contains("`autoUpdate` is off for slugger"), "{says}");
        assert!(!says.contains("turn(s)"), "{says}");
    }

    /// What a build from before `held` left on disk.
    #[test]
    fn an_older_build_s_state_still_reads() {
        let kept = json!({"candidate": NEW, "seen_ms": 5, "failed": null});
        let state: State = serde_json::from_value(kept).unwrap();
        assert_eq!((state.seen_ms, state.held, state.looked_ms), (5, None, 0));
    }

    #[test]
    fn an_agent_started_by_hand_after_down_is_still_restarted_and_checked() {
        for (good, steps) in [(true, 1), (false, 2)] {
            let mut world = World::new(good);
            world.down = Some("by hand");
            let done = run(&world);
            assert_eq!(matches!(done, Done::Installed { .. }), good, "{done:?}");
            let restarts = world.steps.borrow();
            let restarts = restarts.iter().filter(|s| s.starts_with("restart"));
            assert_eq!(restarts.count(), steps);
        }
    }

    #[test]
    fn a_turn_that_starts_after_the_install_holds_the_restart_until_it_ends() {
        struct Late(World);
        impl Host for Late {
            fn now_ms(&self) -> u64 {
                self.0.now_ms()
            }
            fn pause(&self, time: Duration) {
                // What doctor reads during the wait.
                let now = self
                    .state()
                    .restarting
                    .expect("the job says what it installed");
                assert_eq!((now.tag.as_str(), now.pid), (NEW, std::process::id()));
                assert_eq!(now.commit, format!("commit-of-{NEW}"));
                assert_eq!(now.from, format!("commit-of-{OLD}"));
                self.0.pause(time);
            }
            fn agents(&self) -> Vec<Agent> {
                self.0.agents()
            }
            fn live(&self, a: &Agent) -> Live {
                self.0.live(a)
            }
            fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
                self.0.newer(hold, failed)
            }
            fn installed(&self) -> Option<(String, String)> {
                self.0.installed()
            }
            fn on_hold(&self) -> Option<Hold> {
                self.0.on_hold()
            }
            fn install(
                &self,
                hold: bool,
                failed: &[String],
                priority: Option<(&str, &str)>,
            ) -> Result<Option<String>, String> {
                let done = self.0.install(hold, failed, priority);
                *self.0.turns.borrow_mut() = vec![1, 1, 0];
                done
            }
            fn put_back(&self) -> Result<(), String> {
                self.0.put_back()
            }
            fn restart(&self, a: &Agent) -> Result<(), String> {
                self.0.restart(a)
            }
            fn stopped(&self, a: &Agent) -> bool {
                self.0.stopped(a)
            }
            fn restarting(&self, a: &Agent) -> bool {
                self.0.restarting(a)
            }
            fn runs(&self, a: &Agent, c: &str) -> bool {
                self.0.runs(a, c)
            }
            fn lines(&self, a: &Agent) -> Option<Vec<(String, bool)>> {
                self.0.lines(a)
            }
            fn state(&self) -> State {
                self.0.state()
            }
            fn save(&self, s: &State) {
                self.0.save(s)
            }
        }
        let late = Late(World::new(true));
        let before = late.0.now.get();
        assert_eq!(run(&late), onto(NEW));
        assert_eq!(late.0.now.get(), before + 2 * MIN, "it waited out the turn");
    }

    #[test]
    fn a_turn_that_never_ends_puts_the_release_back_without_calling_it_bad() {
        struct Busy(World);
        impl Host for Busy {
            fn now_ms(&self) -> u64 {
                self.0.now_ms()
            }
            fn pause(&self, time: Duration) {
                self.0.pause(time)
            }
            fn agents(&self) -> Vec<Agent> {
                self.0.agents()
            }
            fn live(&self, a: &Agent) -> Live {
                self.0.live(a)
            }
            fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
                self.0.newer(hold, failed)
            }
            fn installed(&self) -> Option<(String, String)> {
                self.0.installed()
            }
            fn on_hold(&self) -> Option<Hold> {
                self.0.on_hold()
            }
            fn install(
                &self,
                hold: bool,
                failed: &[String],
                priority: Option<(&str, &str)>,
            ) -> Result<Option<String>, String> {
                let done = self.0.install(hold, failed, priority);
                *self.0.turns.borrow_mut() = vec![1];
                done
            }
            fn put_back(&self) -> Result<(), String> {
                self.0.put_back()
            }
            fn restart(&self, a: &Agent) -> Result<(), String> {
                self.0.restart(a)
            }
            fn stopped(&self, a: &Agent) -> bool {
                self.0.stopped(a)
            }
            fn restarting(&self, a: &Agent) -> bool {
                self.0.restarting(a)
            }
            fn runs(&self, a: &Agent, c: &str) -> bool {
                self.0.runs(a, c)
            }
            fn lines(&self, a: &Agent) -> Option<Vec<(String, bool)>> {
                self.0.lines(a)
            }
            fn state(&self) -> State {
                self.0.state()
            }
            fn save(&self, s: &State) {
                self.0.save(s)
            }
        }
        let busy = Busy(World::new(true));
        let Done::Waiting(why) = run(&busy) else {
            panic!("a busy agent is never restarted")
        };
        assert!(why.contains("kept running a turn"), "{why}");
        assert_eq!(
            *busy.0.steps.borrow(),
            ["install v2-alpha.48", "put back"],
            "nothing was restarted"
        );
        let state = busy.state();
        assert_eq!(state.failed, None, "the release is tried again");
        assert_eq!(state.candidate.as_deref(), Some(NEW));
    }

    #[test]
    fn with_no_agent_found_on_the_install_nothing_is_installed() {
        struct Nobody(World);
        impl Host for Nobody {
            fn now_ms(&self) -> u64 {
                self.0.now_ms()
            }
            fn pause(&self, time: Duration) {
                self.0.pause(time)
            }
            fn agents(&self) -> Vec<Agent> {
                Vec::new()
            }
            fn live(&self, a: &Agent) -> Live {
                self.0.live(a)
            }
            fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
                self.0.newer(hold, failed)
            }
            fn installed(&self) -> Option<(String, String)> {
                self.0.installed()
            }
            fn on_hold(&self) -> Option<Hold> {
                self.0.on_hold()
            }
            fn install(
                &self,
                hold: bool,
                failed: &[String],
                priority: Option<(&str, &str)>,
            ) -> Result<Option<String>, String> {
                self.0.install(hold, failed, priority)
            }
            fn put_back(&self) -> Result<(), String> {
                self.0.put_back()
            }
            fn restart(&self, a: &Agent) -> Result<(), String> {
                self.0.restart(a)
            }
            fn stopped(&self, a: &Agent) -> bool {
                self.0.stopped(a)
            }
            fn restarting(&self, a: &Agent) -> bool {
                self.0.restarting(a)
            }
            fn runs(&self, a: &Agent, c: &str) -> bool {
                self.0.runs(a, c)
            }
            fn lines(&self, a: &Agent) -> Option<Vec<(String, bool)>> {
                self.0.lines(a)
            }
            fn state(&self) -> State {
                self.0.state()
            }
            fn save(&self, s: &State) {
                self.0.save(s)
            }
        }
        let nobody = Nobody(World::new(true));
        assert!(matches!(run(&nobody), Done::Failed(_)));
        assert!(nobody.0.steps.borrow().is_empty());
    }

    #[test]
    fn an_agent_that_opts_out_holds_the_shared_install() {
        let world = World::new(true);
        world.auto_update.set(false);
        assert_eq!(run(&world), Done::Held("slugger".into()));
        assert!(world.steps.borrow().is_empty());
    }

    /// macOS has killed the daemon and three senses seconds after their first start, and launchd
    /// started them again (ourostack/ouroboros#4090).
    #[test]
    fn a_new_build_that_macos_kills_once_and_launchd_starts_again_stays() {
        let mut world = World::new(true);
        // The daemon is gone, then its senses are, then every line is as it was.
        *world.killed.borrow_mut() = vec!["daemon", "senses"];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(*world.installed.borrow(), NEW);
        assert_eq!(world.steps.borrow().len(), 2, "{:?}", world.steps);
        assert!(world.killed.borrow().is_empty(), "the job saw both");

        // One that never comes back is still put back.
        world = World::new(true);
        *world.killed.borrow_mut() = vec!["daemon"; SETTLE_LOOKS as usize];
        assert!(matches!(run(&world), Done::RolledBack { .. }));
    }

    #[test]
    fn a_bad_build_is_put_back_and_doctor_says_so_in_red() {
        let mut world = World::new(false);
        let Done::RolledBack { tag, why } = run(&world) else {
            panic!("a build that turns a line red is put back")
        };
        assert_eq!(tag, NEW);
        assert!(why.contains("lanes"), "{why}");
        assert_eq!(
            *world.steps.borrow(),
            [
                "install v2-alpha.48",
                "restart onto v2-alpha.48",
                "put back",
                "restart onto v2-alpha.47"
            ]
        );
        assert_eq!(*world.installed.borrow(), OLD);
        let state = world.state();
        let failed = state.failed.as_ref().unwrap();
        assert!(failed.rolled_back);

        let red = line(true, Some(OLD), &state, None);
        if cfg!(target_os = "macos") {
            assert!(!red.ok);
            assert_eq!(red.area, "update");
            assert!(red.says.contains("v2-alpha.48 failed"), "{}", red.says);
            assert!(
                red.says.contains("v2-alpha.47 was put back"),
                "{}",
                red.says
            );
            // Once another build is installed, the line is about that one.
            assert!(line(true, Some("v2-alpha.49"), &state, None).ok);
        } else {
            assert!(red.ok && red.says.contains("only by hand"), "{}", red.says);
        }

        // It never tries the same bad build again; a newer one installs.
        world.steps.borrow_mut().clear();
        assert_eq!(run(&world), Done::KnownBad(NEW.into()));
        assert!(world.steps.borrow().is_empty());

        let now = world.now.get() + 24 * HOUR;
        world.now.set(now);
        world.release = Some(NEWER);
        world.good = true;
        world.last_inbound.set(Some(now));
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now + 15 * MIN);
    }

    #[test]
    fn a_rollback_it_cannot_see_running_names_the_way_back() {
        struct Broken(World);
        impl Host for Broken {
            fn now_ms(&self) -> u64 {
                self.0.now_ms()
            }
            fn pause(&self, time: Duration) {
                self.0.pause(time)
            }
            fn agents(&self) -> Vec<Agent> {
                self.0.agents()
            }
            fn live(&self, a: &Agent) -> Live {
                self.0.live(a)
            }
            fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
                self.0.newer(hold, failed)
            }
            fn installed(&self) -> Option<(String, String)> {
                self.0.installed()
            }
            fn on_hold(&self) -> Option<Hold> {
                self.0.on_hold()
            }
            fn install(
                &self,
                hold: bool,
                failed: &[String],
                priority: Option<(&str, &str)>,
            ) -> Result<Option<String>, String> {
                self.0.install(hold, failed, priority)
            }
            fn put_back(&self) -> Result<(), String> {
                Err("disk full".into())
            }
            fn restart(&self, a: &Agent) -> Result<(), String> {
                self.0.restart(a)
            }
            fn stopped(&self, a: &Agent) -> bool {
                self.0.stopped(a)
            }
            fn restarting(&self, a: &Agent) -> bool {
                self.0.restarting(a)
            }
            fn runs(&self, a: &Agent, c: &str) -> bool {
                self.0.runs(a, c)
            }
            fn lines(&self, a: &Agent) -> Option<Vec<(String, bool)>> {
                self.0.lines(a)
            }
            fn state(&self) -> State {
                self.0.state()
            }
            fn save(&self, s: &State) {
                self.0.save(s)
            }
        }
        let broken = Broken(World::new(false));
        let Done::Stuck { why, .. } = run(&broken) else {
            panic!("an unverified rollback is stuck")
        };
        assert!(why.contains("disk full"), "{why}");
        let state = broken.state();
        assert!(!state.failed.as_ref().unwrap().rolled_back);
        // The new build is still installed, and the line stays red until another is.
        let red = line(true, Some(NEW), &state, None);
        assert!(line(true, Some("v2-alpha.49"), &state, None).ok);
        if cfg!(target_os = "macos") {
            assert!(!red.ok);
            let fix = red.fix.unwrap();
            assert!(
                fix.contains("ouro-v2 update --version v2-alpha.47")
                    && fix.contains("ouro-v2 restart --agent slugger"),
                "{fix}"
            );
        }
    }

    /// Real launchd, under a label of the test's own: both runs find no job, both ask for one.
    #[cfg(target_os = "macos")]
    #[test]
    fn two_runs_by_hand_at_once_start_one_job() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("keeper.ouro");
        std::fs::create_dir_all(root.join("state")).unwrap();
        let program = dir.path().join("ouro-v2");
        std::fs::write(&program, "#!/bin/sh\necho ran\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plist = json!({"ProgramArguments": [program, "up", "--bundle", root]}).to_string();
        let label = format!("{}.test-{}", launchd::UPDATE_JOB, std::process::id());
        let both_looked = std::sync::Barrier::new(2);
        let launchctl = |program: &str, args: &[&str]| {
            if program == "plutil" && args[1] == "json" {
                return Ok(plist.clone());
            }
            if program == "plutil" {
                let job = std::fs::read_to_string(args[2]).unwrap();
                std::fs::write(args[2], job.replace(launchd::UPDATE_JOB, &label)).unwrap();
            }
            let args: Vec<String> = args
                .iter()
                .map(|a| a.replace(launchd::UPDATE_JOB, &label))
                .collect();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let said = launchd::system(program, &args);
            if args[0] == "list" {
                both_looked.wait();
            }
            said
        };
        let agent = Agent {
            name: "keeper".into(),
            root: root.clone(),
            auto_update: true,
        };
        let asked: Vec<_> = std::thread::scope(|s| {
            let runs = [(); 2].map(|()| s.spawn(|| ask(&launchctl, dir.path(), &agent)));
            runs.map(|run| run.join().unwrap()).into()
        });
        let ran = || std::fs::read_to_string(launchd::update_log(&root)).unwrap_or_default();
        for _ in 0..200 {
            if !ran().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Long enough for a second job to have started too.
        std::thread::sleep(Duration::from_secs(1));
        let ran = ran();
        let _ = launchd::system("launchctl", &["remove", &label]);
        assert!(asked.iter().all(Result::is_ok), "{asked:?}");
        assert_eq!(ran, "ran\n");
    }

    #[test]
    fn the_line_says_what_this_install_does() {
        let state = State::default();
        let on = line(true, Some(OLD), &state, None);
        let off = line(false, Some(OLD), &state, None);
        assert!(on.ok && off.ok);
        if cfg!(target_os = "macos") {
            assert!(on.says.contains("at a lull"), "{}", on.says);
            assert!(off.says.contains("`autoUpdate` is off"), "{}", off.says);
        } else {
            assert!(on.says.contains("only by hand"), "{}", on.says);
        }
    }

    /// The real job, launchd and restarts, with the real v2-alpha.74 as the build before and this
    /// build standing in for a newer release that turns out bad.
    #[cfg(target_os = "macos")]
    struct Trial {
        mac: Mac,
        agent: Agent,
        /// This build's `ouro-v2`.
        new: PathBuf,
        /// Whether doctor's lines stay green on this build.
        good: bool,
        /// Whether v2-2.0.7 is marked bad. Once it has been, the job asks GitHub for releases.
        marked: std::rc::Rc<Cell<bool>>,
        /// How many turns ran when it was installed.
        cut: Cell<usize>,
        priority: Cell<bool>,
        applied: Cell<bool>,
        /// Unloads the agent however the test ends, then removes the folder.
        _leave: Leave,
        dir: tempfile::TempDir,
    }

    /// GitHub as it was when v2-2.0.7 was the newest release, with the mark put into its answer
    /// here: marking the real one would send every machine back.
    #[cfg(target_os = "macos")]
    struct MarkedOnTheWay(std::rc::Rc<Cell<bool>>);

    #[cfg(target_os = "macos")]
    impl updater::ReleaseTransport for MarkedOnTheWay {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            let real = updater::HttpsReleaseTransport::new(crate::cli_version());
            let api = format!("https://api.github.com/repos/{}", updater::DEFAULT_REPO);
            if url == format!("{api}/git/matching-refs/tags/v2-") {
                let tags = ["v2-2.0.6", "v2-2.0.7"];
                return Ok(json!(
                    tags.map(|tag| json!({"ref": format!("refs/tags/{tag}")}))
                ));
            }
            let mut found = real.get_json(url)?;
            if self.0.get() && url == format!("{api}/releases/tags/v2-2.0.7") {
                found["body"] = json!(
                    "> **Bad release.** Works on v2-2.0.6. Case: a message sent during a restart is lost"
                );
            }
            Ok(found)
        }
        fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            updater::HttpsReleaseTransport::new(crate::cli_version()).get_bytes(url, max_bytes)
        }
    }

    #[cfg(target_os = "macos")]
    struct Leave(launchd::Service, PathBuf);

    #[cfg(target_os = "macos")]
    impl Drop for Leave {
        fn drop(&mut self) {
            self.0.unload(&launchd::system, Duration::from_secs(1));
            let _ = std::fs::remove_file(&self.1);
        }
    }

    #[cfg(target_os = "macos")]
    impl Trial {
        fn say(&self, key: &str, message: &str) -> String {
            let desc = crate::read_descriptor(&self.agent.root).unwrap();
            let message = json!({"message": message, "trust": "family", "inbound_key": key});
            let said = ControlClient::from_descriptor(&desc).post_message("terminal", &message);
            said.unwrap().to_string()
        }

        /// A turn and a background job, both on the build that runs now.
        fn use_it(&self, key: &str) {
            let said = self.say(
                key,
                &format!("/tool shell {}", json!({"command": "echo works"})),
            );
            assert!(said.contains("works"), "{key}: {said}");
            let job = json!({"command": "sleep 1", "background": true});
            let said = self.say(&format!("{key}-job"), &format!("/tool shell {job}"));
            assert!(said.contains("job_id"), "{key}: {said}");
        }

        /// A copy of the release it started on.
        fn before(&self) -> PathBuf {
            self.dir.path().join("before")
        }

        fn comes_up(&self, binary: &Path) -> bool {
            (0..60).any(|_| {
                self.pause(Duration::ZERO);
                self.runs_build(binary)
            })
        }

        fn runs_build(&self, binary: &Path) -> bool {
            let build = Record::read(binary)
                .unwrap_or_else(|| panic!("no build of ouro-v2 at {}", binary.display()));
            self.runs(&self.agent, &build.commit)
        }
    }

    #[cfg(target_os = "macos")]
    impl Host for Trial {
        fn now_ms(&self) -> u64 {
            self.mac.now_ms()
        }
        fn pause(&self, _: Duration) {
            std::thread::sleep(Duration::from_secs(1));
        }
        fn agents(&self) -> Vec<Agent> {
            let mut agents = self.mac.agents();
            agents.iter_mut().for_each(|a| a.auto_update = true);
            agents
        }
        fn live(&self, agent: &Agent) -> Live {
            self.mac.live(agent)
        }
        fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
            if self.marked.get() {
                return self.mac.newer(hold, failed);
            }
            Ok((!self.applied.get()).then(|| "v2-alpha.999".into()))
        }
        fn priority(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(self
                .priority
                .get()
                .then(|| Record::read(&self.new).unwrap().commit))
        }
        fn marked(&self) -> Vec<BadRelease> {
            self.mac.marked()
        }
        fn unmarked(&self, tag: &str) -> bool {
            self.mac.unmarked(tag)
        }
        fn installed(&self) -> Option<(String, String)> {
            self.mac.installed()
        }
        fn on_hold(&self) -> Option<Hold> {
            None
        }
        fn install(
            &self,
            hold: bool,
            failed: &[String],
            priority: Option<(&str, &str)>,
        ) -> Result<Option<String>, String> {
            if self.marked.get() {
                return self.mac.install(hold, failed, priority);
            }
            if let Some((_, commit)) = priority {
                assert_eq!(Record::read(&self.new).unwrap().commit, commit);
            }
            if let Live::Up(status) = self.live(&self.agent) {
                self.cut.set(turns(&status).unwrap_or(0));
            }
            let staged = self.mac.dir.join("staged");
            std::fs::copy(&self.new, &staged).map_err(|e| e.to_string())?;
            let staged = [(TOOL_NAME.to_string(), staged)];
            updater::install_binaries_atomically(&self.mac.dir, &staged, true)?;
            self.applied.set(true);
            Ok(Some("v2-alpha.999".into()))
        }
        fn put_back(&self) -> Result<(), String> {
            self.mac.put_back()?;
            self.applied.set(false);
            Ok(())
        }
        fn restart(&self, agent: &Agent) -> Result<(), String> {
            self.mac.restart(agent)
        }
        fn stopped(&self, agent: &Agent) -> bool {
            self.mac.stopped(agent)
        }
        fn restarting(&self, agent: &Agent) -> bool {
            self.mac.restarting(agent)
        }
        fn runs(&self, agent: &Agent, commit: &str) -> bool {
            self.mac.runs(agent, commit)
        }
        fn lines(&self, agent: &Agent) -> Option<Vec<(String, bool)>> {
            let lines = self.mac.lines(agent)?;
            if self.good || !self.runs_build(&self.new) {
                return Some(lines);
            }
            // The new build works, takes messages, and one of doctor's lines turns red.
            if self.mac.state().seen_ms == 1 {
                self.use_it("on-the-new-build");
                let state = State {
                    seen_ms: 2,
                    ..self.mac.state()
                };
                self.mac.save(&state);
            }
            Some(lines.into_iter().map(|(area, _)| (area, false)).collect())
        }
        fn state(&self) -> State {
            self.mac.state()
        }
        fn save(&self, state: &State) {
            self.mac.save(state);
        }
    }

    /// A throwaway agent that launchd runs on the real release `release`, on a Mac no agent
    /// lives on.
    #[cfg(target_os = "macos")]
    fn trial_on(release: Option<&str>, good: bool) -> Trial {
        let agents_dir = launchd::agents_dir();
        let ours = std::fs::read_dir(&agents_dir)
            .into_iter()
            .flatten()
            .flatten();
        let lives_here = |name: String| name.starts_with("bot.ouro.");
        assert!(
            !ours
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .any(lives_here),
            "an agent lives on this Mac"
        );
        let world = tempfile::tempdir().unwrap();
        let dir = world.path().canonicalize().unwrap();
        let sh = |script: &str| {
            let mut shell = std::process::Command::new("sh");
            shell.args(["-ec", script]).current_dir(&dir);
            let done = shell.output().unwrap();
            assert!(
                done.status.success(),
                "{script}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        let target = updater::current_target().unwrap();
        let built = std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|dir| dir.join("ouro-v2"))
            .find(|built| built.is_file())
            .expect("this build's ouro-v2");
        if let Some(release) = release {
            let asset = target.archive_name(release);
            let releases = format!(
                "https://github.com/{}/releases/download",
                updater::DEFAULT_REPO
            );
            sh(&format!(
                "curl -fsSL -o old.tgz {releases}/{release}/{asset}; mkdir old bin; tar -xzf old.tgz -C old; \
                 cp \"$(find old -name ouro-v2 -type f)\" bin/ouro-v2; cp bin/ouro-v2 before"
            ));
        } else {
            std::fs::create_dir(dir.join("bin")).unwrap();
            std::fs::copy(&built, dir.join("bin/ouro-v2")).unwrap();
            std::fs::copy(&built, dir.join("before")).unwrap();
        }
        let root = dir.join("twin.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        // Off, so its daemon doesn't start a real update job next to this one.
        let agent = json!({"name": "twin", "outward": lane, "inner": lane, "desk": false,
            "autoUpdate": false});
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        let label = launchd::label_for("twin");
        let plist = agents_dir.join(format!("{label}.plist"));
        std::fs::create_dir_all(&agents_dir).unwrap();
        let args = [
            dir.join("bin/ouro-v2").to_string_lossy().into_owned(),
            "up".into(),
            "--foreground".into(),
            "--synthetic".into(),
            "--bundle".into(),
            root.to_string_lossy().into_owned(),
        ];
        let args: String = args
            .iter()
            .map(|a| format!("<string>{a}</string>"))
            .collect();
        std::fs::write(
            &plist,
            format!(
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Label</key>\
                 <string>{label}</string><key>RunAtLoad</key><true/><key>KeepAlive</key><true/>\
                 <key>ProgramArguments</key><array>{args}</array></dict></plist>"
            ),
        )
        .unwrap();
        let marked = std::rc::Rc::new(Cell::new(false));
        let trial = Trial {
            mac: Mac {
                dir: dir.join("bin"),
                starter: Some(root.clone()),
                state: dir.join("kept"),
                target,
                marked: RefCell::default(),
                github: Box::new(MarkedOnTheWay(marked.clone())),
            },
            marked,
            agent: Agent {
                name: "twin".into(),
                root: root.clone(),
                auto_update: true,
            },
            new: built,
            good,
            cut: Cell::new(0),
            priority: Cell::new(false),
            applied: Cell::new(false),
            _leave: Leave(
                launchd::Service::new(&launchd::system, &label, plist.clone()).unwrap(),
                plist,
            ),
            dir: world,
        };
        let loaded = trial
            ._leave
            .0
            .load(&launchd::system, Duration::from_secs(1), true);
        loaded.unwrap();
        assert!(trial.comes_up(&trial.before()), "{release:?} starts");
        trial
    }

    /// Branch binaries and stand-in priority input, not a released-updater hourly acceptance run.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "adds a synthetic LaunchAgent; disposable GitHub runner only"]
    fn priority_busy_disposable_runner_waits_for_ordinary_then_continues_once() {
        assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
        let trial = trial_on(None, true);
        let ran = trial.agent.root.join("ran.txt");
        let work = json!({"command": format!("echo ran >> '{}'; sleep 600", ran.display())});
        let store = ouro_arc::ArcStore::open_bundle(&trial.agent.root).unwrap();
        let turn = || store.turn_attempt("priority-busy").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let desc = crate::read_descriptor(&trial.agent.root).unwrap();
                let message = json!({"message": format!("/tool shell {work}"),
                    "trust": "family", "inbound_key": "priority-busy"});
                let _ = ControlClient::from_descriptor(&desc).post_message("terminal", &message);
            });
            for _ in 0..60 {
                if ran.exists() {
                    break;
                }
                trial.pause(Duration::ZERO);
            }
            assert!(ran.exists(), "the synthetic turn started");
            let before = crate::read_descriptor(&trial.agent.root)
                .unwrap()
                .started_at_ms;
            let ordinary = run(&trial);
            assert!(matches!(ordinary, Done::Waiting(_)), "{ordinary:?}");
            assert_eq!(trial.cut.get(), 0);
            assert_eq!(
                crate::read_descriptor(&trial.agent.root)
                    .unwrap()
                    .started_at_ms,
                before
            );
            assert!(
                matches!(trial.live(&trial.agent), Live::Up(status) if turns(&status) == Some(1))
            );
            eprintln!("ordinary control: waiting, turn still active, no install or restart");

            trial.priority.set(true);
            let started = std::time::Instant::now();
            let urgent = run(&trial);
            assert!(matches!(urgent, Done::Installed { .. }), "{urgent:?}");
            assert_eq!(trial.cut.get(), 1);
            let restarted = crate::read_descriptor(&trial.agent.root)
                .unwrap()
                .started_at_ms;
            assert!(restarted > before);
            eprintln!(
                "priority next check: {urgent:?}; elapsed {:?}",
                started.elapsed()
            );
            assert_eq!(run(&trial), Done::UpToDate);
            assert_eq!(
                crate::read_descriptor(&trial.agent.root)
                    .unwrap()
                    .started_at_ms,
                restarted
            );
        });
        for _ in 0..60 {
            if turn().is_some_and(|t| t.status == ouro_arc::TurnStatus::Completed) {
                break;
            }
            trial.pause(Duration::ZERO);
        }
        let end = turn().unwrap();
        assert_eq!(end.status, ouro_arc::TurnStatus::Completed, "{end:?}");
        assert_eq!(end.attempts, 2, "{end:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        eprintln!(
            "::notice title=Priority busy-agent proof::ordinary waited with one active turn; priority installed at the next check; one completed turn, two attempts, one side effect; repeated check did not restart"
        );
    }

    /// Run it on a Mac no agent lives on, since it adds a LaunchAgent:
    /// `cargo on-macos test -p ouro-cli never_idle_agent_on_a_real_mac -- --ignored`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "downloads a release and adds a LaunchAgent"]
    fn a_never_idle_agent_on_a_real_mac_is_updated_and_its_turn_finishes_once() {
        let trial = trial_on(Some("v2-2.0.7"), true);
        let ran = trial.agent.root.join("ran.txt");
        let work = json!({"command": format!("echo ran >> '{}'; sleep 600", ran.display())});
        let store = ouro_arc::ArcStore::open_bundle(&trial.agent.root).unwrap();
        let turn = || store.turn_attempt("long").unwrap();
        std::thread::scope(|s| {
            // The restart ends this call, and the turn goes on without it.
            s.spawn(|| {
                let desc = crate::read_descriptor(&trial.agent.root).unwrap();
                let message = json!({"message": format!("/tool shell {work}"),
                    "trust": "family", "inbound_key": "long"});
                let _ = ControlClient::from_descriptor(&desc).post_message("terminal", &message);
            });
            for _ in 0..60 {
                if ran.exists() {
                    break;
                }
                trial.pause(Duration::ZERO);
            }
            assert!(ran.exists(), "the turn started");
            trial.save(&State {
                candidate: Some("v2-alpha.999".into()),
                seen_ms: 1,
                ..State::default()
            });
            let done = run(&trial);
            assert!(matches!(done, Done::Installed { .. }), "{done:?}");
        });
        assert_eq!(trial.cut.get(), 1, "a turn ran during the install");
        for _ in 0..60 {
            if turn().is_some_and(|t| t.status == ouro_arc::TurnStatus::Completed) {
                break;
            }
            trial.pause(Duration::ZERO);
        }
        let end = turn().unwrap();
        assert_eq!(end.status, ouro_arc::TurnStatus::Completed, "{end:?}");
        assert_eq!(end.attempts, 2, "{end:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        assert!(trial.runs_build(&trial.new));
    }

    /// Run it on a Mac no agent lives on, since it adds a LaunchAgent:
    /// `cargo test -p ouro-cli goes_back_to_v2_alpha_74 -- --ignored`. Without `--lib`, which
    /// leaves this build's `ouro-v2` unbuilt.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "downloads a release and adds a LaunchAgent"]
    fn a_failed_update_goes_back_to_v2_alpha_74_on_the_same_database() {
        let trial = trial_on(Some("v2-alpha.74"), false);
        let (root, before) = (trial.agent.root.clone(), trial.before());
        let up = |binary: &Path| trial.comes_up(binary);
        trial.use_it("before");
        // Seen long ago, so it doesn't wait for a quiet quarter of an hour.
        trial.save(&State {
            candidate: Some("v2-alpha.999".into()),
            seen_ms: 1,
            ..State::default()
        });

        let done = run(&trial);
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        assert!(up(&before), "v2-alpha.74 runs again");
        trial.use_it("after");
        let answered = |store: &ouro_arc::ArcStore| {
            let done = Some(ouro_arc::TurnStatus::Completed);
            for key in ["before", "on-the-new-build", "after"] {
                let turn = store.turn_attempt(key).unwrap();
                assert_eq!(turn.map(|t| t.status), done, "{key}");
            }
        };
        // This build opens it again: the rows v2-alpha.74 added are this machine's.
        trial.install(false, &[], None).unwrap();
        trial.restart(&trial.agent).unwrap();
        assert!(up(&trial.new), "this build runs again");
        trial.use_it("forward");
        let store = ouro_arc::ArcStore::open_bundle(&root).unwrap();
        answered(&store);
        let elsewhere = store.elsewhere();
        let jobs = store.list_jobs(None).unwrap();
        assert_eq!(jobs.len(), 4, "one from each time: {jobs:?}");
        assert!(jobs.iter().all(|job| !elsewhere(job.machine_id.as_deref())));
        assert_eq!(
            jobs.iter().filter(|j| j.machine_id.is_none()).count(),
            2,
            "{jobs:?}"
        );
    }

    /// Run it on a Mac no agent lives on, since it adds a LaunchAgent:
    /// `cargo on-macos test -p ouro-cli leaves_a_release_marked_bad -- --ignored`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "downloads two releases and adds a LaunchAgent"]
    fn a_real_mac_leaves_a_release_marked_bad_and_one_not_on_it_yet_stays() {
        let trial = trial_on(Some("v2-2.0.7"), true);
        trial.use_it("on-the-bad-one");
        assert_eq!(
            trial.mac.newer(false, &[]),
            Ok(None),
            "nothing is marked yet"
        );

        // The Mac on it goes back, and what it was told before is still there.
        trial.marked.set(true);
        let done = run(&trial);
        let Done::WentBack { back, .. } = &done else {
            panic!("{done:?}")
        };
        assert_eq!((&*back.bad.tag, &*back.to), ("v2-2.0.7", "v2-2.0.6"));
        let (here, commit) = trial.installed().unwrap();
        assert_eq!(here, "v2-2.0.6");
        assert!(trial.runs(&trial.agent, &commit), "the agent runs it");
        trial.use_it("after");
        let store = ouro_arc::ArcStore::open_bundle(&trial.agent.root).unwrap();
        for key in ["on-the-bad-one", "after"] {
            let turn = store.turn_attempt(key).unwrap().unwrap();
            assert_eq!(turn.status, ouro_arc::TurnStatus::Completed, "{key}");
        }
        let told = line(true, Some(&here), &trial.state(), None);
        assert!(
            !told.ok
                && told
                    .says
                    .contains("a message sent during a restart is lost")
        );

        // Now it is a second machine: on v2-2.0.6, with the marked one the newest.
        trial.save(&State::default());
        assert_eq!(run(&trial), Done::UpToDate);
        let says = line(true, Some(&here), &trial.state(), None).says;
        assert!(
            says.contains("a message sent during a restart is lost"),
            "{says}"
        );
        assert!(says.contains("so it isn't installed here"), "{says}");
        println!("told on the one that went back: {}", told.says);
        println!("told on the one that skipped it: {says}");

        // v2-2.0.6 turned out to have the fault too, so the mark comes off.
        trial.marked.set(false);
        assert_eq!(trial.mac.newer(false, &[]), Ok(Some("v2-2.0.7".into())));
    }
}
