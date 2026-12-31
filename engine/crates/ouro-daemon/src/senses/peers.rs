//! Peers watch peers: every agent checks that the A2A peers in its peers file still answer, so
//! a machine that goes dark is noticed within minutes by an agent on another machine, not only
//! by checks that run on the dark machine itself.
//!
//! Each minute it asks every peer with a `url` for its agent card. A peer that misses [`DARK_AFTER`]
//! checks in a row can be at fault, or this machine can (a proxy, a VPN, a wrong address), so from
//! the check before that its machine is asked over ssh whether its daemon runs ([`daemon_there`]):
//!
//! - It runs, twice in a row: only the link is broken. The events log gets `a2a <peer> link-broken
//!   <machine>`, and the agent is woken to mend it and leave the peer and its work alone.
//! - It doesn't, or the machine can't say: the peer is dark. The log gets `a2a <peer> dark
//!   <machine>`, and the agent is woken by a one-shot scheduled task that names the machine and
//!   how to bring it back. If the machine couldn't say, the wake says so and starts with this side.
//!
//! The machine is asked at every check until the card answers, so either verdict is corrected: a
//! peer that goes down behind a broken link is dark within minutes, and a dark one whose daemon
//! has run for [`DARK_AFTER`] checks has only lost its link.
//!
//! While an upgrade is running on the peer's machine it isn't called dark yet, for up to
//! [`READ_EVERY`], and while its own daemon is being restarted there, for up to [`RESTART_TAKES`].
//! So planned work wakes nobody and work that hangs still does. When the peer
//! answers again the log gets `a2a <peer> back <machine>`, and a wake that hasn't started is
//! cancelled. What it last saw is kept in `state/events/a2a-peers.json`, so a restart neither
//! repeats a wake nor misses one.
//!
//! A peer can also answer and still be half alive: a sense down, a lane without its credential. So
//! each peer's own doctor is read too, on its machine over ssh, by the agent and machine its card
//! names ([`READ_EVERY`]). A line that turned red wakes the agent, with its fix, and what is still
//! red after [`SAY_AGAIN`] is said again unless it needs a person or this machine's fleet file says
//! it is in hand ([`doctor_owners`]). When that time passes, the next read says it again. Copies
//! share the time each warning was given only after its turn finishes. A machine this one can't ssh
//! into is only not read, which doctor's `peers` line says.
//!
//! The agent's own doctor on this machine is run too, peers or none ([`watch_own`]).
//!
//! The peer watch is on whenever the bundle has an A2A peers file; there is nothing to set.

use crate::Daemon;
use crate::senses::doctor_owners::{self, Owner, Red};
use crate::senses::events::{TAILNET, append, remember, remembered};
use ouro_arc::{PeerDoctorWake, PeerWarning};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod warnings;
pub use warnings::{FleetReads, heard_warnings, include_local, warning_id};
pub(crate) use warnings::{
    already_heard, completed_warnings, fleet_finished, remember_warnings, wake_finished,
};

/// How often each peer is asked.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Missed checks in a row before a peer is dark: about three minutes.
pub const DARK_AFTER: u32 = 3;
/// What this watch remembers, beside the tailnet watch's.
const A2A: &str = "a2a-peers";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often each peer's doctor is read. Slugger and Ouroboros chose 30 minutes for the scripts
/// this replaces (2026-12-22): soon enough to help, rare enough not to load the peer.
pub const READ_EVERY: Duration = Duration::from_secs(30 * 60);
/// How long a peer may be silent while it is being restarted. The agent fixing
/// ourostack/ouroboros#4492 chose 15 minutes on 2026-12-28, a guess: `ouro-v2 restart` gives a new
/// daemon 11 minutes to answer before it starts over, and stopping the old one takes up to a few.
/// One whose daemon never answers goes on for good, so without a limit it would hide an outage.
pub const RESTART_TAKES: Duration = Duration::from_secs(15 * 60);
/// How long what is red stays so before it is said again. Lane harness-small-fixes chose 6 hours
/// on 2026-12-24 from Slugger's "a few hours": a turn that did nothing about it isn't the last
/// word, and four wakes a day for one fault is still little. A guess, not measured.
pub const SAY_AGAIN: Duration = Duration::from_secs(6 * 60 * 60);
/// Checks in a row that must find the agent's own doctor due before the daemon runs it. Lane
/// harness-small-fixes chose ten, so ten minutes, on 2026-12-24: after a boot, a wake from sleep
/// or an update, senses have connected and a scheduled `doctor --tell`, which runs at those
/// moments too, has spoken. A guess, not measured.
const STAND_BACK: u32 = 10;
/// How long the own doctor's run gets: two looks, each up to 3.5 minutes with `--probe`, and the
/// agent's turn of up to 5. Lane new-mac-installs-its-own-tools chose it on 2026-12-24 as room
/// above those, not from a measurement.
const TELL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a peer's doctor gets to answer, as `ouro-v2 doctor --all` gives one.
const READ_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a peer's machine gets to say whether its daemon runs. The agent fixing
/// ourostack/ouroboros#3824 chose it on 2026-12-27, a guess: `status` gives its daemon 2 seconds and
/// ssh 10 to connect, a loaded machine needs more, and the other peers wait meanwhile.
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
/// Answers in a row that settle whether a peer's daemon runs, so one taken during a restart
/// doesn't. Chosen with [`STATUS_TIMEOUT`], also a guess.
const SETTLED: u32 = 2;
/// How often the wait for silence, and for a dark peer to run again, doubles: up to 12 checks. The
/// agent fixing ourostack/ouroboros#3824 chose it on 2026-12-27, a guess, so that an outage behind a
/// link that keeps dropping is still told within minutes.
const MOST_DOUBLINGS: u32 = 2;
/// [`probe_card`]'s error for a card whose sense says that it can't reach its daemon.
const SENSE_ALONE: &str = "its a2a sense answers there, and its daemon does not";
/// When this machine's `ouro-v2 doctor --all --tell` last told the agent about each peer, by name.
const TOLD: &str = "doctor-told";

/// A peer the watch can ask: its name for people, its DID, its card URL and the machine it is on,
/// as its last good card named it or, failing that, as its URL does (which can be a local proxy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    pub did: String,
    pub card_url: String,
    pub host: String,
}

/// What the watch last saw of one peer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub misses: u32,
    pub dark: bool,
    /// The task that woke the agent for it.
    #[serde(default)]
    pub wake: Option<String>,
    /// The machine its last good card named, and the agent.
    pub machine: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    /// The agent was told that only the link to it is broken: its daemon runs.
    #[serde(default)]
    pub link_broken: bool,
    /// How many checks it had missed when its machine last said its daemon runs.
    #[serde(default)]
    pub ran_at_miss: u32,
    /// Checks at which its machine said that its daemon runs, since it last said that none does or
    /// the peer went dark. One at which it couldn't say doesn't count either way, until a dark
    /// peer's machine hasn't said it for [`DARK_AFTER`] checks.
    #[serde(default)]
    pub ran: u32,
    /// Checks at which it said that none runs, since it last ran for [`DARK_AFTER`] in a row.
    #[serde(default)]
    pub down: u32,
    /// Times it went from dark to a broken link since its card last answered. Each doubles how long
    /// silence, or a daemon that runs again, has to hold, up to [`MOST_DOUBLINGS`], so a machine
    /// that comes and goes wakes the agent less. One that says its daemon is down isn't doubted.
    #[serde(default)]
    pub flips: u32,
    /// Its a2a sense answered the last check, without its daemon: the link works.
    #[serde(default)]
    pub sense_alone: bool,
    /// It is dark, and its machine said that its daemon doesn't run.
    #[serde(default)]
    pub daemon_down: bool,
    /// It is dark, and the agent was told that its a2a sense lost its daemon.
    #[serde(default)]
    pub sense_told: bool,
    /// How many checks it may miss for the planned work last seen on its machine.
    #[serde(default)]
    pub planned: u32,
    /// The missed check at which that work was last seen running.
    #[serde(default)]
    pub worked: u32,
    /// What was last read of its own doctor.
    #[serde(default)]
    pub doctor: Doctor,
}

impl Seen {
    fn fault(&self) -> Fault {
        match self {
            s if s.daemon_down => Fault::Daemon,
            s if s.sense_alone => Fault::Sense,
            s if s.link_broken => Fault::Link,
            _ => Fault::Unknown,
        }
    }
}

/// Where the fault is when a peer's card gives no good answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Its machine says that its daemon runs, so it is the way there.
    Link,
    /// Its a2a sense answers, and can't reach its daemon.
    Sense,
    /// Its machine says that its daemon doesn't run.
    Daemon,
    /// Its machine couldn't say, so it can be on either side.
    Unknown,
}

/// What the watch last read of a peer's own doctor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doctor {
    /// When it was last asked for, and when it last answered.
    tried_ms: Option<u64>,
    read_ms: Option<u64>,
    /// Why the last try got no answer.
    error: Option<String>,
    /// The red lines the agent was woken for and that are still red ([`problem`]).
    red: BTreeSet<String>,
    /// Older watches kept one reminder time for the whole peer.
    #[serde(default)]
    said_ms: Option<u64>,
    #[serde(default)]
    notices: BTreeMap<String, Notice>,
    /// Last complete read of each area missing from the latest report.
    #[serde(default)]
    unread: BTreeMap<String, Option<u64>>,
    /// Those of `red` that are in hand here, and when each was last found so, so one that no
    /// longer is gets said.
    #[serde(default)]
    in_hand: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Notice {
    id: String,
    /// Another copy's note is evidence only while this copy can read it.
    local_ms: Option<u64>,
    /// While this task is pending, do not queue it a second time.
    #[serde(default)]
    pending: Option<String>,
    /// A notice from before the last green read belongs to a different streak.
    after_ms: Option<u64>,
}

/// `text` without its numbers, commits and the units of its ages, so "64 min ago" becoming
/// "2 h ago" reads the same.
pub fn steady(text: &str) -> String {
    let unit = |w: &str| {
        let w = w.trim_matches(|c: char| !c.is_alphabetic());
        matches!(w, "s" | "min" | "h" | "d")
    };
    let words = text.split_whitespace();
    let kept = words.filter(|w| !w.contains(|c: char| c.is_ascii_digit()) && !unit(w));
    kept.collect::<Vec<_>>().join(" ")
}

/// A red doctor line's identity across runs: its area and which problem it is, else what it says
/// without the parts that change on their own.
pub fn problem(area: &str, problem: Option<&str>, says: &str) -> String {
    format!(
        "{area}: {}",
        problem.map_or_else(|| steady(says), str::to_string)
    )
}

/// Whether a peer's red line is news to this agent. Its failed turns are its own to report, and
/// one a person decides on, such as running on one machine, is known and not a peer's to fix.
pub fn concerns_a_peer(area: &str, actor: Option<&str>) -> bool {
    area != "work" && actor != Some("human-choice")
}

/// A person may have to act or decide. Neither calls for another agent turn.
pub fn needs_person(actor: Option<&str>) -> bool {
    matches!(actor, Some("human-required" | "human-choice"))
}

/// Keeps that this machine's fleet doctor just told the agent in `root` about `peers`, so the
/// watch doesn't read them again.
pub fn told(root: &Path, peers: &[&str], now_ms: u64) -> std::io::Result<()> {
    let mut known: BTreeMap<String, u64> = remembered(root, TOLD);
    known.extend(peers.iter().map(|p| (p.to_lowercase(), now_ms)));
    remember(root, TOLD, &known)
}

/// Reads the doctor of an agent, given its machine and its name, as its lines.
pub type ReadDoctor<'a> = &'a dyn Fn(&str, &str) -> Result<Vec<Value>, String>;

/// The command lines running on `host`, one a line, asked over ssh. `None` when it can't be
/// asked.
pub fn commands_on(host: &str) -> Option<String> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
        .arg("ps -axo args || ps -eo args");
    let out = crate::credentials::output_by(&mut cmd, Some(Instant::now() + READ_TIMEOUT)).ok()?;
    let commands = String::from_utf8_lossy(&out.stdout).into_owned();
    (!commands.trim().is_empty()).then_some(commands)
}

/// How long `agent` may be silent for the planned work among these command lines.
fn planned(commands: &str, agent: &str) -> Duration {
    if names_an_upgrade(commands) {
        READ_EVERY
    } else if names_a_restart(commands, agent) {
        RESTART_TAKES
    } else {
        Duration::ZERO
    }
}

/// Notes the planned work running on `peer`'s machine. A loaded machine may not say at every check,
/// so what it said last holds until it says otherwise.
fn note_work(seen: &mut Seen, peer: &Peer, commands: &dyn Fn(&str) -> Option<String>) {
    if let Some(commands) = commands(&peer.host) {
        let agent = seen.agent.as_deref().unwrap_or(&peer.name);
        let checks = planned(&commands, agent).as_secs() / CHECK_EVERY.as_secs();
        seen.planned = u32::try_from(checks).unwrap_or(u32::MAX);
        if seen.planned > 0 {
            seen.worked = seen.misses;
        }
    }
}

/// Whether planned work explains `waited` checks without an answer.
fn shipping(seen: &Seen, waited: u32) -> bool {
    CHECK_EVERY * waited < READ_EVERY && waited < seen.planned
}

/// Whether planned work ended so lately that the new daemon may still be coming up. A restart ends
/// once its senses are loaded, so the peer then gets as long to answer as any silence.
fn settling(seen: &Seen) -> bool {
    seen.planned == 0 && seen.worked > 0 && seen.misses - seen.worked < DARK_AFTER
}

/// Whether one of these command lines is the process that replaces `agent`'s daemon: what
/// `ouro-v2 restart` hands to launchd, or starts apart from itself.
pub fn names_a_restart(commands: &str, agent: &str) -> bool {
    let bundle = format!("{agent}.ouro");
    commands.lines().any(|line| {
        let Some((program, rest)) = line.split_once(" restart --bundle ") else {
            return false;
        };
        let path = rest.split_once(" --replacing ").map(|(path, _)| path);
        let name = path.and_then(|path| path.rsplit('/').next());
        program.contains("ouro")
            && !program.contains(char::is_whitespace)
            && name.is_some_and(|name| name.eq_ignore_ascii_case(&bundle))
    })
}

/// Whether one of these command lines is Ouro's `upgrade`, `update` or `rollback`, run directly or
/// by `node`. The hourly `update --at-lull` isn't one: it mostly waits, for up to an hour, and
/// each agent it does stop is stopped by a restart of its own ([`names_a_restart`]).
pub fn names_an_upgrade(commands: &str) -> bool {
    commands.lines().any(|line| {
        let mut words = line.split_whitespace().peekable();
        words.next_if(|w| w.rsplit('/').next() == Some("node"));
        words.next().is_some_and(|program| program.contains("ouro"))
            && matches!(words.next(), Some("upgrade" | "update" | "rollback"))
            && !words.any(|word| word == "--at-lull")
    })
}

/// Runs `ouro-v2 <command>` for `agent` on `host` over ssh and answers its report, which it also
/// prints when it exits with an error.
fn ask_there(host: &str, agent: &str, command: &str, wait: Duration) -> Result<Value, String> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
        .arg(format!(
            "~/.local/bin/ouro-v2 {command} --bundle ~/AgentBundles/{agent}.ouro --json"
        ));
    let out = crate::credentials::output_by(&mut cmd, Some(Instant::now() + wait))
        .map_err(|e| format!("ssh {host}: {e}"))?;
    serde_json::from_slice(&out.stdout)
        .map_err(|_| format!("`ssh {host}` got no {command} report ({})", out.status))
}

/// Whether `agent`'s daemon on `host` runs and answers there, asked over ssh, which doesn't use
/// the peer's `url`. `None` when the machine can't say.
pub fn daemon_there(host: &str, agent: &str) -> Option<bool> {
    daemon_answers(
        &ask_there(host, agent, "status", STATUS_TIMEOUT).ok()?,
        agent,
    )
}

/// What an `ouro-v2 status --json` report says of `agent`'s daemon: `Some(false)` when none runs,
/// `None` when it doesn't say or one runs that didn't answer in time, which a loaded machine's
/// healthy daemon does too.
pub fn daemon_answers(report: &Value, agent: &str) -> Option<bool> {
    let data = &report["data"];
    let same = data["agent"].as_str()?.eq_ignore_ascii_case(agent);
    let runs = data["daemon_running"].as_bool()?;
    (same && data["daemon_silent"].is_null()).then_some(runs)
}

/// Runs `agent`'s own doctor on `host` over ssh and answers its lines.
pub fn read_doctor(host: &str, agent: &str) -> Result<Vec<Value>, String> {
    let report = ask_there(host, agent, "doctor", READ_TIMEOUT)?;
    let lines = report["data"]["lines"].as_array();
    lines
        .cloned()
        .ok_or_else(|| format!("the doctor on {host} listed no lines"))
}

/// Whether what was said `at` and is still red is to be said again.
pub fn say_again(at: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(at) >= SAY_AGAIN.as_millis() as u64
}

/// The lines in `lines` that turned red since `seen`, which then holds those red now. Once
/// [`SAY_AGAIN`] has passed, those that neither need a person nor are in hand by `owners`, this
/// machine's own [`doctor_owners`]. When one stops being in hand, the next read says it once, even
/// when it needs a person.
pub fn turned_red(seen: &mut Doctor, lines: &[Value], owners: &Value, now_ms: u64) -> Vec<String> {
    red_notices(seen, lines, owners, now_ms, "", &BTreeMap::new())
        .into_iter()
        .map(|line| line.text)
        .collect()
}

fn red_notices(
    seen: &mut Doctor,
    lines: &[Value],
    owners: &Value,
    now_ms: u64,
    agent: &str,
    heard: &BTreeMap<String, u64>,
) -> Vec<PeerWarning> {
    let mut fresh = Vec::new();
    let mut red = BTreeSet::new();
    let mut sent: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    let failing: Vec<&Value> = lines.iter().filter(|l| l["ok"] == false).collect();
    let reds: Vec<Red<'_>> = failing
        .iter()
        .map(|l| Red {
            area: l["area"].as_str().unwrap_or_default(),
            problem: l["problem"].as_str(),
            says: l["says"].as_str().unwrap_or_default(),
        })
        .collect();
    let owned = doctor_owners::owners_of(&reds, owners, now_ms);
    let (mut held, mut loose) = (BTreeMap::new(), BTreeSet::new());
    for (line, owner) in failing.into_iter().zip(owned) {
        let text = |key: &str| line[key].as_str();
        let (area, says) = (
            text("area").unwrap_or_default(),
            text("says").unwrap_or_default(),
        );
        // A sign-in that has yet to end works still, and its own agent is told of it.
        if !concerns_a_peer(area, text("actor")) || line["ends_ms"].is_u64() {
            continue;
        }
        let key = problem(area, text("problem"), says);
        let id = warning_id(agent, &key);
        let previous = seen.notices.get(&key);
        let was = seen.red.contains(&key) && previous.is_none_or(|n| n.id == id);
        let in_hand = owner.as_ref().is_some_and(Owner::open);
        if in_hand {
            held.insert(key.clone(), now_ms);
        } else {
            loose.insert(key.clone());
        }
        // A notice still waiting to run will say it. Otherwise only one from after the last read
        // that found it in hand counts, whoever gave it.
        let last_in_hand = seen.in_hand.get(&key).copied();
        let last_in_hand =
            last_in_hand.filter(|_| !in_hand && previous.is_none_or(|n| n.pending.is_none()));
        let lapsed = last_in_hand.is_some();
        let after_ms = if lapsed {
            last_in_hand
        } else if was {
            previous.and_then(|n| n.after_ms)
        } else {
            seen.unread.get(area).copied().unwrap_or(seen.read_ms)
        };
        let local = if was {
            previous.map_or_else(|| Some(seen.said_ms.unwrap_or(now_ms)), |n| n.local_ms)
        } else {
            None
        }
        .filter(|at| !lapsed || Some(*at) > after_ms);
        let other = heard.get(&id).copied().filter(|at| Some(*at) > after_ms);
        let at = local.max(other);
        let human = needs_person(text("actor"));
        let due = match at {
            // The record of who heard it can be lost while it's in hand.
            None => !(was && in_hand),
            Some(at) => !human && !in_hand && say_again(at, now_ms),
        };
        if due {
            let fix = text("fix").map_or_else(String::new, |fix| {
                let actor = text("actor").map_or_else(String::new, |a| format!(" ({a})"));
                format!(" Fix{actor}: {fix}")
            });
            let still = if at.is_some() || lapsed {
                "still red, "
            } else {
                ""
            };
            let notice = PeerWarning {
                id: id.clone(),
                after_ms,
                text: format!("- {area}: {still}{says}.{fix}"),
            };
            match sent.get_mut(&key) {
                None => {
                    sent.insert(key.clone(), (fresh.len(), human));
                    fresh.push(notice);
                }
                Some((slot, was_human)) if *was_human && !human => {
                    fresh[*slot] = notice;
                    *was_human = false;
                }
                _ => {}
            }
        }
        let first = red.insert(key.clone());
        if lapsed || (first && (!was || previous.is_none())) {
            seen.notices.insert(
                key,
                Notice {
                    id,
                    local_ms: local,
                    pending: None,
                    after_ms,
                },
            );
        }
    }
    // An area that couldn't be read in full may still hold what was red in it.
    let mut unread = BTreeMap::new();
    for line in lines.iter().filter(|l| l["unread"] == true) {
        let area = line["area"].as_str().unwrap_or_default();
        unread.insert(
            area.to_string(),
            seen.unread.get(area).copied().unwrap_or(seen.read_ms),
        );
        let prefix = format!("{area}:");
        red.extend(seen.red.iter().filter(|k| k.starts_with(&prefix)).cloned());
        for (key, at) in &seen.in_hand {
            if key.starts_with(&prefix) {
                held.entry(key.clone()).or_insert(*at);
            }
        }
    }
    seen.unread = unread;
    seen.notices.retain(|k, _| red.contains(k));
    for key in sent.keys() {
        if let Some(notice) = seen.notices.get_mut(key) {
            notice.local_ms = Some(now_ms);
        }
    }
    seen.red = red;
    // Two lines can share a key; both must be in hand.
    held.retain(|k, _| !loose.contains(k));
    seen.in_hand = held;
    seen.read_ms = Some(now_ms);
    fresh
}

/// A machine's own name from a hostname or URL host: a tailnet or LAN name is shortened, an
/// address is kept. Agents are told to run commands with it, so nothing else passes.
pub(crate) fn machine_name(host: &str) -> Option<String> {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Some(host.into());
    }
    let name = host.split('.').next()?.to_ascii_lowercase();
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_[:]".contains(c);
    (!name.is_empty() && !name.starts_with('-') && name.chars().all(plain)).then_some(name)
}

/// The entries of `<state>/senses/a2a/peers.json`.
fn listed(bundle_root: &Path) -> Vec<Value> {
    let path = bundle_root.join("state/senses/a2a/peers.json");
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or_default();
    let list = value.get("peers").unwrap_or(&value).as_array();
    list.cloned().unwrap_or_default()
}

fn url_of(peer: &Value) -> Option<&str> {
    ["url", "directUrl", "direct_url"]
        .iter()
        .find_map(|k| peer.get(*k).and_then(Value::as_str))
}

/// The peers in `<state>/senses/a2a/peers.json` that have a direct `url`. A peer reached only
/// through a relay has no machine of its own to check.
pub fn peers(bundle_root: &Path) -> Vec<Peer> {
    let mut known: BTreeMap<String, Seen> = remembered(bundle_root, A2A);
    listed(bundle_root)
        .iter()
        .filter_map(|p| {
            let raw = url_of(p)?;
            let (scheme, rest) = raw.trim().split_once("://")?;
            let authority = rest.split(['/', '?', '#']).next()?;
            let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
            let host = machine_name(host)?;
            let did = ["did", "peerDid", "peer_did"]
                .iter()
                .find_map(|k| p.get(*k).and_then(Value::as_str))?
                .trim();
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(did);
            let name = name.split_whitespace().collect::<Vec<_>>().join("-");
            let machine = known.remove(&name).and_then(|s| s.machine);
            Some(Peer {
                name,
                did: did.to_string(),
                card_url: format!("{scheme}://{authority}/.well-known/agent-card.json"),
                host: machine.unwrap_or(host),
            })
        })
        .collect()
}

/// The event line for one check of `peer`, if its state flipped, updating `seen`. From the check
/// before it can be called dark, `daemon` asks its machine whether its daemon runs ([`daemon_there`]) and
/// `commands` what is running there ([`commands_on`]), for planned work that explains the silence.
pub fn observe(
    seen: &mut Seen,
    peer: &Peer,
    answered: bool,
    daemon: &dyn Fn() -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let line = |what: &str| Some(format!("a2a {} {what} {}", peer.name, peer.host));
    if answered {
        let told = seen.dark || seen.link_broken;
        (seen.misses, seen.ran_at_miss, seen.ran) = (0, 0, 0);
        (seen.down, seen.flips) = (0, 0);
        (seen.planned, seen.worked) = (0, 0);
        (seen.dark, seen.link_broken, seen.daemon_down) = (false, false, false);
        seen.sense_told = false;
        return told.then(|| line("back")).flatten();
    }
    seen.misses = seen.misses.saturating_add(1);
    if seen.misses + 1 < DARK_AFTER {
        return None;
    }
    let runs = daemon();
    match runs {
        Some(true) => {
            (seen.ran, seen.ran_at_miss) = (seen.ran.saturating_add(1), seen.misses);
            if seen.ran >= DARK_AFTER {
                seen.down = 0;
            }
        }
        Some(false) => (seen.ran, seen.down) = (0, seen.down.saturating_add(1)),
        // It may have gone down again since: what it said before a long silence no longer counts.
        None if seen.dark && seen.misses.saturating_sub(seen.ran_at_miss) >= DARK_AFTER => {
            seen.ran = 0;
        }
        None => {}
    }
    let silent = seen.misses.saturating_sub(seen.ran_at_miss);
    let waited = if seen.link_broken {
        silent
    } else {
        seen.misses
    };
    // Asked at each check while something may still be said: a short restart shows at only one.
    let settled = if runs == Some(true) {
        seen.link_broken
    } else {
        seen.dark
    };
    if !settled && CHECK_EVERY * waited < READ_EVERY {
        note_work(seen, peer, commands);
    }
    if seen.misses < DARK_AFTER {
        return None;
    }
    let hold = DARK_AFTER << seen.flips.min(MOST_DOUBLINGS);
    // One that was down comes back daemon first, so its senses get time to follow.
    let up = if seen.dark { hold } else { SETTLED };
    if runs == Some(true) && seen.ran >= up {
        if seen.link_broken {
            // Its daemon runs, so planned work seen earlier doesn't explain a later silence.
            seen.planned = 0;
            return None;
        }
        if shipping(seen, waited) || settling(seen) {
            return None;
        }
        // Told already where to look, which the daemon's answer doesn't change.
        let known = seen.sense_told && seen.fault() == Fault::Sense;
        seen.flips += u32::from(seen.dark);
        seen.sense_told = false;
        (seen.dark, seen.link_broken, seen.daemon_down) = (false, true, false);
        return if known { None } else { line("link-broken") };
    }
    let down = seen.down >= SETTLED;
    if seen.dark {
        seen.daemon_down |= down;
        return None;
    }
    // A daemon that keeps crashing is caught running now and then, so how often it was down counts
    // too, and a peer nothing was said of yet isn't left in doubt for long.
    let gone = if seen.link_broken {
        silent >= hold || seen.down >= DARK_AFTER
    } else {
        let unsettled = seen.misses >= 2 * DARK_AFTER;
        silent >= DARK_AFTER || down || unsettled
    };
    // Right after planned work, a machine that could say until now has a daemon slow to come up.
    let slow = runs.is_none() && seen.ran + seen.down > 0 && settling(seen);
    if runs == Some(true) || !gone || shipping(seen, waited) || slow {
        return None;
    }
    // Only if that was the last it said: it may have run since, and then gone silent.
    let down = down && seen.ran == 0;
    (seen.dark, seen.link_broken, seen.daemon_down) = (true, false, down);
    seen.ran = 0;
    if !down {
        seen.down = 0;
    }
    seen.sense_told = seen.fault() == Fault::Sense;
    line("dark")
}

/// Whether Housesitter keeps a KVM for `host`, asked of `housesitter` itself: it refuses a machine
/// that isn't in its config before it tries the network, and exits 0 for one that is, reachable or
/// not. So one still busy after `wait` knows the machine.
pub fn has_kvm(housesitter: &Path, host: &str, wait: Duration) -> bool {
    let mut cmd = Command::new(housesitter);
    cmd.args(["status", host, "--json"]);
    match crate::credentials::output_by(&mut cmd, Some(Instant::now() + wait)) {
        Ok(out) => out.status.success(),
        Err(e) => e.kind() == std::io::ErrorKind::TimedOut,
    }
}

/// [`has_kvm`] by this machine's `housesitter`.
pub fn kvm_here(host: &str) -> bool {
    has_kvm(Path::new("housesitter"), host, PROBE_TIMEOUT)
}

/// The name Housesitter knows this machine by, when it keeps a KVM for it.
pub fn this_kvm() -> Option<String> {
    let host = ouro_core::turn::read_local_machine_name()
        .unwrap_or_else(|| ouro_core::turn::local_host_id().into());
    machine_name(&host).filter(|name| kvm_here(name))
}

/// What to do about a `peer` that doesn't answer, for the wake and doctor alike. `fault` is where
/// the fault is and `tailnet` what the tailnet watch last saw of its machine (`None` without one);
/// `kvm` says whether Housesitter keeps a KVM for it.
pub fn recovery(
    peer: &Peer,
    fault: Fault,
    tailnet: Option<bool>,
    kvm: &dyn Fn(&str) -> bool,
) -> String {
    let host = &peer.host;
    let url = "its `url` in `state/senses/a2a/peers.json`";
    let own_side = format!(
        "check that {url} is right (`curl {}` shows what answers there), then the proxy or VPN \
         this machine goes through to reach it, and whether your other peers answer",
        peer.card_url
    );
    let hung = format!(
        "A restart still running after {} minutes has hung: `state/restart.log` in the agent's \
         bundle there has what it last did.",
        RESTART_TAKES.as_secs() / 60
    );
    // Known only by a `url` that goes through this machine.
    let unnamed = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
    match fault {
        Fault::Link => {
            return format!(
                "Its daemon on {host} is running, so don't restart it or take over its work. Start \
                 on your own side: {own_side}. If your side is right, its a2a sense may be off: its \
                 own doctor says (`ouro-v2 doctor` on {host}, over ssh)."
            );
        }
        Fault::Sense => {
            let there = if unnamed {
                "its own machine"
            } else {
                host.as_str()
            };
            return format!(
                "Your link to it works: its a2a sense answers, and says it can't reach the agent's \
                 daemon. So look on {there}: `ouro-v2 status` and `ouro-v2 doctor` there say what is \
                 wrong. If an upgrade or restart of the agent is running, let it finish and check \
                 again. If its daemon runs, leave that and its work alone and mend the a2a sense; \
                 restart the daemon only if it isn't running. {hung}"
            );
        }
        Fault::Daemon => {
            return format!(
                "{host} answered ssh and said the agent's daemon isn't running. If an upgrade or \
                 restart of the agent is running there, let it finish and check again; if not, \
                 restart the agent's daemon. {hung}"
            );
        }
        Fault::Unknown if unnamed => {
            return format!(
                "Whether the fault is on your side or the peer's isn't known, and neither is its \
                 machine: {url} goes through this one. Start on your own side: {own_side}. Only if \
                 your side is right, turn to the agent itself."
            );
        }
        Fault::Unknown => {}
    }
    let state = match tailnet {
        Some(true) => format!(
            "{host} is still on the tailnet, so the machine is up: ssh in and run `ouro-v2 status`. \
             If an upgrade or restart of the agent is running there, let it finish and check \
             again; restart the agent's daemon only if it isn't running, or runs and stays silent."
        ),
        Some(false) => format!(
            "{host} is off the tailnet too, so the machine is down or frozen, unless \
             `tailscale ping {host}` or ssh reaches it now."
        ),
        None => format!("check whether {host} is up (`tailscale ping {host}`, ssh)."),
    };
    let next = if kvm(host) {
        format!(
            "`housesitter status {host}` shows its screen and any recovery already running; take \
             the next step from there and don't start a second one."
        )
    } else {
        "it needs someone at the machine: no KVM for it is set up here.".into()
    };
    format!(
        "Whether the fault is on your side or on {host} isn't known: this machine couldn't find out \
         whether the agent's daemon runs there. Start on your own side: {own_side}. Only if your \
         side is right, turn to {host}: {state} If ssh doesn't answer, {next} If {host} and its \
         agent are both up and {url} won't reach them again, and both agents use a relay, take the \
         `url` out and restart this agent: messages then go straight to the relay, and nothing \
         watches whether that peer is up."
    )
}

/// What the agent is told when `peer` stops answering, with what to do ([`recovery`]).
pub fn dark_prompt(peer: &Peer, misses: u32, why: &str, fault: Fault, recovery: &str) -> String {
    let (name, host) = (&peer.name, &peer.host);
    let mins = u64::from(misses) * CHECK_EVERY.as_secs() / 60;
    let take_over = "take the unfinished ones over here (`gh pr list --author @me --state open` \
                     and the open desk cards), each in a new worktree on its branch with a lane \
                     given its card";
    let lanes =
        format!("Its lanes' work lives on their pushed branches and desk cards, not on {host}");
    let state = match fault {
        Fault::Sense => "has an a2a sense that lost its daemon",
        _ => "can't be reached from here",
    };
    let rest = match fault {
        Fault::Link => format!(
            "{recovery} If you can't mend the link, tell your owner what you tried. You are woken \
             again if its daemon stops."
        ),
        Fault::Daemon => format!(
            "You are on another machine, so bringing it back may be yours. {recovery} {lanes}: if \
             it stays down, {take_over}. If you can't bring it back, tell your owner what you tried."
        ),
        Fault::Sense | Fault::Unknown => format!(
            "{recovery} {lanes}: once you have seen that {host} or its agent is down, and it stays \
             down, {take_over}. If you can't settle it, tell your owner what you tried."
        ),
    };
    format!(
        "{name}, your A2A peer on {host}, {state}: its agent card has given no \
         good answer for at least {mins} minutes ({url}: {why}). {rest} `a2a {name} back {host}` \
         lands in the events log when it answers again.",
        url = peer.card_url,
    )
}

/// `name` when it can be an agent's name in a command run over ssh.
fn plain(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let ok = !name.is_empty() && chars.all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    ok.then(|| name.to_string())
}

/// Checks every peer once with `probe` (`Ok` when its card answered), writes the lines for
/// those that flipped, wakes the agent for each that went dark or whose link broke (`runs` is
/// [`daemon_there`], `commands` as in [`observe`], `kvm` as in [`recovery`]), cancels that wake if
/// the peer is back, or turns out to have the other fault, before it starts, wakes it for each whose own `doctor`, by its machine and agent, has a line that turned red (`fleet` is this machine's [`doctor_owners::fleet_path`]), and keeps
/// what it saw. Returns the lines written.
pub fn check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
    kvm: &dyn Fn(&str) -> bool,
    doctor: ReadDoctor<'_>,
    fleet: &Path,
) -> std::io::Result<Vec<String>> {
    let root = daemon.bundle().root();
    let told: BTreeMap<String, u64> = remembered(root, TOLD);
    let now_ms = daemon.clock().now_ms();
    let mut known: BTreeMap<String, Seen> = remembered(root, A2A);
    let tailnet: BTreeMap<String, bool> = remembered(root, TAILNET);
    let before = known.clone();
    let mut lines = Vec::new();
    for peer in peers(root) {
        let result = probe(&peer);
        let seen = known.entry(peer.name.clone()).or_default();
        if let Ok(card) = &result {
            let machine = card["metadata"]["ouro"]["machine"].as_str();
            seen.machine = machine.and_then(machine_name);
            let agent = card["name"].as_str().filter(|n| plain(n).is_some());
            seen.agent = agent.map(str::to_string);
            let due = |at: Option<u64>| {
                at.is_none_or(|at| now_ms.saturating_sub(at) >= READ_EVERY.as_millis() as u64)
            };
            if let Some((host, agent)) = seen.machine.clone().zip(agent)
                && due(seen.doctor.tried_ms)
                && due(told.get(&peer.name.to_lowercase()).copied())
            {
                seen.doctor.tried_ms = Some(now_ms);
                let read = doctor(&host, agent);
                seen.doctor.error = read.as_ref().err().map(|e| daemon.redactor().redact(e));
                if let Ok(lines) = read {
                    if seen
                        .doctor
                        .notices
                        .values()
                        .any(|notice| notice.pending.is_some())
                    {
                        let store = daemon.arc_store().map_err(std::io::Error::other)?;
                        warnings::settle_pending(&store, &mut seen.doctor)
                            .map_err(std::io::Error::other)?;
                    }
                    let heard = warnings::known_warnings(daemon);
                    let owners = doctor_owners::declared(fleet, agent, &host);
                    let mut fresh =
                        red_notices(&mut seen.doctor, &lines, &owners, now_ms, agent, &heard);
                    if !fresh.is_empty() {
                        let title = format!("{} on {host} has a red doctor line", peer.name);
                        for line in &mut fresh {
                            line.text = daemon.redactor().redact(&line.text);
                        }
                        let wake = PeerDoctorWake {
                            name: daemon.redactor().redact(&peer.name),
                            host: daemon.redactor().redact(&host),
                            agent: daemon.redactor().redact(agent),
                            lines: fresh,
                        };
                        let id = format!(
                            "{}{now_ms}-{}",
                            warnings::WAKE_PREFIX,
                            ouro_core::random_hex(&ouro_core::OsRng, 4)
                        );
                        for notice in seen.doctor.notices.values_mut() {
                            if wake.lines.iter().any(|line| line.id == notice.id) {
                                notice.pending = Some(id.clone());
                            }
                        }
                        let store = daemon.arc_store().map_err(std::io::Error::other)?;
                        let mut task = store.wake_task(
                            id,
                            title,
                            red_prompt(&wake),
                            ouro_core::Trust::Family.as_str(),
                            now_ms,
                        );
                        task.peer_warnings = Some(wake);
                        store
                            .create_scheduled_task(&task)
                            .map_err(std::io::Error::other)?;
                        daemon.mark_snapshots_dirty();
                    }
                }
            }
        }
        seen.sense_alone = result.as_ref().is_err_and(|why| why == SENSE_ALONE);
        let on = |host: &str| match tailnet.get(host) {
            Some(false) => Some(String::new()),
            _ => commands(host),
        };
        // Only a machine its own card named: the one in its `url` can be this one, as a proxy.
        // A record from before the agent was kept has only the name in the peers file, a guess, so
        // only a daemon that runs by that name counts.
        let there = seen.machine.clone().zip(seen.agent.clone());
        let guess = seen.machine.clone().zip(plain(&peer.name));
        let daemon_runs = || match &there {
            Some((host, agent)) => runs(host, agent),
            None => guess
                .as_ref()
                .and_then(|(host, name)| runs(host, name).filter(|up| *up)),
        };
        let Some(line) = observe(seen, &peer, result.is_ok(), &daemon_runs, &on) else {
            continue;
        };
        if let Some(id) = seen.wake.take() {
            let arc = daemon.arc_store().map_err(std::io::Error::other)?;
            let task = arc.get_scheduled_task(&id).map_err(std::io::Error::other)?;
            if task.is_some_and(|t| t.body.status == "active") {
                arc.cancel_scheduled_task(&id)
                    .map_err(std::io::Error::other)?;
            }
        }
        if let Err(why) = &result {
            let how = recovery(&peer, seen.fault(), tailnet.get(&peer.host).copied(), kvm);
            seen.wake = Some(wake(daemon, &peer, seen, why, &how)?);
        }
        lines.push(line);
    }
    append(root, &lines)?;
    if known != before {
        remember(root, A2A, &known)?;
    }
    Ok(lines)
}

/// What the agent is told when lines of a peer's doctor turned red.
fn red_prompt(wake: &PeerDoctorWake) -> String {
    let PeerDoctorWake {
        name,
        host,
        agent,
        lines,
    } = wake;
    format!(
        "{name}'s own doctor on {host} has {} line(s) that turned red:\n{}\n{name} may not have \
         noticed. Ask it whether it is on this, and help where you can. Reminders after {} \
         hours skip fixes that need a person. Now: \
         `ssh {host} '~/.local/bin/ouro-v2 doctor --bundle ~/AgentBundles/{agent}.ouro'`. If it \
         is in hand and has to wait for a day, stop the reminders until then: `ouro-v2 doctor \
         --agent {agent} --on {host} --in-hand <area> --owner <track/task or org/repo#123> \
         --until <YYYY-MM-DDTHH:MMZ>`. This quiets only this machine's reminders; run it on \
         each of your machines that watches this peer.",
        lines.len(),
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        SAY_AGAIN.as_secs() / 3600,
    )
}

/// What `ouro-v2 doctor --tell` told this agent, and when. Every run that told what it had writes
/// it, whoever started it, so the daemon and a scheduled job never repeat each other.
pub fn doctor_said(root: &Path) -> PathBuf {
    root.join("state/doctor-said.json")
}

/// When a live model probe was last recorded and told, independently of other doctor runs.
pub fn doctor_probed(root: &Path) -> PathBuf {
    root.join("state/doctor-probed")
}

/// A sign-in that ends soon, as [`doctor_said`] holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ending {
    /// The agent whose it is, and the line's [`problem`].
    pub key: String,
    pub ends_ms: u64,
    /// When this copy was told of it, or left it to another.
    pub at_ms: u64,
    /// Why this copy wasn't told of it: [`HELD`] or [`ELSEWHERE`].
    pub quiet: Option<String>,
}

/// A sign-in's end that another copy is first in line to be told.
pub const HELD: &str = "held";
/// A sign-in's end that another copy was told.
pub const ELSEWHERE: &str = "elsewhere";
/// What the [`problem`] of a sign-in that ends starts with, before the sign-in's name.
pub const SIGN_IN_ENDS: &str = "sign_in_ends ";

/// How far apart two ends of one sign-in may be and still be the same end. A server may work its
/// end out from the time left at each look, which moves it by as long as the answer took. Chosen by
/// the writer of #4127 on 28 Dec 2026 as longer than such an answer takes and far shorter than any
/// renewal; a guess, not measured.
const SAME_END_MS: u64 = 60_000;

/// Whether `a` and `b`, read at different times or by different copies, are one end of a sign-in.
pub fn same_end(a: u64, b: u64) -> bool {
    a.abs_diff(b) < SAME_END_MS
}

/// The sign-ins of [`doctor_said`] that end after `now_ms`.
pub fn endings(root: &Path, now_ms: u64) -> Vec<Ending> {
    let said = std::fs::read_to_string(doctor_said(root)).unwrap_or_default();
    let said: BTreeMap<String, Value> = serde_json::from_str(&said).unwrap_or_default();
    let ending = |(key, told): (String, Value)| {
        let ends_ms = told["ends_ms"].as_u64().filter(|at| *at > now_ms)?;
        let quiet = told["quiet"].as_str().map(str::to_string);
        Some(Ending {
            key,
            ends_ms,
            at_ms: told["at_ms"].as_u64().unwrap_or(now_ms),
            quiet,
        })
    };
    said.into_iter().filter_map(ending).collect()
}

/// The stand-back counter for the agent's own live doctor.
#[derive(Default)]
pub struct OwnDoctorWatch {
    due: u32,
}

impl OwnDoctorWatch {
    /// Whether a live doctor is due at this look.
    pub fn check(&mut self, root: &Path, now: SystemTime) -> bool {
        let probed = std::fs::metadata(doctor_probed(root)).and_then(|m| m.modified());
        let heard = probed.is_ok_and(|at| now.duration_since(at).is_ok_and(|ago| ago < READ_EVERY));
        self.due = if heard { 0 } else { self.due + 1 };
        if self.due == STAND_BACK {
            self.due = 0;
            true
        } else {
            false
        }
    }
}

/// Runs `tell` when nothing has probed the agent's own doctor for [`READ_EVERY`], looking every
/// `check` until `stop` is set. It waits for [`STAND_BACK`] such looks in a row, and as many again
/// after a run that couldn't tell what it had.
pub fn watch_own(
    root: &Path,
    stop: &(Mutex<bool>, Condvar),
    check: Duration,
    tell: &mut dyn FnMut(),
) {
    let mut watch = OwnDoctorWatch::default();
    while !crate::senses::events::wait_stopped(stop, check) {
        if watch.check(root, SystemTime::now()) {
            tell();
        }
    }
}

/// Runs this program's `doctor --probe --fix --tell` for the agent at `root`: it asks each sense,
/// model and tool server live, makes the safe repairs, and tells the agent what is still red.
fn tell_own(root: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let agent = root.file_stem().unwrap_or_default();
    let mut cmd = Command::new(me);
    cmd.args(["doctor", "--probe", "--fix", "--json", "--bundle"])
        .arg(root);
    cmd.arg("--tell").arg(agent);
    let out = crate::credentials::output_by(&mut cmd, Some(Instant::now() + TELL_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let report: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| format!("doctor gave no report ({})", out.status))?;
    let told = &report["data"]["told"];
    match told["error"].as_str() {
        Some(error) => Err(error.to_string()),
        None if !told.is_object() => Err(format!("doctor told nothing: {}", report["summary"])),
        None if told["recorded"] == false => Err("what was told couldn't be written down".into()),
        None => Ok(()),
    }
}

fn wake(
    daemon: &Daemon,
    peer: &Peer,
    seen: &Seen,
    why: &str,
    how: &str,
) -> std::io::Result<String> {
    let (name, host, fault) = (&peer.name, &peer.host, seen.fault());
    let title = match fault {
        Fault::Link => format!("Your link to {name} on {host} is broken"),
        Fault::Sense => format!("{name}'s a2a sense on {host} can't reach its daemon"),
        Fault::Daemon => format!("{name} on {host} is dark"),
        Fault::Unknown => format!("{name} on {host} can't be reached from here"),
    };
    let prompt = dark_prompt(
        peer,
        seen.misses,
        &daemon.redactor().redact(why),
        fault,
        how,
    );
    let id = daemon
        .wake_agent(title, prompt)
        .map_err(std::io::Error::other)?;
    let now_ms = daemon.clock().now_ms();
    let event = if seen.link_broken {
        TelemetryEvent::new("senses", "a2a_peer_link_broken", Level::Warn, now_ms)
    } else {
        TelemetryEvent::new("senses", "a2a_peer_dark", Level::Warn, now_ms)
    };
    daemon
        .telemetry_sink()
        .emit(event.attr("peer", name.clone()).attr("host", host.clone()));
    Ok(id)
}

/// Fetches a peer's agent card. A card that names another agent's DID is not this peer's answer,
/// and neither is one whose sense says its daemon is gone.
pub fn probe_card(peer: &Peer) -> Result<Value, String> {
    let answer = ureq::get(&peer.card_url).timeout(PROBE_TIMEOUT).call();
    let text = answer.map_err(|e| e.to_string())?.into_string();
    let card: Value = serde_json::from_str(&text.map_err(|e| e.to_string())?)
        .map_err(|e| format!("its agent card is not JSON: {e}"))?;
    match card["did"].as_str() {
        Some(did) if did != peer.did => Err(format!("another agent answers there ({did})")),
        _ if card["metadata"]["ouro"]["daemonAnswers"] == false => Err(SENSE_ALONE.into()),
        _ => Ok(card),
    }
}

/// Checks the peers every [`CHECK_EVERY`], and the agent's own doctor ([`watch_own`]), each on a
/// thread of its own until `stop` is set.
pub fn spawn(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let (own, own_stop) = (Arc::clone(&daemon), Arc::clone(&stop));
    let _ = std::thread::Builder::new()
        .name("ouro-own-doctor".into())
        .spawn(move || {
            let root = own.bundle().root();
            watch_own(root, &own_stop, CHECK_EVERY, &mut || {
                if let Err(error) = tell_own(root) {
                    let now_ms = own.clock().now_ms();
                    own.telemetry_sink().emit(
                        TelemetryEvent::new("senses", "own_doctor_untold", Level::Warn, now_ms)
                            .attr("error", own.redactor().redact(&error)),
                    );
                }
            });
        });
    let _ = std::thread::Builder::new()
        .name("ouro-peer-watch".into())
        .spawn(move || {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            let fleet = doctor_owners::fleet_path(Path::new(&home.unwrap_or_default()));
            while !crate::senses::events::wait_stopped(&stop, CHECK_EVERY) {
                if let Err(error) = check(
                    &daemon,
                    &probe_card,
                    &daemon_there,
                    &commands_on,
                    &kvm_here,
                    &read_doctor,
                    &fleet,
                ) {
                    let now_ms = daemon.clock().now_ms();
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new("senses", "a2a_peer_watch_failed", Level::Warn, now_ms)
                            .attr("error", error.to_string()),
                    );
                }
            }
        });
}

/// What doctor shows: each watched peer, whether the watch has it dark or `link_broken` (its
/// daemon runs and only the way to it is broken), and from its card,
/// fetched now, whether its machine is another than `here` (this machine's id). `elsewhere` is
/// null when the card can't settle that, `error` says why a peer didn't answer, `fix` what to
/// do about one the watch can't reach ([`recovery`]), `doctor_read_ago_ms` how long ago its doctor was last read and
/// `doctor_error` why the last try to failed. `relay_only` counts the peers with no `url`, which
/// nothing watches. `None` when the A2A sense is off, since then there are no
/// peers to watch.
pub fn report(
    daemon: &Daemon,
    here: Option<&str>,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    kvm: &dyn Fn(&str) -> bool,
) -> Option<Value> {
    let root = daemon.bundle().root();
    daemon
        .bundle()
        .agent
        .senses
        .get("a2a")
        .filter(|s| s.enabled)?;
    let known: BTreeMap<String, Seen> = remembered(root, A2A);
    let tailnet: BTreeMap<String, bool> = remembered(root, TAILNET);
    let told: BTreeMap<String, u64> = remembered(root, TOLD);
    let now_ms = daemon.clock().now_ms();
    let list: Vec<Value> = peers(root)
        .into_iter()
        .map(|p| {
            let seen = known.get(&p.name).cloned().unwrap_or_default();
            let (dark, link_broken, fault) = (seen.dark, seen.link_broken, seen.fault());
            let (out, doctor) = (dark || link_broken, seen.doctor);
            let told_ms = told.get(&p.name.to_lowercase()).copied();
            let card = if out { Ok(Value::Null) } else { probe(&p) };
            let there = card.as_ref().ok();
            let there = there.and_then(|c| c["metadata"]["ouro"]["machineId"].as_str());
            serde_json::json!({
                "name": p.name, "host": p.host, "dark": dark, "link_broken": link_broken,
                "elsewhere": there.zip(here).map(|(there, here)| there != here),
                "fix": out.then(|| recovery(&p, fault, tailnet.get(&p.host).copied(), kvm)),
                "error": card.err().map(|e| daemon.redactor().redact(&e)),
                "doctor_read_ago_ms": doctor.read_ms.max(told_ms).map(|at| now_ms.saturating_sub(at)),
                "doctor_error": doctor.error.filter(|_| told_ms <= doctor.tried_ms),
            })
        })
        .collect();
    let relay_only = listed(root).iter().filter(|p| url_of(p).is_none()).count();
    Some(serde_json::json!({ "peers": list, "relay_only": relay_only }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn peer_reminders_keep_the_first_notice_but_skip_fixes_that_need_a_person()
    -> serde_json::Result<()> {
        let required = json!({"area":"custody","ok":false,"actor":"human-required",
            "says":"login unverified","problem":"login"});
        let other = json!({"area":"mail","ok":false,"actor":"agent-runnable","says":"mail is off",
            "owner":{"status":"open"}});
        let lines = [required.clone(), other];
        let mut seen = Doctor::default();
        let first = turned_red(&mut seen, &lines, &Value::Null, 0);
        assert_eq!(first.len(), 2);
        assert!(first[0].contains("login unverified"));
        let prompt = red_prompt(&PeerDoctorWake {
            name: "Peer".into(),
            host: "box".into(),
            agent: "peer".into(),
            lines: red_notices(
                &mut Doctor::default(),
                &lines,
                &Value::Null,
                0,
                "peer",
                &BTreeMap::new(),
            ),
        });
        assert!(prompt.contains("need a person"), "{prompt}");

        let mut saved = serde_json::to_value(&seen)?;
        let mut seen: Doctor = serde_json::from_value(saved.clone())?;
        saved["notices"] = json!({});
        saved["said_ms"] = Value::Null;
        let mut legacy: Doctor = serde_json::from_value(saved)?;
        assert!(turned_red(&mut legacy, &lines, &Value::Null, 1).is_empty());
        let due = SAY_AGAIN.as_millis() as u64;
        assert!(turned_red(&mut seen, &lines, &Value::Null, due - 1).is_empty());
        let again = turned_red(&mut seen, &lines, &Value::Null, due);
        assert_eq!(again, ["- mail: still red, mail is off."]);
        assert!(turned_red(&mut seen, &lines, &Value::Null, due + 1).is_empty());
        let twin = json!({"area":"custody","ok":false,"actor":"agent-runnable",
            "says":"retry login","problem":"login"});
        for pair in [[&required, &twin], [&twin, &required]] {
            let lines = [
                pair[0].clone(),
                pair[1].clone(),
                json!({"area":"other",
                "ok":false,"says":"needs approval","actor":"human-required"}),
            ];
            assert_eq!(
                turned_red(&mut Doctor::default(), &lines, &Value::Null, 0),
                ["- custody: retry login.", "- other: needs approval."]
            );
        }
        let again = turned_red(&mut seen, &[required.clone(), twin], &Value::Null, due * 2);
        assert_eq!(again, ["- custody: still red, retry login."]);
        assert!(turned_red(&mut seen, &[], &Value::Null, due * 2).is_empty());
        assert_eq!(
            turned_red(&mut seen, &[required], &Value::Null, due * 2),
            [first[0].clone()]
        );
        Ok(())
    }

    #[test]
    fn a_peers_sign_in_that_ends_is_left_to_that_peer_until_it_has_ended() {
        let mut line = json!({"area": "copilot", "ok": false, "actor": "agent-runnable",
            "says": "the token ends", "problem": format!("{SIGN_IN_ENDS}github-copilot"),
            "ends_ms": 9});
        let mut seen = Doctor::default();
        assert!(turned_red(&mut seen, std::slice::from_ref(&line), &Value::Null, 0).is_empty());
        line["ends_ms"] = Value::Null;
        assert_eq!(turned_red(&mut seen, &[line], &Value::Null, 1).len(), 1);
    }

    #[test]
    fn a_peer_reminder_is_due_from_the_other_copys_turn_not_from_the_next_read() {
        let lines = [json!({"area":"mail","ok":false,"says":"no reply for 2 h"})];
        let heard = BTreeMap::from([(warning_id("Other", "mail: no reply for"), 0)]);
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        let first = red_notices(&mut seen, &lines, &Value::Null, due - 1, "other", &heard);
        assert!(first.is_empty());
        let again = red_notices(&mut seen, &lines, &Value::Null, due, "other", &heard);
        assert_eq!(again[0].text, "- mail: still red, no reply for 2 h.");
        let different = red_notices(&mut seen, &lines, &Value::Null, due, "another", &heard);
        assert_eq!(different[0].text, "- mail: no reply for 2 h.");
    }

    #[test]
    fn an_unread_first_look_does_not_clear_a_warning_another_copy_handled() {
        let heard = BTreeMap::from([(warning_id("other", "mail: offline"), 10)]);
        let mut seen = Doctor::default();
        for at in [20, 30] {
            let unread = [json!({"area":"mail","ok":true,"unread":true})];
            assert!(red_notices(&mut seen, &unread, &Value::Null, at, "other", &heard).is_empty());
        }
        let red = [json!({"area":"mail","ok":false,"says":"offline"})];
        assert!(red_notices(&mut seen, &red, &Value::Null, 40, "other", &heard).is_empty());
    }

    #[test]
    fn an_area_that_could_not_be_read_keeps_what_was_red_in_it() {
        let failing = json!({"area": "imessage", "ok": false, "says": "sends fail",
            "problem": "imessage_send_failing"});
        let sense = |unread: bool| json!({"area": "imessage", "ok": true, "says": "connected", "unread": unread});
        let mut seen = Doctor::default();
        assert_eq!(
            turned_red(&mut seen, std::slice::from_ref(&failing), &Value::Null, 0).len(),
            1
        );
        assert!(turned_red(&mut seen, &[sense(true)], &Value::Null, 0).is_empty());
        let still = [sense(false), failing.clone()];
        assert!(
            turned_red(&mut seen, &still, &Value::Null, 0).is_empty(),
            "it never cleared"
        );
        assert!(turned_red(&mut seen, &[sense(false)], &Value::Null, 0).is_empty());
        assert_eq!(
            turned_red(&mut seen, &[failing], &Value::Null, 0).len(),
            1,
            "it had cleared"
        );
    }

    #[test]
    fn a_line_in_hand_here_waits_for_its_day_and_then_is_said_at_the_next_read() {
        let hour = 60 * 60 * 1000;
        let line = |problem: &str| {
            json!({"area": "copies", "ok": false, "says": "1 copy alive", "problem": problem,
                "actor": "agent-runnable", "owner": {"status": "open"}})
        };
        let owners = json!([{"area": "copies", "problem": "copies_too_few", "ref": "ops/second",
            "status": "open", "until": ouro_arc::format_iso8601_utc(24 * hour)}]);
        let few = [line("copies_too_few")];
        let mut seen = Doctor::default();
        let mut wakes = |lines: &[Value], owners: &Value, hours: std::ops::RangeInclusive<u64>| {
            hours
                .filter(|h| !turned_red(&mut seen, lines, owners, h * hour).is_empty())
                .collect::<Vec<_>>()
        };
        assert_eq!(wakes(&few, &Value::Null, 0..=0), [0]);
        assert!(wakes(&few, &owners, 1..=18).is_empty());
        // Another problem in the same area is news, and the first stays quiet.
        let both = [line("copies_too_few"), line("copy_unreadable")];
        assert_eq!(wakes(&both, &owners, 19..=19), [19]);
        assert!(wakes(&few, &owners, 20..=23).is_empty());
        // Its day comes: said at once, then every six hours as before.
        assert_eq!(wakes(&few, &owners, 24..=36), [24, 30, 36]);
        // A new day quiets it again, and closing it early brings it back.
        let mut later = owners.clone();
        later[0]["until"] = json!(ouro_arc::format_iso8601_utc(90 * hour));
        assert!(wakes(&few, &later, 37..=50).is_empty());
        later[0]["status"] = json!("closed");
        assert_eq!(wakes(&few, &later, 51..=52), [51]);
    }

    #[test]
    fn a_line_in_hand_stays_quiet_when_the_note_of_who_heard_it_is_lost() {
        let (lines, owners, heard) = in_hand_until(100);
        let lost = BTreeMap::new();
        let mut seen = Doctor::default();
        let mut say = |owners: &Value, heard, now: u64| {
            !red_notices(&mut seen, &lines, owners, now * 1000, "other", heard).is_empty()
        };
        assert!(!say(&Value::Null, &heard, 20));
        assert!(!say(&owners, &heard, 30) && !say(&owners, &lost, 40));
        assert!(say(&owners, &lost, 100));
    }

    #[test]
    fn only_a_warning_given_since_a_line_was_last_in_hand_counts_when_its_time_is_over() {
        let (lines, owners, mut heard) = in_hand_until(100);
        let mut seen = Doctor::default();
        for at in [20_000, 90_000] {
            assert!(red_notices(&mut seen, &lines, &owners, at, "other", &heard).is_empty());
        }
        let mut copy = seen.clone();
        let said = red_notices(&mut seen, &lines, &owners, 110_000, "other", &heard);
        assert_eq!(said[0].text, "- mail: still red, offline.");
        assert_eq!(
            said[0].after_ms,
            Some(90_000),
            "one from the hold doesn't stop its turn"
        );

        // Another copy has said so by now.
        heard.insert(warning_id("other", "mail: offline"), 110_000);
        assert!(red_notices(&mut copy, &lines, &owners, 120_000, "other", &heard).is_empty());
    }

    #[test]
    fn a_line_for_a_person_is_said_once_more_when_its_time_is_over() {
        let (mut lines, owners, _) = in_hand_until(100);
        lines[0]["actor"] = json!("human-required");
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        let said: Vec<bool> = [1, 50_000, 100_000, due + 100_000]
            .map(|at| !turned_red(&mut seen, &lines, &owners, at).is_empty())
            .into();
        assert_eq!(said, [true, false, true, false]);
    }

    #[test]
    fn a_line_beside_one_that_could_not_be_read_is_said_when_its_time_is_over() {
        let ([line], owners, heard) = in_hand_until(100);
        let lines = [line, json!({"area": "mail", "ok": true, "unread": true})];
        let mut seen = Doctor::default();
        let mut say = |lines: &[Value], owners: &Value, now| {
            red_notices(&mut seen, lines, owners, now, "other", &heard)
        };
        assert!(say(&[], &Value::Null, 5_000).is_empty());
        assert!(say(&lines, &Value::Null, 20_000).is_empty());
        assert!(say(&lines, &owners, 90_000).is_empty());
        // This read missed the line, so it doesn't count as finding it in hand.
        assert!(say(&lines[1..], &owners, 95_000).is_empty());
        assert_eq!(say(&lines, &owners, 110_000)[0].after_ms, Some(90_000));
    }

    #[test]
    fn a_line_whose_time_is_over_starts_afresh_beside_one_still_in_hand() {
        let line = |host: &str| json!({"area": "mail", "ok": false, "says": format!("{host} off")});
        let owner = |host: &str, seconds: u64| {
            json!({"area": "mail", "problem": format!("{host} off"), "ref": "ops/mail",
                "status": "open", "until": ouro_arc::format_iso8601_utc(seconds * 1000)})
        };
        let lines = [line("host1"), line("host2")];
        let owners = json!([owner("host1", 900), owner("host2", 100)]);
        let mut seen = Doctor::default();
        assert_eq!(turned_red(&mut seen, &lines, &Value::Null, 10_000).len(), 1);
        assert!(turned_red(&mut seen, &lines, &owners, 90_000).is_empty());
        assert_eq!(
            turned_red(&mut seen, &lines, &owners, 110_000),
            ["- mail: still red, host2 off."]
        );
        assert_eq!(seen.notices["mail: off"].after_ms, Some(90_000));
    }

    /// A red line, who has it in hand and until when, and a warning another copy gave at ten seconds.
    fn in_hand_until(seconds: u64) -> ([Value; 1], Value, BTreeMap<String, u64>) {
        let until = ouro_arc::format_iso8601_utc(seconds * 1000);
        (
            [json!({"area": "mail", "ok": false, "says": "offline"})],
            json!([{"area": "mail", "problem": "offline", "ref": "ops/mail", "status": "open",
                "until": until}]),
            BTreeMap::from([(warning_id("other", "mail: offline"), 10_000)]),
        )
    }

    #[test]
    fn a_line_in_hand_that_could_not_be_read_is_still_in_hand() {
        let red = json!({"area": "mail", "ok": false, "says": "off", "problem": "mail_off"});
        let unread = json!({"area": "mail", "ok": true, "says": "on", "unread": true});
        let owners = json!([{"area": "mail", "problem": "mail_off", "ref": "ops/mail",
            "status": "open", "until": ouro_arc::format_iso8601_utc(10_000)}]);
        let mut seen = Doctor::default();
        let mut say = |line: &Value, now| {
            !turned_red(&mut seen, std::slice::from_ref(line), &owners, now).is_empty()
        };
        assert!(say(&red, 1));
        assert!(!say(&red, 2) && !say(&unread, 3) && !say(&red, 4));
        assert!(!say(&unread, 10_001), "nothing red was read");
        assert!(say(&red, 10_002));
    }
}
