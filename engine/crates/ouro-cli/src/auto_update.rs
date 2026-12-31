//! `ouro-v2 update --at-lull`: the launchd job a daemon starts, unless it runs already, while its
//! agent's `autoUpdate` is on ([`ouro_daemon::heart::launchd::submit_update`]). It looks for a
//! newer `v2-*` release every half minute ([`LOOK_EVERY`]), also while one waits or an agent is too
//! busy to restart, and launchd starts it again whenever it ends, so a new build looks with its own
//! program. It downloads a release as soon as it sees it, and installs it through the same
//! [`updater::run_update`] as `ouro-v2 update` once no turn runs in any agent this install starts,
//! or after [`FALLBACK_MS`] whatever runs, except that a live phone call ends first. A verified
//! priority fix doesn't wait for running turns at all.
//! The new daemon goes on with the turns the restart cuts off. An agent on its way back from
//! a restart holds it either way, for up to [`BACK_MS`]. Then it restarts each agent the old
//! build ran, checks the new build answers and that every doctor line that was green still is, and
//! puts the old binaries back when not, unless the red has another cause than the build
//! ([`crate::passing_reds`]).
//!
//! Beside that the job keeps v1's `ouro` up to date where nothing else does
//! ([`crate::ouro_update`]).
//!
//! A release marked bad on GitHub ([`crate::bad_release`]) is passed over, and an install that is on
//! one goes back to the newest good one as soon as the job sees the mark, without waiting for
//! running turns. Each run of the job reads a release's mark once, so it sees a new one within an
//! hour.
//!
//! [`line`] is doctor's `update` line: what this install does, and red after a rollback.

use crate::ax::{AxRef, OutcomeBuilder, OutcomeState};
use crate::bad_release::BadRelease;
use crate::doctor_report::Line;
use crate::launchd_check::UpdateJob;
use crate::passing_reds::{Cause, cause};
use crate::previous::{self, Hold};
use crate::restart_cli::LONGEST_CALL;
use crate::{ExecResult, TOOL_NAME, failure, updater};
use ouro_core::exec::OutputOnceEnded;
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

// 30 s: Slugger 12-31, so that a release runs within two minutes of being published: at most half a
// minute until it is seen, this, and about a minute to install, stop and start. A short answer ends
// in it, and a turn that is cut off goes on from its last saved step; guess, not measured.
pub(crate) const FALLBACK_MS: u64 = 30 * 1000;
// 5 s: Slugger 12-31, between looks at the agents while a release waits for their turns, so that
// the first lull is used, for half a minute at most; guess, not measured.
const LULL_EVERY: Duration = Duration::from_secs(5);
// 3 h: Slugger 12-31, after a release could wait 24 h with nobody told. Longer than an hour's phone call,
// putting the release back and the hour before the next try; guess, not measured.
const TOO_LONG_MS: u64 = 3 * 60 * 60 * 1000;
// 30 s: Slugger 12-31, a quarter of the two minutes a release may take to run here. A look is git's
// tag list, 12 KB, and one small file, neither counted by GitHub's API limit; guess, not measured.
const LOOK_EVERY: Duration = Duration::from_secs(30);
// 2 min: Slugger 12-31, a daemon that is silent this long is stuck and not just slow, and a voice
// sense is normally back within 30 s; guess, not measured.
const SILENT_MS: u64 = 2 * 60 * 1000;
// 1 h: coordinating session for #2979 12-22, after which launchd starts the job again, which also
// updates v1's `ouro` hourly; and how long an agent may hold its restart. Guess, not measured.
const RUN_MS: u64 = 60 * 60 * 1000;
// 1 min: butler-sanctuary for #5583 12-31, before the second try of an install that failed, doubled
// for each one after it; guess, not measured.
const FIRST_GAP_MS: u64 = 60 * 1000;
// 30 min: butler-sanctuary for #5583 12-31, the longest gap between tries of an install that keeps
// failing. A release is about 26 MB, so two tries an hour are about 1.3 GB a day; guess, not
// measured.
pub(crate) const LONGEST_GAP_MS: u64 = 30 * 60 * 1000;
// 1 h: butler-sanctuary for #5583 12-31, before a release put back because an agent was busy is
// tried again, as when the job ran hourly; derived from that hour.
const PUT_BACK_GAP_MS: u64 = 60 * 60 * 1000;
// 2 min: butler-sanctuary for #5583 12-31, the issue's "a couple of minutes" before a priority check
// that failed is tried again. A signed-in account has 5,000 points an hour and a query of ten
// commits took 12 (measured 12-31), so 30 repeats of the one batch that fails are about 360, or
// twice that when each is asked twice; derived from the issue.
pub(crate) const ASK_AGAIN_MS: u64 = 2 * 60 * 1000;
// 20 looks: butler-sanctuary for #5583 12-31, a release missing for ten minutes has been withdrawn,
// and a shorter gap is one wrong answer, which must not start its wait again; guess, not
// measured.
const GONE_AFTER: u32 = 20;
// 6 looks, about 3 minutes: butler-sanctuary for #5583 12-31, failing in a row before it counts as an outage that
// may be why an install failed. One lost look isn't, or a full disk would fetch 26 MB after each;
// guess, not measured.
const OUTAGE_LOOKS: u32 = 6;
// 12 min: coordinating session for #2979 12-22, the restart job's own 11-minute wait for a
// daemon plus a minute to hear from its senses; derived from restart_cli's COMES_BACK.
const SETTLE_LOOKS: u32 = 72;
// 10 s between checks of a restarted agent: coordinating session for #2979 12-22, so 72 of them
// make the 12 minutes above; guess, not measured.
const SETTLE_EVERY: Duration = Duration::from_secs(10);
// 3 looks: worker for #6384 1-1, so that the half minute in which a busy Mac can miss a look isn't
// taken for a build that stopped answering; guess, not measured.
const MISSED_LOOKS: u32 = 3;
// 12 min: worker for #4279 12-28, the same 12 minutes SETTLE_LOOKS gives a restarted agent; derived
// from it. After that the update goes ahead, since a newer build may be what a daemon that can't
// start needs, and the agent is checked once the others are.
const BACK_MS: u64 = 12 * 60 * 1000;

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
    /// No lull came while it looked; launchd starts the job again at once.
    Waiting(String),
    /// Nothing was changed.
    Failed(String),
    Installed {
        tag: String,
        /// The agents it saw running the new build.
        checked: Vec<String>,
        /// The rest: stopped, or never back from a restart.
        unchecked: Vec<String>,
        /// Those of `checked` whose new daemon none of the senses here has connected to.
        unreached: Vec<String>,
    },
    /// Off a release that is marked bad, with the agents as in [`Done::Installed`].
    WentBack {
        back: Box<WentBack>,
        checked: Vec<String>,
        unchecked: Vec<String>,
        unreached: Vec<String>,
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
    /// The build that is installed now, when it is neither `tag` nor `from`: an urgent release was
    /// put back to it, and an agent that never ran it before doesn't run well on it.
    #[serde(default)]
    pub on: String,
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
    /// The commit of the last build that ran well on every agent, which isn't `from` when an urgent
    /// release was installed over one still on trial. Empty when an older build wrote this.
    #[serde(default)]
    pub proven: String,
    /// The agents seen running well on `commit`.
    #[serde(default)]
    pub well: BTreeSet<String>,
}

impl Restarting {
    /// Whether `agent`, on the build `on`, runs one that the job doesn't know to run well there.
    fn unproven(&self, agent: &str, on: &str) -> bool {
        let proven = match (&*self.proven, self.back) {
            ("", true) => &self.commit,
            ("", false) => &self.from,
            (proven, _) => proven,
        };
        on != proven && !(on == self.commit && self.well.contains(agent))
    }
}

/// Whether `agent`'s daemon, on the build `on`, is on trial: a turn's start on it says nothing
/// against the turn, since launchd starts a release that crashes again and again. It lasts from the
/// install until the job has seen the agent run well or has put the build back, and ends with the
/// job's own process however that ends.
fn on_trial(state: State, agent: &str, on: &str, run: launchd::Runner<'_>) -> bool {
    // Its own record first, so launchd is only asked during an update.
    let unproven = |now: &Restarting| now.unproven(agent, on);
    state.restarting.as_ref().is_some_and(unproven) && restarting(state, run).is_some()
}

/// [`on_trial`] for this process, as `agent`'s daemon, asked afresh each time.
pub(crate) fn trial_of(agent: &str) -> ouro_arc::OnTrial {
    let agent = agent.to_string();
    std::sync::Arc::new(move || {
        let state = read_state(crate::user_home_dir().as_deref());
        on_trial(state, &agent, ouro_core::build::commit(), &launchd::system)
    })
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
    /// The last install that didn't last, kept so that a new run doesn't repeat it early.
    #[serde(default)]
    pub tried: Option<Tried>,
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

/// An install that failed, or was put back because an agent was busy, and when it is tried again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Tried {
    pub tag: String,
    pub next_ms: u64,
    pub gap_ms: u64,
    pub why: String,
    /// It was put back because an agent was busy, which a release that may cut turns off needn't
    /// wait out.
    pub put_back: bool,
}

impl State {
    /// Whether the wait for a lull is over at `now`, so running turns no longer hold it.
    fn overdue(&self, now: u64) -> bool {
        now.saturating_sub(self.seen_ms) >= FALLBACK_MS
    }

    /// Whether the candidate has waited so long that something must be wrong. Not while the job moves
    /// agents onto another build, since the candidate may be minutes old and comes next.
    fn too_long(&self) -> bool {
        self.restarting.is_none() && self.looked_ms.saturating_sub(self.seen_ms) >= TOO_LONG_MS
    }

    /// Every release that failed here, none of which is tried again.
    fn all_failed(&self) -> Vec<String> {
        let last = self.failed.as_ref().map(|f| f.tag.clone());
        self.failed_before.iter().cloned().chain(last).collect()
    }

    /// What outlasts a wait and an install: what failed here, and what GitHub says of releases.
    fn lasting(&self) -> Self {
        Self {
            failed: self.failed.clone(),
            failed_before: self.failed_before.clone(),
            marked: self.marked.clone(),
            went_back: self.went_back.clone(),
            ..Self::default()
        }
    }

    /// Notes that every agent moved from the build `from` onto `tag`.
    fn moved(&mut self, from: &str, tag: &str) {
        let left = self.marked.clone().filter(|bad| bad.tag == from);
        self.went_back = left
            .filter(|_| updater::is_newer(tag, from))
            .map(|bad| WentBack {
                bad,
                to: tag.into(),
            });
        // One that failed here is still not tried again, nor an older one if a mark sends this Mac
        // back. The build it leaves has worked here since.
        let all = self.all_failed();
        self.failed = self
            .failed
            .take()
            .filter(|f| f.tag != from && updater::is_newer(tag, &f.tag));
        let last = self.failed.as_ref().map(|f| &f.tag);
        self.failed_before = all
            .into_iter()
            .filter(|one| one != tag && one != from && Some(one) != last)
            .collect();
    }

    /// Keeps for doctor why the candidate still waits.
    fn waits(&mut self, host: &dyn Host, why: &str) {
        if self.candidate.is_some() {
            self.held = Some(why.into());
            self.looked_ms = host.now_ms();
            host.save(self);
        }
    }

    /// Notes that installing `tag` failed, and doubles the wait before the next try.
    fn failed_to_install(&mut self, now: u64, tag: &str, why: &str) {
        let last = self.tried.as_ref().filter(|t| t.tag == tag && !t.put_back);
        let gap_ms = last.map_or(FIRST_GAP_MS, |t| {
            (t.gap_ms * 2).clamp(FIRST_GAP_MS, LONGEST_GAP_MS)
        });
        self.tried = Some(Tried {
            tag: tag.into(),
            next_ms: now + gap_ms,
            gap_ms,
            why: why.into(),
            put_back: false,
        });
    }
}

/// One answer of doctor's.
pub(crate) struct Doctor {
    /// Each line's area, and whether it is green.
    pub lines: Vec<(String, bool)>,
    /// The facts the lines were made from.
    pub data: Value,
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
    /// metadata keeps the ordinary wait, and says why.
    fn priority(&self, _base: &str, _tag: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// The installed build: its release tag (or its commit) and its commit.
    fn installed(&self) -> Option<(String, String)>;
    /// Why updates wait, when someone went back to an older build.
    fn on_hold(&self) -> Option<Hold>;
    /// Downloads `tag` for [`Host::install`], unless it is here already, so that nothing waits for
    /// it later. After a failure the install downloads it.
    fn fetch(&self, _tag: &str) {}
    /// Installs the release [`Host::newer`] names, when there still is one, and returns its tag. With
    /// a `priority_commit` it installs only `tag`, built from that commit. The replaced build is
    /// kept for [`Host::put_back`].
    fn install(
        &self,
        tag: &str,
        priority_commit: Option<&str>,
        hold: bool,
        failed: &[String],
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
    /// Whether any sense of `agent` with a job here is connected to its daemon, or none is on.
    fn senses_back(&self, _agent: &Agent) -> bool {
        true
    }
    /// What doctor says of `agent`, from the installed build.
    fn lines(&self, agent: &Agent) -> Option<Doctor>;
    /// Writes `what` in the job's log.
    fn say(&self, what: &str) {
        crate::printing::say_err!("{what}");
    }
    fn state(&self) -> State;
    fn save(&self, state: &State);
}

/// How many turns `status` says are running, when it says.
fn turns(status: &Value) -> Option<usize> {
    status["active_turns"].as_array().map(Vec::len)
}

/// How many live conversations a restart would end for good, by the senses' last heartbeats. `None`
/// when the voice sense is on but not connected, or hasn't reported yet: a call goes on without the
/// daemon.
fn calls(status: &Value) -> Option<u64> {
    let mut live = 0;
    for sense in status["senses"]["senses"].as_array().into_iter().flatten() {
        if sense["connected"] == true && sense["health"].is_object() {
            live += sense["health"]["live"].as_u64().unwrap_or(0);
        } else if sense["id"] == "voice" && sense["enabled"] == true {
            return None;
        }
    }
    Some(live)
}

/// Something every look finds, since the first of them.
#[derive(Clone, Copy)]
struct Lasting {
    since_ms: u64,
    looks: u32,
}

impl Lasting {
    /// `before` seen once more at `now`.
    fn again(before: Option<Self>, now: u64) -> Self {
        before.map_or(
            Self {
                since_ms: now,
                looks: 1,
            },
            // A clock set back since doesn't make it last longer than it can.
            |b| Self {
                since_ms: b.since_ms.min(now),
                looks: b.looks + 1,
            },
        )
    }

    /// Whether it has lasted `ms` at `now`. While a Mac sleeps time passes and nothing is looked at,
    /// so it takes several looks too.
    fn lasted(self, now: u64, ms: u64) -> bool {
        self.looks > 2 && now.saturating_sub(self.since_ms) >= ms
    }
}

/// What a run remembers of the agents from one look to the next.
#[derive(Clone, Default)]
struct Seen {
    /// The agents on their way back.
    back: BTreeMap<String, Lasting>,
    /// The agents whose voice sense reported a phone call the last time it reported at all.
    on_call: BTreeSet<String>,
}

impl Seen {
    /// Notes what `status` says of calls, and answers whether `agent` is on one as far as anybody
    /// knows. A voice sense that is only away doesn't end one.
    fn on_call(&mut self, agent: &str, status: &Value) -> bool {
        match calls(status) {
            Some(0) => {
                self.on_call.remove(agent);
            }
            Some(_) => {
                self.on_call.insert(agent.to_string());
            }
            None => {}
        }
        self.on_call.contains(agent)
    }
}

/// Whether `agent` is on its way back from a restart, unless it couldn't be asked.
fn comes_back(host: &dyn Host, agent: &Agent, live: &Live) -> Option<bool> {
    match live {
        Live::Down => Some(!host.stopped(agent)),
        Live::Up(_) => Some(host.restarting(agent)),
        Live::Unsure(_) => None,
    }
}

/// Drops from `back` each agent whose restart has ended, so that its next one is waited for too.
/// Every look needs it, since not every look gets as far as [`at_lull`].
fn forget_those_back(host: &dyn Host, agents: &[Agent], back: &mut BTreeMap<String, Lasting>) {
    back.retain(|name, _| {
        let agent = agents.iter().find(|a| a.name == *name);
        agent.is_some_and(|a| comes_back(host, a, &host.live(a)) != Some(false))
    });
}

/// The agents that run and those still not back after [`BACK_MS`], when all can update now; or
/// everything that holds them. Once the wait is `overdue`, only an agent that is on a live call,
/// doesn't answer or is on its way back holds it.
fn at_lull(
    host: &dyn Host,
    agents: &[Agent],
    overdue: bool,
    seen: &mut Seen,
) -> Result<(Vec<Agent>, Vec<Agent>), String> {
    let now = host.now_ms();
    let mut holds = Vec::new();
    let (mut running, mut late) = (Vec::new(), Vec::new());
    for agent in agents {
        let name = &agent.name;
        let live = host.live(agent);
        let coming_back = comes_back(host, agent, &live);
        if coming_back == Some(true) {
            let back = Lasting::again(seen.back.get(name).copied(), now);
            seen.back.insert(name.clone(), back);
            if !back.lasted(now, BACK_MS) {
                holds.push(format!("{name} is restarting or not answering yet"));
                continue;
            }
        } else if coming_back == Some(false) {
            seen.back.remove(name);
        }
        let status = match live {
            Live::Down => {
                if coming_back == Some(true) {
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
        // A turn goes on after the restart; a phone call would be cut off for good.
        // A voice sense that isn't there may never come, so with no call seen it holds only the
        // restart, for a while.
        if seen.on_call(name, &status) {
            holds.push(match calls(&status) {
                Some(n) => format!("{name} is on {n} live call(s)"),
                None => format!("{name} was on a live call when its voice sense was last heard"),
            });
        }
        match turns(&status) {
            Some(n) if n == 0 || overdue => {}
            Some(n) => holds.push(format!("{name} is running {n} turn(s)")),
            None => holds.push(format!("{name} does not say what it runs")),
        }
    }
    if holds.is_empty() {
        Ok((running, late))
    } else {
        Err(holds.join("; "))
    }
}

/// The areas of `lines` that are green, each with no red line.
pub(crate) fn green(lines: &[(String, bool)]) -> BTreeSet<String> {
    let red: BTreeSet<&String> = lines.iter().filter(|(_, ok)| !ok).map(|(a, _)| a).collect();
    lines
        .iter()
        .filter(|(area, _)| !red.contains(area))
        .map(|(area, _)| area.clone())
        .collect()
}

/// Doctor's notes that are there only while something is unusual, so one that is gone means it is
/// over: texts that came late, a refused turn, a turn nobody waits for, a task that runs as a
/// guest, a machine that couldn't confine a command. None of them is where a release that can't read its own state would show: `work` and the
/// daemon's own line are.
///
/// `habits`, `copilot` and `sign-ins` aren't here, though the last two can also go when all is
/// well: each goes too when what it is about can't be read, and no other line has to say so.
const PASSING_NOTES: &[&str] = &[
    "imessage arrivals",
    "refusals",
    "turns",
    "saved tasks",
    "shell",
];

/// The areas that were green `before` and are now red or gone, other than a passing note that is
/// gone. All of them when doctor gave no answer.
fn lost<'a>(before: &'a BTreeSet<String>, after: Option<&[(String, bool)]>) -> Vec<&'a String> {
    let Some(after) = after else {
        return before.iter().collect();
    };
    let still_green = green(after);
    let over =
        |area: &str| PASSING_NOTES.contains(&area) && !after.iter().any(|(there, _)| there == area);
    before
        .iter()
        .filter(|area| !still_green.contains(*area) && !over(area))
        .collect()
}

/// Why [`restart_onto`] stopped, and how many agents it had restarted by then (counting the
/// one it stopped at when it restarted that one).
#[derive(Debug)]
struct Halt {
    restarted: usize,
    why: String,
    /// The agent could not be restarted, so it was left alone: nothing says the build is bad.
    busy: bool,
    /// While it waited for a turn to end, an urgent release was installed over the one it waited
    /// with.
    over: Option<Box<Move>>,
}

/// A build that is installed, and the agents still to be moved onto it.
#[derive(Debug)]
struct Move {
    tag: String,
    /// The build it replaced: its tag (or commit) and commit.
    from: (String, String),
    /// All the agents here.
    names: Vec<String>,
    /// Those that ran before it, each with the doctor lines that were green then.
    running: Vec<(Agent, BTreeSet<String>)>,
    late: Vec<Agent>,
    /// Whether it may cut turns off at once.
    cut: bool,
    /// The build every agent ran before `from`, when `from` was still being moved onto and so
    /// isn't known to run well on each of them.
    proven: Option<(String, String)>,
}

/// Restarts each of `agents` onto `commit` once it is on no call, and waits until it runs that build
/// with every area of `before` still green, or red for a cause other than the build
/// ([`crate::passing_reds`]). Without `cut`, running turns first get what is left of
/// the release's own [`FALLBACK_MS`] to end. Answers the names of those it saw run well, which
/// leaves out any that someone stopped. While it waits, `watch` looks for an urgent release.
/// An `earlier` build than the one `before` is from may not have all its areas yet.
fn restart_onto(
    host: &dyn Host,
    agents: &[(Agent, BTreeSet<String>)],
    commit: &str,
    cut: bool,
    earlier: bool,
    watch: &mut Watch,
) -> Result<Vec<String>, Halt> {
    let mut checked = Vec::new();
    for (done, (agent, before)) in agents.iter().enumerate() {
        match restart_one(host, agent, before, commit, cut, earlier, watch) {
            Ok(true) => {
                // With no line to check, nothing says it runs well.
                if !before.is_empty() {
                    watch.well.insert((agent.name.clone(), commit.to_string()));
                    let mut state = host.state();
                    if let Some(now) = state.restarting.as_mut().filter(|r| r.commit == commit) {
                        now.well.insert(agent.name.clone());
                        host.save(&state);
                    }
                }
                checked.push(agent.name.clone());
            }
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
    watch: &mut Watch,
) -> Result<bool, Halt> {
    // One started by hand runs the old build, so it is restarted and checked like any other.
    let stopped = || host.stopped(agent) && matches!(host.live(agent), Live::Down);
    let halt = |restarted, why| Halt {
        restarted,
        why,
        busy: false,
        over: None,
    };
    // Unless what is installed changed again since.
    let on_another = || {
        host.installed().is_some_and(|(_, now)| now == commit)
            && matches!(host.live(agent), Live::Up(status)
                if status["engine"]["commit"].as_str().is_some_and(|on| on != commit))
    };
    let mut why = String::new();
    let mut cut_turns = false;
    let mut passed = None;
    'restart: for again in [false, true] {
        let mut busy = false;
        let mut began = host.now_ms();
        // Whether nothing says if a call is on.
        let mut silent: Option<Lasting> = None;
        loop {
            let now = host.now_ms();
            // A clock set back since doesn't make a wait longer than it can be.
            began = began.min(now);
            watch.since_ms = watch.since_ms.min(now);
            let over = cut || now.saturating_sub(watch.since_ms) >= FALLBACK_MS;
            let idle = match host.live(agent) {
                Live::Down => true,
                // A call can have started since the install.
                Live::Up(status) => {
                    let on_call = watch.seen.on_call(&agent.name, &status);
                    let known = calls(&status).is_some();
                    silent = (!known).then(|| Lasting::again(silent, now));
                    let stuck = silent.is_some_and(|s| s.lasted(now, SILENT_MS));
                    busy = turns(&status) != Some(0);
                    !on_call && (known || stuck) && (over || !busy)
                }
                // A busy Mac misses a look now and then, and a call may be on meanwhile.
                Live::Unsure(_) => {
                    let since = Lasting::again(silent, now);
                    silent = Some(since);
                    let on_call = watch.seen.on_call.contains(&agent.name);
                    cut && !on_call && since.lasted(now, SILENT_MS)
                }
            };
            if idle {
                break;
            }
            if let Some(next) = watch.look(host) {
                return Err(Halt {
                    over: Some(next),
                    ..halt(0, "an urgent release was installed".into())
                });
            }
            if now.saturating_sub(began) >= RUN_MS {
                return Err(Halt {
                    busy: true,
                    ..halt(
                        0,
                        if watch.seen.on_call.contains(&agent.name) {
                            format!("{} was on a phone call for an hour", agent.name)
                        } else {
                            format!("{} could not be restarted for an hour", agent.name)
                        },
                    )
                });
            }
            host.pause(if over { LOOK_EVERY } else { LULL_EVERY });
        }
        if stopped() {
            return Ok(false);
        }
        cut_turns |= busy;
        let restarted = host.restart(agent);
        // Whatever call there was is over.
        watch.seen.on_call.remove(&agent.name);
        if let Err(e) = restarted {
            if stopped() {
                return Ok(false);
            }
            // A failed restart may have stopped the daemon, so it counts as restarted.
            return Err(halt(1, format!("{} did not restart: {e}", agent.name)));
        }
        // The last look at which every red had a cause other than this build, and those causes.
        let mut passing: Option<(u32, String)> = None;
        // When the daemon started, by the first look that says, and whether it did so again since.
        let mut started = None;
        let mut came_back = false;
        // A push that failed still counts when the next one is cut off.
        let mut sync_counts = false;
        let mut look = 0;
        let mut finishing = Duration::ZERO;
        while look < SETTLE_LOOKS {
            if look > 0 || !finishing.is_zero() {
                host.pause(SETTLE_EVERY);
            }
            if !host.runs(agent, commit) {
                if !again && on_another() {
                    continue 'restart;
                }
                // The voice sense finishes a call on the build before, which takes none of the time
                // to settle.
                let on_call = matches!(host.live(agent), Live::Up(status)
                    if calls(&status).is_some_and(|live| live > 0));
                if on_call && finishing < LONGEST_CALL {
                    finishing += SETTLE_EVERY;
                    look = 0;
                    passing = None;
                    continue;
                }
                look += 1;
                let build = commit.get(..12).unwrap_or(commit);
                why = format!("{} does not run build {build}", agent.name);
                // One that runs and is only too busy to answer may still be well.
                if !matches!(host.live(agent), Live::Unsure(_)) {
                    passing = None;
                }
                continue;
            }
            look += 1;
            let now = host.lines(agent);
            let mut lost = lost(before, now.as_ref().map(|d| d.lines.as_slice()));
            // A turn this restart cut off can leave `work` red for a while.
            if cut_turns && now.is_some() {
                lost.retain(|area| *area != "work");
            }
            if let Some(now) = now.as_ref().filter(|_| earlier) {
                lost.retain(|area| now.lines.iter().any(|(there, _)| there == *area));
            }
            if lost.is_empty() {
                return Ok(true);
            }
            if let Some(now) = &now {
                let start = now.data["started_ms"].as_u64();
                started = started.or(start);
                came_back |= start != started;
                let mut causes: Vec<_> = lost.iter().map(|a| (*a, cause(a, now))).collect();
                sync_counts = causes
                    .iter()
                    .any(|(a, c)| *a == "sync" && (sync_counts || *c == Cause::Counts));
                for (area, cause) in &mut causes {
                    // A daemon that went down by itself after the update isn't well.
                    let counts = came_back || (sync_counts && *area == "sync");
                    if counts && matches!(cause, Cause::NotYet(_)) {
                        *cause = Cause::Counts;
                    }
                }
                let whys = causes.iter().filter_map(|(area, cause)| match cause {
                    Cause::Never(why) | Cause::NotYet(why) => Some(format!("`{area}`: {why}")),
                    Cause::Counts => None,
                });
                let whys: Vec<String> = whys.collect();
                passing = (whys.len() == lost.len()).then(|| (look, whys.join("; ")));
                // The others get all the looks, in case one shows a cause that counts.
                if causes.iter().all(|(_, c)| matches!(c, Cause::Never(_))) {
                    break;
                }
            }
            let lost: Vec<&str> = lost.iter().map(|a| a.as_str()).collect();
            why = format!(
                "doctor's {} line(s) for {} turned red",
                lost.join(", "),
                agent.name
            );
        }
        passed = passing.filter(|(at, _)| look - at <= MISSED_LOOKS);
        break;
    }
    if stopped() {
        Ok(false)
    } else if let Some((_, whys)) = passed {
        host.say(&format!(
            "{} stays on the new build, which isn't why these lines turned red: {whys}",
            agent.name
        ));
        Ok(true)
    } else {
        Err(halt(1, why))
    }
}

/// Those of `agents` seen running (`checked`) that none of their senses is back with, once they
/// have had as long as a restart gives them, unless someone stopped the agent. A sense that was green before holds the update up
/// by itself ([`lost`]); one that wasn't must not put a release back, but is no success either.
fn unreached<'a>(
    host: &dyn Host,
    agents: impl Iterator<Item = &'a Agent>,
    checked: &[String],
) -> Vec<String> {
    let mut left: Vec<&Agent> = agents.filter(|a| checked.contains(&a.name)).collect();
    let mut waited = Duration::ZERO;
    loop {
        left.retain(|agent| !host.senses_back(agent) && !host.stopped(agent));
        if left.is_empty() || waited >= crate::restart_cli::COMES_BACK {
            break;
        }
        host.pause(SETTLE_EVERY);
        waited += SETTLE_EVERY;
    }
    left.iter().map(|agent| agent.name.clone()).collect()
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

/// One run of the job, for an hour.
pub(crate) fn run(host: &dyn Host) -> Done {
    run_until(host, &|| false)
}

/// [`update`], keeping for doctor why a release still waits.
fn run_until(host: &dyn Host, over: &dyn Fn() -> bool) -> Done {
    let done = update(host, over);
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

/// Whether a release is urgent. Asked once for each pair of builds, since GitHub counts these
/// requests, and again every [`ASK_AGAIN_MS`] while the check fails.
struct Priority {
    asked: Option<(Result<String, &'static str>, String)>,
    answer: Result<Option<String>, String>,
    again_ms: u64,
}

impl Priority {
    fn new() -> Self {
        Self {
            asked: None,
            answer: Ok(None),
            again_ms: 0,
        }
    }

    /// `tag`'s commit when it is urgent for a Mac with the build `installed`, whose last failed
    /// update is `failed`.
    fn of(
        &mut self,
        host: &dyn Host,
        tag: &str,
        installed: Option<&(String, String)>,
        failed: Option<&Failure>,
    ) -> &Result<Option<String>, String> {
        let base = match (installed, failed) {
            // What it was put back from had these fixes, so only later ones are a reason to hurry.
            (Some((installed, _)), Some(failed))
                if [&failed.from, &failed.on].contains(&installed)
                    || updater::is_newer(installed, &failed.tag) =>
            {
                if failed.commit.is_empty() {
                    Err("which commit the failed update was built from is not known")
                } else {
                    Ok(failed.commit.clone())
                }
            }
            (Some((_, commit)), _) => Ok(commit.clone()),
            (None, _) => Err("the installed build could not be read"),
        };
        let question = Some((base.clone(), tag.to_string()));
        if self.asked != question || (self.answer.is_err() && host.now_ms() >= self.again_ms) {
            self.answer = base
                .map_err(str::to_string)
                .and_then(|base| host.priority(&base, tag));
            self.asked = question;
            self.again_ms = host.now_ms() + ASK_AGAIN_MS;
        }
        &self.answer
    }
}

/// Looks for an urgent release while an ordinary one waits for a busy agent's restart.
struct Watch {
    priority: Priority,
    failed: Option<Failure>,
    /// The other releases that failed here.
    failed_before: Vec<String>,
    seen: Seen,
    /// When the wait for running turns began.
    since_ms: u64,
    /// What it couldn't install, and when it may try again.
    tries: State,
    /// Each agent seen running well on a build, with that build's commit.
    well: BTreeSet<(String, String)>,
}

impl Watch {
    /// `seen` is what the job knows of the agents already.
    fn new(state: &State, seen: Seen, since_ms: u64) -> Self {
        Self {
            priority: Priority::new(),
            failed: state.failed.clone(),
            failed_before: state.failed_before.clone(),
            seen,
            since_ms,
            tries: State::default(),
            well: BTreeSet::new(),
        }
    }

    /// The agents seen running well on `commit`.
    fn well_on(&self, commit: &str) -> BTreeSet<String> {
        let on = self.well.iter().filter(|(_, on)| on == commit);
        on.map(|(agent, _)| agent.clone()).collect()
    }

    /// Installs an urgent release over what is installed, if there is one. Until its files are in
    /// place nothing changes, so a failure leaves the wait as it was.
    fn look(&mut self, host: &dyn Host) -> Option<Box<Move>> {
        let agents = host.agents();
        forget_those_back(host, &agents, &mut self.seen.back);
        if off(&agents).is_some() || host.on_hold().is_some() {
            return None;
        }
        let tag = host.newer(false, &[]).ok().flatten()?;
        let failed = self.failed.iter().map(|f| &f.tag);
        if failed.chain(&self.failed_before).any(|one| *one == tag) {
            // For doctor, while the build before it is put back.
            let why = format!("{tag} failed and is not tried again");
            host.state().waits(host, &why);
            return None;
        }
        let installed = host.installed();
        let failed = self.failed.as_ref();
        let why = match self.priority.of(host, &tag, installed.as_ref(), failed) {
            Ok(Some(commit)) => {
                let commit = commit.clone();
                match self.install(host, &tag, &commit, &agents) {
                    Ok(next) => return Some(next),
                    Err(why) => why,
                }
            }
            unhurried => {
                let first = installed.map_or_else(String::new, |(on, _)| on);
                let why = format!("every agent moves onto {first} first");
                match unhurried {
                    Err(error) => format!("{why}; priority not verified: {error}"),
                    _ => why,
                }
            }
        };
        // For doctor. The job's own record of what it moves agents onto stays.
        let mut state = host.state();
        if state.candidate.is_none() {
            state.seen_ms = host.now_ms();
        }
        state.candidate = Some(tag);
        state.waits(host, &why);
        None
    }

    fn install(
        &mut self,
        host: &dyn Host,
        tag: &str,
        commit: &str,
        agents: &[Agent],
    ) -> Result<Box<Move>, String> {
        let tried = self.tries.tried.as_ref().filter(|t| t.tag == tag);
        if let Some(tried) = tried.filter(|t| host.now_ms() < t.next_ms) {
            return Err(tried.why.clone());
        }
        let ready = at_lull(host, agents, true, &mut self.seen)?;
        match begin(host, tag, Some(commit), agents, ready, true, None, &[]) {
            Ok(next) => {
                self.tries = State::default();
                Ok(Box::new(next))
            }
            Err(done) => {
                let why = said(&done).0;
                self.tries.failed_to_install(host.now_ms(), tag, &why);
                Err(why)
            }
        }
    }
}

/// Why nothing may install here at all.
fn off(agents: &[Agent]) -> Option<Done> {
    let off = agents.iter().find(|a| !a.auto_update);
    off.map(|a| Done::Held(a.name.clone()))
}

/// The marked release that matters here: the build `here`, or else the newest one passed over.
fn mark(host: &dyn Host, here: Option<&str>) -> Option<BadRelease> {
    let marked = host.marked();
    let ours = marked.iter().find(|bad| Some(&*bad.tag) == here);
    ours.or(marked.first()).cloned()
}

/// Looks for a newer release every [`LOOK_EVERY`] for an hour, and installs it at the first lull or
/// after [`FALLBACK_MS`], or at once when it is urgent. It returns early only once it has installed
/// something, or when no agent uses this install: launchd or a daemon starts the job again when it ends, so ending early on a
/// failure would repeat that failure every few seconds. Once `over`, the look under way is its last.
fn update(host: &dyn Host, over: &dyn Fn() -> bool) -> Done {
    let mut state = host.state();
    let mut priority = Priority::new();
    let mut seen = Seen::default();
    // How many looks in a row found no newer release, and how many failed.
    let (mut missing, mut offline) = (0, 0);
    let mut began = host.now_ms();
    loop {
        began = began.min(host.now_ms());
        let agents = host.agents();
        if agents.is_empty() {
            return Done::Failed("no agent's LaunchAgent starts this install".into());
        }
        // Whether a release is here and waits for running turns to end.
        let mut waits = false;
        forget_those_back(host, &agents, &mut seen.back);
        let done = 'look: {
            if let Some(done) = off(&agents) {
                // Somebody chose this, so the wait begins once it is over.
                state.seen_ms = host.now_ms();
                state.waits(host, &said(&done).0);
                break 'look done;
            }
            // On hold it still leaves a build that is marked bad, unless someone installed that one
            // by name.
            let hold = host.on_hold();
            if let Some(hold) = hold.clone().filter(|hold| hold.named.is_some()) {
                break 'look Done::OnHold(hold);
            }
            let failed = state.all_failed();
            // Nor does the job install the release someone went back from.
            let from = hold.as_ref().map(|hold| hold.from.clone());
            let skip: Vec<String> = failed.iter().cloned().chain(from).collect();
            let found = match host.newer(hold.is_some(), &skip) {
                Ok(found) => found,
                // Nothing installs without a network either.
                Err(e) => {
                    offline += 1;
                    let why = format!("could not look for a release: {e}");
                    state.no_answer = Some(NoAnswer {
                        at_ms: host.now_ms(),
                        why: e,
                    });
                    host.save(&state);
                    state.waits(host, &why);
                    break 'look Done::Failed(why);
                }
            };
            if std::mem::take(&mut offline) >= OUTAGE_LOOKS {
                // What failed meanwhile may work now.
                priority.again_ms = 0;
                if let Some(tried) = state.tried.as_mut().filter(|t| !t.put_back) {
                    tried.next_ms = 0;
                    tried.gap_ms = 0;
                    // A failed install reads the state again.
                    host.save(&state);
                }
            }
            let installed = host.installed();
            let here = installed.as_ref().map(|(tag, _)| tag.as_str());
            let old = state.clone();
            state.no_answer = None;
            state.marked = mark(host, here);
            // With a newer good release out, the look doesn't come to the mark it went back for.
            state
                .went_back
                .take_if(|back| here != Some(&*back.to) || host.unmarked(&back.bad.tag));
            // A mark ends the wait of the one that waited.
            let waits_bad = |bad: &BadRelease| state.candidate.as_ref() == Some(&bad.tag);
            if host.marked().iter().any(waits_bad) && found != state.candidate {
                state = State {
                    seen_ms: state.seen_ms,
                    restarting: state.restarting.clone(),
                    ..state.lasting()
                };
            }
            if state != old {
                host.save(&state);
            }
            let Some(tag) = found else {
                if let Some(hold) = hold {
                    break 'look Done::OnHold(hold);
                }
                missing += 1;
                let as_new = state.candidate.as_deref().is_some_and(|old| {
                    let build = installed.as_ref();
                    build.is_some_and(|(build, _)| !updater::is_newer(build, old))
                });
                if state.candidate.is_some() && (as_new || missing >= GONE_AFTER) {
                    state = State {
                        seen_ms: state.seen_ms,
                        restarting: state.restarting.clone(),
                        ..state.lasting()
                    };
                    host.save(&state);
                }
                break 'look Done::UpToDate;
            };
            missing = 0;
            if failed.contains(&tag) {
                break 'look Done::KnownBad(tag);
            }
            if state.candidate.as_deref() != Some(tag.as_str()) {
                // One installed by hand since the last look has ended its wait.
                let ended = state.candidate.as_deref().is_none_or(|old| {
                    installed
                        .as_ref()
                        .is_some_and(|(build, _)| !updater::is_newer(build, old))
                });
                if ended {
                    state.seen_ms = host.now_ms();
                }
                state.candidate = Some(tag.clone());
                host.save(&state);
            }
            // A marked build is left without waiting for a lull: each message it takes may be the
            // next one it loses.
            let leaving = (state.marked.as_ref()).is_some_and(|bad| Some(&*bad.tag) == here);
            let no_hurry = Ok(None);
            let priority = if leaving {
                // Nothing to ask: it doesn't wait for a lull anyway.
                &no_hurry
            } else {
                priority.of(host, &tag, installed.as_ref(), state.failed.as_ref())
            };
            let priority_commit = priority.as_ref().ok().and_then(|commit| commit.as_deref());
            let now = host.now_ms();
            // A clock set back since doesn't make the wait longer than it can be.
            state.seen_ms = state.seen_ms.min(now);
            let hurry = leaving || priority_commit.is_some();
            let cut = hurry || state.overdue(now);
            if let Some(tried) = state.tried.clone().filter(|t| {
                let left = t.next_ms.saturating_sub(now);
                t.tag == tag && left > 0 && left <= PUT_BACK_GAP_MS && !(t.put_back && hurry)
            }) {
                state.waits(host, &tried.why);
                break 'look if tried.put_back {
                    Done::Waiting(tried.why)
                } else {
                    Done::Failed(tried.why)
                };
            }
            if !cut {
                host.fetch(&tag);
            }
            let cut = cut || state.overdue(host.now_ms());
            let ready = match at_lull(host, &agents, cut, &mut seen) {
                Ok(ready) => ready,
                Err(why) => {
                    let why = match priority {
                        Err(error) => format!("{why}; priority not verified: {error}"),
                        _ => why,
                    };
                    state.waits(host, &why);
                    waits = !cut;
                    break 'look Done::Waiting(format!("{tag} waits for a lull: {why}"));
                }
            };
            let mut watch = Watch::new(&state, std::mem::take(&mut seen), state.seen_ms);
            let begun = begin(
                host,
                &tag,
                priority_commit,
                &agents,
                ready,
                cut,
                hold.as_ref(),
                &skip,
            );
            let done = match begun {
                Ok(next) => move_onto(host, state, next, &mut watch),
                Err(done) => done,
            };
            // An agent that came back while it watched is waited for again.
            seen = watch.seen;
            if matches!(
                done,
                Done::Installed { .. }
                    | Done::WentBack { .. }
                    | Done::RolledBack { .. }
                    | Done::Stuck { .. }
            ) || host.installed() != installed
            {
                return done;
            }
            state = host.state();
            let now = host.now_ms();
            match &done {
                Done::OnHold(_) => {}
                Done::Waiting(why) => {
                    // An urgent one that couldn't be installed over it keeps its own wait, since
                    // that one is next.
                    state.tried.get_or_insert_with(|| Tried {
                        tag,
                        next_ms: now + PUT_BACK_GAP_MS,
                        gap_ms: PUT_BACK_GAP_MS,
                        why: why.clone(),
                        put_back: true,
                    });
                    state.waits(host, why);
                }
                done => {
                    let why = match done {
                        Done::UpToDate => format!("{tag} was no longer there to install"),
                        done => said(done).0,
                    };
                    state.failed_to_install(now, &tag, &why);
                    state.waits(host, &why);
                }
            }
            done
        };
        let every = u64::try_from(LOOK_EVERY.as_millis()).unwrap_or(RUN_MS);
        if host.now_ms().saturating_sub(began) + every >= RUN_MS || over() {
            return done;
        }
        until_next_look(host, &agents, &state, waits, &mut seen);
    }
}

/// Waits [`LOOK_EVERY`]. While a release `waits` for running turns, it ends as soon as none runs or
/// their time is up.
fn until_next_look(host: &dyn Host, agents: &[Agent], state: &State, waits: bool, seen: &mut Seen) {
    let mut left = LOOK_EVERY;
    while !left.is_zero() {
        let mut nap = left;
        if waits {
            let turns_end = (state.seen_ms + FALLBACK_MS).saturating_sub(host.now_ms());
            if turns_end == 0 {
                return;
            }
            nap = left.min(LULL_EVERY).min(Duration::from_millis(turns_end));
        }
        host.pause(nap);
        left -= nap;
        if waits && at_lull(host, agents, false, seen).is_ok() {
            return;
        }
    }
}

/// Restarts the agents that are running or late onto the build `next` installed and checks them,
/// and puts the old build back when one fails. An urgent release that appears while it waits for a
/// turn is installed over that build, and every agent is moved onto that one instead.
fn move_onto(host: &dyn Host, mut state: State, mut next: Move, watch: &mut Watch) -> Done {
    loop {
        match finish(host, state, &next, watch) {
            Ok(done) => return done,
            Err(over) => {
                let last = std::mem::replace(&mut next, *over);
                // What was green before the first install, for an agent not seen running well since:
                // the build that waited may be at fault for what is red now. With nothing from then,
                // what is green now is all there is to go by.
                for (agent, before) in &mut next.running {
                    let seen = (agent.name.clone(), next.from.1.clone());
                    if watch.well.contains(&seen) {
                        continue;
                    }
                    let first = last.running.iter().find(|(a, _)| a.name == agent.name);
                    if let Some((_, first)) = first.filter(|(_, first)| !first.is_empty()) {
                        before.clone_from(first);
                        before.remove("work");
                    }
                }
                next.proven = if next.from.1 == last.from.1 {
                    last.proven
                } else {
                    Some(last.proven.unwrap_or(last.from))
                };
                state = State {
                    candidate: Some(next.tag.clone()),
                    tried: None,
                    held: None,
                    ..host.state()
                };
            }
        }
    }
}

/// The areas `doctor` proved well. When it couldn't read the copies' notes, the lines that need them
/// proved nothing, so a red there later is no news.
fn proven(doctor: &Doctor) -> BTreeSet<String> {
    let mut areas = green(&doctor.lines);
    if doctor.data["copies"]["unread"].is_string() {
        areas.remove("copies");
        areas.remove("teams bot");
    }
    areas
}

/// Installs `tag`, and notes what each running agent's doctor says before it. `hold` is the hold it
/// leaves a marked build in spite of, and `skip` what may not replace such a build.
#[allow(clippy::too_many_arguments)]
fn begin(
    host: &dyn Host,
    tag: &str,
    priority_commit: Option<&str>,
    agents: &[Agent],
    (running, late): (Vec<Agent>, Vec<Agent>),
    cut: bool,
    hold: Option<&Hold>,
    skip: &[String],
) -> Result<Move, Done> {
    // Those that answered at the lull, without asking again: one that has begun to restart since
    // is checked like the rest.
    let running: Vec<(Agent, BTreeSet<String>)> = running
        .into_iter()
        .map(|a| {
            let mut before = host.lines(&a).map(|d| proven(&d)).unwrap_or_default();
            // `ouro` is another program: how it does says nothing about this build.
            before.remove(crate::ouro_update::AREA);
            // This job's own line says how long a release has waited, not how this one runs.
            before.remove("update");
            // So does a download this Mac waits for.
            before.remove("tools");
            // And a job of Housesitter's, which no build here brings.
            before.remove(crate::push_line_check::AREA);
            // And a permission or an app these two need.
            before.remove("whereabouts");
            before.remove("read_chat");
            // And BlueBubbles, which updates itself.
            before.remove(crate::doctor_bluebubbles::AREA);
            // And a turn the restart cuts off for good.
            if cut {
                before.remove("work");
            }
            // This one goes when macOS clears its crash reports away.
            before.remove(crate::launchd_check::MACOS_KILLS);
            // And whether the agent's other machines can answer people: this one's own senses have
            // their own line.
            before.remove(crate::doctor_report::ANSWERING);
            // This one goes when the daemon gives its full status again.
            before.remove(crate::doctor_report::UNASKED);
            (a, before)
        })
        .collect();
    let Some(from) = host.installed() else {
        return Err(Done::Failed("the installed build could not be read".into()));
    };
    // Someone may have gone back to an older build, or installed another, since the lull or during
    // the download, so both look again.
    let new_hold = || host.on_hold().filter(|now| Some(now) != hold);
    if let Some(hold) = new_hold() {
        return Err(Done::OnHold(hold));
    }
    match host.install(tag, priority_commit, hold.is_some(), skip) {
        Ok(Some(tag)) => Ok(Move {
            tag,
            from,
            names: agents.iter().map(|a| a.name.clone()).collect(),
            running,
            late,
            cut,
            proven: None,
        }),
        Ok(None) => Err(Done::UpToDate),
        Err(e) => Err(new_hold().map_or_else(
            || {
                Done::Failed(format!(
                    "could not install {tag}, and tries again by itself: {e}"
                ))
            },
            Done::OnHold,
        )),
    }
}

/// Moves the agents onto the build that [`begin`] installed, or puts the old one back. Its error is
/// an urgent release that `watch` installed meanwhile, which every agent is to move onto instead.
fn finish(
    host: &dyn Host,
    mut state: State,
    this: &Move,
    watch: &mut Watch,
) -> Result<Done, Box<Move>> {
    let Move {
        tag,
        from: (from, from_commit),
        names,
        running,
        late,
        cut,
        proven,
    } = this;
    let cut = *cut;
    let known_good = proven.as_ref().map_or(from_commit, |(_, commit)| commit);
    // If it is put back for now, this is the one that waits.
    state.candidate = Some(tag.clone());
    // The build it leaves, or the one that waited, may have been marked during the wait.
    state.marked = mark(host, Some(from));
    // The agents' lines are from the last build that ran well.
    let lines_from = proven.as_ref().map_or(from, |(build, _)| build);
    let earlier = updater::is_newer(tag, lines_from);
    let build = host.installed();
    if let Some((_, commit)) = &build {
        state.restarting = Some(Restarting {
            tag: tag.clone(),
            commit: commit.clone(),
            from: from_commit.clone(),
            at_ms: host.now_ms(),
            pid: std::process::id(),
            back: false,
            proven: known_good.clone(),
            well: watch.well_on(commit),
        });
        host.save(&state);
    }
    let checked = match &build {
        Some((_, commit)) => restart_onto(host, running, commit, cut, earlier, watch),
        None => Err(Halt {
            restarted: 0,
            why: format!("{tag} was installed and its build could not be read"),
            busy: false,
            over: None,
        }),
    };
    let halt = match checked {
        Ok(mut checked) => {
            state.moved(from, tag);
            state = State {
                restarting: host.state().restarting,
                ..state.lasting()
            };
            host.save(&state);
            // One that didn't run before says nothing against this build when it doesn't now, so
            // it never puts the build back.
            for agent in late {
                let commit = build.as_ref().map_or("", |(_, commit)| commit);
                let one = [(agent.clone(), BTreeSet::new())];
                match restart_onto(host, &one, commit, cut, earlier, watch) {
                    Ok(seen) => checked.extend(seen),
                    Err(Halt {
                        over: Some(next), ..
                    }) => return Err(next),
                    Err(_) => {}
                }
            }
            host.save(&State {
                tried: watch.tries.tried.clone(),
                ..state.lasting()
            });
            let mut unchecked = names.clone();
            unchecked.retain(|name| !checked.contains(name));
            let unreached = unreached(host, running.iter().map(|(a, _)| a).chain(late), &checked);
            if let Some(back) = state.went_back {
                return Ok(Done::WentBack {
                    back: Box::new(back),
                    checked,
                    unchecked,
                    unreached,
                });
            }
            return Ok(Done::Installed {
                tag: tag.clone(),
                checked,
                unchecked,
                unreached,
            });
        }
        Err(Halt {
            over: Some(next), ..
        }) => return Err(next),
        Err(halt) => halt,
    };
    if let (Some((_, ours)), Some((other, theirs))) = (&build, host.installed())
        && *ours != theirs
    {
        return Ok(Done::Waiting(format!(
            "{other} was installed over {tag} while the job checked it, so the job left it there"
        )));
    }
    if !halt.busy {
        // It failed, so an urgent one isn't installed again while it's being put back.
        watch.failed = Some(Failure {
            tag: tag.clone(),
            from: from.clone(),
            at_ms: host.now_ms(),
            why: halt.why.clone(),
            rolled_back: false,
            agents: Vec::new(),
            commit: build.as_ref().map_or_else(String::new, |b| b.1.clone()),
            on: String::new(),
        });
    }
    let mut left = Vec::new();
    let mut unwell = Vec::new();
    let mut over = None;
    let none = BTreeSet::new();
    // An agent whose build didn't fail gets the whole wait for its turns again.
    watch.since_ms = host.now_ms();
    let back = host
        .put_back()
        .and_then(|()| match host.installed() {
            Some((_, commit)) if commit == *from_commit => Ok(()),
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
                proven: known_good.clone(),
                well: watch.well_on(from_commit),
            });
            host.save(&state);
            // A build that failed is not left running until its turns end.
            let cut = cut || !halt.busy;
            let earlier = updater::is_newer(from, lines_from);
            // What an agent never ran is checked like a new build, by the lines it had before.
            let ran = running.iter().map(|(agent, before)| {
                let before = if proven.is_some() { before } else { &none };
                (agent, before, false)
            });
            let all = ran.chain(late.iter().map(|agent| (agent, &none, true)));
            for (at, (agent, before, late)) in all.enumerate() {
                // The rest still run the old build, unless a restart of their own put them on the
                // new one. One that never answers may hang because of a build that failed; else it
                // may be at work on the old one.
                if at >= halt.restarted {
                    match needs(host, agent, from_commit) {
                        Some(true) => {}
                        // One that came onto this build by itself was never checked on it.
                        Some(false)
                            if proven.is_some()
                                && !late
                                && !watch
                                    .well
                                    .contains(&(agent.name.clone(), from_commit.clone())) => {}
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
                let one = [(agent.clone(), before.clone())];
                match restart_onto(host, &one, from_commit, cut, earlier, watch) {
                    Err(Halt {
                        over: Some(next), ..
                    }) => {
                        over = Some(next);
                        return Ok(());
                    }
                    Err(halt) if halt.busy => {
                        left.push(format!("{}, so it was left on {tag}", halt.why));
                    }
                    // The new build may have been what started a late one, and nothing says that
                    // build failed.
                    Err(why) if late && halt.busy => left.push(why.why),
                    // A late one that still doesn't start is as it was before.
                    Err(halt) if !(late && was_down && down()) => {
                        if proven.is_none() {
                            return Err(halt.why);
                        }
                        // The rest move too, so that all end on one build.
                        unwell.push(halt.why);
                    }
                    _ => {}
                }
            }
            if unwell.is_empty() {
                Ok(())
            } else {
                Err(unwell.join("; "))
            }
        });
    if let Some(next) = over {
        return Err(next);
    }
    state.restarting = None;
    let why = [vec![halt.why], left].concat().join("; ");
    if halt.busy && back.is_ok() {
        // The build was never judged: it is tried again at the next lull.
        let why = format!("{tag} was put back for now: {why}");
        state.held = Some(why.clone());
        state.tried = watch.tries.tried.clone();
        host.save(&state);
        return Ok(Done::Waiting(why));
    }
    let proven = proven.as_ref().filter(|_| back.is_err());
    let on = proven.and_then(|_| host.installed()).map(|(on, _)| on);
    let failed = Failure {
        tag: tag.clone(),
        from: proven.map_or_else(|| from.clone(), |(proven, _)| proven.clone()),
        on: on.filter(|on| on == from).unwrap_or_default(),
        at_ms: host.now_ms(),
        why: match &back {
            Ok(()) => why.clone(),
            Err(e) => format!("{why}; putting {from} back: {e}"),
        },
        rolled_back: back.is_ok(),
        agents: running
            .iter()
            .map(|(a, _)| a)
            .chain(late)
            .map(|a| a.name.clone())
            .collect(),
        commit: build.map_or_else(String::new, |(_, commit)| commit),
    };
    let mut failed_before = state.all_failed();
    failed_before.retain(|one| one != tag);
    state = State {
        seen_ms: state.seen_ms,
        failed: Some(failed.clone()),
        failed_before,
        tried: watch.tries.tried.clone(),
        ..state.lasting()
    };
    host.save(&state);
    Ok(match back {
        Ok(()) => Done::RolledBack {
            tag: tag.clone(),
            why,
        },
        Err(_) => Done::Stuck {
            tag: tag.clone(),
            from: from.clone(),
            why: failed.why,
        },
    })
}

/// The command that puts `from` back by hand, with each agent's restart.
fn recovery(failed: &Failure, tool: &str) -> String {
    if crate::schema_compatibility::refused(&failed.why) {
        return crate::schema_compatibility::REPAIR.replace("`ouro ", &format!("`{tool} "));
    }
    let mut steps = vec![format!("`{tool} update --version {}`", failed.from)];
    steps.extend(failed.agents.iter().map(|a| {
        format!(
            "`{tool} restart --agent {}`",
            ouro_core::ouro_cli::shell_word(a)
        )
    }));
    steps.join(", then ")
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

/// What held the release that waits at the last check.
fn last_check(state: &State) -> String {
    let at = ouro_arc::format_iso8601_utc(state.looked_ms);
    state.held.as_ref().map_or_else(String::new, |why| {
        format!(". At the last check, {at}: {why}")
    })
}

/// Which release waits, since when, what held it at the last check, and when turns and messages
/// stop holding it. Nothing once a build as new is installed, whoever installed it.
fn waiting(installed: Option<&str>, state: &State, tool: &str) -> Option<String> {
    let tag = state.candidate.as_deref()?;
    if !updater::is_newer(installed?, tag) {
        return None;
    }
    let at = ouro_arc::format_iso8601_utc;
    let held = last_check(state);
    let since = format!(
        "{tag} has waited to install since {}{held}",
        at(state.seen_ms)
    );
    if state.restarting.is_some() {
        return Some(since);
    }
    Some(format!(
        "{since}. From {}, running turns no longer hold it; `{tool} update` installs it now",
        at(state.seen_ms + FALLBACK_MS)
    ))
}

/// What to do about a release that waits [`State::too_long`], and which problem that is.
const TOO_LONG_FIX: &str =
    "look at what held it at the last check, and fix that; a real phone call may finish first";
const TOO_LONG: &str = "a release has waited too long to install";

/// With automatic updates off, only a fresh lookup can tell whether this install is current.
fn manual_line(installed: Option<&str>, tool: &str) -> Line {
    let off = |what: String| {
        Line::green(
            "update",
            format!("`autoUpdate` is off in agent.json; {what}"),
        )
    };
    let notice = |what| Line {
        unread: true,
        ..off(what)
    };
    let Some(installed) = installed
        .filter(|tag| updater::validate_tag(tag).is_ok() && updater::parse_version(tag).is_some())
    else {
        return notice("can't compare this install without a verified v2 release tag".into());
    };
    let unknown = || {
        notice(format!(
            "{installed} is installed; couldn't check GitHub for a newer release with `gh`. Doctor will try again next time"
        ))
    };
    let Some((release, marked)) = updater::release_for_doctor() else {
        return unknown();
    };
    let latest = &release.tag_name;
    if updater::validate_tag(latest).is_err() {
        return unknown();
    }
    if let Some(bad) = marked.iter().find(|bad| bad.tag == installed) {
        return notice(format!("{bad}; `{tool} update` goes back to {latest}"));
    }
    match updater::compare_versions(installed, latest) {
        Some(std::cmp::Ordering::Less) => {
            let available = match release.published_at {
                Some(when) => format!("has been available since {when}"),
                None => "is available (publication date unknown)".into(),
            };
            notice(format!("{installed} is behind; {latest} {available}"))
        }
        Some(std::cmp::Ordering::Equal) => off(format!("{installed} is current")),
        Some(std::cmp::Ordering::Greater) => off(format!(
            "{installed} is newer than the latest published release, {latest}"
        )),
        None => unknown(),
    }
}

fn job_problem(job: UpdateJob) -> Option<&'static str> {
    Some(match job {
        UpdateJob::Unsupported | UpdateJob::Loaded => return None,
        UpdateJob::Missing => {
            "this copy can't start its update job because it has no LaunchAgent plist"
        }
        UpdateJob::Unloaded => "this copy's LaunchAgent is not loaded",
        UpdateJob::Inactive => "this copy's LaunchAgent is loaded but not running",
        UpdateJob::Drift => "the loaded LaunchAgent doesn't match its plist",
        UpdateJob::Mismatch => "the LaunchAgent doesn't start this copy from this install",
        UpdateJob::Unreadable => "doctor couldn't verify this copy's LaunchAgent",
    })
}

fn enabled_line(job: UpdateJob, pending: Option<String>, tool: &str) -> Line {
    let Some(why) = job_problem(job) else {
        return Line::green(
            "update",
            pending.unwrap_or_else(|| {
                "automatic updates are on; this copy's loaded LaunchAgent matches this install"
                    .into()
            }),
        );
    };
    let next = pending.unwrap_or_else(|| format!("run `{tool} update` by hand"));
    Line {
        unread: true,
        ..Line::green("update", format!("`autoUpdate` is on, but {why}; {next}"))
    }
}

/// Doctor's `update` line. A rollback that still needs attention takes precedence over
/// checking for newer releases, even when automatic updates have since been turned off.
pub(crate) fn line(
    on: bool,
    job: UpdateJob,
    installed: Option<&str>,
    state: &State,
    hold: Option<&Hold>,
) -> Line {
    let binary = updater::current_main_binary();
    let tool = match binary.as_deref() {
        Ok(name) => name
            .strip_suffix(std::env::consts::EXE_SUFFIX)
            .unwrap_or(name),
        Err(_) => TOOL_NAME,
    };
    let mut report = line_for(tool, on, job, installed, state, hold);
    if let Err(why) = &binary {
        report.unread = true;
        report.says.push_str(&format!("; couldn't identify the native command: {why}. Check which install `{tool}` starts before using it"));
    }
    report
}

fn line_for(
    tool: &str,
    on: bool,
    job: UpdateJob,
    installed: Option<&str>,
    state: &State,
    hold: Option<&Hold>,
) -> Line {
    if on && job == UpdateJob::Unsupported {
        return Line::green(
            "update",
            format!(
                "updates only by hand here, since automatic updates run under macOS launchd: run `{tool} update`"
            ),
        );
    }
    let no_answer = no_answer(state).filter(|_| on);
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
        .filter(|bad| on && installed == Some(bad.tag.as_str()));
    // On a marked build a failed step off it is what matters, whatever holds newer ones, unless
    // someone has installed that build by name since.
    let stuck = here.is_some()
        && hold.is_none_or(|hold| hold.named.is_none())
        && (state.failed.as_ref()).is_some_and(|f| installed == Some(f.from.as_str()));
    let next = if on {
        waiting(installed, state, tool)
    } else {
        None
    };
    let leaving = here.map(|bad| {
        // By hand it would install one that failed here again.
        let now = if state.all_failed().is_empty() {
            format!("; `{tool} update` installs the newest good one now")
        } else {
            String::new()
        };
        // Unless the line also names a newer release that waits, which says this itself.
        let named = hold.is_none() && !stuck && next.is_some();
        let held = if named || state.candidate.is_none() {
            String::new()
        } else {
            last_check(state)
        };
        format!("{bad}, so this install leaves it by itself for a good release that hasn't failed here, as soon as there is one{now}{held}")
    });
    if let Some(hold) = hold.filter(|_| on && went_back.is_none() && !stuck) {
        let leaving = leaving
            .filter(|_| hold.named.is_none())
            .map_or_else(String::new, |says| format!(". {says}"));
        let mut line = enabled_line(job, None, tool);
        if line.unread {
            line.says.push_str(&format!(
                "; automatic updates are also on hold until {}",
                ouro_arc::format_iso8601_utc(hold.until_ms)
            ));
        } else {
            line.says = hold.why(tool);
        }
        line.says.push_str(&format!("{leaving}{also}"));
        return line;
    }
    let too_long =
        (next.is_some() || (leaving.is_some() && state.candidate.is_some())) && state.too_long();
    // A rollback is news while its build is installed; one it could not check, until another
    // build is.
    if job != UpdateJob::Unsupported
        && let Some(failed) = &state.failed
        && if failed.on.is_empty() {
            installed == Some(failed.from.as_str())
                || (!failed.rolled_back && installed == Some(failed.tag.as_str()))
        } else {
            installed == Some(failed.on.as_str())
        }
    {
        let when = ouro_arc::format_iso8601_utc(failed.at_ms);
        let hold = format!(
            ". Automatic updates, urgent ones too, then wait 7 days or until `{tool} update`"
        );
        let (mut says, fix) = if failed.rolled_back {
            (
                format!(
                    "the automatic update to {} failed at {when} ({}), so {} was put back",
                    failed.tag, failed.why, failed.from
                ),
                if on && job == UpdateJob::Loaded {
                    format!(
                        "{}; `{tool} update --version {}` tries this one again",
                        if stuck {
                            "every other good release gets one try by itself"
                        } else {
                            "a newer release can be tried at the next lull"
                        },
                        failed.tag
                    )
                } else if on {
                    format!(
                        "automatic updates aren't verified; run `{tool} update --check` to check for a newer release"
                    )
                } else {
                    format!(
                        "`autoUpdate` is off; run `{tool} update --check` to check for a newer release"
                    )
                },
            )
        } else if !failed.on.is_empty() {
            (
                format!(
                    "the automatic update to {} failed at {when}, and {}, which was put back, doesn't run well either: {}. {} is the last build that did",
                    failed.tag, failed.on, failed.why, failed.from
                ),
                format!("run {}{hold}", recovery(failed, tool)),
            )
        } else {
            (
                format!(
                    "the automatic update to {} failed at {when}, and {} could not be seen running again: {}",
                    failed.tag, failed.from, failed.why
                ),
                format!(
                    "run {}{}",
                    recovery(failed, tool),
                    if installed == Some(failed.from.as_str()) {
                        ""
                    } else {
                        &hold
                    }
                ),
            )
        };
        if on && let Some(why) = job_problem(job) {
            says.push_str(&format!("; {why}"));
        }
        // The agent has heard of the failure, so a long wait after it is a problem of its own.
        let (fix, problem) = if too_long {
            (format!("{TOO_LONG_FIX}. {fix}"), TOO_LONG.to_string())
        } else {
            (fix, format!("{} failed", failed.tag))
        };
        let next = leaving.filter(|_| stuck).or(next);
        return Line {
            area: "update".into(),
            ok: false,
            says: says + &next.map_or_else(String::new, |next| format!(". {next}")) + &also,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            problem: Some(problem),
            ..Line::default()
        };
    }
    if !on {
        return manual_line(installed, tool);
    }
    if let Some(WentBack { bad, to }) = went_back {
        let next = hold.map_or_else(
            || "a newer release can be tried at the next lull".into(),
            |hold| hold.says(tool),
        );
        let problem = job_problem(job).map_or_else(String::new, |why| format!("; {why}"));
        return Line {
            area: "update".into(),
            ok: false,
            says: format!("{bad}, so {to} was put back{problem}{also}"),
            fix: Some(format!(
                "{next}; `{tool} update --version {}` installs {} anyway",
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
    let mut line = enabled_line(job, next, tool);
    for more in marked.into_iter().chain(no_answer) {
        line.says.push_str(&format!(". {more}"));
    }
    if too_long {
        line.ok = false;
        line.fix = Some(TOO_LONG_FIX.into());
        line.actor = Some("agent-runnable".into());
        line.problem = Some(TOO_LONG.into());
    }
    line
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
#[derive(Clone)]
struct Mac {
    dir: PathBuf,
    main: String,
    /// The bundle of the agent whose daemon started the job, which may live outside
    /// `~/AgentBundles`.
    starter: Option<PathBuf>,
    state: PathBuf,
    target: updater::ReleaseTarget,
    /// The commits this process has seen to be no priority fix.
    ordinary: RefCell<BTreeSet<String>>,
    /// The release [`Host::fetch`] downloaded, and its archive.
    fetched: RefCell<Option<(String, updater::Archive)>>,
    /// The marks this process has read.
    marks: updater::Marks,
    /// For [`Host::marked`].
    marked: RefCell<Vec<BadRelease>>,
}

impl Mac {
    fn main_binary(&self) -> PathBuf {
        self.dir.join(&self.main)
    }

    fn starts_agent(&self, args: &[String], root: &Path) -> bool {
        if !launchd::runs_this_agent(args, root) {
            return false;
        }
        let Some(program) = args.first() else {
            return false;
        };
        let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let program = resolve(Path::new(program));
        let main = resolve(&self.main_binary());
        program == main
            || (main
                .file_name()
                .is_some_and(|name| name == self.target.main_binary_name().as_str())
                && launchd::native_program(&program)
                    .is_some_and(|name| name.starts_with("ouro-v2-"))
                && program.parent() == main.parent())
    }

    fn update(
        &self,
        hold: bool,
        failed: &[String],
        pinned: Option<(&str, &str)>,
    ) -> Result<updater::UpdateResult, String> {
        let options = updater::UpdateOptions {
            current_version: crate::cli_version().to_string(),
            repo: updater::DEFAULT_REPO.to_string(),
            requested_version: None,
            check_only: false,
            older: hold,
            failed: failed.to_vec(),
            install_dir: Some(self.dir.clone()),
            target: self.target,
        };
        let github = updater::HttpsReleaseTransport::new(crate::cli_version());
        let fetched = self.fetched.take().map(|(_, archive)| archive);
        let transport = updater::Fetched::new(&github, fetched);
        updater::run_pinned_update(&options, &transport, pinned)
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
            if self.starts_agent(&args, &root) {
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
        let Some(desc) = crate::contact_descriptor(&agent.root) else {
            return Live::Down;
        };
        match ControlClient::from_descriptor(&desc).status() {
            Ok(status) => Live::Up(status),
            Err(e) if crate::restart_cli::nobody_there(&e) => Live::Down,
            Err(e) => Live::Unsure(e),
        }
    }

    fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
        let transport = updater::HttpsReleaseTransport::new(crate::cli_version());
        let tag = Record::read(&self.main_binary()).and_then(|record| record.tag);
        let (tag, marked) = updater::newer_release(
            &transport,
            tag.as_deref(),
            self.target,
            hold,
            failed,
            &self.marks,
        )?;
        self.marked.replace(marked);
        Ok(tag)
    }

    fn marked(&self) -> Vec<BadRelease> {
        self.marked.borrow().clone()
    }

    fn unmarked(&self, tag: &str) -> bool {
        let transport = updater::HttpsReleaseTransport::new(crate::cli_version());
        self.marks.unmarked(&transport, tag)
    }

    fn priority(&self, base: &str, tag: &str) -> Result<Option<String>, String> {
        updater::priority::released(base, tag, &self.ordinary)
    }

    fn installed(&self) -> Option<(String, String)> {
        let record = Record::read(&self.main_binary()).filter(|r| !r.commit.is_empty())?;
        let name = record.tag.clone().unwrap_or_else(|| record.commit.clone());
        Some((name, record.commit))
    }

    fn on_hold(&self) -> Option<Hold> {
        previous::hold(&self.dir, self.now_ms())
    }

    fn fetch(&self, tag: &str) {
        let mut fetched = self.fetched.borrow_mut();
        if fetched.as_ref().is_none_or(|(here, _)| here != tag) {
            let github = updater::HttpsReleaseTransport::new(crate::cli_version());
            let archive = updater::fetch_archive(&github, tag, self.target).ok();
            *fetched = archive.map(|archive| (tag.into(), archive));
        }
    }

    fn install(
        &self,
        tag: &str,
        priority_commit: Option<&str>,
        hold: bool,
        failed: &[String],
    ) -> Result<Option<String>, String> {
        let pinned = priority_commit.map(|commit| (tag, commit));
        let (installed, marked) = match self.update(hold, failed, pinned)? {
            updater::UpdateResult::Installed(rep) => {
                // Where builds before this one kept the replaced build.
                let _ = std::fs::remove_dir_all(self.state.join("auto-update-previous"));
                (Some(rep.latest_version), rep.marked)
            }
            updater::UpdateResult::UpToDate(updater::CheckReport { marked, .. })
            | updater::UpdateResult::NoneGood { marked, .. } => (None, marked),
            // Only a first install unpacks the release beside it, and this one is installed.
            updater::UpdateResult::Check(_) | updater::UpdateResult::InstalledUnpacked(_) => {
                return Ok(None);
            }
        };
        // It read them afresh, so the next look needn't take a marked one for good.
        self.marks.learn(&marked);
        self.marked.replace(marked);
        Ok(installed)
    }

    fn put_back(&self) -> Result<(), String> {
        // Not the failed build: `ouro-v2 rollback` would go to it.
        previous::put_back(&self.dir, false)
    }

    fn restart(&self, agent: &Agent) -> Result<(), String> {
        let old = crate::read_descriptor(&agent.root).map_or(0, |d| d.started_at_ms);
        crate::restart_cli::submit(&agent.name, &agent.root, true)?;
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

    fn senses_back(&self, agent: &Agent) -> bool {
        let here = launchd::senses(&launchd::system, &launchd::agents_dir(), &agent.root);
        let here: Vec<String> = here.into_iter().map(|(id, _)| id).collect();
        here.is_empty()
            || crate::live_client_for(&agent.root)
                .and_then(|(_, client)| client.senses().ok())
                .is_some_and(|now| crate::restart_cli::any_back(&here, &now))
    }

    fn lines(&self, agent: &Agent) -> Option<Doctor> {
        let root = agent.root.to_string_lossy();
        let out = std::process::Command::new(self.main_binary())
            .args(["doctor", "--bundle", &root, "--json"])
            .output_once_ended()
            .ok()?;
        let mut report: Value = serde_json::from_slice(&out.stdout).ok()?;
        let data = report["data"].take();
        let lines = data["lines"].as_array()?;
        let lines = lines
            .iter()
            .filter_map(|l| Some((l["area"].as_str()?.to_string(), l["ok"] == true)))
            .collect();
        Some(Doctor { lines, data })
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
fn seen_on(checked: &[String], unchecked: &[String], unreached: &[String]) -> String {
    let mut text = String::new();
    if !checked.is_empty() {
        text += &format!("; seen running it: {}", checked.join(", "));
    }
    if !unchecked.is_empty() {
        text += &format!("; not seen running it: {}", unchecked.join(", "));
    }
    if !unreached.is_empty() {
        text += &format!(
            "; running it with none of their senses connected, so `{TOOL_NAME} doctor` is needed there: {}",
            unreached.join(", ")
        );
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
        Done::OnHold(hold) => (hold.why(TOOL_NAME), false),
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
            unreached,
        } => {
            let seen = seen_on(checked, unchecked, unreached);
            (format!("installed {tag}{seen}"), false)
        }
        Done::WentBack {
            back,
            checked,
            unchecked,
            unreached,
        } => {
            let WentBack { bad, to } = &**back;
            let seen = seen_on(checked, unchecked, unreached);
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
/// a run by hand asks for that job.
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
                let onto = match &done {
                    Done::Installed { tag, .. } => Some(tag),
                    Done::WentBack { back, .. } => Some(&back.to),
                    _ => None,
                };
                if let Some(tag) = onto {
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

/// Whether launchd is to start the job again now that a run ended with `done`. If not, a daemon
/// whose agent has `autoUpdate` on starts it within a minute. The job names the bundle it was
/// started for, so it ends with that agent, and while every agent here is stopped.
fn goes_on(host: &dyn Host, done: &Done, starter: Option<&Path>) -> bool {
    let agents = host.agents();
    !matches!(done, Done::Held(_) | Done::OnHold(_))
        && starter.is_none_or(|root| agents.iter().any(|a| a.root == root))
        && agents.iter().any(|a| !host.stopped(a))
}

/// Keeps the job from ending under one of `ouro`'s own update passes, and a pass from starting once
/// the job ends.
#[derive(Default)]
struct Passes {
    running: bool,
    ending: bool,
}

impl Passes {
    fn begin(&mut self) -> bool {
        // The first one is running from the moment the job starts it.
        self.running |= !self.ending;
        self.running
    }

    /// Whether the job may end now. No pass starts after this is asked.
    fn over(&mut self) -> bool {
        self.ending = true;
        !self.running
    }
}

/// `ouro`'s side of the job, in a thread of its own.
struct OuroJob<L> {
    home: PathBuf,
    mac: Mac,
    passes: Arc<Mutex<Passes>>,
    log: L,
}

impl<L: Fn(&str)> crate::ouro_update::Job for OuroJob<L> {
    fn now_ms(&self) -> u64 {
        self.mac.now_ms()
    }

    fn pause(&self, time: Duration) {
        self.mac.pause(time);
    }

    fn begin(&self) -> bool {
        lock(&self.passes).begin()
    }

    fn pass(&self) -> Option<crate::ouro_update::Kept> {
        let (agents, now) = (self.mac.agents(), self.mac.now_ms());
        let did = crate::ouro_update::run(&self.home, &agents, &launchd::system, now);
        if let Some(did) = &did {
            (self.log)(&format!("ouro: {}", did.says));
        }
        did
    }

    fn newer(&self) -> Result<(String, Vec<updater::OuroRelease>), String> {
        let installed = crate::ouro_update::installed(&self.home);
        updater::newer_ouro(&installed.ok_or("no `ouro` version is selected here")?)
    }

    fn urgent(&self, base: &str, commit: &str) -> Result<bool, String> {
        self.mac.priority(base, commit).map(|fix| fix.is_some())
    }

    fn retry(&self) -> crate::ouro_update::Retry {
        crate::ouro_update::retry(&self.home)
    }

    fn keep_retry(&self, retry: &crate::ouro_update::Retry) {
        crate::ouro_update::keep_retry(&self.home, retry);
        // Only now, or the job could end before the gap is kept.
        lock(&self.passes).running = false;
    }
}

fn lock(passes: &Mutex<Passes>) -> std::sync::MutexGuard<'_, Passes> {
    passes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs the job until `ouro`'s own update pass is over too, so that neither holds up the other and
/// the job never ends under that pass. After the first hour or install it ends as soon as the pass
/// does, for launchd to start the build that is installed by then.
fn beside(
    host: &dyn Host,
    goes_on: &dyn Fn(&Done) -> bool,
    pass_over: &dyn Fn() -> bool,
    log: &dyn Fn(&str),
) -> Done {
    let mut done = run(host);
    loop {
        log(&said(&done).0);
        if pass_over() {
            return done;
        }
        if !goes_on(&done) {
            host.pause(LOOK_EVERY);
        }
        done = run_until(host, pass_over);
    }
}

/// Runs the job for an hour, or until it has installed something. launchd then starts it again,
/// unless it is removed ([`goes_on`]). Run by hand, it only asks launchd for the job.
fn job(starter: Option<PathBuf>) -> Result<Done, String> {
    if !cfg!(target_os = "macos") {
        return Err("automatic updates run under macOS launchd".into());
    }
    let mac = Mac {
        dir: updater::default_install_dir()?,
        main: updater::current_main_binary()?,
        starter,
        state: state_dir().ok_or("no home folder to keep the update's state in")?,
        target: updater::current_target()?,
        ordinary: RefCell::default(),
        fetched: RefCell::default(),
        marks: updater::Marks::default(),
        marked: RefCell::default(),
    };
    // launchd names the job a process runs in XPC_SERVICE_NAME.
    if std::env::var("XPC_SERVICE_NAME").is_ok_and(|job| job == launchd::UPDATE_JOB) {
        let log = |text: &str| {
            let now = ouro_arc::format_iso8601_utc(SystemClock.now_ms());
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "{now} {text}");
            let _ = stdout.flush();
        };
        // A pass needs no lull and can take 45 minutes, in which a release may come out.
        let passes = Arc::new(Mutex::new(Passes::default()));
        let pass = crate::user_home_dir().map(|home| {
            // Before the thread starts, so that the job can't end ahead of the first pass.
            lock(&passes).running = true;
            let ouro = OuroJob {
                home,
                mac: mac.clone(),
                passes: Arc::clone(&passes),
                log,
            };
            std::thread::spawn(move || crate::ouro_update::watch(&ouro))
        });
        let again = |done: &Done| goes_on(&mac, done, mac.starter.as_deref());
        let over = || {
            lock(&passes).over()
                || pass
                    .as_ref()
                    .is_none_or(std::thread::JoinHandle::is_finished)
        };
        let done = beside(&mac, &again, &over, &log);
        if !again(&done) {
            // Ends this process, which is why everything is said first.
            let _ = launchd::system("launchctl", &["remove", launchd::UPDATE_JOB]);
        }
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
            "started the update job, which looks for a release every half minute and installs it within a minute of seeing it; {} says what it did",
            log.display()
        )
    } else {
        "the update job is already under way, and looks for a release every half minute".into()
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    #[test]
    fn either_native_discovery_keeps_versioned_copies_and_resolved_links_in_their_install() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&install).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        let root = dir.path().join("Ada.ouro");
        let target = updater::current_target().unwrap();
        let args = |program: &Path| {
            vec![
                program.to_string_lossy().into_owned(),
                "up".into(),
                "--foreground".into(),
                "--bundle".into(),
                root.to_string_lossy().into_owned(),
            ]
        };
        for main in ["ouro", "ouro-v2"] {
            let mac = Mac {
                dir: install.clone(),
                main: format!("{main}{}", target.exe_suffix),
                starter: None,
                state: dir.path().join("state"),
                target,
                ordinary: RefCell::default(),
                fetched: RefCell::default(),
                marks: updater::Marks::default(),
                marked: RefCell::default(),
            };
            for name in ["ouro", "ouro-v2", "ouro-v2-2.0.37", "ouro-v2-2.0.37-helper"] {
                let program = install.join(format!("{name}{}", target.exe_suffix));
                std::fs::write(&program, b"synthetic native program").unwrap();
                assert_eq!(
                    mac.starts_agent(&args(&program), &root),
                    name == main || (main == "ouro-v2" && name == "ouro-v2-2.0.37"),
                    "{main}: {name}"
                );
                let other_install = elsewhere.join(format!("{name}{}", target.exe_suffix));
                std::fs::write(&other_install, b"another install").unwrap();
                assert!(!mac.starts_agent(&args(&other_install), &root));
                assert!(!mac.starts_agent(&args(&program), &dir.path().join("Bea.ouro")));
            }
            #[cfg(unix)]
            {
                let links = dir.path().join(format!("{main}-links"));
                std::fs::create_dir(&links).unwrap();
                let native_link = links.join("ouro");
                std::os::unix::fs::symlink(mac.main_binary(), &native_link).unwrap();
                assert!(mac.starts_agent(&args(&native_link), &root));
            }
        }
    }

    const OLD: &str = "v2-alpha.47";
    const NEW: &str = "v2-alpha.48";
    const NEWER: &str = "v2-alpha.49";
    const NEWEST: &str = "v2-alpha.50";
    const MIN: u64 = 60_000;
    const HOUR: u64 = 60 * MIN;

    #[test]
    fn the_job_ends_between_ouro_passes_and_never_under_one() {
        let mut first = Passes {
            running: true,
            ending: false,
        };
        assert!(!first.over());
        assert!(first.begin(), "the pass it was started for still runs");
        first.running = false;
        assert!(first.over() && !first.begin() && first.over());
    }

    #[test]
    fn the_job_may_end_once_an_ouro_pass_has_kept_what_to_do_next() {
        let dir = tempfile::tempdir().unwrap();
        let passes = Arc::new(Mutex::new(Passes::default()));
        let ouro = OuroJob {
            home: dir.path().into(),
            mac: Mac {
                dir: dir.path().into(),
                main: updater::current_main_binary().unwrap(),
                starter: None,
                state: dir.path().into(),
                target: updater::current_target().unwrap(),
                ordinary: RefCell::default(),
                fetched: RefCell::default(),
                marks: updater::Marks::default(),
                marked: RefCell::default(),
            },
            passes: passes.clone(),
            log: |_: &str| {},
        };
        assert!(crate::ouro_update::Job::begin(&ouro));
        crate::ouro_update::Job::keep_retry(&ouro, &Default::default());
        assert!(lock(&passes).over());
    }

    /// `tag` installed, and checked on the one agent.
    fn onto(tag: &str) -> Done {
        Done::Installed {
            tag: tag.into(),
            checked: vec!["slugger".into()],
            unchecked: Vec::new(),
            unreached: Vec::new(),
        }
    }

    /// Doctor's areas, and whether each is fine.
    type Areas = Vec<(String, bool)>;

    /// A test world: one agent on one install, a release, and every step it was asked for.
    struct World {
        now: Cell<u64>,
        auto_update: Cell<bool>,
        turns: RefCell<Vec<usize>>,
        release: Option<&'static str>,
        /// The good release before the one installed, for a step back.
        before: Option<&'static str>,
        /// The releases marked bad on GitHub, and those marked once a download has begun.
        marked: Vec<BadRelease>,
        marked_later: Option<Vec<BadRelease>>,
        downloaded: Cell<bool>,
        /// The marks the last look or install met.
        met: RefCell<Vec<BadRelease>>,
        /// Why every install fails.
        install_error: Option<&'static str>,
        /// The builds that doctor is red on.
        fails: Vec<&'static str>,
        /// Whether doctor has a line that the old build lacks.
        new_area: bool,
        /// The build the busy second agent runs at first.
        neighbour_on: &'static str,
        /// What a look finds from each moment (ms) on, instead of `release`, or why it fails.
        looks: Vec<(u64, Result<Option<&'static str>, String>)>,
        began: u64,
        priority: Result<bool, String>,
        /// The one release that is urgent whatever `priority` says.
        urgent: Option<&'static str>,
        /// The minute and release of each question about priority.
        asked: RefCell<Vec<(u64, String)>>,
        /// Whether downloads fail, and the minute of each try.
        no_download: bool,
        /// How long a release takes to download.
        fetch_takes: u64,
        downloads: RefCell<Vec<u64>>,
        /// The build that already has that priority fix.
        fixed_in: Option<&'static str>,
        installed: RefCell<&'static str>,
        /// The build the last install replaced.
        previous: Cell<&'static str>,
        /// A build someone installs by hand at the job's first pause.
        by_hand: Cell<Option<&'static str>>,
        /// Whether the new build comes up running and green.
        good: bool,
        /// The one build that doesn't, whatever `good` says.
        bad: Option<&'static str>,
        /// Whether the second agent does badly on every build but the old one.
        unwell_neighbour: bool,
        /// Whether the first agent's mail works, by the moment (ms) and the installed build.
        mail: fn(u64, &str) -> bool,
        /// The one release that can't be downloaded.
        no_download_of: Option<&'static str>,
        /// The minute of the last install.
        installed_at: Cell<u64>,
        /// Whether an install leaves the twin down until `twin_at`.
        twin_stays_down: bool,
        /// The minutes between which the twin restarts a second time.
        twin_again: Option<(u64, u64)>,
        /// The first minute doctor can be read for the first agent.
        doctor_from: u64,
        /// What doctor could read at the first pause from this minute on.
        peek_at: u64,
        peeked: RefCell<Option<State>>,
        /// Whether a restart may cut a running turn off.
        may_cut: bool,
        /// When the first agent's phone call ends.
        call_until: Cell<u64>,
        /// Whether the first agent starts a turn that doesn't end once the new build is installed.
        turn_after_install: bool,
        /// The minutes at which the first agent doesn't answer once the new build is installed.
        no_answer: std::ops::Range<u64>,
        /// The minutes at which its voice sense is between connections.
        no_voice: std::ops::Range<u64>,
        /// Whether doctor's `work` line is red once the new build is installed.
        work_turns_red: bool,
        /// How long the first agent is on a call that starts with the install.
        call_after_install: u64,
        /// How long it is on a call that starts during the restart. Its voice sense runs the old
        /// build until then.
        call_during_restart: u64,
        /// Whether a second agent starts a turn once the new build is installed, and the first
        /// one when the old build is back.
        busy_neighbour: bool,
        /// Whether that second agent is on a call instead, until the new build is gone.
        on_call: bool,
        /// What happens once the old build is back, instead of that second agent being idle: it is
        /// "silent" until restarted, or "on the new build" and as busy as before, or its
        /// "sense" is on that build; or the "first" agent has a turn, or "the first a call", that
        /// doesn't end; or the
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
        /// Whether no sense connects to any daemon.
        unheard: bool,
        /// When a second agent's daemon is back, with one there.
        twin_at: Cell<Option<u64>>,
        /// The build that daemon runs.
        twin_on: Cell<&'static str>,
        state: RefCell<State>,
        hold: RefCell<Option<Hold>>,
        hold_during_checks: RefCell<Option<Hold>>,
        /// Doctor's lines on the old release and on the new one, instead of the usual ones.
        line_change: RefCell<Option<[Areas; 2]>>,
        /// Doctor's facts at each look at the new build beside those lines, the last one from then
        /// on, or "no answer". At a "busy" or "down" look the daemon doesn't say what it runs.
        facts: RefCell<Vec<Value>>,
        /// Which of those two the last look was.
        mute: Cell<Option<&'static str>>,
        /// What the job wrote in its log.
        log: RefCell<Vec<String>>,
        steps: RefCell<Vec<String>>,
        /// Each change of the build the first agent runs and whether that is on trial.
        trials: RefCell<Vec<(String, bool)>>,
    }

    /// launchd, running the update job as process `pid`, or not at all.
    fn job_as(pid: Option<u32>) -> impl Fn(&str, &[&str]) -> Result<String, String> {
        move |program, _| match (program, pid) {
            ("id", _) => Ok("501\n".into()),
            (_, Some(pid)) => Ok(format!("job = {{\n\tstate = running\n\tpid = {pid}\n}}")),
            _ => Err("Could not find service".into()),
        }
    }

    impl World {
        fn new(good: bool) -> Self {
            Self {
                now: Cell::new(100 * HOUR),
                auto_update: Cell::new(true),
                turns: RefCell::new(vec![0]),
                release: Some(NEW),
                before: None,
                marked: Vec::new(),
                marked_later: None,
                downloaded: Cell::new(false),
                met: RefCell::default(),
                install_error: None,
                fails: Vec::new(),
                new_area: false,
                neighbour_on: OLD,
                looks: Vec::new(),
                began: 100 * HOUR,
                priority: Ok(false),
                urgent: None,
                asked: RefCell::default(),
                no_download: false,
                fetch_takes: 0,
                downloads: RefCell::default(),
                fixed_in: None,
                installed: RefCell::new(OLD),
                previous: Cell::new(OLD),
                by_hand: Cell::new(None),
                good,
                bad: None,
                unwell_neighbour: false,
                mail: |_, _| true,
                no_download_of: None,
                installed_at: Cell::new(0),
                twin_stays_down: false,
                twin_again: None,
                doctor_from: 0,
                peek_at: u64::MAX,
                peeked: RefCell::default(),
                may_cut: false,
                call_until: Cell::new(0),
                turn_after_install: false,
                no_answer: 0..0,
                no_voice: 0..0,
                work_turns_red: false,
                call_after_install: 0,
                call_during_restart: 0,
                busy_neighbour: false,
                on_call: false,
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
                unheard: false,
                twin_at: Cell::new(None),
                twin_on: Cell::new(OLD),
                state: RefCell::default(),
                hold: RefCell::default(),
                hold_during_checks: RefCell::default(),
                line_change: RefCell::default(),
                facts: RefCell::default(),
                mute: Cell::new(None),
                log: RefCell::default(),
                steps: RefCell::default(),
                trials: RefCell::default(),
            }
        }

        fn note_trial(&self) {
            let agent = self.agent();
            let on = self.on(&agent);
            let job = job_as(Some(std::process::id()));
            let now = on_trial(self.state(), &agent.name, &on, &job);
            let mut trials = self.trials.borrow_mut();
            if trials.last() != Some(&(on.clone(), now)) {
                trials.push((on, now));
            }
        }

        fn on_trial(&self) -> Vec<(String, bool)> {
            self.trials.borrow().clone()
        }

        fn minute(&self) -> u64 {
            self.elapsed() / MIN
        }

        fn elapsed(&self) -> u64 {
            self.now.get() - self.began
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
            let later = self.marked_later.as_ref().filter(|_| self.downloaded.get());
            later.unwrap_or(&self.marked)
        }

        fn on_a_marked_build(&self) -> bool {
            !self.unmarked(*self.installed.borrow())
        }

        /// What GitHub offers, as [`Host::newer`] says, noting the marks met on the way.
        fn pick(&self, hold: bool, failed: &[String]) -> Result<Option<&'static str>, String> {
            let mut release = Ok(self.release);
            for (from, next) in &self.looks {
                if self.elapsed() >= *from {
                    release = next.clone();
                }
            }
            let here = *self.installed.borrow();
            let release = release?.filter(|tag| self.unmarked(tag));
            let found = if self.on_a_marked_build() {
                let good = |tag: &&str| !failed.iter().any(|one| one == tag) && self.unmarked(tag);
                let (release, before) = (release.filter(good), self.before.filter(good));
                if hold {
                    before.or(release)
                } else {
                    release.or(before)
                }
            } else {
                release.filter(|tag| !hold && updater::is_newer(here, tag))
            };
            let mut met = self.marks().to_vec();
            met.retain(|bad| {
                bad.tag == here || found.is_none_or(|good| updater::is_newer(good, &bad.tag))
            });
            self.met.replace(met);
            Ok(found)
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
            self.note_trial();
            if self.minute() >= self.peek_at && self.peeked.borrow().is_none() {
                *self.peeked.borrow_mut() = Some(self.state());
            }
            self.now.set(self.now.get() + ms);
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
                let busy = *self.installed.borrow() != self.neighbour_on || stays;
                let turns = usize::from(busy && !self.on_call);
                let live = usize::from(
                    self.on_call && busy && (stays || *self.installed.borrow() != NEWER),
                );
                let commit =
                    |new| format!("commit-of-{}", if new { NEW } else { self.neighbour_on });
                return Live::Up(json!({"active_turns": vec![json!({}); turns],
                    "engine": {"commit": commit(stays)},
                    "installed_engine": {"commit": self.installed().unwrap().1},
                    "senses": {"senses": [{"id": "teams", "connected": true,
                        "health": {"commit": commit(stays || then == Some("sense")), "live": live}}]}}));
            }
            match self.mute.get().filter(|_| *self.installed.borrow() != OLD) {
                Some("down") => return Live::Down,
                Some(_) => return Live::Unsure("timed out".into()),
                None => {}
            }
            let twin_at = self.twin_at.get().filter(|_| agent.name == "twin");
            let again = self
                .twin_again
                .is_some_and(|(from, to)| (from..to).contains(&self.minute()));
            if twin_at.is_some_and(|at| self.now.get() < at || again) {
                return Live::Down;
            }
            if self.stopped.get() && self.down != Some("by hand")
                || self.now.get() < self.back_at.get()
            {
                return Live::Down;
            }
            if *self.installed.borrow() != OLD && self.no_answer.contains(&self.minute()) {
                return Live::Unsure("timed out".into());
            }
            let connected = !self.no_voice.contains(&self.minute());
            let mut status = json!({"active_turns": vec![json!({}); self.turns.borrow()[0]],
                "senses": {"senses": [{"id": "voice", "enabled": true, "connected": connected,
                    "health": {"live": usize::from(self.now.get() < self.call_until.get())}}]}});
            status["engine"] = json!({"commit": self.on(agent)});
            Live::Up(status)
        }
        fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
            Ok(self.pick(hold, failed)?.map(str::to_string))
        }
        fn marked(&self) -> Vec<BadRelease> {
            self.met.borrow().clone()
        }
        fn unmarked(&self, tag: &str) -> bool {
            !self.marks().iter().any(|bad| bad.tag == tag)
        }
        fn priority(&self, base: &str, tag: &str) -> Result<Option<String>, String> {
            self.asked.borrow_mut().push((self.minute(), tag.into()));
            if self.urgent == Some(tag) {
                return Ok(Some(format!("commit-of-{tag}")));
            }
            if self
                .fixed_in
                .is_some_and(|build| base == format!("commit-of-{build}"))
            {
                return Ok(None);
            }
            self.priority
                .clone()
                .map(|urgent| urgent.then(|| format!("commit-of-{tag}")))
        }
        fn installed(&self) -> Option<(String, String)> {
            let tag = *self.installed.borrow();
            Some((tag.into(), format!("commit-of-{tag}")))
        }
        fn on_hold(&self) -> Option<Hold> {
            self.hold.borrow().clone()
        }
        fn fetch(&self, _: &str) {
            self.now.set(self.now.get() + self.fetch_takes);
            self.downloaded.set(true);
        }
        fn install(
            &self,
            tag: &str,
            priority_commit: Option<&str>,
            hold: bool,
            failed: &[String],
        ) -> Result<Option<String>, String> {
            let idle = self.turns.borrow()[0] == 0;
            assert!(idle || self.may_cut, "installed during a running turn");
            if self.no_download || self.no_download_of == Some(tag) {
                self.downloads.borrow_mut().push(self.minute());
                return Err("connection reset".into());
            }
            if let Some(why) = self.install_error {
                return Err(why.into());
            }
            let leaves = self.on_a_marked_build();
            let release = if leaves {
                self.pick(hold, failed)?.unwrap()
            } else {
                let all = [NEW, NEWER, NEWEST];
                all.into_iter().find(|r| *r == tag).unwrap()
            };
            if let Some(commit) = priority_commit {
                assert_eq!(commit, format!("commit-of-{release}"));
            }
            if !leaves && !updater::is_newer(*self.installed.borrow(), release) {
                return Ok(None);
            }
            self.step(&format!("install {release}"));
            if self.call_after_install > 0 {
                self.call_until
                    .set(self.now.get() + self.call_after_install);
            }
            if self.turn_after_install {
                *self.turns.borrow_mut() = vec![1];
            }
            self.previous.set(self.installed.replace(release));
            self.installed_at.set(self.minute());
            if !self.twin_stays_down {
                self.twin_at.set(self.twin_at.get().map(|_| 0));
            }
            self.twin_on.set(release);
            self.stopped
                .set(matches!(self.down, Some("before" | "by hand")));
            Ok(Some(release.into()))
        }
        fn put_back(&self) -> Result<(), String> {
            self.step("put back");
            let was = std::mem::replace(&mut *self.installed.borrow_mut(), self.previous.get());
            if self.busy_neighbour && was == NEW {
                let ends = self.then != Some("first");
                if self.then == Some("the first a call") {
                    self.call_until.set(u64::MAX);
                }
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
            let back = self
                .steps
                .borrow()
                .iter()
                .rev()
                .find_map(|s| match s.as_str() {
                    "put back" => Some(true),
                    s => s.starts_with("install").then_some(false),
                });
            assert_eq!(now, Some((format!("commit-of-{tag}"), back == Some(true))));
            self.step(&format!("restart onto {tag}"));
            self.note_trial();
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
            if self.call_during_restart > 0 {
                self.call_until
                    .set(self.now.get() + self.call_during_restart);
            }
            if agent.name == "twin" {
                self.twin_on.set(tag);
            } else {
                self.behind.set(self.earlier.take());
                if self.behind.get().is_some() {
                    // The turn the restart cut off is over by the next one.
                    *self.turns.borrow_mut() = vec![0];
                }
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
            let facts = &mut *self.facts.borrow_mut();
            let next = facts.first().and_then(Value::as_str);
            self.mute
                .set(["busy", "down"].into_iter().find(|how| next == Some(how)));
            if *self.installed.borrow() != OLD && self.mute.get().is_some() {
                if facts.len() > 1 {
                    facts.remove(0);
                }
                return false;
            }
            let old_voice = self.call_during_restart > 0 && self.now.get() < self.call_until.get();
            commit == self.on(agent) && !old_voice
        }
        fn senses_back(&self, _: &Agent) -> bool {
            !self.unheard
        }
        fn say(&self, what: &str) {
            self.log.borrow_mut().push(what.into());
        }
        fn lines(&self, agent: &Agent) -> Option<Doctor> {
            if let Some(hold) = self.hold_during_checks.take() {
                *self.hold.borrow_mut() = Some(hold);
            }
            if let Some([before, after]) = self.line_change.borrow().as_ref() {
                let new = *self.installed.borrow() != OLD;
                let looks = &mut *self.facts.borrow_mut();
                let data = match looks.len() {
                    _ if !new => Value::Null,
                    0 => Value::Null,
                    1 => looks[0].clone(),
                    _ => looks.remove(0),
                };
                if new && data == "no answer" {
                    return None;
                }
                return Some(Doctor {
                    lines: if new { after.clone() } else { before.clone() },
                    data,
                });
            }
            if agent.name == "slugger" && self.minute() < self.doctor_from {
                return None;
            }
            let new = *self.installed.borrow() != OLD;
            let unwell = self.unwell_neighbour && agent.name == "neighbour";
            let here = *self.installed.borrow();
            let bad = new && (!self.good || unwell)
                || self.bad == Some(here)
                || self.fails.contains(&here);
            let mut killed = self.killed.borrow_mut();
            let senses_down = new && killed.first() == Some(&"senses");
            if senses_down {
                killed.remove(0);
            }
            let mut lines = vec![
                ("lanes".into(), !bad),
                ("work".into(), !(new && self.work_turns_red)),
                ("teams".into(), !senses_down),
                ("copies".into(), false),
                (
                    "mail".into(),
                    agent.name == "neighbour"
                        || (self.mail)(self.elapsed(), *self.installed.borrow()),
                ),
                // BlueBubbles updated itself at the same moment, which is no fault of the build.
                (crate::doctor_bluebubbles::AREA.into(), !new),
                // A newer release has waited too long by the time this one is checked.
                ("update".into(), !new),
                // Another machine was paused meanwhile, which says nothing about this build.
                (crate::doctor_report::ANSWERING.into(), !new),
            ];
            if !new {
                lines.push((crate::launchd_check::MACOS_KILLS.into(), true));
                lines.push((crate::doctor_report::UNASKED.into(), true));
            }
            if new && self.new_area {
                lines.push(("new".into(), true));
            }
            Some(Doctor {
                lines,
                data: Value::Null,
            })
        }
        fn state(&self) -> State {
            self.state.borrow().clone()
        }
        fn save(&self, state: &State) {
            *self.state.borrow_mut() = state.clone();
        }
    }

    #[test]
    fn notes_that_could_not_be_read_before_an_update_hold_nothing_against_it() {
        let areas = |copies: Value| {
            let lines = ["copies", "teams bot", "work"].map(|a| (a.to_string(), true));
            let doctor = Doctor {
                lines: lines.to_vec(),
                data: json!({"copies": copies}),
            };
            proven(&doctor).into_iter().collect::<Vec<_>>()
        };
        assert_eq!(areas(json!([])), ["copies", "teams bot", "work"]);
        assert_eq!(areas(json!({"unread": "git: gone"})), ["work"]);
    }

    use crate::schema_compatibility::fixture as data;

    struct CompatibilityDisk {
        world: World,
        dir: tempfile::TempDir,
        db: PathBuf,
        migrate: bool,
    }
    impl Host for CompatibilityDisk {
        fn now_ms(&self) -> u64 {
            self.world.now_ms()
        }
        fn pause(&self, time: Duration) {
            self.world.pause(time);
        }
        fn agents(&self) -> Vec<Agent> {
            self.world.agents()
        }
        fn live(&self, agent: &Agent) -> Live {
            self.world.live(agent)
        }
        fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
            self.world.newer(hold, failed)
        }
        fn marked(&self) -> Vec<BadRelease> {
            self.world.marked()
        }
        fn unmarked(&self, tag: &str) -> bool {
            self.world.unmarked(tag)
        }
        fn priority(&self, base: &str, tag: &str) -> Result<Option<String>, String> {
            self.world.priority(base, tag)
        }
        fn installed(&self) -> Option<(String, String)> {
            self.world.installed()
        }
        fn on_hold(&self) -> Option<Hold> {
            self.world.on_hold()
        }
        fn install(
            &self,
            tag: &str,
            commit: Option<&str>,
            hold: bool,
            failed: &[String],
        ) -> Result<Option<String>, String> {
            let schema = ouro_arc::SCHEMA_VERSION - u32::from(tag == OLD);
            data::install(self.dir.path(), tag, schema)?;
            let tag = self.world.install(tag, commit, hold, failed)?;
            if tag.is_some() && self.migrate {
                data::migrate_database(self.dir.path(), &self.db);
            }
            Ok(tag)
        }
        fn put_back(&self) -> Result<(), String> {
            previous::put_back(self.dir.path(), false)?;
            self.world.put_back()
        }
        fn restart(&self, agent: &Agent) -> Result<(), String> {
            self.world.restart(agent)
        }
        fn stopped(&self, agent: &Agent) -> bool {
            self.world.stopped(agent)
        }
        fn restarting(&self, agent: &Agent) -> bool {
            self.world.restarting(agent)
        }
        fn runs(&self, agent: &Agent, commit: &str) -> bool {
            self.world.runs(agent, commit)
        }
        fn lines(&self, agent: &Agent) -> Option<Doctor> {
            self.world.lines(agent)
        }
        fn state(&self) -> State {
            self.world.state()
        }
        fn save(&self, state: &State) {
            self.world.save(state);
        }
    }

    #[test]
    pub(crate) fn recovery_compatibility_checks_real_installed_files_and_saved_data() {
        for migrate in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = data::prepare(dir.path(), false);
            let (out, text) = previous::go_back(dir.path(), 1, None);
            assert!(out.error.is_none(), "{text}");
            let host = CompatibilityDisk {
                world: World::new(false),
                dir,
                db,
                migrate,
            };
            let done = run(&host);
            let binary = data::main(host.dir.path());
            let actual = Record::read(&binary).unwrap();
            if migrate {
                assert!(matches!(done, Done::Stuck { .. }), "{done:?}");
                assert_eq!(actual.tag.as_deref(), Some(NEW));
                data::assert_readable(&host.db, ouro_arc::SCHEMA_VERSION);
                let failed = host.state().failed.unwrap();
                assert!(!failed.rolled_back);
                assert!(crate::schema_compatibility::refused(&failed.why));
                assert!(
                    recovery(&failed, "ouro").contains("`ouro update --version <compatible-tag>`")
                );
                assert!(
                    recovery(&failed, "/opt/ouro-v2")
                        .contains("`/opt/ouro-v2 update --version <compatible-tag>`")
                );
                assert!(!recovery(&failed, "ouro").contains(&format!("--version {OLD}")));
                let before = host.world.steps.borrow().clone();
                let unchanged = std::fs::read(&binary).unwrap();
                assert_eq!(run(&host), Done::UpToDate);
                assert_eq!(host.state().failed, Some(failed));
                assert_eq!(std::fs::read(&binary).unwrap(), unchanged);
                assert_eq!(*host.world.steps.borrow(), before);
                data::assert_readable(&host.db, ouro_arc::SCHEMA_VERSION);
            } else {
                assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
                assert_eq!(actual.tag.as_deref(), Some(OLD));
                data::assert_readable(&host.db, ouro_arc::SCHEMA_VERSION - 1);
            }
        }
    }

    #[test]
    pub(crate) fn marked_bad_compatibility_preserves_the_build_data_hold_and_mark_after_migration()
    {
        for migrated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = data::prepare(dir.path(), migrated);
            let binary = data::main(dir.path());
            let kept = previous::folder(dir.path()).join(binary.file_name().unwrap());
            let hold_path = previous::folder(dir.path()).join("hold.json");
            let hold = Hold {
                from: NEWER.into(),
                until_ms: u64::MAX,
                named: None,
            };
            std::fs::write(&hold_path, serde_json::to_vec(&hold).unwrap()).unwrap();
            let before = [
                std::fs::read(&binary).unwrap(),
                std::fs::read(&kept).unwrap(),
                std::fs::read(&hold_path).unwrap(),
            ];
            let mut world = on_a_marked_release();
            world.release = None;
            *world.hold.borrow_mut() = Some(hold);
            let mark = world.marked[0].clone();
            let host = CompatibilityDisk {
                world,
                dir,
                db,
                migrate: false,
            };
            let done = run(&host);
            if migrated {
                let text = said(&done).0;
                assert!(matches!(done, Done::Failed(_)), "{done:?}");
                assert!(crate::schema_compatibility::refused(&text), "{text}");
                assert!(
                    text.contains("ouro update --version <compatible-tag>"),
                    "{text}"
                );
                assert_eq!(
                    [
                        std::fs::read(&binary).unwrap(),
                        std::fs::read(&kept).unwrap(),
                        std::fs::read(&hold_path).unwrap(),
                    ],
                    before
                );
                assert_eq!(host.installed().unwrap().0, NEW);
                assert_eq!(host.state().marked, Some(mark));
                assert!(host.state().went_back.is_none());
                assert!(host.world.steps.borrow().is_empty());
                data::assert_readable(&host.db, ouro_arc::SCHEMA_VERSION);
            } else {
                assert!(
                    matches!(done, Done::WentBack { ref back, .. } if back.to == OLD),
                    "{done:?}"
                );
                assert_eq!(Record::read(&binary).unwrap().tag.as_deref(), Some(OLD));
                assert_eq!(host.state().went_back.unwrap().bad, mark);
                data::assert_readable(&host.db, ouro_arc::SCHEMA_VERSION - 1);
            }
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

        let doctor = line(
            true,
            UpdateJob::Loaded,
            Some(OLD),
            &State::default(),
            Some(&hold),
        );
        assert!(doctor.ok);
        assert!(
            doctor.says.contains("wait until 2023-11-14"),
            "{}",
            doctor.says
        );
        let missing = line(
            true,
            UpdateJob::Missing,
            Some(OLD),
            &State::default(),
            Some(&hold),
        );
        assert!(missing.unread && missing.says.contains("on hold until 2023-11-14"));

        *world.hold.borrow_mut() = None;
        run(&world);
        assert_eq!(*world.installed.borrow(), NEW);
    }

    #[test]
    fn a_release_published_while_it_looks_installs_at_the_next_look() {
        let mut world = World::new(true);
        world.looks = vec![
            (0, Ok(None)),
            (7 * MIN, Err("connection reset".into())),
            (9 * MIN, Ok(Some(NEW))),
        ];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.minute(), 9);

        // One look at an agent.json that can't be read, or a hold that ends, holds only that look.
        for on_hold in [false, true] {
            let world = Mends {
                world: World::new(true),
                on_hold,
            };
            assert_eq!(run(&world), onto(NEW), "{on_hold}");
            assert_eq!(world.world.minute(), 3, "{on_hold}");
        }

        // A look that fails all hour is repeated all hour, and never ends the run early.
        let mut world = World::new(true);
        world.looks = vec![(0, Err("connection reset".into()))];
        let done = run(&world);
        assert!(matches!(done, Done::Failed(_)), "{done:?}");
        assert_eq!(world.minute(), 59);
    }

    #[test]
    fn a_newer_release_replaces_the_one_that_waits() {
        for urgent in [Some(NEWER), None] {
            let mut world = World::new(true);
            world.looks = vec![(0, Ok(Some(NEW))), (10_000, Ok(Some(NEWER)))];
            world.urgent = urgent;
            world.may_cut = true;
            *world.turns.borrow_mut() = vec![1];
            assert_eq!(run(&world), onto(NEWER), "{urgent:?}");
            assert_eq!(world.elapsed(), FALLBACK_MS, "{urgent:?}");
            // GitHub counts this question, so it is asked once for each release.
            let asked = [(0, NEW.to_string()), (0, NEWER.to_string())];
            assert_eq!(*world.asked.borrow(), asked);
        }
    }

    #[test]
    fn a_failed_priority_check_is_repeated_every_two_minutes() {
        let mut world = never_idle(true, 0);
        world.call_until.set(u64::MAX);
        world.priority = Err("HTTP 403".into());
        assert!(matches!(run(&world), Done::Waiting(_)));
        let asked: Vec<u64> = world.asked.borrow().iter().map(|(at, _)| *at).collect();
        let every_two: Vec<u64> = (0..60).step_by(2).collect();
        assert_eq!(asked, every_two);
    }

    #[test]
    fn a_download_that_keeps_failing_is_tried_less_and_less_often_across_runs() {
        let mut world = World::new(true);
        world.no_download = true;
        for _ in 0..3 {
            let done = run(&world);
            assert!(matches!(done, Done::Failed(_)), "{done:?}");
        }
        let tries = [0, 1, 3, 7, 15, 31, 61, 91, 121, 151];
        assert_eq!(*world.downloads.borrow(), tries);
        let held = world.state().held.unwrap();
        assert!(held.contains("connection reset"), "{held}");

        // The next release starts afresh.
        world.release = Some(NEWER);
        world.downloads.borrow_mut().clear();
        let start = world.minute();
        run(&world);
        assert_eq!(world.downloads.borrow()[..3], [start, start + 1, start + 3]);
    }

    #[test]
    fn a_network_that_comes_back_is_used_at_once() {
        let mut world = never_idle(true, 0);
        world.may_cut = true;
        world.urgent = Some(NEW);
        world.no_download = true;
        world.looks = vec![
            (0, Ok(Some(NEW))),
            (4 * MIN, Err("offline".into())),
            (17 * MIN, Ok(Some(NEW))),
        ];
        run(&world);
        assert_eq!(world.downloads.borrow()[..5], [0, 1, 3, 17, 18]);
    }

    #[test]
    fn a_release_put_back_for_a_busy_agent_waits_an_hour_even_in_a_new_run() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        assert!(matches!(run(&world), Done::Waiting(_)));
        let installs = |world: &World| {
            let steps = world.steps.borrow();
            steps.iter().filter(|s| s.starts_with("install")).count()
        };
        assert_eq!(installs(&world), 1);
        let next = world.state().tried.unwrap().next_ms;
        // The run after one that ended late starts at once.
        world.now.set(next - HOUR + MIN);
        world.busy_neighbour = false;
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), next);

        // One that has become urgent doesn't wait for that.
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        run(&world);
        let next = world.state().tried.unwrap().next_ms;
        world.now.set(next - HOUR + MIN);
        world.may_cut = true;
        // Now only a turn holds it, which an urgent one may cut off.
        world.on_call = false;
        world.urgent = Some(NEW);
        run(&world);
        assert_eq!(installs(&world), 2);
        assert!(world.now.get() < next);
    }

    #[test]
    fn an_urgent_release_ends_the_wait_for_a_busy_agent_and_moves_every_agent() {
        for good in [true, false] {
            let mut world = World::new(good);
            world.busy_neighbour = true;
            world.may_cut = true;
            world.good = true;
            world.bad = (!good).then_some(NEWER);
            world.looks = vec![(0, Ok(Some(NEW))), (10_000, Ok(Some(NEWER)))];
            world.urgent = Some(NEWER);
            let done = run(&world);
            assert_eq!(
                world.steps.borrow()[..3],
                [
                    "install v2-alpha.48",
                    "restart onto v2-alpha.48",
                    "install v2-alpha.49",
                ]
            );
            if good {
                assert!(world.elapsed() < FALLBACK_MS, "{}", world.elapsed());
                let Done::Installed { tag, checked, .. } = done else {
                    panic!("{done:?}")
                };
                assert_eq!((tag.as_str(), checked.len()), (NEWER, 2));
                assert_eq!(world.state(), State::default());
            } else {
                assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
                let failed = world.state().failed.unwrap();
                assert_eq!((failed.tag.as_str(), failed.from.as_str()), (NEWER, NEW));
                assert_eq!(*world.installed.borrow(), NEW);
            }
        }
    }

    #[test]
    fn a_release_is_on_trial_until_the_agent_runs_well_on_it_or_it_is_put_back() {
        let on = |build: &str, trial| (format!("commit-of-{build}"), trial);
        for good in [true, false] {
            let mut world = World::new(good);
            // Keeps the job busy after it has seen the first agent.
            world.busy_neighbour = true;
            world.may_cut = true;
            run(&world);
            let after = if good { NEW } else { OLD };
            assert_eq!(world.on_trial(), [on(NEW, true), on(after, false)]);
        }
    }

    #[test]
    fn a_build_put_back_before_it_was_known_good_is_still_on_trial() {
        let of = |build: &str| format!("commit-of-{build}");
        // An urgent release went over one that nobody had seen run well yet, and came back off.
        let mut now = Restarting {
            commit: of(NEW),
            from: of(NEWER),
            proven: of(OLD),
            back: true,
            ..Default::default()
        };
        assert!(now.unproven("slugger", &of(NEW)) && now.unproven("slugger", &of(NEWER)));
        assert!(!now.unproven("slugger", &of(OLD)));
        now.well.insert("slugger".into());
        assert!(!now.unproven("slugger", &of(NEW)) && now.unproven("twin", &of(NEW)));

        // An older job says only which build it installs, and over which.
        for (back, good, new) in [(false, OLD, NEW), (true, NEW, OLD)] {
            let old = json!({"tag": NEW, "commit": of(NEW), "from": of(OLD), "at_ms": 1,
                "pid": 1, "back": back});
            let old: Restarting = serde_json::from_value(old).unwrap();
            assert!(!old.unproven("slugger", &of(good)));
            assert!(old.unproven("slugger", &of(new)));
        }
    }

    #[test]
    fn an_update_job_that_dies_during_a_trial_leaves_no_turn_without_a_limit() {
        for after in [None, Some(43)] {
            let dir = tempfile::tempdir().unwrap();
            let job = std::sync::Arc::new(std::sync::Mutex::new(Some(42)));
            let runs = std::sync::Arc::clone(&job);
            let store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
            let store = store.with_trial(std::sync::Arc::new(move || {
                let restarting = Some(Restarting {
                    commit: NEW.into(),
                    from: OLD.into(),
                    pid: 42,
                    ..Default::default()
                });
                let state = State {
                    restarting,
                    ..State::default()
                };
                on_trial(state, "slugger", NEW, &job_as(*runs.lock().unwrap()))
            }));
            let message = ouro_arc::InboundEvent {
                transport: "test",
                idempotency_key: "k",
                payload: &json!({}),
            };
            store.record_inbound(&message, 1).unwrap();
            let start = || {
                let started = store.begin_turn("k", 3, 10).unwrap();
                store.recover_incomplete(3).unwrap();
                started
            };
            for attempt in 1..=5 {
                assert_eq!(start(), ouro_arc::TurnStart::Started { attempt });
            }
            *job.lock().unwrap() = after;
            for attempt in 6..=8 {
                assert_eq!(start(), ouro_arc::TurnStart::Started { attempt });
            }
            let turn = store.turn_attempt("k").unwrap().unwrap();
            assert_eq!(turn.status, ouro_arc::TurnStatus::Abandoned);
        }
    }

    #[test]
    fn a_failed_urgent_release_never_leaves_an_agent_on_a_build_it_does_not_run_well_on() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.may_cut = true;
        world.unwell_neighbour = true;
        world.looks = vec![(0, Ok(Some(NEW))), (10_000, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        let done = run(&world);
        assert!(matches!(done, Done::Stuck { .. }), "{done:?}");
        let state = world.state();
        let failed = state.failed.as_ref().unwrap();
        assert_eq!(
            (&*failed.tag, &*failed.on, &*failed.from),
            (NEWER, NEW, OLD)
        );
        let red = line(true, UpdateJob::Loaded, Some(NEW), &state, None);
        assert!(!red.ok);
        let fix = red.fix.unwrap();
        assert!(fix.contains(&format!("update --version {OLD}`")), "{fix}");
        assert!(fix.contains("wait 7 days"), "{fix}");
        assert!(line(true, UpdateJob::Loaded, Some(OLD), &state, None).ok);
        let missing = line(true, UpdateJob::Missing, Some(NEW), &state, None);
        assert!(!missing.ok && missing.says.contains("no LaunchAgent plist"));
        assert_eq!(missing.fix.as_deref(), Some(fix.as_str()));
    }

    #[test]
    fn an_urgent_release_answers_for_what_it_breaks_and_nothing_else() {
        let outcome = |mail: fn(u64, &str) -> bool| {
            let mut world = World::new(true);
            world.busy_neighbour = true;
            world.may_cut = true;
            world.mail = mail;
            world.looks = vec![(0, Ok(Some(NEW))), (20_000, Ok(Some(NEWER)))];
            world.urgent = Some(NEWER);
            run(&world)
        };
        // Its sign-in ran out while the job waited for the other agent.
        let done = outcome(|ms, _| ms < 10_000);
        assert!(
            matches!(&done, Done::Installed { tag, .. } if tag == NEWER),
            "{done:?}"
        );
        // The release before had mended it.
        let done = outcome(|_, on| on == NEW);
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
    }

    #[test]
    fn an_agent_that_came_onto_the_waiting_build_by_itself_is_checked_on_it() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.may_cut = true;
        world.unwell_neighbour = true;
        world.bad = Some(NEWER);
        world.then = Some("on the new build");
        world.looks = vec![(0, Ok(Some(NEW))), (10_000, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        let done = run(&world);
        assert!(matches!(done, Done::Stuck { .. }), "{done:?}");
    }

    #[test]
    fn doctor_names_the_release_that_waits_behind_a_busy_agent_and_why() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        world.priority = Err("gh is signed out".into());
        world.looks = vec![(0, Ok(Some(NEW))), (5 * MIN, Ok(Some(NEWER)))];
        world.peek_at = 30;
        run(&world);
        let seen = world.peeked.borrow().clone().unwrap();
        assert_eq!(seen.candidate.as_deref(), Some(NEWER));
        let held = seen.held.unwrap();
        assert!(held.contains("gh is signed out"), "{held}");
    }

    #[test]
    fn a_failed_download_keeps_its_place_after_the_older_release_is_put_back() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        world.may_cut = true;
        world.no_download_of = Some(NEWER);
        world.looks = vec![(0, Ok(Some(NEW))), (5 * MIN, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        for _ in 0..3 {
            run(&world);
        }
        let tries = world.downloads.borrow();
        let gaps: Vec<u64> = tries.windows(2).map(|t| t[1] - t[0]).collect();
        assert!(gaps.len() > 5, "{tries:?}");
        assert!(gaps.is_sorted(), "{tries:?}");
    }

    #[test]
    fn an_agent_already_waited_out_does_not_hold_an_urgent_release_again() {
        for down in [true, false] {
            let mut world = World::new(true);
            world.busy_neighbour = true;
            world.may_cut = true;
            if down {
                world.twin_at.set(Some(u64::MAX));
                world.twin_stays_down = true;
            } else {
                // Up, with a restart that never ends.
                world.job_done_at.set(u64::MAX);
            }
            world.looks = vec![(0, Ok(Some(NEW))), (17 * MIN, Ok(Some(NEWER)))];
            world.urgent = Some(NEWER);
            *world.installed.borrow_mut() = NEW;
            let mut seen = Seen::default();
            for minute in 0..=12 {
                world.now.set(world.began + minute * MIN);
                let _ = at_lull(&world, &world.agents(), true, &mut seen);
            }
            let mut watch = Watch::new(&State::default(), seen, world.began);
            world.now.set(world.began + 17 * MIN);
            assert_eq!(watch.look(&world).unwrap().tag, NEWER);
            assert_eq!(world.installed_at.get(), 17);
        }
        // One that came back at minute 14 is waited for when it restarts again at 40.
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.may_cut = true;
        world.twin_at.set(Some(world.began + 14 * MIN));
        world.twin_stays_down = true;
        world.twin_again = Some((40, 45));
        world.looks = vec![(0, Ok(Some(NEW))), (41 * MIN, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        *world.installed.borrow_mut() = NEW;
        let mut seen = Seen::default();
        for minute in 0..=12 {
            world.now.set(world.began + minute * MIN);
            let _ = at_lull(&world, &world.agents(), true, &mut seen);
        }
        let mut watch = Watch::new(&State::default(), seen, world.began);
        for minute in 13..45 {
            world.now.set(world.began + minute * MIN);
            assert!(watch.look(&world).is_none(), "{minute}");
        }
        world.now.set(world.began + 45 * MIN);
        let next = watch.look(&world).unwrap();
        assert_eq!((next.tag.as_str(), next.running.len()), (NEWER, 3));
        assert_eq!(world.installed_at.get(), 45);
    }

    #[test]
    fn an_agent_that_came_back_while_the_watch_waited_is_waited_for_again() {
        let mut world = World::new(true);
        world.twin_at.set(Some(world.began + 14 * MIN));
        world.twin_stays_down = true;
        world.twin_again = Some((40, 45));
        *world.installed.borrow_mut() = NEW;
        let mut seen = Seen::default();
        for minute in 0..=12 {
            world.now.set(world.began + minute * MIN);
            let _ = at_lull(&world, &world.agents(), true, &mut seen);
        }
        let mut watch = Watch::new(&State::default(), seen, world.began);
        world.now.set(world.began + 14 * MIN);
        assert!(watch.look(&world).is_none());
        seen = watch.seen;
        world.now.set(world.began + 41 * MIN);
        assert!(
            at_lull(&world, &world.agents(), true, &mut seen)
                .unwrap_err()
                .contains("twin is restarting")
        );
        world.now.set(world.began + 45 * MIN);
        let (running, late) = at_lull(&world, &world.agents(), true, &mut seen).unwrap();
        assert_eq!((running.len(), late.len()), (2, 0));
    }

    #[test]
    fn a_second_restart_is_waited_for_after_failed_downloads_too() {
        let mut world = World::new(true);
        world.no_download = true;
        // The tries fall at minutes 12, 13, 15, 19, 27 and 43.
        world.twin_at.set(Some(world.began + 30 * MIN));
        world.twin_again = Some((40, 48));
        run(&world);
        let tries = world.downloads.borrow();
        assert!(tries.contains(&27) && tries.contains(&48), "{tries:?}");
        assert!(!tries.iter().any(|at| (40..48).contains(at)), "{tries:?}");
    }

    #[test]
    fn an_agent_doctor_could_not_read_before_is_judged_by_what_it_says_before_the_urgent_one() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        world.may_cut = true;
        world.doctor_from = 30;
        world.mail = |_, on| on != NEWER;
        world.looks = vec![(0, Ok(Some(NEW))), (40 * MIN, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        let done = run(&world);
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        let why = world.state().failed.unwrap().why;
        assert!(why.contains("doctor's mail line(s) for slugger"), "{why}");
    }

    #[test]
    fn one_lost_look_does_not_start_a_failing_install_afresh() {
        let mut world = World::new(true);
        world.no_download = true;
        world.looks = vec![(0, Ok(Some(NEW)))];
        for lost in (9..180).step_by(10) {
            world.looks.push((lost * MIN, Err("timed out".into())));
            world.looks.push(((lost + 1) * MIN, Ok(Some(NEW))));
        }
        for _ in 0..3 {
            run(&world);
        }
        let tries = world.downloads.borrow();
        let last_hour = tries.iter().filter(|at| **at >= 120).count();
        assert!(last_hour <= 3, "{tries:?}");
    }

    #[test]
    fn an_urgent_release_also_ends_the_wait_to_put_one_back() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        world.may_cut = true;
        world.then = Some("first");
        // The neighbour's hour is over by then, and the wait for the first agent's turn has begun.
        world.looks = vec![(0, Ok(Some(NEW))), (HOUR + 10_000, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        let done = run(&world);
        assert!(
            matches!(&done, Done::Installed { tag, .. } if tag == NEWER),
            "{done:?}"
        );
        assert_eq!(
            world.steps.borrow()[2..4],
            ["put back", "install v2-alpha.49"]
        );
        assert!(world.minute() < 72, "{}", world.minute());
    }

    #[test]
    fn a_release_missing_for_one_look_keeps_its_place() {
        let mut world = World::new(true);
        world.may_cut = true;
        *world.turns.borrow_mut() = vec![1];
        // The call ends while the release is missing, and the wait for the turn was over by then.
        world.call_until.set(world.now.get() + 170_000);
        world.looks = vec![
            (0, Ok(Some(NEW))),
            (150_000, Ok(None)),
            (180_000, Ok(Some(NEW))),
        ];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.elapsed(), 180_000);
    }

    #[test]
    fn a_release_installs_while_ouro_s_own_pass_still_runs() {
        let mut world = World::new(true);
        world.looks = vec![(0, Ok(None)), (MIN, Ok(Some(NEW)))];
        let at = Cell::new(None);
        let log = |said: &str| {
            if said.starts_with("installed") {
                at.set(Some(world.minute()));
            }
        };
        beside(&world, &|_| true, &|| world.minute() >= 30, &log);
        assert_eq!(at.get(), Some(1));
        assert!(world.minute() >= 30, "ending the job would end the pass");

        // The installed build takes over once the pass is done.
        let mut world = World::new(true);
        world.looks = vec![(0, Ok(None)), (MIN, Ok(Some(NEW)))];
        beside(&world, &|_| true, &|| world.minute() >= 5, &|_| {});
        assert!((5..7).contains(&world.minute()), "{}", world.minute());
    }

    /// A world where updates are held for its first three minutes: by an agent.json that can't be
    /// read, or by a build someone went back to.
    struct Mends {
        world: World,
        on_hold: bool,
    }

    impl Mends {
        fn held(&self) -> bool {
            self.world.minute() < 3
        }
    }

    impl Host for Mends {
        fn now_ms(&self) -> u64 {
            self.world.now_ms()
        }
        fn pause(&self, time: Duration) {
            self.world.pause(time);
        }
        fn agents(&self) -> Vec<Agent> {
            self.world.auto_update.set(self.on_hold || !self.held());
            self.world.agents()
        }
        fn live(&self, a: &Agent) -> Live {
            self.world.live(a)
        }
        fn newer(&self, hold: bool, failed: &[String]) -> Result<Option<String>, String> {
            assert!(
                !self.held() || hold,
                "looked for a newer one while updates are held"
            );
            self.world.newer(hold, failed)
        }
        fn installed(&self) -> Option<(String, String)> {
            self.world.installed()
        }
        fn on_hold(&self) -> Option<Hold> {
            (self.on_hold && self.held()).then(|| Hold {
                from: NEW.into(),
                until_ms: self.world.began + 3 * MIN,
                named: None,
            })
        }
        fn install(
            &self,
            tag: &str,
            commit: Option<&str>,
            hold: bool,
            failed: &[String],
        ) -> Result<Option<String>, String> {
            self.world.install(tag, commit, hold, failed)
        }
        fn put_back(&self) -> Result<(), String> {
            self.world.put_back()
        }
        fn restart(&self, a: &Agent) -> Result<(), String> {
            self.world.restart(a)
        }
        fn stopped(&self, a: &Agent) -> bool {
            self.world.stopped(a)
        }
        fn restarting(&self, a: &Agent) -> bool {
            self.world.restarting(a)
        }
        fn runs(&self, a: &Agent, c: &str) -> bool {
            self.world.runs(a, c)
        }
        fn lines(&self, a: &Agent) -> Option<Doctor> {
            self.world.lines(a)
        }
        fn state(&self) -> State {
            self.world.state()
        }
        fn save(&self, s: &State) {
            self.world.save(s);
        }
    }

    #[test]
    fn the_job_goes_on_until_updates_are_off_or_its_agent_is_gone_or_stopped() {
        let world = World::new(true);
        let root = world.agent().root;
        let again = |done: &Done, starter: &Path| goes_on(&world, done, Some(starter));
        for done in [
            Done::UpToDate,
            Done::Failed("offline".into()),
            Done::KnownBad(NEW.into()),
            onto(NEW),
        ] {
            assert!(again(&done, &root), "{done:?}");
        }
        assert!(!again(&Done::Held("slugger".into()), &root));
        let hold = Hold {
            from: NEW.into(),
            until_ms: 1,
            named: None,
        };
        assert!(!again(&Done::OnHold(hold), &root));
        assert!(!again(&Done::UpToDate, Path::new("/b/gone.ouro")));
        world.stopped.set(true);
        assert!(!again(&Done::UpToDate, &root));
    }

    /// An update during which doctor's lines go from `before` to `after`.
    fn update_between(before: &[(&str, bool)], after: &[(&str, bool)]) -> (World, Done) {
        let world = World::new(true);
        let lines = |of: &[(&str, bool)]| of.iter().map(|(a, ok)| ((*a).into(), *ok)).collect();
        *world.line_change.borrow_mut() = Some([lines(before), lines(after)]);
        let done = run(&world);
        (world, done)
    }

    #[test]
    fn a_release_that_turns_imessage_healthy_stays() {
        let before = [("imessage", false), ("imessage arrivals", true)];
        let (world, done) = update_between(&before, &[("imessage", true)]);
        assert_eq!(done, onto(NEW));
        assert_eq!(*world.installed.borrow(), NEW);
        assert_eq!(world.state(), State::default());
    }

    #[test]
    fn a_release_stays_when_a_passing_note_clears_and_goes_when_it_turns_red() {
        for note in PASSING_NOTES {
            let before = [("lanes", true), (*note, true)];
            let (_, cleared) = update_between(&before, &[("lanes", true)]);
            assert_eq!(cleared, onto(NEW), "{note}");
            let (_, red) = update_between(&before, &[("lanes", true), (*note, false)]);
            assert!(matches!(red, Done::RolledBack { .. }), "{note}: {red:?}");
        }
    }

    #[test]
    fn a_release_goes_back_when_imessage_turns_red_or_a_line_is_gone() {
        let before = [("imessage", true), ("imessage arrivals", true)];
        let (world, done) = update_between(&before, &[("imessage", false)]);
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        assert_eq!(*world.installed.borrow(), OLD);
        assert!(world.state().failed.unwrap().why.contains("imessage"));

        // The last three are gone when what they are about can't be read.
        for area in ["lanes", "imessage", "habits", "copilot", "sign-ins"] {
            let (world, done) =
                update_between(&[("daemon", true), (area, true)], &[("daemon", true)]);
            assert!(matches!(done, Done::RolledBack { .. }), "{area}: {done:?}");
            assert!(world.state().failed.unwrap().why.contains(area));
        }
    }

    /// What doctor knows on a busy Mac where the new build, up since ms 1000, runs well: it wrote a
    /// note that isn't out yet, its first sync was cut off, and the other copy is late too.
    fn slow() -> Value {
        json!({
            "started_ms": 1_000,
            "sync": {"problem": "slow", "at_ms": 2_000, "push_failed": false},
            "copies": [
                {"machine": "m1", "name": "mini", "host": "h1", "here": true, "alive": false,
                    "stopped": true, "teams": {"why": "sense_unhealthy"}},
                {"machine": "m2", "name": "studio", "host": "h2", "here": false, "alive": false,
                    "stopped": false, "teams": {"offers": "b"}},
            ],
            "own_note": {"at_ms": 2_000, "age_ms": 30_000, "sent": false,
                "teams": {"offers": "a", "verdict": {"kind": "here"}}},
        })
    }

    /// An update after which `red` are red, with what doctor knows at each look.
    fn turned_red(red: &[&str], facts: Vec<Value>) -> (World, Done) {
        let all = ["lanes", "teams", "opening", "sync", "copies", "teams bot"];
        let world = World::new(true);
        let lines = |red: &[&str]| all.map(|a| (a.to_string(), !red.contains(&a))).to_vec();
        *world.line_change.borrow_mut() = Some([lines(&[]), lines(red)]);
        *world.facts.borrow_mut() = facts;
        let done = run(&world);
        (world, done)
    }

    fn stays(red: &[&str], facts: Value) -> World {
        let (world, done) = turned_red(red, vec![facts.clone()]);
        assert_eq!(done, onto(NEW), "{red:?} {facts}");
        assert_eq!(*world.installed.borrow(), NEW);
        assert_eq!(world.steps.borrow().len(), 2, "one restart");
        world
    }

    fn goes_back(red: &[&str], facts: Value) {
        let (world, done) = turned_red(red, vec![facts.clone()]);
        assert!(matches!(done, Done::RolledBack { .. }), "{red:?} {facts}");
        assert_eq!(*world.installed.borrow(), OLD);
        // As long as a check has always taken.
        assert_eq!(world.minute(), 11, "{red:?} {facts}");
    }

    #[test]
    fn a_release_stays_through_reds_it_did_not_cause_and_the_log_says_why() {
        let world = stays(&["opening"], Value::Null);
        assert_eq!(world.minute(), 0, "nothing to wait for");
        assert!(world.log.borrow()[0].contains("opening"));
        let (_, gone) = update_between(&[("opening", true)], &[("lanes", true)]);
        assert_eq!(gone, onto(NEW));

        let world = stays(&["copies", "opening", "teams bot"], slow());
        let log = world.log.borrow().join("\n");
        for area in ["copies", "opening", "teams bot"] {
            assert!(log.contains(&format!("`{area}`")), "{log}");
        }
        assert!(log.contains("not out yet"), "{log}");

        stays(&["sync"], slow());
        // No try of the new build's has ended yet: what is there is from the one before it.
        let mut before = slow();
        before["sync"] = json!({"problem": "git: refused", "at_ms": 999});
        stays(&["sync"], before.clone());
        before["sync"] = json!({"problem": "its first sync hasn't finished yet"});
        stays(&["sync"], before);
        // Its own note is out, and only the other copy's is late.
        let mut other = slow();
        other["copies"][0] = json!({"machine": "m1", "name": "mini", "host": "h1", "here": true,
            "alive": true});
        other["own_note"]["sent"] = json!(true);
        other["own_note"]["teams"]["verdict"] =
            json!({"kind": "held", "holder_machine": "m2", "answers": true, "proves": false});
        stays(&["copies", "teams bot"], other);
    }

    #[test]
    fn a_release_goes_back_when_the_new_build_is_why_a_line_is_red() {
        let all = ["opening", "sync", "copies", "teams bot"];
        // Beside a line that is really broken, and with no facts to go by.
        for area in all {
            goes_back(&[area, "lanes"], slow());
            goes_back(&[area, "teams"], slow());
        }
        for area in ["sync", "copies", "teams bot"] {
            goes_back(&[area], Value::Null);
        }
        let with = |at: &str, value: Value| {
            let mut facts = slow();
            *facts.pointer_mut(at).unwrap() = value;
            facts
        };
        goes_back(&["sync"], with("/sync/push_failed", json!(true)));
        goes_back(&["sync"], with("/sync/push_failed", Value::Null));

        // The new build wrote no note, can't read one, or can't tell its copies or machine.
        for area in ["copies", "teams bot"] {
            goes_back(&[area], with("/own_note", Value::Null));
            goes_back(&[area], with("/own_note/at_ms", json!(999)));
            // Written once, by a daemon that has stopped writing them since.
            goes_back(&[area], with("/own_note/age_ms", json!(600_000)));
            goes_back(&[area], with("/copies/1", json!({"unreadable": true})));
            goes_back(&[area], with("/copies", json!({"off": "no_remote"})));
        }
        // All notes are in.
        let mut heard = slow();
        for copy in heard["copies"].as_array_mut().unwrap() {
            copy["alive"] = json!(true);
        }
        heard["own_note"]["sent"] = json!(true);
        goes_back(&["copies"], heard.clone());
        goes_back(&["teams bot"], heard);
        let mut unplaced = slow();
        unplaced["copies"][0] = json!({"name": "mini", "host": null, "here": true, "alive": true});
        goes_back(&["copies"], unplaced);

        // What the new build itself says of Teams is bad, however late the notes are.
        for word in [
            Value::Null,
            json!({"offers": "a", "why": "sense_unhealthy", "verdict": {"kind": "here"}}),
            json!({"offers": "a", "proved": false, "verdict": {"kind": "here"}}),
            json!({"offers": "a", "unread": true, "verdict": {"kind": "here"}}),
            json!({"offers": "a", "model_login_rejected": true, "verdict": {"kind": "here"}}),
            json!({"offers": "a", "verdict": {"kind": "lost"}}),
            json!({"offers": "a", "verdict": {"kind": "held", "holder_machine": "m2",
                "answers": false, "proves": true}}),
        ] {
            goes_back(&["teams bot"], with("/own_note/teams", word));
        }
    }

    #[test]
    fn a_cause_that_only_shows_later_in_the_check_still_puts_the_release_back() {
        let mut refused = slow();
        refused["sync"]["push_failed"] = json!(true);
        // Also when the push after it is cut off.
        for facts in [
            vec![slow(), slow(), refused.clone()],
            vec![slow(), refused, slow()],
        ] {
            let (_, done) = turned_red(&["sync"], facts);
            assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        }
        // A daemon that went down and came back by itself isn't well, whatever it says now.
        let mut again = slow();
        again["started_ms"] = json!(1_500);
        let (_, done) = turned_red(&["sync"], vec![slow(), again.clone()]);
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        let (_, done) = turned_red(&["opening"], vec![slow(), again]);
        assert_eq!(done, onto(NEW));

        // A busy Mac misses a look, also the last. A build that stopped answering misses more.
        let missed = |looks: usize| {
            let mut facts = vec![slow(); SETTLE_LOOKS as usize - looks];
            facts.extend(vec![json!("no answer"); looks]);
            turned_red(&["sync"], facts).1
        };
        assert_eq!(missed(1), onto(NEW));
        assert!(matches!(missed(4), Done::RolledBack { .. }));

        // So it does one that can't say what it runs, but not one that is down at the end.
        let ends = |how: &str| {
            let mut facts = vec![slow(); SETTLE_LOOKS as usize - 1];
            facts.push(json!(how));
            turned_red(&["sync"], facts).1
        };
        assert_eq!(ends("busy"), onto(NEW));
        assert!(matches!(ends("down"), Done::RolledBack { .. }));
    }

    /// The new build installed with the one agent not running.
    fn unchecked() -> Done {
        Done::Installed {
            tag: NEW.into(),
            checked: Vec::new(),
            unchecked: vec!["slugger".into()],
            unreached: Vec::new(),
        }
    }

    #[test]
    fn an_update_says_when_no_sense_came_back_and_keeps_a_release_that_did_not_cause_it() {
        let mut world = World::new(true);
        world.unheard = true;
        let done = run(&world);
        let Done::Installed {
            checked, unreached, ..
        } = &done
        else {
            panic!("{done:?}")
        };
        assert_eq!(checked, &["slugger"]);
        assert_eq!(unreached, checked);
        assert!(said(&done).0.contains("none of their senses connected"));

        let agent = world.agent();
        let checked = [agent.name.clone()];
        assert_eq!(
            super::unreached(&world, [&agent].into_iter(), &checked),
            checked
        );
        world.stopped.set(true);
        assert!(super::unreached(&world, [&agent].into_iter(), &checked).is_empty());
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
    fn nothing_cuts_a_phone_call_off_and_the_release_goes_in_once_it_ends() {
        for urgent in [None, Some(NEW)] {
            let mut world = never_idle(true, 2 * FALLBACK_MS);
            world.urgent = urgent;
            world.call_until.set(world.now.get() + 40 * MIN);
            assert_eq!(run(&world), onto(NEW), "{urgent:?}");
            assert_eq!(world.minute(), 40, "{urgent:?}");
        }
        let world = never_idle(true, 2 * FALLBACK_MS);
        world.call_until.set(u64::MAX);
        let Done::Waiting(why) = run(&world) else {
            panic!("a call holds the update")
        };
        assert!(why.contains("slugger is on 1 live call(s)"), "{why}");
        assert!(world.steps.borrow().is_empty());
    }

    #[test]
    fn a_call_that_starts_with_the_install_ends_before_any_restart() {
        for urgent in [None, Some(NEW)] {
            let mut world = World::new(true);
            world.urgent = urgent;
            world.call_after_install = 20 * MIN;
            assert_eq!(run(&world), onto(NEW), "{urgent:?}");
            assert_eq!(world.minute(), 20, "{urgent:?}");
        }
    }

    #[test]
    fn a_call_that_starts_during_the_restart_does_not_fail_the_release() {
        let mut world = World::new(true);
        world.call_during_restart = 30 * MIN;
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.minute(), 30);
    }

    #[test]
    fn a_missed_look_does_not_end_a_call() {
        let mut world = World::new(true);
        world.urgent = Some(NEW);
        world.call_after_install = 20 * MIN;
        // The call was seen before the silence, however long that is.
        world.no_answer = 5..12;
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.minute(), 20);

        // Silent from the start, so nothing says whether a call is on.
        let mut world = World::new(true);
        world.urgent = Some(NEW);
        world.call_after_install = 20 * MIN;
        world.no_answer = 0..2;
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.minute(), 20);
    }

    #[test]
    fn a_voice_sense_between_connections_does_not_end_a_call_or_hold_a_restart_for_good() {
        for (call, away, at) in [
            (20 * MIN, 5..12, 20),
            (20 * MIN, 0..2, 20),
            // It never comes back, and no call was seen.
            (0, 0..u64::MAX, SILENT_MS / MIN),
        ] {
            let mut world = World::new(true);
            world.urgent = Some(NEW);
            world.call_after_install = call;
            world.no_voice = away.clone();
            assert_eq!(run(&world), onto(NEW), "{away:?}");
            assert_eq!(world.minute(), at, "{away:?}");
        }
    }

    #[test]
    fn a_call_seen_earlier_still_counts_while_the_voice_sense_is_away() {
        // Seen while the release waited, and away when the wait was over.
        for urgent in [None, Some(NEW)] {
            let mut world = World::new(true);
            world.urgent = urgent;
            world.may_cut = true;
            world.call_until.set(world.now.get() + 20 * MIN);
            world.no_voice = 2..12;
            assert_eq!(run(&world), onto(NEW), "{urgent:?}");
            assert_eq!(world.installed_at.get(), 20, "{urgent:?}");
        }

        // Seen while a restart waited, and away when an urgent release came out.
        let mut world = World::new(true);
        world.looks = vec![(0, Ok(Some(NEW))), (6 * MIN, Ok(Some(NEWER)))];
        world.urgent = Some(NEWER);
        world.call_after_install = 20 * MIN;
        world.no_voice = 5..12;
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.minute(), 20);
    }

    #[test]
    fn a_red_work_line_counts_unless_the_restart_cut_a_turn_off() {
        for turn in [true, false] {
            let mut world = World::new(true);
            world.may_cut = true;
            world.work_turns_red = true;
            world.turn_after_install = turn;
            let done = run(&world);
            assert_eq!(done == onto(NEW), turn, "{done:?}");
        }

        // Restarted twice, with the turn cut off by the first.
        let mut world = World::new(true);
        world.may_cut = true;
        world.work_turns_red = true;
        world.turn_after_install = true;
        world.earlier.set(Some(OLD));
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.steps.borrow().len(), 3);
    }

    #[test]
    fn a_failed_urgent_release_is_not_installed_again_while_it_is_put_back() {
        let mut world = World::new(false);
        world.urgent = Some(NEW);
        // So the restart onto the old build waits, and looks for urgent releases meanwhile.
        world.no_voice = 0..u64::MAX;
        // Withdrawn after an hour, so that a job that did install it again would still end.
        world.looks = vec![(0, Ok(Some(NEW))), (60 * MIN, Ok(None))];
        // While the restart onto the old build waits.
        world.peek_at = 14;
        let done = run(&world);
        let held = world.peeked.borrow().clone().unwrap().held.unwrap();
        assert!(held.contains("failed and is not tried again"), "{held}");
        assert!(matches!(done, Done::RolledBack { .. }), "{done:?}");
        assert_eq!(
            *world.steps.borrow(),
            [
                "install v2-alpha.48",
                "restart onto v2-alpha.48",
                "put back",
                "restart onto v2-alpha.47",
            ]
        );
        assert_eq!(world.state().failed.unwrap().tag, NEW);
    }

    #[test]
    fn a_running_turn_holds_the_install_and_the_restart_until_one_wait_is_over() {
        // It starts once the release is in, or runs from the start.
        for late in [true, false] {
            let mut world = World::new(true);
            world.may_cut = true;
            world.peek_at = 0;
            world.turn_after_install = late;
            *world.turns.borrow_mut() = vec![usize::from(!late)];
            assert_eq!(run(&world), onto(NEW), "{late}");
            assert_eq!(world.elapsed(), FALLBACK_MS, "{late}");
            if !late {
                let held = world.peeked.borrow().clone().unwrap().held.unwrap();
                assert!(held.contains("running 1 turn(s)"), "{held}");
            }
        }
    }

    #[test]
    fn a_slow_download_is_part_of_the_wait() {
        for takes in [20_000, 40_000] {
            let mut world = never_idle(true, 0);
            world.save(&State::default());
            world.fetch_takes = takes;
            assert_eq!(run(&world), onto(NEW));
            assert_eq!(world.elapsed(), takes.max(FALLBACK_MS), "{takes}");
        }
    }

    #[test]
    fn a_release_goes_in_within_seconds_of_the_last_turn_ending() {
        let world = World::new(true);
        *world.turns.borrow_mut() = vec![1, 1, 0];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.elapsed(), 2 * LULL_EVERY.as_millis() as u64);
    }

    /// What the two minutes from published to running are made of, but for the work itself, which
    /// `a_published_release_runs_on_a_busy_real_mac_within_two_minutes` measures.
    #[test]
    fn a_release_is_seen_and_waits_for_a_minute_at_most() {
        let mut world = never_idle(true, 0);
        world.save(&State::default());
        // Published just after a look.
        world.looks = vec![(0, Ok(None)), (1, Ok(Some(NEW)))];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.elapsed(), 60_000);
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
        let mut world = never_idle(true, FALLBACK_MS - 10_000);
        let start = world.now.get();
        world.release = Some(NEWER);
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), start + 10_000);
    }

    #[test]
    fn a_replacement_installs_as_soon_as_the_wait_is_over() {
        let mut world = World::new(true);
        let now = world.now.get();
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: now + 10_000 - FALLBACK_MS,
            ..State::default()
        });
        world.release = Some(NEWER);
        world.may_cut = true;
        *world.turns.borrow_mut() = vec![1];
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now + 10_000);
    }

    #[test]
    fn finding_no_update_ends_the_wait() {
        let mut world = World::new(true);
        let now = world.now.get();
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: now - FALLBACK_MS,
            ..State::default()
        });
        world.release = None;
        assert_eq!(run(&world), Done::UpToDate);

        let now = world.now.get();
        world.release = Some(NEWER);
        world.may_cut = true;
        *world.turns.borrow_mut() = vec![1];
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now + FALLBACK_MS);
    }

    /// An agent with a turn running at every check, and a release it first saw `ago` ms ago.
    fn never_idle(good: bool, ago: u64) -> World {
        let mut world = World::new(good);
        *world.turns.borrow_mut() = vec![1];
        // The job looks for an hour, which is longer than the wait.
        world.may_cut = true;
        world.save(&State {
            candidate: Some(NEW.into()),
            seen_ms: world.now.get() - ago,
            ..State::default()
        });
        world
    }

    #[test]
    fn an_agent_that_is_never_idle_gets_the_release_once_the_wait_is_over() {
        let world = never_idle(true, FALLBACK_MS - 10_000);
        let now = world.now.get();
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.now.get(), now + 10_000, "not before the wait is over");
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
    fn an_ordinary_release_and_one_whose_priority_cannot_be_read_wait_first() {
        for priority in [Ok(false), Err("metadata unavailable".to_string())] {
            let mut world = never_idle(true, 0);
            world.peek_at = 0;
            world.priority = priority.clone();
            assert_eq!(run(&world), onto(NEW));
            assert_eq!(world.elapsed(), FALLBACK_MS);
            let held = world.peeked.borrow().clone().unwrap().held.unwrap();
            let unread = "priority not verified: metadata unavailable";
            assert_eq!(held.contains(unread), priority.is_err(), "{held}");
        }
    }

    #[test]
    fn a_priority_release_that_was_put_back_does_not_hurry_the_releases_after_it() {
        let mut world = never_idle(false, 0);
        world.priority = Ok(true);
        assert!(matches!(run(&world), Done::RolledBack { .. }));
        let kept = world.state();
        world.release = Some(NEWER);
        world.good = true;
        let waited = |world: &World, state: &State| {
            *world.installed.borrow_mut() = OLD;
            world.save(state);
            let from = world.now.get();
            assert_eq!(run(world), onto(NEWER));
            world.now.get() - from
        };
        world.fixed_in = Some(NEW);
        assert_eq!(waited(&world, &kept), FALLBACK_MS);

        // A build before this one didn't keep the failed release's commit.
        let mut old = serde_json::to_value(&kept).unwrap();
        old["failed"].as_object_mut().unwrap().remove("commit");
        let old = serde_json::from_value(old).unwrap();
        assert_eq!(waited(&world, &old), FALLBACK_MS);

        // One with a priority fix of its own still hurries.
        world.fixed_in = None;
        assert_eq!(waited(&world, &kept), 0);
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
    fn a_restart_under_way_holds_the_release_after_the_wait_too() {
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
        world.installed = RefCell::new(NEW);
        world.release = Some(NEWER);
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.elapsed(), FALLBACK_MS);
    }

    /// The first agent runs the new build when the second turns out busy, and has a turn of its
    /// own by the time it is put back. No build failed, so that turn ends first.
    #[test]
    fn a_release_put_back_for_an_agent_on_a_call_lets_the_turn_of_another_end() {
        let mut world = World::new(true);
        world.busy_neighbour = true;
        world.on_call = true;
        let Done::Waiting(why) = run(&world) else {
            panic!("a busy agent puts the release back")
        };
        assert!(
            why.contains("neighbour was on a phone call for an hour"),
            "{why}"
        );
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
                "the first a call",
                "slugger was on a phone call for an hour, so it was",
                3,
            ),
        ] {
            let mut world = World::new(true);
            world.busy_neighbour = true;
            world.on_call = true;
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
        for good in [true, false] {
            let mut world = World::new(good);
            world.busy_neighbour = true;
            world.on_call = true;
            world.may_cut = true;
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

    fn bad(tag: &str, works_on: &str) -> BadRelease {
        BadRelease {
            tag: tag.into(),
            works_on: works_on.into(),
            case: "a message sent during a restart is lost".into(),
        }
    }

    /// On `NEW`, which is marked bad, with `NEWER` out and `OLD` before it.
    fn on_a_marked_release() -> World {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(NEWER);
        world.before = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        world
    }

    fn failed_on(tag: &str, from: &str) -> Failure {
        Failure {
            tag: tag.into(),
            from: from.into(),
            rolled_back: true,
            ..Failure::default()
        }
    }

    fn says(installed: &str, state: &State, hold: Option<&Hold>) -> Line {
        line(true, UpdateJob::Loaded, Some(installed), state, hold)
    }

    #[test]
    fn a_marked_release_is_passed_over_and_doctor_says_why() {
        let mut world = World::new(true);
        world.release = None;
        world.marked = vec![bad(NEW, OLD)];
        assert_eq!(run(&world), Done::UpToDate);
        assert!(world.steps.borrow().is_empty());
        let passed = says(OLD, &world.state(), None).says;
        assert!(passed.contains("v2-alpha.48 is marked bad"), "{passed}");
        assert!(passed.contains("so it isn't installed here"), "{passed}");
        // Someone installed a newer one by hand since.
        let newer = says(NEWER, &world.state(), None).says;
        assert!(!newer.contains("marked bad"), "{newer}");
    }

    #[test]
    fn a_machine_already_on_a_marked_release_goes_back() {
        let mut world = World::new(true);
        *world.installed.borrow_mut() = NEW;
        world.release = Some(OLD);
        world.marked = vec![bad(NEW, OLD)];
        // It failed here once, and worked when someone installed it by hand.
        world.state.borrow_mut().failed = Some(failed_on(NEW, OLD));
        // Doctor says so before the job has gone back.
        let state = State {
            marked: Some(bad(NEW, OLD)),
            ..State::default()
        };
        let before = says(NEW, &state, None).says;
        assert!(before.contains("v2-alpha.48 is marked bad"), "{before}");
        assert!(
            before.contains("leaves it by itself for a good release"),
            "{before}"
        );
        // It doesn't wait for the turn to end, or ask whether the other one is urgent.
        *world.turns.borrow_mut() = vec![1];
        world.may_cut = true;
        let done = run(&world);
        assert_eq!(world.elapsed(), 0, "it waited");
        assert!(world.asked.borrow().is_empty());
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
        let red = says(OLD, &world.state(), None);
        assert!(!red.ok);
        assert!(
            red.says.contains("so v2-alpha.47 was put back"),
            "{}",
            red.says
        );
        assert!(red.fix.unwrap().contains("update --version v2-alpha.48"));
        // The fault turned out to be in the release before too, so the mark came off.
        world.marked.clear();
        world.release = Some(NEW);
        *world.turns.borrow_mut() = vec![0];
        assert_eq!(run(&world), onto(NEW));
        assert_eq!(world.state(), State::default());
        assert!(says(NEW, &world.state(), None).ok);
    }

    #[test]
    fn a_mark_moves_a_machine_on_from_a_release_with_a_newer_one_out_without_a_lull() {
        let mut world = on_a_marked_release();
        *world.turns.borrow_mut() = vec![1];
        world.may_cut = true;
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.elapsed(), 0, "it waited");
        assert_eq!(world.state().went_back, None);
    }

    #[test]
    fn a_phone_call_ends_before_a_marked_release_is_left() {
        let world = on_a_marked_release();
        world.call_until.set(world.began + 5 * MIN);
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.minute(), 5);
    }

    #[test]
    fn a_machine_on_hold_leaves_a_marked_release_for_an_older_one_and_stays_on_hold() {
        let hold = |named: Option<&str>| Hold {
            from: NEWER.into(),
            until_ms: 1_700_000_000_000,
            named: named.map(str::to_owned),
        };
        let world = on_a_marked_release();
        // One that someone installed by name stays.
        *world.hold.borrow_mut() = Some(hold(Some(NEW)));
        assert_eq!(run(&world), Done::OnHold(hold(Some(NEW))));

        *world.hold.borrow_mut() = Some(hold(None));
        assert!(matches!(run(&world), Done::WentBack { back, .. } if back.to == OLD));
        assert_eq!(run(&world), Done::OnHold(hold(None)));
        assert_eq!(*world.installed.borrow(), OLD);
        let line = says(OLD, &world.state(), Some(&hold(None)));
        assert!(!line.ok);
        assert!(line.fix.unwrap().contains("automatic updates wait until"));
    }

    #[test]
    fn the_release_someone_went_back_from_is_not_put_back_when_the_older_one_is_marked() {
        let hold = Hold {
            from: NEWER.into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        let mut world = on_a_marked_release();
        world.fails = vec![OLD];
        *world.hold.borrow_mut() = Some(hold.clone());
        assert!(matches!(run(&world), Done::RolledBack { tag, .. } if tag == OLD));
        world.steps.borrow_mut().clear();
        assert_eq!(run(&world), Done::OnHold(hold.clone()));
        assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);

        // `update` by hand would install the one that failed again.
        let stuck = says(NEW, &world.state(), Some(&hold)).says;
        assert!(
            !stuck.contains("installs the newest good one now"),
            "{stuck}"
        );
        // Installed by name since, it stays, so nothing failed is left to repair.
        let named = Hold {
            named: Some(NEW.into()),
            ..hold
        };
        let line = says(NEW, &world.state(), Some(&named));
        assert!(line.ok, "{}", line.says);
        assert!(!line.says.contains("leaves it by itself"), "{}", line.says);
    }

    #[test]
    fn a_newer_release_that_failed_here_does_not_keep_a_machine_on_a_marked_one() {
        let world = on_a_marked_release();
        world.state.borrow_mut().failed = Some(failed_on(NEWER, NEW));
        assert!(matches!(run(&world), Done::WentBack { back, .. } if back.to == OLD));
        // It still isn't tried again, and the agent is still told.
        assert_eq!(run(&world), Done::KnownBad(NEWER.into()));
        assert!(world.state().went_back.is_some());
        assert_eq!(*world.installed.borrow(), OLD);
    }

    #[test]
    fn each_good_release_gets_one_try_from_a_marked_one_on_hold_or_not() {
        let hold = Hold {
            from: "a build from source".into(),
            until_ms: 1_700_000_000_000,
            named: None,
        };
        for on_hold in [true, false] {
            let mut world = on_a_marked_release();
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
                let line = says(NEW, &world.state(), world.on_hold().as_ref());
                assert!(!line.ok, "{}", line.says);
                assert!(line.says.contains(&format!("update to {tag} failed")));
                assert!(line.says.contains("v2-alpha.48 is marked bad"));
            }
            // Both have failed here, so neither is tried again.
            world.steps.borrow_mut().clear();
            run(&world);
            assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);
            // The next release is.
            world.release = Some(NEWEST);
            assert_eq!(run(&world), onto(NEWEST));
            // Nor are they once that one is marked too.
            world.marked.push(bad(NEWEST, OLD));
            world.steps.borrow_mut().clear();
            run(&world);
            assert!(world.steps.borrow().is_empty(), "{:?}", world.steps);
        }
    }

    #[test]
    fn a_release_marked_while_it_waited_no_longer_waits() {
        let mut world = World::new(true);
        world.marked = vec![bad(NEWER, OLD)];
        world.save(&State {
            candidate: Some(NEWER.into()),
            held: Some("slugger is running 1 turn(s)".into()),
            failed: Some(failed_on(NEW, OLD)),
            ..State::default()
        });
        assert_eq!(run(&world), Done::KnownBad(NEW.into()));
        let state = world.state();
        assert!(state.candidate.is_none() && state.held.is_none());
        assert!(state.failed.is_some());
    }

    #[test]
    fn a_step_back_from_a_release_marked_during_the_download_says_so() {
        let mut world = on_a_marked_release();
        world.marked.clear();
        world.marked_later = Some(vec![bad(NEWER, OLD), bad(NEW, OLD)]);
        let done = run(&world);
        let Done::WentBack { back, .. } = &done else {
            panic!("{done:?}")
        };
        assert_eq!((&*back.bad.tag, &*back.to), (NEW, OLD));
        assert_eq!(world.state().went_back.as_ref(), Some(&**back));
    }

    #[test]
    fn a_step_back_put_off_for_now_is_what_waits() {
        let mut world = on_a_marked_release();
        world.marked.clear();
        world.marked_later = Some(vec![bad(NEWER, OLD), bad(NEW, OLD)]);
        world.busy_neighbour = true;
        world.on_call = true;
        world.neighbour_on = NEW;
        let done = run_until(&world, &|| true);
        assert!(
            matches!(&done, Done::Waiting(why) if why.contains("put back for now")),
            "{done:?}"
        );
        assert_eq!(world.state().candidate.as_deref(), Some(OLD));
        let waits = says(NEW, &world.state(), None).says;
        assert!(
            waits.contains("v2-alpha.47 was put back for now: neighbour"),
            "{waits}"
        );
    }

    #[test]
    fn going_back_is_not_undone_by_a_doctor_line_the_older_build_lacks() {
        let mut world = on_a_marked_release();
        world.release = Some(OLD);
        world.new_area = true;
        assert!(matches!(run(&world), Done::WentBack { .. }));
        assert_eq!(*world.installed.borrow(), OLD);
    }

    #[test]
    fn a_fix_that_failed_here_does_not_hurry_a_later_release_after_a_step_back() {
        let mut world = never_idle(true, 0);
        world.priority = Ok(true);
        world.fixed_in = Some(NEWER);
        world.release = Some(NEWEST);
        // It failed on NEW, which was then marked bad and left for OLD.
        world.state.borrow_mut().failed = Some(Failure {
            commit: format!("commit-of-{NEWER}"),
            ..failed_on(NEWER, NEW)
        });
        assert_eq!(run(&world), onto(NEWEST));
        assert_eq!(world.elapsed(), FALLBACK_MS, "it hurried");
    }

    #[test]
    fn a_look_that_gets_no_answer_changes_nothing_and_doctor_says_so() {
        let mut world = World::new(true);
        world.looks = vec![(0, Err("no route to host".into()))];
        assert!(matches!(run(&world), Done::Failed(_)));
        assert!(world.steps.borrow().is_empty());
        let line = says(OLD, &world.state(), None);
        assert!(line.ok);
        assert!(line.says.contains("couldn't check"), "{}", line.says);
        assert!(line.says.contains("no route to host"), "{}", line.says);
        world.looks.clear();
        assert_eq!(run(&world), onto(NEW));
        let line = says(NEW, &world.state(), None);
        assert!(!line.says.contains("couldn't check"), "{}", line.says);
    }

    #[test]
    fn a_failed_install_is_what_doctor_says_holds_a_step_off_a_marked_release() {
        let mut world = on_a_marked_release();
        world.release = None;
        world.install_error = Some("the bad-release mark can't be read");
        assert!(matches!(run(&world), Done::Failed(_)));
        assert!(world.steps.borrow().is_empty());
        let line = says(NEW, &world.state(), None).says;
        assert!(
            line.contains("the bad-release mark can't be read"),
            "{line}"
        );
        world.install_error = None;
        assert!(matches!(run(&world), Done::WentBack { .. }));
        assert_eq!(world.state().held, None);
    }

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
            failed: Some(failed_on(OLD, NEW)),
            ..waits.clone()
        };
        let hold = Hold {
            from: NEWER.into(),
            until_ms: 1,
            named: None,
        };
        for (state, hold) in [(&waits, None), (&waits, Some(&hold)), (&stuck, None)] {
            let says = says(NEW, state, hold).says;
            assert_eq!(says.matches(why).count(), 1, "{says}");
        }
    }

    #[test]
    fn doctor_names_the_next_release_after_one_was_put_back() {
        let mut world = World::new(false);
        run(&world);
        world.release = Some(NEWER);
        world.call_until.set(u64::MAX);
        assert!(matches!(run(&world), Done::Waiting(_)));
        let red = line(true, UpdateJob::Loaded, Some(OLD), &world.state(), None);
        assert!(!red.ok);
        assert!(red.says.contains("v2-alpha.48 failed"), "{}", red.says);
        let next = "v2-alpha.49 has waited to install since";
        assert!(red.says.contains(next), "{}", red.says);
    }

    #[test]
    fn doctor_turns_red_when_a_release_has_waited_too_long() {
        let loaded =
            |installed, state: &State| line(true, UpdateJob::Loaded, Some(installed), state, None);
        let waited = |ms| State {
            candidate: Some(NEW.into()),
            seen_ms: MIN,
            looked_ms: MIN + ms,
            held: Some("slugger is on 1 live call(s)".into()),
            ..State::default()
        };
        assert!(loaded(OLD, &waited(TOO_LONG_MS - 1)).ok);
        let red = loaded(OLD, &waited(TOO_LONG_MS));
        assert!(!red.ok);
        assert!(red.says.contains("live call(s)"), "{}", red.says);
        assert_eq!(red.problem.as_deref(), Some(TOO_LONG));
        let missing = line(
            true,
            UpdateJob::Missing,
            Some(OLD),
            &waited(TOO_LONG_MS),
            None,
        );
        assert!(!missing.ok && missing.says.contains("no LaunchAgent plist"));
        assert!(missing.says.contains("live call(s)"));
        assert_eq!(missing.problem, red.problem);
        // After a failed release it is a problem of its own, which the agent hasn't heard of.
        let failed = |ms| State {
            failed: Some(Failure {
                tag: "v2-alpha.47.1".into(),
                from: OLD.into(),
                rolled_back: true,
                ..Failure::default()
            }),
            ..waited(ms)
        };
        let problem = |state| loaded(OLD, &state).problem.unwrap();
        assert_eq!(problem(failed(TOO_LONG_MS - 1)), "v2-alpha.47.1 failed");
        assert_eq!(problem(failed(TOO_LONG_MS)), TOO_LONG);
        let late = failed(TOO_LONG_MS);
        let unloaded = line(true, UpdateJob::Unloaded, Some(OLD), &late, None);
        assert!(!unloaded.ok && unloaded.says.contains("not loaded"));
        assert!(unloaded.says.contains("v2-alpha.47.1 failed"));
        assert_eq!(unloaded.problem.as_deref(), Some(TOO_LONG));
        let manual = line(false, UpdateJob::Loaded, Some(OLD), &late, None);
        assert_eq!(manual.problem.as_deref(), Some("v2-alpha.47.1 failed"));
        assert!(!manual.says.contains("has waited"));
        // While the job moves agents onto another build, this one only comes next.
        let moving = State {
            restarting: Some(Restarting::default()),
            ..waited(TOO_LONG_MS)
        };
        let line_then = loaded(OLD, &moving);
        assert!(line_then.ok);
        assert!(
            !line_then.says.contains("installs it now"),
            "{}",
            line_then.says
        );
        // Installed since. The manual-install CLI test covers a saved wait with updates off.
        assert!(loaded(NEW, &waited(TOO_LONG_MS)).ok);
    }

    #[test]
    fn doctor_names_the_release_that_waits_and_what_held_it() {
        let world = never_idle(true, HOUR);
        world.call_until.set(u64::MAX);
        assert!(matches!(run(&world), Done::Waiting(_)));
        let state = world.state();
        assert_eq!(state.looked_ms, world.now.get());
        let says = line(true, UpdateJob::Loaded, Some(OLD), &state, None).says;
        let at = ouro_arc::format_iso8601_utc;
        for part in [
            format!("{NEW} has waited to install since {}", at(state.seen_ms)),
            format!("At the last check, {}", at(state.looked_ms)),
            "slugger is on 1 live call(s)".into(),
            format!("From {}", at(state.seen_ms + FALLBACK_MS)),
        ] {
            assert!(says.contains(&part), "{part}: {says}");
        }
        // A saved wait doesn't prove the job is still loaded.
        let unloaded = line(true, UpdateJob::Unloaded, Some(OLD), &state, None);
        assert!(unloaded.unread && unloaded.says.contains("not loaded"));
        assert!(unloaded.says.contains(&says), "{}", unloaded.says);
        assert!(unloaded.says.contains("`ouro-v2 update`"));
        // Someone installed it by hand, and the job hasn't looked since.
        let says = line(true, UpdateJob::Loaded, Some(NEW), &state, None).says;
        assert!(
            !says.contains("has waited") && says.contains("loaded"),
            "{says}"
        );

        world.auto_update.set(false);
        assert!(matches!(run(&world), Done::Held(_)));
        let says = line(true, UpdateJob::Loaded, Some(OLD), &world.state(), None).says;
        assert!(says.contains("`autoUpdate` is off for slugger"), "{says}");
        assert!(!says.contains("live call(s)"), "{says}");
        // However long somebody keeps it off, that isn't a release waiting too long.
        assert_eq!(world.state().seen_ms, world.state().looked_ms);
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
                tag: &str,
                commit: Option<&str>,
                hold: bool,
                failed: &[String],
            ) -> Result<Option<String>, String> {
                let done = self.0.install(tag, commit, hold, failed);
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
            fn lines(&self, a: &Agent) -> Option<Doctor> {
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
        assert_eq!(late.0.now.get(), before + 10_000, "it waited out the turn");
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
                tag: &str,
                commit: Option<&str>,
                hold: bool,
                failed: &[String],
            ) -> Result<Option<String>, String> {
                let done = self.0.install(tag, commit, hold, failed);
                self.0.call_until.set(u64::MAX);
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
            fn lines(&self, a: &Agent) -> Option<Doctor> {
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
            panic!("an agent on a call is never restarted")
        };
        assert!(why.contains("was on a phone call for an hour"), "{why}");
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
                tag: &str,
                commit: Option<&str>,
                hold: bool,
                failed: &[String],
            ) -> Result<Option<String>, String> {
                self.0.install(tag, commit, hold, failed)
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
            fn lines(&self, a: &Agent) -> Option<Doctor> {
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

        let red = line(true, UpdateJob::Loaded, Some(OLD), &state, None);
        assert!(!red.ok);
        assert_eq!(red.area, "update");
        assert!(red.says.contains("v2-alpha.48 failed"), "{}", red.says);
        assert!(
            red.says.contains("v2-alpha.47 was put back"),
            "{}",
            red.says
        );
        let manual = line(false, UpdateJob::Missing, Some(OLD), &state, None);
        assert!(!manual.ok && manual.says == red.says);
        assert!(manual.fix.unwrap().contains("`autoUpdate` is off"));
        let missing = line(true, UpdateJob::Missing, Some(OLD), &state, None);
        assert!(!missing.ok && missing.says.starts_with(&red.says));
        assert!(missing.says.contains("no LaunchAgent plist"));
        assert!(missing.fix.unwrap().contains("`ouro-v2 update --check`"));
        // Once another build is installed, the line is about that one.
        assert!(line(true, UpdateJob::Loaded, Some("v2-alpha.49"), &state, None).ok);
        let other = line(true, UpdateJob::Unsupported, Some(OLD), &state, None);
        assert!(
            other.ok && other.says.contains("only by hand"),
            "{}",
            other.says
        );

        // It never tries the same bad build again; a newer one installs.
        world.steps.borrow_mut().clear();
        assert_eq!(run(&world), Done::KnownBad(NEW.into()));
        assert!(world.steps.borrow().is_empty());

        let now = world.now.get() + 24 * HOUR;
        world.now.set(now);
        world.release = Some(NEWER);
        world.good = true;
        assert_eq!(run(&world), onto(NEWER));
        assert_eq!(world.now.get(), now);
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
                tag: &str,
                commit: Option<&str>,
                hold: bool,
                failed: &[String],
            ) -> Result<Option<String>, String> {
                self.0.install(tag, commit, hold, failed)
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
            fn lines(&self, a: &Agent) -> Option<Doctor> {
                self.0.lines(a)
            }
            fn state(&self) -> State {
                self.0.state()
            }
            fn save(&self, s: &State) {
                self.0.save(s)
            }
        }
        let mut broken = Broken(World::new(false));
        let Done::Stuck { why, .. } = run(&broken) else {
            panic!("an unverified rollback is stuck")
        };
        assert!(why.contains("disk full"), "{why}");
        let state = broken.state();
        assert!(!state.failed.as_ref().unwrap().rolled_back);
        // The new build is still installed, and the line stays red until another is.
        let red = line(true, UpdateJob::Missing, Some(NEW), &state, None);
        assert!(line(true, UpdateJob::Loaded, Some("v2-alpha.49"), &state, None).ok);
        assert!(!red.ok);
        let fix = red.fix.unwrap();
        assert!(
            fix.contains("ouro-v2 update --version v2-alpha.47")
                && fix.contains("ouro-v2 restart --agent slugger"),
            "{fix}"
        );
        // Only going back from it starts the hold.
        assert!(fix.contains("wait 7 days"), "{fix}");
        let there = line(true, UpdateJob::Loaded, Some(OLD), &state, None)
            .fix
            .unwrap();
        assert!(!there.contains("wait 7 days"), "{there}");

        broken.0.release = Some(NEWER);
        broken.0.call_until.set(u64::MAX);
        assert!(matches!(run(&broken), Done::Waiting(_)));
        let missing = line(true, UpdateJob::Missing, Some(NEW), &broken.state(), None);
        assert!(!missing.ok && missing.says.contains("v2-alpha.48 failed"));
        assert!(missing.says.contains("v2-alpha.49 has waited to install"));
        assert!(
            missing.says.contains("no LaunchAgent plist"),
            "{}",
            missing.says
        );
        assert_eq!(missing.fix.as_deref(), Some(fix.as_str()));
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
        // What it holds is the fake `plutil`'s to say, but it's only asked about one that is there.
        std::fs::write(dir.path().join("bot.ouro.v2.keeper.plist"), "").unwrap();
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
        let on = line(true, UpdateJob::Unsupported, Some(OLD), &state, None);
        let off = line(false, UpdateJob::Missing, None, &state, None);
        assert!(on.ok && off.ok && off.unread);
        assert!(
            off.says.contains("without a verified v2 release tag"),
            "{}",
            off.says
        );
        assert!(on.says.contains("only by hand"), "{}", on.says);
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
        /// How many turns ran when it was installed.
        cut: Cell<usize>,
        priority: Cell<bool>,
        applied: Cell<bool>,
        /// When a release came out, for a trial that installs the newest published one itself and
        /// says when each step was over.
        published: Cell<Option<std::time::Instant>>,
        real: bool,
        /// Unloads the agent however the test ends, then removes the folder.
        _leave: Leave,
        dir: tempfile::TempDir,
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

        fn step(&self, what: &str) {
            if let Some(at) = self.published.get() {
                eprintln!("STEP {:6.1} s {what}", at.elapsed().as_secs_f32());
            }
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
        fn pause(&self, time: Duration) {
            let short = Duration::from_secs(1);
            std::thread::sleep(if self.real { time.max(short) } else { short });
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
            if self.real {
                if self.published.get().is_none() {
                    // It comes out just after a look, which is the longest it can take to be seen.
                    self.published.set(Some(std::time::Instant::now()));
                    return Ok(None);
                }
                let found = self.mac.newer(hold, failed);
                self.step(&format!("looked: {found:?}"));
                return found;
            }
            Ok((!self.applied.get()).then(|| "v2-alpha.999".into()))
        }
        fn priority(&self, _: &str, _: &str) -> Result<Option<String>, String> {
            Ok(self
                .priority
                .get()
                .then(|| Record::read(&self.new).unwrap().commit))
        }
        fn installed(&self) -> Option<(String, String)> {
            self.mac.installed()
        }
        fn on_hold(&self) -> Option<Hold> {
            None
        }
        fn fetch(&self, tag: &str) {
            if self.real {
                self.mac.fetch(tag);
                self.step("downloaded");
            }
        }
        fn install(
            &self,
            tag: &str,
            commit: Option<&str>,
            hold: bool,
            failed: &[String],
        ) -> Result<Option<String>, String> {
            if let Some(commit) = commit {
                assert_eq!(Record::read(&self.new).unwrap().commit, commit);
            }
            if let Live::Up(status) = self.live(&self.agent) {
                self.cut.set(turns(&status).unwrap_or(0));
            }
            if self.real {
                let done = self.mac.install(tag, commit, hold, failed);
                self.step(&format!("installed: {done:?}"));
                return done;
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
            self.step("restarts");
            let done = self.mac.restart(agent);
            self.step(&format!("the new daemon answers: {done:?}"));
            done
        }
        fn stopped(&self, agent: &Agent) -> bool {
            self.mac.stopped(agent)
        }
        fn restarting(&self, agent: &Agent) -> bool {
            self.mac.restarting(agent)
        }
        fn runs(&self, agent: &Agent, commit: &str) -> bool {
            let runs = self.mac.runs(agent, commit);
            self.step(&format!("runs {commit}: {runs}"));
            runs
        }
        fn lines(&self, agent: &Agent) -> Option<Doctor> {
            let mut seen = self.mac.lines(agent)?;
            self.step("doctor has looked");
            if self.good || !self.runs_build(&self.new) {
                return Some(seen);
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
            for (_, ok) in &mut seen.lines {
                *ok = false;
            }
            Some(seen)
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
        let trial = Trial {
            mac: Mac {
                dir: dir.join("bin"),
                main: target.main_binary_name(),
                starter: Some(root.clone()),
                state: dir.join("kept"),
                target,
                ordinary: RefCell::default(),
                fetched: RefCell::default(),
                marks: updater::Marks::default(),
                marked: RefCell::default(),
            },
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
            published: Cell::new(None),
            real: false,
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
    fn priority_busy_disposable_runner_continues_once() {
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
            "::notice title=Priority busy-agent proof::priority installed with one active turn; one completed turn, two attempts, one side effect; repeated check did not restart"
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

    /// The whole way from published to running, with the real newest release, launchd, downloads and
    /// waits, and a turn that never ends by itself. Run it on a Mac no agent lives on:
    /// `cargo on-macos test -p ouro-cli within_two_minutes -- --ignored --nocapture`.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "downloads two releases and adds a LaunchAgent"]
    fn a_published_release_runs_on_a_busy_real_mac_within_two_minutes() {
        let mut trial = trial_on(Some("v2-2.0.300"), true);
        trial.real = true;
        let ran = trial.agent.root.join("ran.txt");
        let work = json!({"command": format!("echo ran >> '{}'; sleep 600", ran.display())});
        let store = ouro_arc::ArcStore::open_bundle(&trial.agent.root).unwrap();
        let turn = || store.turn_attempt("long").unwrap();
        let (tag, took) = std::thread::scope(|s| {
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
                std::thread::sleep(Duration::from_secs(1));
            }
            assert!(ran.exists(), "the turn started");
            let done = run(&trial);
            let took = trial.published.get().unwrap().elapsed();
            let Done::Installed { tag, checked, .. } = done else {
                panic!("{done:?}")
            };
            assert_eq!(checked, ["twin"]);
            (tag, took)
        });
        assert_eq!(trial.cut.get(), 1, "a turn ran during the install");
        eprintln!("STEP {:6.1} s {tag} is checked", took.as_secs_f32());
        for _ in 0..60 {
            if turn().is_some_and(|t| t.status == ouro_arc::TurnStatus::Completed) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let end = turn().unwrap();
        assert_eq!(end.status, ouro_arc::TurnStatus::Completed, "{end:?}");
        assert_eq!(end.attempts, 2, "{end:?}");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");
        assert!(took < Duration::from_secs(120), "{took:?}");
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
        trial.install("v2-alpha.999", None, false, &[]).unwrap();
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
}
