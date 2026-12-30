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
//! red after [`SAY_AGAIN`] is said again unless it needs a person. A machine this one can't ssh into is only not read,
//! which doctor's `peers` line says.
//!
//! The agent's own doctor on this machine is run too, peers or none ([`watch_own`]).
//!
//! The peer watch is on whenever the bundle has an A2A peers file; there is nothing to set.

use crate::Daemon;
use crate::heart::copies::PeerAnswer;
use crate::senses::events::{TAILNET, append, remember, remembered};
use ouro_core::exec::Trust;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{OsRng, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How often each peer is asked.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Missed checks in a row before a peer is dark: about three minutes.
pub const DARK_AFTER: u32 = 3;
/// What this watch remembers, beside the tailnet watch's.
const A2A: &str = "a2a-peers";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Chosen for #5248 on 2026-12-30 as a tentative bound above a normal probe, only before the
/// agent is told of a peer whose daemon isn't known to be down. It reduces transient false alarms without delaying every check.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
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
/// The model providers' hosts this machine has connected to.
const REACHED: &str = "peer-watch-reached";
const LOCAL_TAILSCALE: &str = "peer-watch-local-tailscale";

/// A local status read, kept separate from peer probes so tests need no network or installed VPN.
pub type LocalTailscale<'a> = &'a dyn Fn() -> Result<Value, String>;

/// Reads only this machine's Tailscale status, with the same bound as a card probe.
pub fn local_tailscale() -> Result<Value, String> {
    let mut command = Command::new("tailscale");
    command.args(["status", "--json"]);
    let out = crate::credentials::output_by(&mut command, Some(Instant::now() + PROBE_TIMEOUT))
        .map_err(|e| format!("local Tailscale status: {e}"))?;
    if !out.status.success() {
        return Err(format!("local Tailscale status exited {}", out.status));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("local Tailscale status: {e}"))
}

/// A recognized backend state; missing or future values establish nothing about local service.
pub fn tailscale_backend(report: &Value) -> Option<&str> {
    report["BackendState"].as_str().filter(|state| {
        matches!(
            *state,
            "Running"
                | "Stopped"
                | "Starting"
                | "NeedsLogin"
                | "NeedsMachineAuth"
                | "NoState"
                | "InUseOtherUser"
        )
    })
}

/// Whether the card probe uses a Tailscale destination, not the machine its last card named.
pub fn tailnet_card(peer: &Peer) -> bool {
    let Ok(url) = url::Url::parse(&peer.card_url) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Domain(host)) => {
            // Funnel's public HTTPS ports (#5082) don't establish a private Tailscale route.
            let public = url.scheme() == "https"
                && matches!(url.port_or_known_default(), Some(443 | 8443 | 10000));
            host.trim_end_matches('.').ends_with(".ts.net") && !public
        }
        Some(url::Host::Ipv4(ip)) => {
            let [a, b, _, _] = ip.octets();
            a == 100 && (64..128).contains(&b)
        }
        Some(url::Host::Ipv6(ip)) => {
            ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]
                || ip.to_ipv4_mapped().is_some_and(|ip| {
                    let [a, b, _, _] = ip.octets();
                    a == 100 && (64..128).contains(&b)
                })
        }
        None => false,
    }
}

#[derive(Default, Serialize, Deserialize)]
struct LocalOutage {
    wake: Option<String>,
}

fn read_local_outage(root: &Path) -> std::io::Result<LocalOutage> {
    match std::fs::read_to_string(
        root.join("state/events")
            .join(format!("{LOCAL_TAILSCALE}.json")),
    ) {
        Ok(text) => serde_json::from_str(&text).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LocalOutage::default()),
        Err(error) => Err(error),
    }
}

fn save_local_outage(root: &Path, outage: &LocalOutage) -> std::io::Result<()> {
    use std::io::Write;
    let dir = root.join("state/events");
    ouro_core::private_files::create_dir(&dir)?;
    let mut pending = tempfile::NamedTempFile::new_in(&dir)?;
    pending.write_all(&serde_json::to_vec(outage)?)?;
    pending.as_file().sync_all()?;
    pending
        .persist(dir.join(format!("{LOCAL_TAILSCALE}.json")))
        .map_err(|e| e.error)?;
    Ok(())
}

fn cancel_wake(daemon: &Daemon, id: &str) -> std::io::Result<()> {
    let arc = daemon.arc_store().map_err(std::io::Error::other)?;
    let task = arc.get_scheduled_task(id).map_err(std::io::Error::other)?;
    if task.is_some_and(|t| t.body.status == "active") {
        arc.cancel_scheduled_task(id)
            .map_err(std::io::Error::other)?;
    }
    Ok(())
}

fn local_outage(
    daemon: &Daemon,
    outage: &mut LocalOutage,
    state: &str,
    affected: &[&Peer],
    watched: &[Peer],
) -> std::io::Result<()> {
    let root = daemon.bundle().root();
    if outage.wake.is_none() {
        outage.wake = Some(format!(
            "task-local-tailscale-{}-{}",
            daemon.clock().now_ms(),
            random_hex(&OsRng, 16)
        ));
        // Keep the identity before scheduling: retrying after any later error is idempotent.
        save_local_outage(root, outage)?;
    }
    let names = |peers: Vec<&Peer>| {
        peers
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let hidden = names(affected.to_vec());
    let routes = names(watched.iter().filter(|p| tailnet_card(p)).collect());
    let prompt = format!(
        "This machine's local Tailscale reports `{state}`, not `Running`. \
         Failed A2A card checks through Tailscale are hidden by this local fault: {hidden}. \
         Watched Tailscale destinations: {routes}; further failures on those routes belong to \
         this same local outage. This does not establish whether any peer or its machine is up \
         or down. Check this machine's `tailscale status` and restore its local connection \
         before diagnosing peers. Don't restart peers or take over their work on this evidence. \
         The peer watch checks them again when local Tailscale runs."
    );
    if let Some(id) = &outage.wake {
        daemon
            .wake_agent_as(
                id.clone(),
                Trust::Family,
                "This machine's Tailscale hides peer checks".into(),
                daemon.redactor().redact(&prompt),
            )
            .map_err(std::io::Error::other)?;
    }
    Ok(())
}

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
    /// An announced peer failure still owes its recovery event after a local connection outage.
    #[serde(default)]
    pub recovery_due: bool,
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
    /// When it missed its first check since it last answered.
    #[serde(default)]
    pub missed_ms: Option<u64>,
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
    /// When all of those were last said.
    #[serde(default)]
    said_ms: Option<u64>,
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

/// Whether planned work on `peer`'s machine explains `misses` checks without an answer. A loaded
/// machine may not say at every check, so what it said last holds until it says otherwise.
fn shipping(
    seen: &mut Seen,
    peer: &Peer,
    misses: u32,
    commands: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if CHECK_EVERY * misses >= READ_EVERY {
        return false;
    }
    if let Some(commands) = commands(&peer.host) {
        let agent = seen.agent.as_deref().unwrap_or(&peer.name);
        let checks = planned(&commands, agent).as_secs() / CHECK_EVERY.as_secs();
        seen.planned = u32::try_from(checks).unwrap_or(u32::MAX);
    }
    misses < seen.planned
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

/// Whether one of these command lines is Ouro's `upgrade`, `update` or `rollback`, run directly or by `node`.
pub fn names_an_upgrade(commands: &str) -> bool {
    commands.lines().any(|line| {
        let mut words = line.split_whitespace().peekable();
        words.next_if(|w| w.rsplit('/').next() == Some("node"));
        words.next().is_some_and(|program| program.contains("ouro"))
            && matches!(words.next(), Some("upgrade" | "update" | "rollback"))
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
/// [`SAY_AGAIN`] has passed, those that don't need a person.
pub fn turned_red(seen: &mut Doctor, lines: &[Value], now_ms: u64) -> Vec<String> {
    let again = seen.said_ms.is_some_and(|at| say_again(at, now_ms));
    if again || seen.red.is_empty() || seen.said_ms.is_none() {
        seen.said_ms = Some(now_ms);
    }
    let mut fresh = Vec::new();
    let mut red = BTreeSet::new();
    let mut sent: BTreeMap<String, (usize, bool)> = BTreeMap::new();
    for line in lines.iter().filter(|l| l["ok"] == false) {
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
        let was = seen.red.contains(&key);
        let human = needs_person(text("actor"));
        if !was || (again && !human) {
            let fix = text("fix").map_or_else(String::new, |fix| {
                let actor = text("actor").map_or_else(String::new, |a| format!(" ({a})"));
                format!(" Fix{actor}: {fix}")
            });
            let still = if was { "still red, " } else { "" };
            let notice = format!("- {area}: {still}{says}.{fix}");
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
        red.insert(key);
    }
    // An area that couldn't be read in full may still hold what was red in it.
    for area in lines.iter().filter(|l| l["unread"] == true) {
        let area = format!("{}:", area["area"].as_str().unwrap_or_default());
        red.extend(seen.red.iter().filter(|k| k.starts_with(&area)).cloned());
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
            let mut url = url::Url::parse(raw.trim()).ok()?;
            let host = machine_name(&url.host()?.to_string())?;
            url.set_path("/.well-known/agent-card.json");
            url.set_query(None);
            url.set_fragment(None);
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
                card_url: url.to_string(),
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
        let told = seen.dark || seen.link_broken || seen.recovery_due;
        (seen.misses, seen.ran_at_miss, seen.ran) = (0, 0, 0);
        (seen.down, seen.flips, seen.planned) = (0, 0, 0);
        (seen.dark, seen.link_broken, seen.daemon_down) = (false, false, false);
        seen.sense_told = false;
        seen.recovery_due = false;
        seen.missed_ms = None;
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
        if shipping(seen, peer, seen.misses, commands) {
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
    let silent = seen.misses.saturating_sub(seen.ran_at_miss);
    // A daemon that keeps crashing is caught running now and then, so how often it was down counts
    // too, and a peer nothing was said of yet isn't left in doubt for long.
    let (gone, waited) = if seen.link_broken {
        (silent >= hold || seen.down >= DARK_AFTER, silent)
    } else {
        let unsettled = seen.misses >= 2 * DARK_AFTER;
        (silent >= DARK_AFTER || down || unsettled, seen.misses)
    };
    if runs == Some(true) || !gone || shipping(seen, peer, waited, commands) {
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
            "The tailnet watch last saw {host} online; that may be stale and doesn't prove the \
             machine is up now. If ssh answers, run `ouro-v2 status`. \
             If an upgrade or restart of the agent is running there, let it finish and check \
             again; restart the agent's daemon only if it isn't running, or runs and stays silent."
        ),
        Some(false) => format!(
            "The tailnet watch last saw {host} offline; that may be stale and doesn't prove the \
             machine is down. Check whether `tailscale ping {host}` or ssh reaches it now."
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
/// the peer is back, or turns out to have the other fault, before it starts, wakes it for each whose own `doctor`, by its machine and agent, has a line that turned red, and keeps
/// what it saw. Returns the lines written.
#[allow(clippy::too_many_arguments)]
pub fn check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
    kvm: &dyn Fn(&str) -> bool,
    doctor: ReadDoctor<'_>,
    local: LocalTailscale<'_>,
) -> std::io::Result<Vec<String>> {
    check_confirming(
        daemon,
        probe,
        probe,
        &|| false,
        runs,
        commands,
        kvm,
        doctor,
        local,
    )
}

/// [`check`], asking a peer that nothing came back from once more with `confirm` before the agent is told, and
/// telling nobody while this machine is `offline` ([`provider_offline`]).
#[allow(clippy::too_many_arguments)]
fn check_confirming(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    confirm: &dyn Fn(&Peer) -> Result<Value, String>,
    offline: &dyn Fn() -> bool,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
    kvm: &dyn Fn(&str) -> bool,
    doctor: ReadDoctor<'_>,
    local: LocalTailscale<'_>,
) -> std::io::Result<Vec<String>> {
    let lock = daemon.session_lock("sense:a2a-peer-watch");
    let _guard = lock
        .lock()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let root = daemon.bundle().root();
    let told: BTreeMap<String, u64> = remembered(root, TOLD);
    let now_ms = daemon.clock().now_ms();
    let mut known: BTreeMap<String, Seen> = remembered(root, A2A);
    let tailnet: BTreeMap<String, bool> = remembered(root, TAILNET);
    let before = known.clone();
    let mut lines = Vec::new();
    let watched = peers(root);
    let results: Vec<_> = watched
        .iter()
        .map(|peer| {
            let result = probe(peer);
            (result, daemon.clock().now_ms())
        })
        .collect();
    let mut answers = Vec::new();
    let (is_offline, mut held) = (OnceCell::new(), Vec::new());
    let affected: Vec<_> = watched
        .iter()
        .zip(&results)
        .filter(|(peer, (result, _))| {
            tailnet_card(peer)
                && result.is_err()
                && !result.as_ref().is_err_and(|why| why == SENSE_ALONE)
        })
        .map(|(peer, _)| peer)
        .collect();
    let (mut outage, local_usable) = match read_local_outage(root) {
        Ok(outage) => (outage, true),
        Err(error) => {
            daemon.telemetry_sink().emit(
                TelemetryEvent::new("senses", "a2a_local_tailscale_unknown", Level::Warn, now_ms)
                    .attr(
                        "error",
                        daemon
                            .redactor()
                            .redact(&format!("local outage record: {error}")),
                    ),
            );
            (LocalOutage::default(), false)
        }
    };
    let local_state = if local_usable && (!affected.is_empty() || outage.wake.is_some()) {
        match local() {
            Ok(report) => {
                let state = tailscale_backend(&report).map(str::to_string);
                if state.is_none() {
                    daemon.telemetry_sink().emit(
                        TelemetryEvent::new(
                            "senses",
                            "a2a_local_tailscale_unknown",
                            Level::Warn,
                            now_ms,
                        )
                        .attr("error", "local status has no recognized BackendState"),
                    );
                }
                state
            }
            Err(error) => {
                daemon.telemetry_sink().emit(
                    TelemetryEvent::new(
                        "senses",
                        "a2a_local_tailscale_unknown",
                        Level::Warn,
                        now_ms,
                    )
                    .attr("error", daemon.redactor().redact(&error)),
                );
                None
            }
        }
    } else {
        None
    };
    if local_state.as_deref() == Some("Running") && outage.wake.is_some() {
        if let Some(id) = &outage.wake {
            cancel_wake(daemon, id)?;
        }
        outage.wake = None;
        save_local_outage(root, &outage)?;
    } else if let Some(state) = local_state.as_deref().filter(|s| *s != "Running")
        && !affected.is_empty()
    {
        local_outage(daemon, &mut outage, state, &affected, &watched)?;
    }
    for (peer, (mut result, mut answer_at)) in watched.into_iter().zip(results) {
        let seen = known.entry(peer.name.clone()).or_default();
        if local_state.as_deref().is_some_and(|s| s != "Running")
            && tailnet_card(&peer)
            && result.is_err()
            && !result.as_ref().is_err_and(|why| why == SENSE_ALONE)
        {
            if let Some(id) = seen.wake.take() {
                cancel_wake(daemon, &id)?;
            }
            *seen = Seen {
                machine: seen.machine.clone(),
                agent: seen.agent.clone(),
                doctor: seen.doctor.clone(),
                recovery_due: seen.recovery_due || seen.dark || seen.link_broken,
                ..Seen::default()
            };
            continue;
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
        if result.is_err() {
            seen.missed_ms.get_or_insert(answer_at);
        }
        let since = seen.missed_ms.unwrap_or(answer_at);
        let ssh = OnceCell::new();
        // Its card answered another machine since it went quiet here: it is up, and the way to it
        // from here is what's broken.
        let up = |sense_alone: bool| {
            ssh.get_or_init(daemon_runs).or_else(|| {
                let copies = daemon.copies().filter(|_| !sense_alone)?;
                (copies.peer_answered_elsewhere(&peer.did, since)).then_some(true)
            })
        };
        let previous = seen.clone();
        let sense_alone = seen.sense_alone;
        let mut line = observe(seen, &peer, result.is_ok(), &|| up(sense_alone), &on);
        if line.is_some()
            && !seen.daemon_down
            && let Err(why) = &result
        {
            // The model a wake would run on is out of reach too, so it could do nothing about it.
            if ssh.get() == Some(&None) && no_connection(why) && *is_offline.get_or_init(offline) {
                *seen = previous;
                held.push(peer.name);
                continue;
            }
            // Another machine got through to it before this one lost it. What it finds next tells
            // a broken link from a dark peer, and is a check away.
            if seen.dark
                && !sense_alone
                && ssh.get() == Some(&None)
                && daemon
                    .copies()
                    .is_some_and(|copies| copies.peer_answer_due(&peer.did))
            {
                *seen = previous;
                continue;
            }
            // The network may have come back since, as well as this machine have been slow.
            if no_connection(why) {
                result = confirm(&peer);
                answer_at = daemon.clock().now_ms();
                let sense_alone = result.as_ref().is_err_and(|why| why == SENSE_ALONE);
                if result.is_ok() || sense_alone {
                    *seen = previous;
                    seen.sense_alone = sense_alone;
                    line = observe(seen, &peer, result.is_ok(), &|| up(sense_alone), &on);
                }
            }
        }
        if let Ok(card) = &result {
            answers.push(PeerAnswer {
                did: peer.did.clone(),
                at_ms: answer_at,
            });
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
                    seen.doctor.read_ms = Some(now_ms);
                    let fresh = turned_red(&mut seen.doctor, &lines, now_ms);
                    if !fresh.is_empty() {
                        let title = format!("{} on {host} has a red doctor line", peer.name);
                        let prompt = red_prompt(&peer.name, &host, agent, &fresh);
                        daemon
                            .wake_agent(title, daemon.redactor().redact(&prompt))
                            .map_err(std::io::Error::other)?;
                    }
                }
            }
        }
        let Some(line) = line else {
            continue;
        };
        if let Some(id) = seen.wake.take() {
            cancel_wake(daemon, &id)?;
        }
        if let Err(why) = &result {
            let how = recovery(&peer, seen.fault(), tailnet.get(&peer.host).copied(), kvm);
            seen.wake = Some(wake(daemon, &peer, seen, why, &how)?);
        }
        lines.push(line);
    }
    if !held.is_empty() {
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("senses", "a2a_peers_held_offline", Level::Warn, now_ms)
                .attr("peers", held.join(", ")),
        );
    }
    append(root, &lines)?;
    if let Some(copies) = daemon.copies() {
        copies.set_peer_answers(answers);
    }
    if known != before {
        remember(root, A2A, &known)?;
    }
    Ok(lines)
}

/// What the agent is told when lines of a peer's doctor turned red.
fn red_prompt(name: &str, host: &str, agent: &str, fresh: &[String]) -> String {
    format!(
        "{name}'s own doctor on {host} has {} line(s) that turned red:\n{}\n{name} may not have \
         noticed. Ask it whether it is on this, and help where you can. Reminders after {} \
         hours skip fixes that need a person. Now: \
         `ssh {host} '~/.local/bin/ouro-v2 doctor --bundle ~/AgentBundles/{agent}.ouro'`.",
        fresh.len(),
        fresh.join("\n"),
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
    probe_card_with_timeout(peer, PROBE_TIMEOUT)
}

fn probe_card_with_timeout(peer: &Peer, timeout: Duration) -> Result<Value, String> {
    let answer = ureq::get(&peer.card_url).timeout(timeout).call();
    let text = answer.map_err(|e| e.to_string())?.into_string();
    let card: Value = serde_json::from_str(&text.map_err(|e| e.to_string())?)
        .map_err(|e| format!("its agent card is not JSON: {e}"))?;
    match card["did"].as_str() {
        Some(did) if did != peer.did => Err(format!("another agent answers there ({did})")),
        _ if card["metadata"]["ouro"]["daemonAnswers"] == false => Err(SENSE_ALONE.into()),
        _ => Ok(card),
    }
}

fn timed_out(why: &str) -> bool {
    let why = why.to_ascii_lowercase();
    why.contains("timeout") || why.contains("timed out")
}

/// Whether nothing at all came back from the other side, which this machine's own network can be
/// the cause of.
fn no_connection(why: &str) -> bool {
    let lower = why.to_ascii_lowercase();
    timed_out(why)
        || [
            "dns failed",
            "unreachable",
            "network is down",
            "no route to host",
            "host is down",
            "can't assign requested address",
        ]
        .iter()
        .any(|said| lower.contains(said))
}

/// The hosts of the model providers that a wake can run on: its lane's, and those it falls back
/// to. Empty when one of them isn't known here, since a wake may still reach that one.
fn provider_hosts(daemon: &Daemon) -> Vec<(&'static str, u16)> {
    let lane = crate::heart::scheduler::scheduler_lane(daemon);
    let agent = &daemon.bundle().agent;
    let fallbacks = crate::providers::parse_lane_fallbacks(agent, lane);
    let first = agent.lane(lane).provider.as_deref();
    let all = first
        .into_iter()
        .chain(fallbacks.iter().map(|to| to.provider.as_str()));
    let host = |provider: &str| {
        let host = match provider {
            "anthropic" => "api.anthropic.com",
            "openai" | "openai-compat" | "openai-codex" => "api.openai.com",
            "minimax" => "api.minimax.io",
            "github-copilot" | "copilot" => "api.githubcopilot.com",
            _ => return None,
        };
        Some((host, 443))
    };
    all.map(host).collect::<Option<_>>().unwrap_or_default()
}

/// Whether `host` takes a connection within `limit`, shared between its addresses.
fn connects(host: &str, port: u16, limit: Duration) -> bool {
    let addresses: Vec<_> = match (host, port).to_socket_addrs() {
        Ok(found) => found.collect(),
        Err(_) => return false,
    };
    let share = limit / u32::try_from(addresses.len().max(1)).unwrap_or(u32::MAX);
    addresses
        .iter()
        .any(|at| TcpStream::connect_timeout(at, share).is_ok())
}

/// Whether this machine can connect to none of `hosts`, each of which it could before. One it
/// never reached, as behind a proxy, says nothing about its network.
fn provider_offline(daemon: &Daemon, hosts: &[(&str, u16)], limit: Duration) -> bool {
    let reached: BTreeSet<String> = remembered(daemon.bundle().root(), REACHED);
    !hosts.is_empty()
        && hosts.iter().all(|(host, _)| reached.contains(*host))
        && !hosts
            .iter()
            .any(|(host, port)| connects(host, *port, limit))
}

/// Notes which of `hosts` this machine connects to, so that failing to later means something.
fn learn_reached(daemon: &Daemon, hosts: &[(&str, u16)], limit: Duration) {
    let root = daemon.bundle().root();
    let mut reached: BTreeSet<String> = remembered(root, REACHED);
    let known = reached.len();
    for (host, port) in hosts {
        if !reached.contains(*host) && connects(host, *port, limit) {
            reached.insert((*host).to_string());
        }
    }
    if reached.len() > known
        && let Err(error) = remember(root, REACHED, &reached)
    {
        let now_ms = daemon.clock().now_ms();
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("senses", "a2a_peer_watch_failed", Level::Warn, now_ms)
                .attr("error", error.to_string()),
        );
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
                let hosts = provider_hosts(&daemon);
                learn_reached(&daemon, &hosts, PROBE_TIMEOUT);
                if let Err(error) = check_confirming(
                    &daemon,
                    &probe_card,
                    &|peer| probe_card_with_timeout(peer, CONFIRM_TIMEOUT),
                    &|| provider_offline(&daemon, &hosts, CONFIRM_TIMEOUT),
                    &daemon_there,
                    &commands_on,
                    &kvm_here,
                    &read_doctor,
                    &local_tailscale,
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

    fn watcher(root: &Path) -> Daemon {
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name":"watcher",
                "outward":{"provider":"synthetic","model":"synthetic"},
                "inner":{"provider":"synthetic","model":"synthetic"},
                "senses":{"a2a":{"enabled":true}}
            })
            .to_string(),
        )
        .unwrap();
        let peers = root.join("state/senses/a2a");
        std::fs::create_dir_all(&peers).unwrap();
        std::fs::write(
            peers.join("peers.json"),
            json!([{"name":"Fern","did":"did:key:fern","url":"http://fern.example.invalid:9"}])
                .to_string(),
        )
        .unwrap();
        Daemon::open(root).unwrap()
    }

    /// One check of a peer whose card gives `answer`.
    fn look(
        daemon: &Daemon,
        answer: Result<Value, String>,
        confirm: &dyn Fn(&Peer) -> Result<Value, String>,
        offline: &dyn Fn() -> bool,
        runs: Option<bool>,
    ) -> Vec<String> {
        check_confirming(
            daemon,
            &|_| answer.clone(),
            confirm,
            offline,
            &|_, _| runs,
            &|_| Some(String::new()),
            &|_| false,
            &|_, _| Err("unavailable".into()),
            &|| Err("unavailable".into()),
        )
        .unwrap()
    }

    fn fern() -> Result<Value, String> {
        Ok(json!({"name":"fern","metadata":{"ouro":{"machine":"fern"}}}))
    }

    #[test]
    fn a_timeout_is_tried_once_more_before_the_agent_is_told_unless_the_daemon_is_down() {
        for (error, runs, confirmed, expected_confirmations) in [
            ("Connect error: connection timed out", None, true, 1),
            ("Connect error: connection timed out", None, false, 1),
            ("timed out reading response", None, true, 1),
            ("timed out reading response", Some(true), true, 1),
            ("timed out reading response", Some(true), false, 1),
            ("timed out reading response", Some(false), true, 0),
            ("Dns Failed: resolve dns name", None, true, 1),
            (
                "Connect error: Network is down (os error 50)",
                None,
                true,
                1,
            ),
            ("connection refused", None, true, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = watcher(dir.path());
            let confirmations = std::cell::Cell::new(0);
            let confirm = |_: &Peer| {
                confirmations.set(confirmations.get() + 1);
                if confirmed {
                    Ok(json!({}))
                } else {
                    Err("still unavailable".into())
                }
            };
            look(&daemon, fern(), &confirm, &|| false, runs);
            for _ in 0..DARK_AFTER {
                look(&daemon, Err(error.into()), &confirm, &|| false, runs);
            }
            assert_eq!(
                confirmations.get(),
                expected_confirmations,
                "{error} {runs:?}"
            );
            let wakes = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
            assert_eq!(
                wakes.len(),
                usize::from(!confirmed || expected_confirmations == 0)
            );
        }
    }

    #[test]
    fn a_machine_that_is_offline_wakes_nobody_about_a_peer_until_it_can_connect_again() {
        let timeout = "Connect error: connection timed out";
        for (error, runs, held) in [
            (timeout, None, true),
            ("Dns Failed: resolve dns name", None, true),
            (
                "Connect error: Network is unreachable (os error 51)",
                None,
                true,
            ),
            // Something came back, so this machine's network works.
            (timeout, Some(true), false),
            (timeout, Some(false), false),
            (
                "Connect error: Connection refused (os error 61)",
                None,
                false,
            ),
            (
                "http://fern.example.invalid:9: status code 502",
                None,
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let daemon = watcher(dir.path());
            let still = |_: &Peer| Err(timeout.to_string());
            look(&daemon, fern(), &still, &|| true, runs);
            let miss = |offline: bool| look(&daemon, Err(error.into()), &still, &|| offline, runs);
            let lines: Vec<_> = (0..4 * DARK_AFTER).flat_map(|_| miss(true)).collect();
            assert_eq!(lines.len(), usize::from(!held), "{error} {runs:?}");
            // A peer that really is down is told of at the first check once the network is back.
            assert_eq!(miss(false).len(), usize::from(held), "{error} {runs:?}");
            let wakes = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
            assert_eq!(wakes.len(), 1, "{error} {runs:?}");
        }
    }

    #[test]
    fn a_retry_that_only_the_sense_answers_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = watcher(dir.path());
        let alone = |_: &Peer| Err(SENSE_ALONE.to_string());
        look(&daemon, fern(), &alone, &|| false, None);
        for _ in 0..DARK_AFTER {
            let timeout = Err("connection timed out".into());
            look(&daemon, timeout, &alone, &|| false, None);
        }
        let known: BTreeMap<String, Seen> = remembered(dir.path(), A2A);
        assert_eq!(known["Fern"].fault(), Fault::Sense);
        let wakes = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0].prompt.contains(SENSE_ALONE), "{}", wakes[0].prompt);
    }

    #[test]
    fn a_machine_is_offline_when_no_provider_it_reached_before_connects() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = watcher(dir.path());
        let listen = || std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = |l: &std::net::TcpListener| l.local_addr().unwrap().port();
        let (first, second) = (listen(), listen());
        let hosts = [("127.0.0.1", port(&first)), ("localhost", port(&second))];
        let offline = |hosts: &[(&str, u16)]| provider_offline(&daemon, hosts, PROBE_TIMEOUT);
        learn_reached(&daemon, &hosts[..1], PROBE_TIMEOUT);
        assert!(!offline(&hosts[..1]) && !offline(&[]));
        drop(first);
        assert!(offline(&hosts[..1]));
        // The other one was never reached.
        assert!(!offline(&hosts));
        learn_reached(&daemon, &hosts, PROBE_TIMEOUT);
        assert!(!offline(&hosts));
        drop(second);
        assert!(offline(&hosts));
    }

    #[test]
    fn a_wake_can_run_on_its_lane_s_provider_or_one_it_falls_back_to() {
        for (fallback, hosts) in [
            (json!([]), vec!["api.anthropic.com"]),
            (
                json!([{"provider":"minimax", "model":"m"}]),
                vec!["api.anthropic.com", "api.minimax.io"],
            ),
            (json!([{"provider":"synthetic", "model":"m"}]), vec![]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            drop(watcher(dir.path()));
            let lane = json!({"provider":"anthropic", "model":"m"});
            let agent = json!({
                "name":"watcher", "outward":lane, "inner":lane,
                "providerFallback":{"enabled":true, "inner":fallback}
            });
            std::fs::write(dir.path().join("agent.json"), agent.to_string()).unwrap();
            let found = provider_hosts(&Daemon::open(dir.path()).unwrap());
            let found: Vec<_> = found.into_iter().map(|(host, _)| host).collect();
            assert_eq!(found, hosts);
        }
    }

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
        let prompt = red_prompt("Peer", "box", "peer", &first);
        assert!(prompt.contains("need a person"), "{prompt}");

        let mut saved = serde_json::to_value(&seen)?;
        let mut seen: Doctor = serde_json::from_value(saved.clone())?;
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
    fn a_peers_sign_in_that_ends_is_left_to_that_peer_until_it_has_ended() {
        let mut line = json!({"area": "copilot", "ok": false, "actor": "agent-runnable",
            "says": "the token ends", "problem": format!("{SIGN_IN_ENDS}github-copilot"),
            "ends_ms": 9});
        let mut seen = Doctor::default();
        assert!(turned_red(&mut seen, std::slice::from_ref(&line), 0).is_empty());
        line["ends_ms"] = Value::Null;
        assert_eq!(turned_red(&mut seen, &[line], 1).len(), 1);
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
