//! Peers watch peers: every agent checks that the A2A peers in its peers file still answer, so
//! a machine that goes dark is noticed within minutes by an agent on another machine, not only
//! by checks that run on the dark machine itself.
//!
//! Each minute it asks every peer with a `url` for its agent card. A peer that misses
//! [`DARK_AFTER`] checks in a row is dark: the events log gets `a2a <peer> dark <machine>`, and the
//! agent is woken at once by a one-shot scheduled task that names the machine and how to bring
//! it back. While an upgrade is running on the peer's machine it isn't called dark yet, for up to
//! [`READ_EVERY`], so a planned ship wakes nobody and one that hangs still does. When the peer
//! answers again the log gets `a2a <peer> back <machine>`, and a wake that hasn't started is
//! cancelled. What it last saw is kept in `state/events/a2a-peers.json`, so a restart neither repeats a wake nor misses one.
//!
//! A peer can also answer and still be half alive: a sense down, a lane without its credential. So
//! each peer's own doctor is read too, on its machine over ssh, by the agent and machine its card
//! names ([`READ_EVERY`]). A line that turned red wakes the agent, with its fix, and what is still
//! red after [`SAY_AGAIN`] is said again unless it needs a person. Copies share the time each
//! warning was given only after its turn finishes. A machine this one can't ssh into is only
//! not read, which doctor's `peers` line says.
//!
//! The agent's own doctor on this machine is run too, peers or none ([`watch_own`]).
//!
//! The peer watch is on whenever the bundle has an A2A peers file; there is nothing to set.

use crate::Daemon;
use crate::senses::events::{TAILNET, append, remember, remembered};
use ouro_arc::{PeerDoctorWake, PeerWarning};
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
    /// The machine its last good card named.
    pub machine: Option<String>,
    /// What was last read of its own doctor.
    #[serde(default)]
    pub doctor: Doctor,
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

/// Whether an Ouro upgrade is running on `host`, by its process list over ssh. A machine that
/// can't be asked counts as no.
pub fn upgrading(host: &str) -> bool {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
        .arg("ps -axo args || ps -eo args");
    crate::credentials::output_by(&mut cmd, Some(Instant::now() + READ_TIMEOUT))
        .is_ok_and(|out| names_an_upgrade(&String::from_utf8_lossy(&out.stdout)))
}

/// Whether one of these command lines is Ouro's `upgrade`, `update` or `rollback`, run directly or by `node`.
pub fn names_an_upgrade(commands: &str) -> bool {
    commands.lines().any(|line| {
        let mut words = line.split_whitespace().peekable();
        words.next_if(|w| w.rsplit('/').next() == Some("node"));
        words.next().is_some_and(|program| program.contains("ouro"))
            && matches!(words.next(), Some("upgrade" | "update" | "rollback"))
    })
}

/// Runs `agent`'s own doctor on `host` over ssh and answers its lines.
pub fn read_doctor(host: &str, agent: &str) -> Result<Vec<Value>, String> {
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host])
        .arg(format!(
            "~/.local/bin/ouro-v2 doctor --bundle ~/AgentBundles/{agent}.ouro --json"
        ));
    let out = crate::credentials::output_by(&mut cmd, Some(Instant::now() + READ_TIMEOUT))
        .map_err(|e| format!("ssh {host}: {e}"))?;
    // It exits 3 when a line is red, which is an answer.
    let report: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| format!("`ssh {host}` got no doctor report ({})", out.status))?;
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
/// [`SAY_AGAIN`] has passed, those that don't need a person.
pub fn turned_red(seen: &mut Doctor, lines: &[Value], now_ms: u64) -> Vec<String> {
    red_notices(seen, lines, now_ms, "", &BTreeMap::new())
        .into_iter()
        .map(|line| line.text)
        .collect()
}

fn red_notices(
    seen: &mut Doctor,
    lines: &[Value],
    now_ms: u64,
    agent: &str,
    heard: &BTreeMap<String, u64>,
) -> Vec<PeerWarning> {
    let mut fresh = Vec::new();
    let mut red = BTreeSet::new();
    let mut sent: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    for line in lines.iter().filter(|l| l["ok"] == false) {
        let text = |key: &str| line[key].as_str();
        let (area, says) = (
            text("area").unwrap_or_default(),
            text("says").unwrap_or_default(),
        );
        if !concerns_a_peer(area, text("actor")) {
            continue;
        }
        let key = problem(area, text("problem"), says);
        let id = warning_id(agent, &key);
        let previous = seen.notices.get(&key);
        let was = seen.red.contains(&key) && previous.is_none_or(|n| n.id == id);
        let after_ms = if was {
            previous.and_then(|n| n.after_ms)
        } else {
            seen.unread.get(area).copied().unwrap_or(seen.read_ms)
        };
        let local = if was {
            previous.map_or_else(|| Some(seen.said_ms.unwrap_or(now_ms)), |n| n.local_ms)
        } else {
            None
        };
        let other = heard.get(&id).copied().filter(|at| Some(*at) > after_ms);
        let at = local.max(other);
        let human = needs_person(text("actor"));
        if at.is_none_or(|at| !human && say_again(at, now_ms)) {
            let fix = text("fix").map_or_else(String::new, |fix| {
                let actor = text("actor").map_or_else(String::new, |a| format!(" ({a})"));
                format!(" Fix{actor}: {fix}")
            });
            let still = if at.is_some() { "still red, " } else { "" };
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
        if red.insert(key.clone()) && (!was || previous.is_none()) {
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
    }
    seen.unread = unread;
    seen.notices.retain(|k, _| red.contains(k));
    for key in sent.keys() {
        if let Some(notice) = seen.notices.get_mut(key) {
            notice.local_ms = Some(now_ms);
        }
    }
    seen.red = red;
    fresh
}

/// A machine's own name from a hostname or URL host: a tailnet or LAN name is shortened, an
/// address is kept. Agents are told to run commands with it, so nothing else passes.
fn machine_name(host: &str) -> Option<String> {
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

/// The event line for one check of `peer`, if its state flipped, updating `seen`. `upgrading`
/// says whether an upgrade is running there, which is asked only when the peer would go dark.
pub fn observe(
    seen: &mut Seen,
    peer: &Peer,
    answered: bool,
    upgrading: &dyn Fn(&str) -> bool,
) -> Option<String> {
    if answered {
        seen.misses = 0;
        return std::mem::take(&mut seen.dark)
            .then(|| format!("a2a {} back {}", peer.name, peer.host));
    }
    seen.misses = seen.misses.saturating_add(1);
    let long = CHECK_EVERY * seen.misses >= READ_EVERY;
    if seen.misses >= DARK_AFTER && !seen.dark && (long || !upgrading(&peer.host)) {
        seen.dark = true;
        return Some(format!("a2a {} dark {}", peer.name, peer.host));
    }
    None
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

/// How to bring back an agent on `host`, for the wake and doctor alike. `tailnet` is what the
/// tailnet watch last saw of the machine (`None` without one), which tells a dead agent from a
/// machine that is gone; `kvm` says whether Housesitter keeps a KVM for it.
pub fn recovery(host: &str, tailnet: Option<bool>, kvm: &dyn Fn(&str) -> bool) -> String {
    let url = "its `url` in `state/senses/a2a/peers.json`";
    if matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        return format!("Check the agent, or the proxy to it, behind {url}.");
    }
    let state = match tailnet {
        Some(true) => format!(
            "{host} is still on the tailnet, so the machine is up and its agent is not: ssh in. \
             If an upgrade or restart of the agent is running there, let it finish and check \
             again; if not, restart the agent's daemon."
        ),
        Some(false) => format!(
            "{host} is off the tailnet too, so the machine is down or frozen, unless \
             `tailscale ping {host}` or ssh reaches it now."
        ),
        None => format!("Check whether {host} is up (`tailscale ping {host}`, ssh)."),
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
        "{state} If ssh doesn't answer, {next} If {host} and its agent are both up, check that \
         {url} still reaches them. If it won't again, and both agents use a relay, take the \
         `url` out and restart this agent: messages then go straight to the relay, and nothing \
         watches whether that peer is up."
    )
}

/// What the agent is told when `peer` goes dark, with how to bring it back ([`recovery`]).
pub fn dark_prompt(peer: &Peer, misses: u32, why: &str, recovery: &str) -> String {
    format!(
        "{name}, your A2A peer on {host}, has not answered for {mins} minutes ({url}: {why}). \
         You are on another machine, so bringing it back may be yours. {recovery} Its lanes' work \
         lives on their pushed branches and desk cards, not on {host}: if it stays dark, take \
         the unfinished ones over here (`gh pr list --author @me --state open` and the open desk \
         cards), each in a new worktree on its branch with a lane given its card. If you can't \
         bring {host} back, tell your owner what you tried. `a2a {name} back {host}` lands in the \
         events log when it answers again.",
        name = peer.name,
        host = peer.host,
        mins = u64::from(misses) * CHECK_EVERY.as_secs() / 60,
        url = peer.card_url,
    )
}

/// Checks every peer once with `probe` (`Ok` when its card answered), writes the lines for
/// those that flipped, wakes the agent for each that went dark (`upgrading` as in [`observe`],
/// `kvm` as in [`recovery`]), cancels that wake if the peer is back before it starts, wakes it for
/// each whose own `doctor`, by its machine and agent, has a line that turned red, and keeps
/// what it saw. Returns the lines written.
pub fn check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    upgrading: &dyn Fn(&str) -> bool,
    kvm: &dyn Fn(&str) -> bool,
    doctor: ReadDoctor<'_>,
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
            let plain = |n: &&str| {
                let mut chars = n.chars();
                !n.is_empty() && chars.all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
            };
            let agent = card["name"].as_str().filter(plain);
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
                    let mut fresh = red_notices(&mut seen.doctor, &lines, now_ms, agent, &heard);
                    seen.doctor.read_ms = Some(now_ms);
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
        let on = |host: &str| tailnet.get(host) != Some(&false) && upgrading(host);
        let Some(line) = observe(seen, &peer, result.is_ok(), &on) else {
            continue;
        };
        if seen.dark {
            let why = result.err().unwrap_or_default();
            let how = recovery(&peer.host, tailnet.get(&peer.host).copied(), kvm);
            seen.wake = Some(wake(daemon, &peer, seen.misses, &why, &how)?);
        } else if let Some(id) = seen.wake.take() {
            let arc = daemon.arc_store().map_err(std::io::Error::other)?;
            let task = arc.get_scheduled_task(&id).map_err(std::io::Error::other)?;
            if task.is_some_and(|t| t.body.status == "active") {
                arc.cancel_scheduled_task(&id)
                    .map_err(std::io::Error::other)?;
            }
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
         `ssh {host} '~/.local/bin/ouro-v2 doctor --bundle ~/AgentBundles/{agent}.ouro'`.",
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

/// Runs `tell` when nothing has run the agent's own doctor for [`READ_EVERY`], looking every
/// `check` until `stop` is set. It waits for [`STAND_BACK`] such looks in a row, and as many again
/// after a run that couldn't tell what it had.
pub fn watch_own(
    root: &Path,
    stop: &(Mutex<bool>, Condvar),
    check: Duration,
    tell: &mut dyn FnMut(),
) {
    let mut due = 0;
    while !crate::senses::events::wait_stopped(stop, check) {
        let said = std::fs::metadata(doctor_said(root)).and_then(|m| m.modified());
        let heard = said.is_ok_and(|at| at.elapsed().is_ok_and(|ago| ago < READ_EVERY));
        due = if heard { 0 } else { due + 1 };
        if due == STAND_BACK {
            due = 0;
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
    misses: u32,
    why: &str,
    how: &str,
) -> std::io::Result<String> {
    let id = daemon
        .wake_agent(
            format!("{} on {} is dark", peer.name, peer.host),
            dark_prompt(peer, misses, &daemon.redactor().redact(why), how),
        )
        .map_err(std::io::Error::other)?;
    let now_ms = daemon.clock().now_ms();
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("senses", "a2a_peer_dark", Level::Warn, now_ms)
            .attr("peer", peer.name.clone())
            .attr("host", peer.host.clone()),
    );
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
        _ if card["metadata"]["ouro"]["daemonAnswers"] == false => {
            Err("its a2a sense answers there, and its daemon does not".into())
        }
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
            while !crate::senses::events::wait_stopped(&stop, CHECK_EVERY) {
                if let Err(error) = check(&daemon, &probe_card, &upgrading, &kvm_here, &read_doctor)
                {
                    let now_ms = daemon.clock().now_ms();
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new("senses", "a2a_peer_watch_failed", Level::Warn, now_ms)
                            .attr("error", error.to_string()),
                    );
                }
            }
        });
}

/// What doctor shows: each watched peer, whether the watch has it dark, and from its card,
/// fetched now, whether its machine is another than `here` (this machine's id). `elsewhere` is
/// null when the card can't settle that, `error` says why a peer didn't answer, `fix` how to
/// bring back a dark one ([`recovery`]), `doctor_read_ago_ms` how long ago its doctor was last read and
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
            let (dark, doctor) = (seen.dark, seen.doctor);
            let told_ms = told.get(&p.name.to_lowercase()).copied();
            let card = if dark { Ok(Value::Null) } else { probe(&p) };
            let there = card.as_ref().ok();
            let there = there.and_then(|c| c["metadata"]["ouro"]["machineId"].as_str());
            serde_json::json!({
                "name": p.name, "host": p.host, "dark": dark,
                "elsewhere": there.zip(here).map(|(there, here)| there != here),
                "fix": dark.then(|| recovery(&p.host, tailnet.get(&p.host).copied(), kvm)),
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
        let first = turned_red(&mut seen, &lines, 0);
        assert_eq!(first.len(), 2);
        assert!(first[0].contains("login unverified"));
        let prompt = red_prompt(&PeerDoctorWake {
            name: "Peer".into(),
            host: "box".into(),
            agent: "peer".into(),
            lines: red_notices(&mut Doctor::default(), &lines, 0, "peer", &BTreeMap::new()),
        });
        assert!(prompt.contains("need a person"), "{prompt}");

        let mut saved = serde_json::to_value(&seen)?;
        let mut seen: Doctor = serde_json::from_value(saved.clone())?;
        saved["notices"] = json!({});
        saved["said_ms"] = Value::Null;
        let mut legacy: Doctor = serde_json::from_value(saved)?;
        assert!(turned_red(&mut legacy, &lines, 1).is_empty());
        let due = SAY_AGAIN.as_millis() as u64;
        assert!(turned_red(&mut seen, &lines, due - 1).is_empty());
        let again = turned_red(&mut seen, &lines, due);
        assert_eq!(again, ["- mail: still red, mail is off."]);
        assert!(turned_red(&mut seen, &lines, due + 1).is_empty());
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
                turned_red(&mut Doctor::default(), &lines, 0),
                ["- custody: retry login.", "- other: needs approval."]
            );
        }
        let again = turned_red(&mut seen, &[required.clone(), twin], due * 2);
        assert_eq!(again, ["- custody: still red, retry login."]);
        assert!(turned_red(&mut seen, &[], due * 2).is_empty());
        assert_eq!(
            turned_red(&mut seen, &[required], due * 2),
            [first[0].clone()]
        );
        Ok(())
    }

    #[test]
    fn a_peer_reminder_is_due_from_the_other_copys_turn_not_from_the_next_read() {
        let lines = [json!({"area":"mail","ok":false,"says":"no reply for 2 h"})];
        let heard = BTreeMap::from([(warning_id("Other", "mail: no reply for"), 0)]);
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        let first = red_notices(&mut seen, &lines, due - 1, "other", &heard);
        assert!(first.is_empty());
        let again = red_notices(&mut seen, &lines, due, "other", &heard);
        assert_eq!(again[0].text, "- mail: still red, no reply for 2 h.");
        let different = red_notices(&mut seen, &lines, due, "another", &heard);
        assert_eq!(different[0].text, "- mail: no reply for 2 h.");
    }

    #[test]
    fn an_unread_first_look_does_not_clear_a_warning_another_copy_handled() {
        let heard = BTreeMap::from([(warning_id("other", "mail: offline"), 10)]);
        let mut seen = Doctor::default();
        for at in [20, 30] {
            let unread = [json!({"area":"mail","ok":true,"unread":true})];
            assert!(red_notices(&mut seen, &unread, at, "other", &heard).is_empty());
            seen.read_ms = Some(at);
        }
        let red = [json!({"area":"mail","ok":false,"says":"offline"})];
        assert!(red_notices(&mut seen, &red, 40, "other", &heard).is_empty());
    }

    #[test]
    fn an_area_that_could_not_be_read_keeps_what_was_red_in_it() {
        let failing = json!({"area": "imessage", "ok": false, "says": "sends fail",
            "problem": "imessage_send_failing"});
        let sense = |unread: bool| json!({"area": "imessage", "ok": true, "says": "connected", "unread": unread});
        let mut seen = Doctor::default();
        assert_eq!(
            turned_red(&mut seen, std::slice::from_ref(&failing), 0).len(),
            1
        );
        assert!(turned_red(&mut seen, &[sense(true)], 0).is_empty());
        let still = [sense(false), failing.clone()];
        assert!(
            turned_red(&mut seen, &still, 0).is_empty(),
            "it never cleared"
        );
        assert!(turned_red(&mut seen, &[sense(false)], 0).is_empty());
        assert_eq!(
            turned_red(&mut seen, &[failing], 0).len(),
            1,
            "it had cleared"
        );
    }
}
