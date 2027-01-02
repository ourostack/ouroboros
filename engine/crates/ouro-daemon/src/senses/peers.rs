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
//! A peer whose card says that its `ouro-v2` program is gone ([`Fault::Program`]) can't be restarted
//! or asked anything there. The agent is told that instead, also when it is found after the peer
//! went dark (`a2a <peer> program-gone <machine>`), and that putting back what security software
//! removed is for the machine's owner to decide. Once the file is back and the peer still isn't, it is
//! told that too (`a2a <peer> program-back <machine>`).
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
//! it is in hand ([`doctor_owners`]). When that time passes, the next read says it again. A line
//! that clears and is red again for the same problem is the same news until it has stayed green for
//! [`STAYS_GREEN`], except for messages, deliveries and sends, which are news each time. Copies
//! share the time each warning was given only after its turn finishes. A daemon that has just started
//! is red for a few minutes for things that only need time, such as a sense that is still
//! connecting. Its doctor marks those lines `settles`, and they wake nobody until the daemon has been
//! up for [`SETTLES`], when it is read again. All its other red lines are told at once. A machine this one can't ssh
//! into is only not read, which doctor's `peers` line says.
//!
//! A card also says whether the peer's model is billed by use, which a turn in a chat with it is
//! shown ([`billing_line`]). So does each message from a peer, for one with no card to ask.
//!
//! The agent's own doctor on this machine is run too, peers or none ([`watch_own`]).
//!
//! The peer watch is on whenever the bundle has an A2A peers file; there is nothing to set.

use crate::Daemon;
use crate::heart::copies::PeerAnswer;
use crate::nerves::plugin_health;
use crate::senses::doctor_owners::{self, Owner, Red};
use crate::senses::events::{TAILNET, append, remember, remembered};
use ouro_arc::{PeerDoctorWake, PeerWarning};
use ouro_core::exec::Trust;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{OsRng, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

mod settling;
mod warnings;
pub use settling::{Uptime, Waits, settling_note, told_but_settling};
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
/// Each peer's [`Billing`] by its DID: two peers can have one name, and neither may look free
/// because of the other.
const BILLING: &str = "a2a-billing";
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
/// How long a peer's line must stay green before its problem counts as over. The agent fixing
/// ourostack/ouroboros#4566 chose 3 hours on 2026-12-29, a guess from one line that came back
/// between 25 minutes and 2 hours after it cleared. One seen on 2027-01-01 was back within 1.5.
pub const STAYS_GREEN: Duration = Duration::from_secs(3 * 60 * 60);
/// How long after its daemon started an agent's `settles` lines are left alone, and the longest they
/// are for a daemon that keeps restarting. The agent fixing ourostack/ouroboros#5888 chose 10
/// minutes on 2027-01-01: in the three restarts timed there the last such line was green after 4.5,
/// 6.5 and 3.5 minutes, and a busier machine takes longer. Three cases, so the room above is a guess.
pub const SETTLES: Duration = Duration::from_secs(10 * 60);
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
/// How its error starts when that sense also says that the daemon's program is gone.
const PROGRAM_GONE: &str = "its a2a sense answers there, its daemon does not, and the `ouro-v2` program is gone from that machine";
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
    #[serde(default)]
    recovered: bool,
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

fn save_watch(root: &Path, name: &str, seen: &impl Serialize) -> std::io::Result<()> {
    use std::io::Write;
    let dir = root.join("state/events");
    ouro_core::private_files::create_dir(&dir)?;
    let mut pending = tempfile::NamedTempFile::new_in(&dir)?;
    pending.write_all(&serde_json::to_vec(seen)?)?;
    pending.as_file().sync_all()?;
    pending
        .persist(dir.join(format!("{name}.json")))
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

fn retire_local_outage(daemon: &Daemon, outage: &mut LocalOutage) -> std::io::Result<()> {
    outage.recovered = true;
    save_watch(daemon.bundle().root(), LOCAL_TAILSCALE, outage)?;
    if let Some(id) = &outage.wake {
        cancel_wake(daemon, id)?;
    }
    outage.wake = None;
    outage.recovered = false;
    save_watch(daemon.bundle().root(), LOCAL_TAILSCALE, outage)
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
        save_watch(root, LOCAL_TAILSCALE, outage)?;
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
                "",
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

/// How a peer's own model is paid for, as its last good card said or, without one, its last message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Billing {
    /// It doesn't say, or nothing it says was read.
    #[default]
    Unknown,
    ByUse,
    Plan,
}

impl Billing {
    fn on(card: &Value) -> Self {
        Self::said(card["metadata"]["ouro"]["modelBilling"].as_str())
    }

    fn said(word: Option<&str>) -> Self {
        match word {
            Some("by-use") => Self::ByUse,
            Some("plan") => Self::Plan,
            _ => Self::Unknown,
        }
    }

    /// What a turn in a chat with that peer is told before it writes. An unknown one is never
    /// passed over in silence, which would read as free.
    fn line(self) -> Option<&'static str> {
        match self {
            Self::ByUse => Some(
                "this agent's model is billed by use: each message you send here starts a turn \
                 there that somebody pays for",
            ),
            Self::Unknown => Some(
                "it isn't known whether this agent's model is billed by use, so don't take its \
                 turns as free",
            ),
            Self::Plan => None,
        }
    }
}

/// What the chat `session` shows of its peer's billing, if it is a chat with another agent.
pub(crate) fn billing_line(daemon: &Daemon, session: &str) -> Option<&'static str> {
    let did = session.strip_prefix("a2a:")?.split('#').next()?;
    let cards: BTreeMap<String, Billing> = remembered(daemon.bundle().root(), BILLING);
    // The watch reads a card every minute, so that is the newer word. A peer that only a relay
    // reaches has none, and says it in each message.
    let billing = cards.get(did).copied().unwrap_or_else(|| {
        let said = || {
            let arc = daemon.arc_store().ok()?;
            // One that changed its key may not have written with the new one yet.
            let past = ouro_sense_sdk::past_dids(&daemon.bundle().root().join("friends"), did);
            let mut dids = std::iter::once(did).chain(past.iter().map(String::as_str));
            dids.find_map(|did| arc.peer_billing(did).ok()?)
        };
        Billing::said(said().as_deref())
    });
    billing.line()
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
    /// Its a2a sense said at the last check that the daemon's program is gone from its machine.
    #[serde(default)]
    pub program_gone: bool,
    /// It is dark, and the agent was told that.
    #[serde(default)]
    pub program_told: bool,
    /// Checks that found the program there again since.
    #[serde(default)]
    pub program_back: u32,
    /// How many checks it may miss for the planned work last seen on its machine.
    #[serde(default)]
    pub planned: u32,
    /// The missed check at which that work was last seen running.
    #[serde(default)]
    pub worked: u32,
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
            s if s.program_gone && !s.link_broken => Fault::Program,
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
    /// Its a2a sense says that the daemon's program is gone, so nothing there can start it.
    Program,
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
    /// The red lines the agent was woken for ([`problem`]); the last gap survives its display.
    red: BTreeSet<String>,
    /// Those that cleared less than [`STAYS_GREEN`] ago, and since when they have been green. Time
    /// in which the area or the whole doctor couldn't be read doesn't count, so it starts again.
    #[serde(default)]
    green: BTreeMap<String, u64>,
    /// Older watches kept one reminder time for the whole peer.
    #[serde(default)]
    said_ms: Option<u64>,
    #[serde(default)]
    legacy_gap_said_ms: Option<u64>,
    #[serde(default)]
    notices: BTreeMap<String, Notice>,
    /// Last complete read of each part missing from the latest report ([`unread_scope`]).
    #[serde(default)]
    unread: BTreeMap<String, Option<u64>>,
    /// Those of `red` that are in hand here, and when each was last found so, so one that no
    /// longer is gets said.
    #[serde(default)]
    in_hand: BTreeMap<String, u64>,
    /// When lines were first left to settle, until a read finds that the daemon has since been up for
    /// [`SETTLES`]. It outlasts a restart of that daemon, so one that keeps restarting gets no new
    /// wait each time.
    #[serde(default)]
    settling_since: Option<u64>,
    /// The daemon's [`Uptime::settled_run`] when that wait began.
    #[serde(default)]
    settled_run: Option<u64>,
    /// When to read it again for them, sooner than [`READ_EVERY`].
    #[serde(default)]
    again_ms: Option<u64>,
}

impl Doctor {
    /// What of `read` can be told at `now_ms`, and the areas of the red lines left to settle. Such a
    /// line stands there as `settling`, with its key, so that what was told of it before and whether
    /// it is in hand stay as they were. The rest of its area is read as ever, or unread if it says so.
    fn leave_to_settle(&mut self, read: DoctorRead, now_ms: u64) -> (Vec<Value>, Vec<String>) {
        self.again_ms = None;
        let left = settling::left(
            &mut self.settling_since,
            &mut self.settled_run,
            self.read_ms,
            read.up,
            now_ms,
        );
        let mut settling = Vec::new();
        let mut lines = read.lines;
        if left == 0 {
            return (lines, settling);
        }
        for line in &mut lines {
            let area = line["area"].as_str().unwrap_or_default().to_string();
            let says = line["says"].as_str().unwrap_or_default();
            let key = problem(&area, line["problem"].as_str(), says);
            if line["ok"] == false && line["settles"] == true && !each_is_new(&key) {
                *line = serde_json::json!({"area": area, "ok": true, "settling": key,
                    "unread": line["unread"]});
                if !settling.contains(&area) {
                    settling.push(area);
                }
            }
        }
        if !settling.is_empty() {
            self.settling_since.get_or_insert(now_ms);
            self.again_ms = Some(now_ms + left);
        }
        (lines, settling)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Notice {
    id: String,
    /// Another copy's note is evidence only while this copy can read it.
    local_ms: Option<u64>,
    /// While this task is pending, do not queue it a second time.
    #[serde(default)]
    pending: Option<String>,
    /// A notice from before this belongs to a different streak.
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

/// The source of a once-only gap in the shared doctor notice state.
pub fn gap_source(key: &str) -> Option<&str> {
    let (source, problem) = key.rsplit_once(" events: ")?;
    crate::senses::events::is_gap("events", Some(problem)).then_some(source)
}

pub fn gap_since(problem: &str) -> Option<u64> {
    problem
        .strip_prefix("missed relayed events at ")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GapDelivery {
    Missing,
    Pending,
    Delivered,
}

/// Keeps accepted turns accountable until they complete, without posting another while one runs.
pub fn gap_delivery(root: &Path, receipt: &Value) -> std::io::Result<GapDelivery> {
    if receipt["pending"] != true {
        return Ok(GapDelivery::Delivered);
    }
    let db = ouro_arc::bundle_db_path(root);
    if !db.exists() {
        return Ok(GapDelivery::Missing);
    }
    let sql = if let Some(wake) = receipt["wake"].as_str() {
        format!(
            "SELECT 1 FROM scheduled_tasks WHERE id = '{}'",
            wake.replace('\'', "''")
        )
    } else if let Some(inbound) = receipt["inbound_key"].as_str() {
        format!(
            "SELECT t.status, t.last_error, {} AS stepped \
             FROM turn_attempts t JOIN inbound_journal j ON j.idempotency_key = t.inbound_key \
             WHERE t.inbound_key = '{}'",
            ouro_arc::HAS_STEPPED,
            inbound.replace('\'', "''")
        )
    } else {
        return Ok(GapDelivery::Missing);
    };
    let found = ouro_arc::query_readonly_sql(&db, &sql, Default::default())
        .map_err(std::io::Error::other)?;
    let Some(row) = found.rows.first() else {
        return Ok(GapDelivery::Missing);
    };
    if receipt["wake"].is_string() {
        return Ok(GapDelivery::Delivered);
    }
    if row["stepped"] == 1 {
        return Ok(GapDelivery::Delivered);
    }
    match row["status"].as_str() {
        Some("completed") if row["last_error"].is_null() => Ok(GapDelivery::Delivered),
        Some("pending" | "running") if row["last_error"].is_null() => Ok(GapDelivery::Pending),
        Some("pending" | "running" | "completed" | "abandoned") => Ok(GapDelivery::Missing),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unknown doctor delivery status",
        )),
    }
}

/// Replaces receipt state without exposing a partial JSON file. Peer-only writes preserve
/// its age: only the agent's own doctor may postpone `watch_own`.
pub fn write_doctor_said(
    root: &Path,
    bytes: &[u8],
    modified: Option<std::time::SystemTime>,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(root.join("state"))?;
    file.write_all(bytes)?;
    if let Some(at) = modified {
        file.as_file().set_modified(at)?;
    }
    let (_file, path) = file.keep().map_err(|error| error.error)?;
    let mut path = tempfile::TempPath::try_from_path(path)?;
    // Rust's rename supports open Windows readers; tempfile's MoveFileExW does not.
    std::fs::rename(&path, doctor_said(root))?;
    path.disable_cleanup(true);
    Ok(())
}

/// Serializes the peer watch and CLI's writes to the same notice state.
pub struct DoctorTelling(std::fs::File);

impl Drop for DoctorTelling {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn lock_doctor_said(root: &Path) -> std::io::Result<DoctorTelling> {
    let path = doctor_said(root).with_extension("lock");
    ouro_core::private_files::create_dir(&root.join("state"))?;
    let file = ouro_core::private_files::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => std::io::Error::from(std::io::ErrorKind::WouldBlock),
        std::fs::TryLockError::Error(error) => error,
    })?;
    Ok(DoctorTelling(file))
}

fn forget_legacy_gap(root: &Path, agent: &str, now_ms: u64) -> std::io::Result<()> {
    let path = doctor_said(root);
    let before = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut told: BTreeMap<String, Value> = serde_json::from_slice(&before)?;
    let legacy = format!("{agent} events: {}", crate::senses::events::MISSED_EVENTS);
    let Some(receipt) = told.get(&legacy) else {
        return Ok(());
    };
    if receipt["at_ms"].as_u64().is_some_and(|at| at > now_ms) {
        return Ok(());
    }
    let _telling = lock_doctor_said(root)?;
    if std::fs::read(&path)? != before {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "doctor notice state changed; the next check retries",
        ));
    }
    let modified = std::fs::metadata(&path)?.modified()?;
    told.remove(&legacy);
    write_doctor_said(root, &serde_json::to_vec_pretty(&told)?, Some(modified))
}

/// Delivers new peer lines, sharing gap receipts with `doctor --tell` for this recipient.
/// A failed delivery leaves both stores as they were, so the next check retries.
pub fn tell_red(
    root: &Path,
    agent: &str,
    seen: &mut Doctor,
    lines: &[Value],
    now_ms: u64,
    send: &(impl Fn(&[String], Option<&str>) -> Result<(), String> + ?Sized),
) -> std::io::Result<()> {
    tell_notices(
        root,
        seen,
        lines,
        now_ms,
        &Value::Null,
        (agent, &BTreeMap::new()),
        &|fresh, wake| {
            let text: Vec<_> = fresh.iter().map(|line| line.text.clone()).collect();
            send(&text, wake)
        },
    )
}

fn tell_notices(
    root: &Path,
    seen: &mut Doctor,
    lines: &[Value],
    now_ms: u64,
    owners: &Value,
    (agent, heard): (&str, &BTreeMap<String, u64>),
    send: &(impl Fn(&[PeerWarning], Option<&str>) -> Result<(), String> + ?Sized),
) -> std::io::Result<()> {
    let gaps: Vec<&Value> = lines
        .iter()
        .filter(|line| {
            line["ok"] == false
                && crate::senses::events::is_gap("events", line["problem"].as_str())
                && line["area"] == "events"
        })
        .collect();
    let without_gap = |seen: &mut Doctor| {
        let other: Vec<Value> = lines
            .iter()
            .filter(|line| !gaps.contains(line))
            .cloned()
            .collect();
        let mut next = seen.clone();
        let fresh = red_notices(&mut next, &other, owners, now_ms, agent, heard);
        if !fresh.is_empty() {
            send(&fresh, None).map_err(std::io::Error::other)?;
        }
        *seen = next;
        Ok::<(), std::io::Error>(())
    };
    if gaps.is_empty()
        && lines
            .iter()
            .any(|line| line["area"] == "events" && line["ok"] == true && line["unread"] != true)
        && let Err(error) = forget_legacy_gap(root, agent, now_ms)
    {
        if error.kind() != std::io::ErrorKind::WouldBlock {
            without_gap(seen)?;
        }
        return Err(error);
    }
    if gaps.is_empty() {
        return without_gap(seen);
    }
    let path = doctor_said(root);
    let state = || {
        let telling = lock_doctor_said(root)?;
        let before = match std::fs::read(&path) {
            Ok(bytes) => Some((bytes, std::fs::metadata(&path)?.modified()?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let told: BTreeMap<String, Value> = before
            .as_ref()
            .map(|(bytes, _)| serde_json::from_slice(bytes))
            .transpose()?
            .unwrap_or_default();
        Ok::<_, std::io::Error>((telling, before, told))
    };
    let (_telling, before, mut told) = match state() {
        Ok(state) => state,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Err(error),
        Err(error) => {
            without_gap(seen)?;
            return Err(error);
        }
    };
    let modified = Some(before.as_ref().map_or(std::time::UNIX_EPOCH, |(_, at)| *at));
    let mut next = seen.clone();
    let mut migrated = false;
    let mut receipts = BTreeMap::new();
    let mut new_keys = Vec::new();
    for gap in &gaps {
        let key = problem("events", gap["problem"].as_str(), "");
        let shared = format!("{agent} {key}");
        let legacy = format!("events: {}", crate::senses::events::MISSED_EVENTS);
        let legacy_shared = format!("{agent} {legacy}");
        let since = gap["problem"].as_str().and_then(gap_since);
        if shared != legacy_shared
            && !told.contains_key(&shared)
            && told.get(&legacy_shared).is_some_and(|receipt| {
                since.is_some_and(|since| receipt["at_ms"].as_u64().is_some_and(|at| at >= since))
            })
            && let Some(receipt) = told.remove(&legacy_shared)
        {
            told.insert(shared.clone(), receipt);
            migrated = true;
            next.red.remove(&legacy);
            next.legacy_gap_said_ms = None;
        }
        let legacy_was_told = next.red.contains(&legacy)
            && since.is_some_and(|since| {
                next.legacy_gap_said_ms
                    .or_else(|| next.notices.get(&legacy).and_then(|notice| notice.local_ms))
                    .or(next.said_ms)
                    .is_some_and(|at| at >= since)
            });
        if legacy_was_told {
            next.red.remove(&legacy);
            next.legacy_gap_said_ms = None;
        }
        let delivered = match told
            .get(&shared)
            .map(|receipt| gap_delivery(root, receipt))
            .transpose()
        {
            Ok(delivered) => delivered.is_some_and(|state| state != GapDelivery::Missing),
            Err(error) => {
                without_gap(seen)?;
                return Err(error);
            }
        };
        if !delivered
            && told.get(&shared).is_some_and(|receipt| {
                receipt["pending"] == true
                    && receipt["inbound_key"].is_string()
                    && receipt["message"].is_string()
            })
        {
            next.red.insert(key);
            continue;
        }
        let already = delivered || (!told.contains_key(&shared) && legacy_was_told);
        if already {
            next.red.insert(key.clone());
        }
        let needs_wake = !next.red.contains(&key);
        if needs_wake {
            new_keys.push(if gap["problem"] == crate::senses::events::MISSED_EVENTS {
                format!(
                    "{shared}@{now_ms}:{}",
                    gap["says"].as_str().unwrap_or_default()
                )
            } else {
                shared.clone()
            });
        }
        if told
            .get(&shared)
            .is_none_or(|receipt| receipt["pending"] == true && !delivered)
        {
            receipts.insert(
                shared,
                serde_json::json!({
                    "at_ms": now_ms, "probe": false, "pending": needs_wake,
                    "says": format!("{agent} events: {}", gap["says"].as_str().unwrap_or_default())
                }),
            );
        }
    }
    new_keys.sort();
    let wake = (!new_keys.is_empty()).then(|| {
        format!(
            "doctor-gap-{:x}",
            Sha256::digest(new_keys.join("|").as_bytes())
        )
    });
    for receipt in receipts
        .values_mut()
        .filter(|receipt| receipt["pending"] == true)
    {
        receipt["wake"] = serde_json::json!(wake);
    }
    let fresh = red_notices(&mut next, lines, owners, now_ms, agent, heard);
    if !receipts.is_empty() || migrated {
        told.extend(receipts.clone());
        if let Err(error) = write_doctor_said(root, &serde_json::to_vec_pretty(&told)?, modified) {
            without_gap(seen)?;
            return Err(error);
        }
    }
    if !fresh.is_empty()
        && let Err(error) = send(&fresh, wake.as_deref())
    {
        match before {
            Some((bytes, _)) => {
                write_doctor_said(root, &bytes, modified)?;
            }
            None => std::fs::remove_file(&path)?,
        }
        return Err(std::io::Error::other(error));
    }
    for receipt in receipts.values_mut() {
        receipt["pending"] = Value::Bool(false);
    }
    if !receipts.is_empty() {
        told.extend(receipts);
        write_doctor_said(root, &serde_json::to_vec_pretty(&told)?, modified)?;
    }
    *seen = next;
    Ok(())
}

pub fn plugin_fault(area: &str, problem: Option<&str>) -> bool {
    area == "bundle" && problem.and_then(|p| p.split(':').next()) == Some(crate::PLUGIN_CHECK)
}

/// Missing plugin details leave just that check unread, not every fault in the bundle.
pub fn unread_prefix(area: &str, problem: Option<&str>) -> String {
    if plugin_fault(area, problem) {
        format!("bundle: {}:", crate::PLUGIN_CHECK)
    } else {
        format!("{area}:")
    }
}

/// What an unread line leaves unknown: its area, just the plugin check, or the one plugin that is
/// on its way.
pub fn unread_scope(area: &str, id: Option<&str>, ok: bool) -> String {
    match id {
        Some(id) if plugin_fault(area, Some(id)) => {
            problem(area, Some(if ok { id } else { crate::PLUGIN_CHECK }), "")
        }
        _ => area.to_string(),
    }
}

/// Whether `part`, a problem or a scope, lies in `scope`.
fn within(part: &str, scope: &str) -> bool {
    part.strip_prefix(scope)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// When `what`, a problem or a scope, was last read in full: `read_ms` unless it was `unread`.
fn last_read(
    unread: &BTreeMap<String, Option<u64>>,
    what: &str,
    read_ms: Option<u64>,
) -> Option<u64> {
    unread
        .iter()
        .filter(|(scope, _)| within(what, scope))
        .map(|(_, at)| *at)
        .min()
        .unwrap_or(read_ms)
}

/// The `scopes` that can't be read now, each with its last full read. One plugin that went unread
/// before its whole check did keeps its own, earlier time.
fn still_unread(
    before: &BTreeMap<String, Option<u64>>,
    scopes: impl Iterator<Item = String>,
    read_ms: Option<u64>,
) -> BTreeMap<String, Option<u64>> {
    let mut now: BTreeMap<_, _> = scopes
        .map(|scope| {
            let at = last_read(before, &scope, read_ms);
            (scope, at)
        })
        .collect();
    let narrower: Vec<_> = before
        .iter()
        .filter(|(part, _)| now.keys().any(|scope| within(part, scope)))
        .collect();
    for (part, at) in narrower {
        now.entry(part.clone()).or_insert(*at);
    }
    now
}

/// A check without names isn't another failure on top of the ones already reported.
pub fn plugins_already_named<'a>(
    key: &str,
    problem: Option<&str>,
    mut known: impl Iterator<Item = &'a String>,
) -> bool {
    if problem != Some(crate::PLUGIN_CHECK) {
        return false;
    }
    let prefix = format!("{key}:");
    known.any(|k| k.starts_with(&prefix))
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

/// What a peer's doctor said.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DoctorRead {
    pub lines: Vec<Value>,
    pub up: Uptime,
}

impl From<Vec<Value>> for DoctorRead {
    fn from(lines: Vec<Value>) -> Self {
        Self {
            lines,
            up: Uptime::default(),
        }
    }
}

/// Reads the doctor of an agent, given its machine and its name.
pub type ReadDoctor<'a> = &'a dyn Fn(&str, &str) -> Result<DoctorRead, String>;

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

/// Runs `agent`'s own doctor on `host` over ssh and answers what it said.
pub fn read_doctor(host: &str, agent: &str) -> Result<DoctorRead, String> {
    let report = ask_there(host, agent, "doctor", READ_TIMEOUT)?;
    let lines = report["data"]["lines"].as_array();
    Ok(DoctorRead {
        lines: peer_lines(
            &report["data"],
            lines.ok_or_else(|| format!("the doctor on {host} listed no lines"))?,
        )
        .into_owned(),
        up: Uptime::of(&report["data"]),
    })
}

/// Old peers send either raw loader errors or just the failed check. Rebuild those lines
/// with the same explanations as the fleet doctor.
fn peer_lines<'a>(data: &Value, lines: &'a [Value]) -> Cow<'a, [Value]> {
    let failed = data["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|c| c["check"] == crate::PLUGIN_CHECK && c["ok"] == false);
    if lines.iter().any(|l| {
        plugin_fault(
            l["area"].as_str().unwrap_or_default(),
            l["problem"].as_str(),
        )
    }) {
        return Cow::Borrowed(lines);
    }
    let rebuild = failed || plugin_health::messages(data, failed).next().is_some();
    let mut out = Vec::new();
    let mut start = 0;
    let mut old = Vec::new();
    let mut check = failed;
    for (index, line) in lines.iter().enumerate() {
        if line["area"] != "bundle" || line["ok"] != false {
            continue;
        }
        let message = line["says"].as_str().unwrap_or_default();
        let mut other = None;
        if line["problem"].is_string() {
            continue;
        } else if let Some(rest) = plugin_health::other_checks(message) {
            check = true;
            if !rest.is_empty() {
                let mut remaining = line.clone();
                remaining["says"] = Value::String(format!("failing check(s): {rest}"));
                other = Some(remaining);
            }
        } else if plugin_health::legacy(message)
            || plugin_health::messages(data, failed).any(|m| m == &line["says"])
        {
            check = true;
            old.push(message);
        } else {
            continue;
        }
        out.extend_from_slice(&lines[start..index]);
        out.extend(other);
        start = index + 1;
    }
    if start == 0 && !rebuild {
        return Cow::Borrowed(lines);
    }
    out.extend_from_slice(&lines[start..]);
    out.extend(
        plugin_health::findings(data, check, old)
            .into_iter()
            .map(|f| {
                serde_json::json!({
                    "area":"bundle", "ok":f.ok, "problem":f.problem, "says":f.says,
                    "fix":f.fix, "actor":"agent-runnable", "unread":f.unread
                })
            }),
    );
    Cow::Owned(out)
}

/// Whether what was said `at` and is still red is to be said again.
pub fn say_again(at: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(at) >= SAY_AGAIN.as_millis() as u64
}

/// Whether each red of the problem `key` is news, however soon it returns, because it can be
/// another person's message or send. A sense's line may carry only its words.
pub fn each_is_new(key: &str) -> bool {
    use crate::nerves::{imessage_health, sense_checks};
    [
        sense_checks::codes::SENSE_MESSAGE_UNANSWERED,
        sense_checks::codes::SENSE_SENDS_UNCONFIRMED,
        imessage_health::codes::IMESSAGE_SEND_FAILING,
        "has no reply",
        "with no delivery receipt",
        "consecutive outbound send failure",
        "delivery from another agent was refused",
    ]
    .iter()
    .any(|what| key.contains(what))
        || (key.contains(" sends ") && key.contains("failed in a row"))
}

// The old watch saved only steady(says), not the original line.
fn migrate_plugin_notices(seen: &mut Doctor, agent: &str, heard: &BTreeMap<String, u64>) {
    let mut renamed = Vec::new();
    seen.red.retain(|key| {
        let mut recovered = Vec::new();
        let Some(message) = key.strip_prefix("bundle: ") else {
            return true;
        };
        if let Some(other) = plugin_health::other_checks(message) {
            if !other.is_empty() {
                recovered.push(problem(
                    "bundle",
                    None,
                    &format!("failing check(s): {other}"),
                ));
            }
            recovered.push(problem("bundle", Some(crate::PLUGIN_CHECK), ""));
        } else if plugin_health::legacy(message) {
            let found = plugin_health::findings(&Value::Null, true, [message]);
            recovered.extend(
                found
                    .iter()
                    .map(|f| problem("bundle", Some(&f.problem), "")),
            );
        } else {
            return true;
        }
        renamed.push((key.clone(), recovered));
        false
    });
    for (old, keys) in renamed {
        let mut notice = seen.notices.remove(&old);
        if let Some(notice) = &mut notice {
            // Another copy's note is under the old name too.
            let other = heard.get(&notice.id).copied();
            notice.local_ms = notice
                .local_ms
                .max(other.filter(|at| Some(*at) > notice.after_ms));
        }
        for key in keys {
            if let Some(notice) = &notice {
                // Its queued task knows only the old name, so its queue time stands for the delivery.
                seen.notices.entry(key.clone()).or_insert_with(|| Notice {
                    id: warning_id(agent, &key),
                    pending: None,
                    ..notice.clone()
                });
            }
            seen.red.insert(key);
        }
    }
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
    let lines = peer_lines(&Value::Null, lines);
    migrate_plugin_notices(seen, agent, heard);
    let legacy = format!("events: {}", crate::senses::events::MISSED_EVENTS);
    if seen.legacy_gap_said_ms.is_none() && seen.red.contains(&legacy) {
        seen.legacy_gap_said_ms = Some(
            seen.notices
                .get(&legacy)
                .and_then(|notice| notice.local_ms)
                .or(seen.said_ms)
                .unwrap_or(0),
        );
    }
    let stays_green = STAYS_GREEN.as_millis() as u64;
    seen.green
        .retain(|_, at| now_ms.saturating_sub(*at) < stays_green);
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
        let gap = crate::senses::events::is_gap(area, text("problem"));
        if plugins_already_named(&key, text("problem"), seen.red.iter()) {
            continue;
        }
        let id = warning_id(agent, &key);
        let previous = seen.notices.get(&key);
        let back = seen.green.contains_key(&key);
        let was = (seen.red.contains(&key) || back) && previous.is_none_or(|n| n.id == id);
        let in_hand = !gap && owner.as_ref().is_some_and(Owner::open);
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
            let read_ms = last_read(&seen.unread, &key, seen.read_ms);
            if gap || each_is_new(&key) {
                read_ms
            } else {
                // Another copy may have told of this problem just before it was green here.
                read_ms.min(Some(now_ms.saturating_sub(stays_green)))
            }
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
        // A missed-events gap is said once and never repeated, in hand or not.
        let due = match at {
            None if gap => !was,
            // The record of who heard it can be lost while it's in hand.
            None => !(was && in_hand),
            Some(at) => !gap && !human && !in_hand && say_again(at, now_ms),
        };
        if due {
            let fix = text("fix").map_or_else(String::new, |fix| {
                let actor = text("actor").map_or_else(String::new, |a| format!(" ({a})"));
                format!(" Fix{actor}: {fix}")
            });
            let still = match at.is_some() || lapsed {
                true if back => "red again, ",
                true => "still red, ",
                false => "",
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
    red.extend(
        seen.red
            .iter()
            .filter(|key| {
                crate::senses::events::is_gap("events", key.strip_prefix("events: "))
                    && !(key.as_str() == legacy
                        && lines.iter().any(|line| {
                            line["area"] == "events" && line["ok"] == true && line["unread"] != true
                        })
                        && !lines.iter().any(|line| {
                            line["area"] == "events"
                                && line["ok"] == false
                                && crate::senses::events::is_gap("events", line["problem"].as_str())
                        }))
            })
            .cloned(),
    );
    // An area that couldn't be read in full may still hold what was red in it, and a line left to
    // settle is red.
    let mut kept = |left: &dyn Fn(&str) -> bool| {
        red.extend(seen.red.iter().filter(|k| left(k)).cloned());
        for (key, at) in seen.in_hand.iter().filter(|(k, _)| left(k)) {
            held.entry(key.clone()).or_insert(*at);
        }
        for (_, at) in seen.green.iter_mut().filter(|(k, _)| left(k)) {
            *at = now_ms;
        }
    };
    for key in lines.iter().filter_map(|l| l["settling"].as_str()) {
        kept(&|k| k == key);
    }
    let mut scopes = Vec::new();
    for line in lines.iter().filter(|l| l["unread"] == true) {
        let (area, id) = (
            line["area"].as_str().unwrap_or_default(),
            line["problem"].as_str(),
        );
        scopes.push(unread_scope(area, id, line["ok"] == true));
        if line["ok"] == true && plugin_fault(area, id) {
            let key = problem(area, id, "");
            kept(&|k| k == key);
            continue;
        }
        let prefix = unread_prefix(area, id);
        kept(&|k| k.starts_with(&prefix));
    }
    seen.unread = still_unread(&seen.unread, scopes.into_iter(), seen.read_ms);
    seen.green.retain(|key, _| !red.contains(key));
    for key in seen.red.difference(&red) {
        let gap = crate::senses::events::is_gap("events", key.strip_prefix("events: "));
        if !gap && !each_is_new(key) {
            seen.green.insert(key.clone(), now_ms);
        }
    }
    // Its day can come while the line is green, and it is still to be said when it is back.
    for (key, at) in &seen.in_hand {
        if seen.green.contains_key(key) {
            held.entry(key.clone()).or_insert(*at);
        }
    }
    let green = &seen.green;
    (seen.notices).retain(|k, _| red.contains(k) || green.contains_key(k));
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
        (seen.down, seen.flips) = (0, 0);
        (seen.planned, seen.worked) = (0, 0);
        (seen.dark, seen.link_broken, seen.daemon_down) = (false, false, false);
        (seen.sense_told, seen.program_told, seen.program_back) = (false, false, 0);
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
        (seen.sense_told, seen.program_told, seen.program_back) = (false, false, 0);
        (seen.dark, seen.link_broken, seen.daemon_down) = (false, true, false);
        return if known { None } else { line("link-broken") };
    }
    let down = seen.down >= SETTLED;
    if seen.dark {
        seen.daemon_down |= down;
        if seen.program_gone {
            // What the agent was told to do, such as a restart, can't work.
            let news = !seen.program_told;
            (seen.program_told, seen.program_back) = (true, 0);
            // What its machine said over ssh was true before the loss.
            (seen.down, seen.daemon_down) = (0, false);
            return news.then(|| line("program-gone")).flatten();
        }
        // Its sense no longer says so, or `ouro-v2` itself answered ssh. The daemon gets time to
        // start before the agent hears that starting it can work again.
        if seen.program_told && (seen.sense_alone || runs == Some(false)) {
            seen.program_back = seen.program_back.saturating_add(1);
            if seen.program_back >= DARK_AFTER {
                (seen.program_told, seen.program_back) = (false, 0);
                seen.sense_told = seen.fault() == Fault::Sense;
                return line("program-back");
            }
        }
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
    seen.program_told = seen.fault() == Fault::Program;
    if seen.program_told {
        (seen.down, seen.daemon_down) = (0, false);
    }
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

/// Whose decision a removed `ouro-v2` is, and what their yes covers.
pub const OWNER_DECIDES: &str = "what happens next is for the machine's owner to decide. Tell your \
    owner what you found. If the machine's owner has already said what to do about this removal, or \
    about any later one, do that; what they said about an earlier removal alone doesn't count. \
    Otherwise ask now, because the agent stays off until it's settled. A yes to installing it again \
    means the newest published release, the usual way. It doesn't cover taking the removed file out \
    of quarantine or changing the security software.";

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
    let there = if unnamed {
        "its own machine"
    } else {
        host.as_str()
    };
    // For a sense too old to say so, or one that is gone as well.
    let lost = format!(
        "If `ouro-v2` itself is gone there, find out what removed it before anything else, only by \
         reading. If security software removed it, or you can't tell what did, {OWNER_DECIDES}"
    );
    match fault {
        Fault::Program => {
            return format!(
                "Its a2a sense still runs on {there} and says that the agent's `ouro-v2` file is \
                 gone. The daemon, its minder and the updater are all that file, so nothing there \
                 can bring the agent back, and `ouro-v2 status`, `doctor` and `restart` can't run. \
                 If an update of the agent is running there, let it finish and check again. If not, \
                 find out what removed the file, only by reading: on a Mac, \
                 `/var/log/com.apple.xpc.launchd/launchd.log` says what killed the daemon, and \
                 `mdatp threat list` what Microsoft Defender removed. Don't use `mdatp threat get` \
                 or `mdatp exclusion list` there: they wait for an admin password on that Mac's \
                 screen. If security software removed it, or you can't tell what did, \
                 {OWNER_DECIDES} If you have seen that something else removed it, install \
                 `ouro-v2` there again."
            );
        }
        Fault::Link => {
            return format!(
                "Its daemon on {host} is running, so don't restart it or take over its work. Start \
                 on your own side: {own_side}. If your side is right, its a2a sense may be off: its \
                 own doctor says (`ouro-v2 doctor` on {host}, over ssh)."
            );
        }
        Fault::Sense => {
            return format!(
                "Your link to it works: its a2a sense answers, and says it can't reach the agent's \
                 daemon. So look on {there}: `ouro-v2 status` and `ouro-v2 doctor` there say what is \
                 wrong. If an upgrade or restart of the agent is running, let it finish and check \
                 again. If its daemon runs, leave that and its work alone and mend the a2a sense; \
                 restart the daemon only if it isn't running. {lost} {hung}"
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
                 your side is right, turn to the agent itself. {lost}"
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
         side is right, turn to {host}: {state} {lost} If ssh doesn't answer, {next} If {host} and its \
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
        Fault::Program => "has lost its `ouro-v2` program",
        Fault::Sense => "has an a2a sense that lost its daemon",
        _ => "can't be reached from here",
    };
    let rest = match fault {
        Fault::Link => format!(
            "{recovery} If you can't mend the link, tell your owner what you tried. You are woken \
             again if its daemon stops."
        ),
        Fault::Program => format!("{recovery} {lanes}: while it stays down, {take_over}."),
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
#[allow(clippy::too_many_arguments)]
pub fn check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    runs: &dyn Fn(&str, &str) -> Option<bool>,
    commands: &dyn Fn(&str) -> Option<String>,
    kvm: &dyn Fn(&str) -> bool,
    doctor: ReadDoctor<'_>,
    local: LocalTailscale<'_>,
    fleet: &Path,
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
        fleet,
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
    fleet: &Path,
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
    let mut billing: BTreeMap<String, Billing> = remembered(root, BILLING);
    let billed_before = billing.clone();
    billing.retain(|did, _| watched.iter().any(|p| p.did == *did));
    let mut affected = Vec::new();
    let mut replaced_wakes = Vec::new();
    let mut answers = Vec::new();
    let (is_offline, mut held) = (OnceCell::new(), Vec::new());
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
    let read_local = || match local() {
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
                TelemetryEvent::new("senses", "a2a_local_tailscale_unknown", Level::Warn, now_ms)
                    .attr("error", daemon.redactor().redact(&error)),
            );
            None
        }
    };
    if outage.recovered {
        retire_local_outage(daemon, &mut outage)?;
    }
    let mut local_read = local_usable && outage.wake.is_some();
    let mut local_state = local_read.then(read_local).flatten();
    // Finish each peer before probing the next: a slow peer must not delay a doctor's wake.
    let checked = (|| -> std::io::Result<()> {
        for peer in &watched {
            let mut result = probe(peer);
            let mut answer_at = daemon.clock().now_ms();
            let hidden = tailnet_card(peer)
                && result.is_err()
                && !result
                    .as_ref()
                    .is_err_and(|why| why == SENSE_ALONE || why.starts_with(PROGRAM_GONE));
            if hidden && local_usable && !local_read {
                local_state = read_local();
                local_read = true;
            }
            let seen = known.entry(peer.name.clone()).or_default();
            if local_state.as_deref().is_some_and(|s| s != "Running") && hidden {
                affected.push(peer);
                if let Some(id) = &seen.wake {
                    replaced_wakes.push((peer.name.clone(), id.clone()));
                }
                *seen = Seen {
                    wake: seen.wake.clone(),
                    machine: seen.machine.clone(),
                    agent: seen.agent.clone(),
                    doctor: seen.doctor.clone(),
                    recovery_due: seen.recovery_due || seen.dark || seen.link_broken,
                    ..Seen::default()
                };
                continue;
            }
            let why = result.as_ref().err();
            seen.program_gone = why.is_some_and(|why| why.starts_with(PROGRAM_GONE));
            seen.sense_alone = seen.program_gone || why.is_some_and(|why| why == SENSE_ALONE);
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
            let mut line = observe(seen, peer, result.is_ok(), &|| up(sense_alone), &on);
            if line.is_some()
                && !seen.daemon_down
                && let Err(why) = &result
            {
                // The model a wake would run on is out of reach too, so it could do nothing about it.
                if ssh.get() == Some(&None)
                    && !sense_alone
                    && (no_connection(why)
                        || url::Url::parse(&peer.card_url).is_ok_and(|url| match url.host() {
                            Some(url::Host::Domain(host)) => host == "localhost",
                            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                            None => false,
                        }))
                    && *is_offline.get_or_init(offline)
                {
                    *seen = previous;
                    held.push(peer.name.clone());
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
                    result = confirm(peer);
                    answer_at = daemon.clock().now_ms();
                    let program_gone = result
                        .as_ref()
                        .is_err_and(|why| why.starts_with(PROGRAM_GONE));
                    let sense_alone =
                        program_gone || result.as_ref().is_err_and(|why| why == SENSE_ALONE);
                    if result.is_ok() || sense_alone {
                        *seen = previous;
                        seen.program_gone = program_gone;
                        seen.sense_alone = sense_alone;
                        line = observe(seen, peer, result.is_ok(), &|| up(sense_alone), &on);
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
                billing.insert(peer.did.clone(), Billing::on(card));
                let due = |at: Option<u64>| {
                    at.is_none_or(|at| now_ms.saturating_sub(at) >= READ_EVERY.as_millis() as u64)
                };
                if let Some((host, agent)) = seen.machine.clone().zip(agent)
                    && (due(seen.doctor.tried_ms)
                        || seen.doctor.again_ms.is_some_and(|at| now_ms >= at))
                    && due(told.get(&peer.name.to_lowercase()).copied())
                {
                    seen.doctor.tried_ms = Some(now_ms);
                    let again = seen.doctor.again_ms.take();
                    let read = doctor(&host, agent);
                    seen.doctor.error = read.as_ref().err().map(|e| daemon.redactor().redact(e));
                    if read.is_err() {
                        // Lines left to settle can still be red, so it is soon tried again, until
                        // the usual time for a read has come.
                        seen.doctor.again_ms = again
                            .filter(|_| !due(seen.doctor.read_ms))
                            .map(|_| now_ms + SETTLES.as_millis() as u64 / 2);
                        for at in seen.doctor.green.values_mut() {
                            *at = now_ms;
                        }
                    }
                    if let Ok(read) = read {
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
                        let (lines, settling) = seen.doctor.leave_to_settle(read, now_ms);
                        let pending = std::cell::RefCell::new(BTreeMap::new());
                        let result = tell_notices(
                            root,
                            &mut seen.doctor,
                            &lines,
                            now_ms,
                            &owners,
                            (agent, &heard),
                            &|fresh, wake_id| {
                                let mut fresh = fresh.to_vec();
                                let title =
                                    format!("{} on {host} has a red doctor line", peer.name);
                                for line in &mut fresh {
                                    line.text = daemon.redactor().redact(&line.text);
                                }
                                let wake = PeerDoctorWake {
                                    name: daemon.redactor().redact(&peer.name),
                                    host: daemon.redactor().redact(&host),
                                    agent: daemon.redactor().redact(agent),
                                    lines: fresh,
                                    settling: settling.clone(),
                                };
                                let id = wake_id.map(str::to_string).unwrap_or_else(|| {
                                    format!(
                                        "{}{now_ms}-{}",
                                        warnings::WAKE_PREFIX,
                                        ouro_core::random_hex(&ouro_core::OsRng, 4)
                                    )
                                });
                                let store =
                                    daemon.arc_store().map_err(|error| error.to_string())?;
                                let mut task = store.wake_task(
                                    id,
                                    title,
                                    red_prompt(&wake),
                                    ouro_core::Trust::Family.as_str(),
                                    now_ms,
                                );
                                task.peer_warnings = Some(wake.clone());
                                store
                                    .create_scheduled_task(&task)
                                    .map_err(|error| error.to_string())?;
                                for line in &wake.lines {
                                    pending
                                        .borrow_mut()
                                        .insert(line.id.clone(), task.id.clone());
                                }
                                daemon.mark_snapshots_dirty();
                                Ok(())
                            },
                        );
                        seen.doctor.read_ms = Some(now_ms);
                        for notice in seen.doctor.notices.values_mut() {
                            if let Some(task) = pending.borrow().get(&notice.id) {
                                notice.pending = Some(task.clone());
                            }
                        }
                        if let Err(error) = result {
                            seen.doctor.error = Some(format!(
                                "doctor notice: {}",
                                daemon.redactor().redact(&error.to_string())
                            ));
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
                let how = recovery(peer, seen.fault(), tailnet.get(&peer.host).copied(), kvm);
                seen.wake = Some(wake(daemon, peer, seen, why, &how)?);
            }
            lines.push(line);
        }
        Ok(())
    })();
    if local_state.as_deref() == Some("Running") && outage.wake.is_some() {
        retire_local_outage(daemon, &mut outage)?;
    } else if let Some(state) = local_state.as_deref().filter(|s| *s != "Running")
        && !affected.is_empty()
    {
        local_outage(daemon, &mut outage, state, &affected, &watched)?;
    }
    checked?;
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
        save_watch(root, A2A, &known)?;
    }
    if !replaced_wakes.is_empty() {
        // Save the replacement alarm and rearmed peer state before retiring the old alarms.
        for (name, id) in replaced_wakes {
            let seen = known
                .get_mut(&name)
                .ok_or_else(|| std::io::Error::other(format!("missing watched peer: {name}")))?;
            cancel_wake(daemon, &id)?;
            seen.wake = None;
        }
        save_watch(root, A2A, &known)?;
    }
    if billing != billed_before {
        save_watch(root, BILLING, &billing)?;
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
        settling,
    } = wake;
    let look = format!(
        "~/.local/bin/ouro-v2 doctor --bundle ~/AgentBundles/{}.ouro",
        ouro_core::ouro_cli::posix_word(agent)
    );
    let settling = match settling.as_slice() {
        [] => String::new(),
        areas => format!("{} ", settling_note("Its", areas)),
    };
    format!(
        "{name}'s own doctor on {host} has {} line(s) that turned red:\n{}\n{settling}{name} may not have \
         noticed. Ask it whether it is on this, and help where you can. Reminders after {} \
         hours skip fixes that need a person. A line that clears and is red again for the same \
         problem within {} hours doesn't wake you again, except for a message without a reply, \
         a refused delivery and a failed send. Now: \
         `ssh {host} {}`. If it is in hand and has to wait for a day, stop the reminders until \
         then: `ouro-v2 doctor --agent {} --on {host} --in-hand <area> \
         --owner <track/task or org/repo#123> --until <YYYY-MM-DDTHH:MMZ>`. This quiets only \
         this machine's reminders; run it on each of your machines that watches this peer.",
        lines.len(),
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        SAY_AGAIN.as_secs() / 3600,
        STAYS_GREEN.as_secs() / 3600,
        ouro_core::ouro_cli::shell_word(&look),
        ouro_core::ouro_cli::shell_word(agent),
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
        Fault::Program => format!("{name}'s `ouro-v2` program is gone from {host}"),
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
        .wake_agent("", title, prompt)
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
        _ if card["metadata"]["ouro"]["daemonAnswers"] == false => {
            Err(sense_alone(&card["metadata"]["ouro"]))
        }
        _ => Ok(card),
    }
}

/// What a sense without its daemon says is wrong there, from its card's `ouro` part.
fn sense_alone(ouro: &Value) -> String {
    if ouro["daemonProgramGone"] != true {
        return SENSE_ALONE.into();
    }
    // The name lands in the agent's prompt, so only what looks like a program's name does.
    let named = |by: &&str| {
        let ok = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        !by.is_empty() && by.len() <= 64 && by.chars().all(ok)
    };
    match ouro["daemonKilledBy"].as_str().filter(named) {
        Some("wdavdaemon") => {
            format!("{PROGRAM_GONE}; `wdavdaemon` (Microsoft Defender) killed the daemon")
        }
        Some(by) => format!("{PROGRAM_GONE}; `{by}` killed the daemon"),
        None => PROGRAM_GONE.into(),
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
            // Copilot can discover or override its endpoint; the default host isn't evidence of
            // whether the selected model is reachable.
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
            let fleet = doctor_owners::fleet_path(&ouro_mind::user_home_dir().unwrap_or_default());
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
            Path::new("synthetic-no-fleet"),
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
    fn an_offline_observer_does_not_blame_a_peer_behind_its_local_proxy() {
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            for error in ["connection refused", "status code 502"] {
                let dir = tempfile::tempdir().unwrap();
                let daemon = watcher(dir.path());
                std::fs::write(
                    dir.path().join("state/senses/a2a/peers.json"),
                    json!([{"name":"Fern", "did":"did:key:fern", "url":format!("http://{host}:9")}])
                        .to_string(),
                )
                .unwrap();
                let fail = |_: &Peer| Err(error.to_string());
                look(&daemon, fern(), &fail, &|| true, None);
                for _ in 0..DARK_AFTER {
                    assert!(look(&daemon, Err(error.into()), &fail, &|| true, None).is_empty());
                }
                assert!(
                    daemon
                        .arc_store()
                        .unwrap()
                        .list_scheduled_tasks()
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    look(&daemon, Err(error.into()), &fail, &|| false, None).len(),
                    1
                );
                assert_eq!(
                    daemon
                        .arc_store()
                        .unwrap()
                        .list_scheduled_tasks()
                        .unwrap()
                        .len(),
                    1
                );
            }
        }
    }

    #[test]
    fn an_answering_local_proxy_reports_explicit_daemon_loss_even_when_offline() {
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            for error in [SENSE_ALONE, PROGRAM_GONE] {
                let dir = tempfile::tempdir().unwrap();
                let daemon = watcher(dir.path());
                std::fs::write(
                    dir.path().join("state/senses/a2a/peers.json"),
                    json!([{"name":"Fern", "did":"did:key:fern", "url":format!("http://{host}:9")}])
                        .to_string(),
                )
                .unwrap();
                let fail = |_: &Peer| Err(error.to_string());
                let lines: Vec<_> = (0..DARK_AFTER)
                    .flat_map(|_| look(&daemon, Err(error.into()), &fail, &|| true, None))
                    .collect();
                assert_eq!(lines.len(), 1);
                let wakes = daemon.arc_store().unwrap().list_scheduled_tasks().unwrap();
                assert_eq!(wakes.len(), 1);
                assert!(wakes[0].prompt.contains(error), "{}", wakes[0].prompt);
            }
        }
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
    fn an_unknown_copilot_endpoint_does_not_hide_a_genuine_peer_outage() {
        let dir = tempfile::tempdir().unwrap();
        drop(watcher(dir.path()));
        let lane = json!({"provider":"github-copilot", "model":"synthetic"});
        std::fs::write(
            dir.path().join("agent.json"),
            json!({"name":"watcher", "outward":lane, "inner":lane,
                "senses":{"a2a":{"enabled":true}}})
            .to_string(),
        )
        .unwrap();
        let daemon = Daemon::open(dir.path()).unwrap();
        remember(
            dir.path(),
            REACHED,
            &BTreeSet::from(["api.githubcopilot.com".to_string()]),
        )
        .unwrap();
        let hosts = provider_hosts(&daemon);
        assert!(
            hosts.is_empty(),
            "the selected endpoint is not known to the watch"
        );
        let offline = || provider_offline(&daemon, &hosts, PROBE_TIMEOUT);
        let fail = |_: &Peer| Err("connection timed out".to_string());
        let lines: Vec<_> = (0..DARK_AFTER)
            .flat_map(|_| look(&daemon, fail(&peers(dir.path())[0]), &fail, &offline, None))
            .collect();
        assert_eq!(lines, ["a2a Fern dark fern"]);
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .len(),
            1
        );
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
            (json!([{"provider":"github-copilot", "model":"m"}]), vec![]),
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
    fn old_peer_loader_lines_and_aggregated_checks_become_individual_notices() {
        let raw = ["fake-1", "fake-2"].map(|name| {
            json!({"area":"bundle","ok":false,
            "says":format!("plugin `{name}`: invalid skill /PRIVATE"), "fix":"GENERIC"})
        });
        let mut seen = Doctor::default();
        let first = turned_red(&mut seen, &raw, &Value::Null, 0);
        assert_eq!(first.len(), 2);
        assert!(first[0].contains("fake-1") && first[1].contains("fake-2"));
        assert!(first[0].contains("invalid skill: /PRIVATE") && !first[0].contains("GENERIC"));
        assert!(!serde_json::to_string(&seen).unwrap().contains("PRIVATE"));
        let data = json!({"plugin_diagnostics":[raw[1]["says"],raw[0]["says"]],
            "lines":[{"area":"bundle","ok":false,"says":"failing check(s): plugins_and_skills_valid, hooks_load"}]});
        let rebuilt = peer_lines(&data, data["lines"].as_array().unwrap());
        assert_eq!(
            turned_red(&mut seen, &rebuilt, &Value::Null, 1),
            ["- bundle: failing check(s): hooks_load."]
        );
        assert_eq!(seen.red.len(), 3);
    }

    #[test]
    fn a_bad_pin_does_not_clear_an_unchecked_plugin_and_a_conflict_names_both_sources() {
        use std::fs;
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        fs::write(
            root.join("agent.json"),
            r#"{"name":"scratch","desk":false}"#,
        )
        .unwrap();
        let mut lock = json!({"version":1, "plugins":{}});
        for name in ["fake-1", "fake-2"] {
            let dir = root.join("plugins").join(name);
            fs::create_dir_all(dir.join("skills/shared")).unwrap();
            fs::write(
                dir.join("plugin.json"),
                json!({"name":name,"version":"1","description":"test"}).to_string(),
            )
            .unwrap();
            fs::write(
                dir.join("skills/shared/SKILL.md"),
                "---\nname: shared\ndescription: test\n---\nbody\n",
            )
            .unwrap();
            lock["plugins"][name] = json!({"source":"test","commit":"1".repeat(40),
                "sha256":ouro_hands::plugins::tree_digest(&dir).unwrap()});
        }
        let read = |lock: &Value| {
            fs::write(root.join("plugins.lock.json"), lock.to_string()).unwrap();
            let data = Daemon::open(root).unwrap().doctor();
            peer_lines(&data, &[]).into_owned()
        };
        let conflict = turned_red(&mut Doctor::default(), &read(&lock), &Value::Null, 0);
        assert_eq!(conflict.len(), 2);
        for (notice, name) in conflict.iter().zip(["fake-1", "fake-2"]) {
            assert!(
                notice.contains(&format!(
                    "plugin `{name}` has a skill whose name is already taken"
                )) && notice.contains("Plugin(\"fake-1\") and Plugin(\"fake-2\")"),
                "{notice}"
            );
        }
        for name in ["fake-1", "fake-2"] {
            lock["plugins"][name]["sha256"] = json!("2".repeat(64));
        }
        let mut seen = Doctor::default();
        let both = read(&lock);
        let told = turned_red(&mut seen, &both, &Value::Null, 0);
        assert_eq!(told.len(), 2);
        // The running agent picks each repair up by itself.
        assert!(!told.iter().chain(&conflict).any(|n| n.contains("restart")));
        lock["plugins"]["fake-1"]["commit"] = json!("invalid");
        assert!(turned_red(&mut seen, &read(&lock), &Value::Null, 1).is_empty());
        assert_eq!(seen.red.len(), 2);
        assert!(turned_red(&mut seen, &both, &Value::Null, 2).is_empty());
    }

    #[test]
    fn an_unnamed_plugin_conflict_keeps_both_peer_reminder_times() {
        let line = |says: &str| json!({"area":"bundle","ok":false,"says":says});
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        let first = [line("plugin `one`: invalid skill /PRIVATE")];
        let both = [line(
            r#"plugin skills conflict: skill `shared` is provided by both Plugin("one") and Plugin("two")"#,
        )];
        assert_eq!(turned_red(&mut seen, &first, &Value::Null, 0).len(), 1);
        assert_eq!(turned_red(&mut seen, &both, &Value::Null, due / 2).len(), 1);
        let unclear = [line(
            "plugin skills conflict: duplicate skill name `PRIVATE`",
        )];
        assert!(turned_red(&mut seen, &unclear, &Value::Null, due - 1).is_empty());
        let mut seen: Doctor = serde_json::from_value(serde_json::to_value(seen).unwrap()).unwrap();
        for (time, name) in [(due, "one"), (due + due / 2, "two")] {
            let wake = turned_red(&mut seen, &both, &Value::Null, time);
            assert_eq!(wake.len(), 1);
            assert!(wake[0].contains(&format!("still red, plugin `{name}`")));
        }
    }

    #[test]
    fn a_saved_peer_plugin_error_keeps_its_identity_and_reminder_on_upgrade() {
        let mut seen: Doctor = serde_json::from_value(json!({
            "red":["bundle: plugin `calendar`: invalid skill /PRIVATE",
                   "bundle: failing check(s): plugins_and_skills_valid, hooks_load"],
            "said_ms": 0
        }))
        .unwrap();
        let due = SAY_AGAIN.as_millis() as u64;
        let line = |says: &str| json!({"area":"bundle","ok":false,"says":says});
        let same = [
            line("plugin `calendar`: different wording"),
            line("failing check(s): hooks_load"),
        ];
        assert!(turned_red(&mut seen, &same, &Value::Null, due - 1).is_empty());
        let saved = serde_json::to_string(&seen).unwrap();
        assert!(!saved.contains("PRIVATE"));
        let mut seen: Doctor = serde_json::from_str(&saved).unwrap();
        let current = [
            line("plugin `calendar`: invalid skill /PRIVATE"),
            line("plugin `mail`: invalid skill /PRIVATE"),
        ];
        let wake = turned_red(&mut seen, &current, &Value::Null, due);
        assert_eq!(wake.len(), 2);
        assert!(wake[0].contains("still red, plugin `calendar`"));
        assert!(wake[1].contains("plugin `mail`") && !wake[1].contains("still red"));
        assert!(wake[1].contains("invalid skill: /PRIVATE"));
    }

    #[test]
    fn a_notice_saved_under_the_loaders_words_keeps_its_time_under_the_plugins_name() {
        let says = "plugin `calendar`: invalid skill /PRIVATE";
        let old = format!("bundle: {says}");
        let old_id = warning_id("other", &old);
        let lines = [json!({"area":"bundle","ok":false,"says":says})];
        let due = 5 + SAY_AGAIN.as_millis() as u64;
        let said_here = (json!(5), BTreeMap::new());
        let said_elsewhere = (Value::Null, BTreeMap::from([(old_id.clone(), 5)]));
        for (local, heard) in [said_here, said_elsewhere] {
            let mut seen: Doctor = serde_json::from_value(json!({
                "red":[old], "notices":{(old.as_str()):{"id":old_id,
                    "local_ms":local, "pending":"peer-doctor-5", "after_ms":null}}
            }))
            .unwrap();
            assert!(
                red_notices(&mut seen, &lines, &Value::Null, due - 1, "other", &heard).is_empty()
            );
            let again = red_notices(&mut seen, &lines, &Value::Null, due, "other", &heard);
            assert_eq!(again.len(), 1);
            assert!(again[0].text.contains("still red, plugin `calendar`"));
            let key = "bundle: plugins_and_skills_valid:calendar";
            assert_eq!(again[0].id, warning_id("other", key));
        }
    }

    #[test]
    fn a_plugin_read_since_the_other_copys_note_is_news_when_it_fails_again() {
        let plugin = |name: &str, ok: bool, unread: bool| {
            json!({"area":"bundle","ok":ok,"unread":unread,"says":name,
                "problem":format!("plugins_and_skills_valid:{name}")})
        };
        let key = "bundle: plugins_and_skills_valid:fake-2";
        let heard = BTreeMap::from([(warning_id("other", key), 15)]);
        let settled = STAYS_GREEN.as_millis() as u64;
        let mut seen = Doctor {
            read_ms: Some(0),
            ..Doctor::default()
        };
        // fake-2 is read as fine at 30. Only then does the whole check go unread.
        assert!(
            red_notices(
                &mut seen,
                &[plugin("fake-1", true, true)],
                &Value::Null,
                settled + 30,
                "other",
                &heard
            )
            .is_empty()
        );
        seen.read_ms = Some(settled + 30);
        let unnamed = json!({"area":"bundle","ok":false,"unread":true,"says":"unknown",
            "problem":"plugins_and_skills_valid"});
        assert_eq!(
            red_notices(
                &mut seen,
                &[unnamed],
                &Value::Null,
                settled + 60,
                "other",
                &heard
            )
            .len(),
            1
        );
        seen.read_ms = Some(settled + 60);
        let fresh = red_notices(
            &mut seen,
            &[plugin("fake-2", false, false)],
            &Value::Null,
            settled + 90,
            "other",
            &heard,
        );
        assert_eq!(fresh.len(), 1);
    }

    #[test]
    fn an_unread_plugin_check_leaves_the_rest_of_the_bundle_read() {
        let hooks = "bundle: failing check(s): hooks_load";
        let plugin = "bundle: plugins_and_skills_valid:fake-1";
        let heard = BTreeMap::from([hooks, plugin].map(|key| (warning_id("other", key), 10)));
        let mut seen = Doctor::default();
        let settled = STAYS_GREEN.as_millis() as u64;
        let unread = [
            json!({"area":"bundle","ok":false,"unread":true,"says":"unknown",
            "problem":"plugins_and_skills_valid"}),
        ];
        assert_eq!(
            red_notices(
                &mut seen,
                &unread,
                &Value::Null,
                settled + 20,
                "other",
                &heard
            )
            .len(),
            1
        );
        seen.read_ms = Some(settled + 20);
        let both = [
            json!({"area":"bundle","ok":false,"says":"failing check(s): hooks_load"}),
            json!({"area":"bundle","ok":false,"says":"fake-1",
                "problem":"plugins_and_skills_valid:fake-1"}),
        ];
        // The other copy's note on hooks is from before they were last read as fine.
        let fresh = red_notices(
            &mut seen,
            &both,
            &Value::Null,
            settled + 30,
            "other",
            &heard,
        );
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].text.contains("hooks_load"));
    }

    #[test]
    fn a_peers_download_on_its_way_keeps_only_its_own_plugin_told() {
        let line = |name: &str, ok: bool| {
            json!({"area":"bundle","ok":ok,"unread":ok,"says":name,
                "problem":format!("plugins_and_skills_valid:{name}")})
        };
        let mut seen = Doctor::default();
        let both = [line("fake-1", false), line("fake-10", false)];
        assert_eq!(turned_red(&mut seen, &both, &Value::Null, 0).len(), 2);
        assert!(turned_red(&mut seen, &[line("fake-1", true)], &Value::Null, 1).is_empty());
        assert!(turned_red(&mut seen, &both, &Value::Null, 2).is_empty());
        let settled = STAYS_GREEN.as_millis() as u64 + 3;
        assert!(turned_red(&mut seen, &[line("fake-1", true)], &Value::Null, 3).is_empty());
        assert!(turned_red(&mut seen, &[line("fake-1", true)], &Value::Null, settled).is_empty());
        // fake-1 is still downloading; only fake-10 stayed green.
        assert_eq!(
            turned_red(&mut seen, &both, &Value::Null, settled + 1),
            ["- bundle: fake-10."]
        );
    }

    #[test]
    fn a_plugin_that_runs_without_its_hooks_is_not_told_on_every_read() {
        let line = json!({"area":"bundle","ok":false,"fix":"reinstall it",
            "says":"plugin `fake-1` is on, but turns run without its hooks: invalid"});
        let mut seen = Doctor::default();
        assert_eq!(
            turned_red(&mut seen, std::slice::from_ref(&line), &Value::Null, 0).len(),
            1
        );
        assert!(turned_red(&mut seen, &[line], &Value::Null, 1).is_empty());
    }

    #[test]
    fn later_plugin_notices_do_not_inherit_the_peer_reminder_deadline() {
        let plugin = |name| {
            json!({"area":"bundle","ok":false,
            "problem":format!("plugins_and_skills_valid:{name}"),"says":name})
        };
        let mail = json!({"area":"mail","ok":false,"says":"off"});
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        assert_eq!(
            turned_red(
                &mut seen,
                &[mail.clone(), plugin("fake-1")],
                &Value::Null,
                0
            )
            .len(),
            2
        );
        let both = [mail, plugin("fake-1"), plugin("fake-2")];
        let late = due - 60_000;
        assert_eq!(
            turned_red(&mut seen, &both, &Value::Null, late),
            ["- bundle: fake-2."]
        );
        let mut seen: Doctor = serde_json::from_value(serde_json::to_value(seen).unwrap()).unwrap();
        assert_eq!(
            turned_red(&mut seen, &both, &Value::Null, due),
            ["- mail: still red, off.", "- bundle: still red, fake-1."]
        );
        assert_eq!(
            turned_red(&mut seen, &both, &Value::Null, due + late),
            ["- bundle: still red, fake-2."]
        );
        assert!(turned_red(&mut seen, &[], &Value::Null, due * 2).is_empty());
        assert!(!seen.notices.is_empty());
        assert!(
            turned_red(
                &mut seen,
                &[],
                &Value::Null,
                due * 2 + STAYS_GREEN.as_millis() as u64
            )
            .is_empty()
        );
        assert!(seen.notices.is_empty());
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
            settling: vec![],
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
        let stayed_green = due * 2 + STAYS_GREEN.as_millis() as u64;
        assert_eq!(
            turned_red(&mut seen, &[required], &Value::Null, stayed_green),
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
        let other = json!({"area": "imessage", "ok": false, "says": "off", "problem": "off"});
        assert_eq!(turned_red(&mut seen, &[other], &Value::Null, 0).len(), 1);
        assert_eq!(
            turned_red(&mut seen, &[failing], &Value::Null, 0).len(),
            1,
            "each failed send is news once it had cleared"
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_busy_writer_defers_peer_notices_and_release_preserves_new_alerts() {
        let dir = tempfile::tempdir().unwrap();
        let lines = [
            serde_json::json!({"area":"events","ok":false,
                "problem":"missed relayed events at 7","says":"dropped events"}),
            serde_json::json!({"area":"mail","ok":false,"says":"mail is off"}),
        ];
        let sent = std::cell::RefCell::new(Vec::new());
        let send = |fresh: &[String], _: Option<&str>| {
            sent.borrow_mut().extend_from_slice(fresh);
            Ok(())
        };
        let lock = lock_doctor_said(dir.path()).unwrap();
        let mut seen = Doctor::default();
        let error = tell_red(dir.path(), "peer", &mut seen, &lines, 1, &send).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert!(sent.borrow().is_empty());
        drop(lock);
        tell_red(dir.path(), "peer", &mut seen, &lines, 2, &send).unwrap();
        assert_eq!(sent.borrow().len(), 2);
        tell_red(dir.path(), "peer", &mut seen, &lines, 3, &send).unwrap();
        assert_eq!(sent.borrow().len(), 2);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_legacy_gap_survives_masking_but_a_healthy_interval_allows_the_next_loss() {
        let dir = tempfile::tempdir().unwrap();
        let gap = |date| {
            serde_json::json!({"area":"events","ok":false,
            "problem":"missed relayed events","says":format!("dropped events, found at {date}")})
        };
        let sent = std::cell::RefCell::new(Vec::new());
        let send = |fresh: &[String], wake: Option<&str>| {
            sent.borrow_mut()
                .push((fresh.to_vec(), wake.map(str::to_string)));
            Ok(())
        };
        let mut seen = Doctor::default();
        tell_red(
            dir.path(),
            "peer",
            &mut seen,
            &[gap("2026-12-30")],
            1,
            &send,
        )
        .unwrap();
        let unread = serde_json::json!({"area":"events","ok":true,"unread":true});
        tell_red(dir.path(), "peer", &mut seen, &[unread], 2, &send).unwrap();
        tell_red(
            dir.path(),
            "peer",
            &mut seen,
            &[gap("2026-12-30")],
            3,
            &send,
        )
        .unwrap();
        let due = SAY_AGAIN.as_millis() as u64;
        tell_red(
            dir.path(),
            "peer",
            &mut seen,
            &[gap("2026-12-30 later")],
            due,
            &send,
        )
        .unwrap();
        assert_eq!(sent.borrow().len(), 1);
        tell_red(
            dir.path(),
            "other",
            &mut Doctor::default(),
            &[gap("2026-12-30")],
            due,
            &|_, _| Ok(()),
        )
        .unwrap();
        let healthy = serde_json::json!({"area":"events","ok":true,"says":"listening"});
        tell_red(dir.path(), "peer", &mut seen, &[healthy], due * 4, &send).unwrap();
        let kept: BTreeMap<String, Value> =
            serde_json::from_slice(&std::fs::read(doctor_said(dir.path())).unwrap()).unwrap();
        assert!(kept.contains_key("other events: missed relayed events"));
        let mut seen = Doctor::default();
        tell_red(
            dir.path(),
            "peer",
            &mut seen,
            &[gap("2026-12-31")],
            due * 4 + 1,
            &send,
        )
        .unwrap();
        assert_eq!(sent.borrow().len(), 2);
        assert_ne!(sent.borrow()[0].1, sent.borrow()[1].1);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn gap_receipts_survive_masking_restart_and_retry_without_muting_other_faults() {
        use serde_json::json;
        use std::cell::RefCell;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let gap = |at| {
            json!({"area":"events", "ok":false,
            "problem":format!("missed relayed events at {at}"),
            "says":"the relay dropped events", "actor":"agent-runnable"})
        };
        let mail = json!({"area":"mail", "ok":false, "says":"mail is off",
            "actor":"agent-runnable"});
        let outage = json!({"area":"events", "ok":false, "says":"the relay is unreachable",
            "problem":"hears no relayed events", "actor":"agent-runnable"});
        let sent = RefCell::new(Vec::new());
        let send = |fresh: &[String], _: Option<&str>| {
            sent.borrow_mut().extend_from_slice(fresh);
            Ok(())
        };
        let mut seen = Doctor::default();
        let lines = [gap(1), mail.clone()];
        assert!(
            tell_red(root, "peer", &mut seen, &lines, 0, &|_, _| Err(
                "offline".into()
            ))
            .is_err()
        );
        assert_eq!(seen, Doctor::default());
        assert!(!doctor_said(root).exists());
        tell_red(root, "peer", &mut seen, &lines, 0, &send).unwrap();
        assert_eq!(sent.borrow().len(), 2);
        let due = SAY_AGAIN.as_millis() as u64;
        for hour in 1..=4 {
            seen = serde_json::from_value(serde_json::to_value(&seen).unwrap()).unwrap();
            tell_red(root, "peer", &mut seen, &lines, due * hour, &send).unwrap();
        }
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("- events:"))
                .count(),
            1
        );
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("- mail:"))
                .count(),
            5
        );
        // A current outage can hide a historical gap, but cannot reset its receipt.
        tell_red(root, "peer", &mut seen, &[outage], due * 4 + 1, &send).unwrap();
        tell_red(root, "peer", &mut seen, &[gap(1)], due * 4 + 2, &send).unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            1
        );
        // Even a fresh peer-watch state adopts the fleet doctor's durable receipt.
        tell_red(
            root,
            "peer",
            &mut Doctor::default(),
            &[gap(1)],
            due * 4 + 3,
            &send,
        )
        .unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            1
        );
        tell_red(root, "peer", &mut seen, &[gap(2)], due * 4 + 4, &send).unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            2
        );
        let kept: BTreeMap<String, Value> =
            serde_json::from_slice(&std::fs::read(doctor_said(root)).unwrap()).unwrap();
        assert_eq!(
            kept.len(),
            2,
            "other copies' visible gaps keep their receipts"
        );

        let mut legacy: Doctor = serde_json::from_value(json!({
            "red":["events: missed relayed events"], "said_ms": 3
        }))
        .unwrap();
        tell_red(root, "legacy", &mut legacy, &[gap(3)], due, &send).unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            2
        );
        legacy = serde_json::from_value(json!({
            "red":["events: missed relayed events"], "said_ms": 2
        }))
        .unwrap();
        turned_red(
            &mut legacy,
            std::slice::from_ref(&mail),
            &Value::Null,
            due * 6,
        );
        tell_red(root, "earlier", &mut legacy, &[gap(3)], due, &send).unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            3
        );
        tell_red(
            root,
            "peer",
            &mut Doctor::default(),
            &[gap(1)],
            due * 5,
            &send,
        )
        .unwrap();
        assert_eq!(
            sent.borrow()
                .iter()
                .filter(|s| s.contains("dropped"))
                .count(),
            3
        );
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn a_gap_wake_interrupted_on_either_side_of_delivery_is_reconciled_once() {
        use serde_json::json;
        use std::cell::Cell;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        for legacy in [false, true] {
            for phase in ["before queue", "after queue", "confirmed"] {
                let delivered = phase != "before queue";
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let store = ouro_arc::ArcStore::open_bundle(root).unwrap();
                let mut gap = json!({"area":"events","ok":false,
                "problem": if legacy {"missed relayed events"} else {"missed relayed events at 7"},
                "says":"dropped 3 events"});
                let queue = |fresh: &[String], id: Option<&str>| {
                    let task = store.wake_task(
                        id.unwrap().into(),
                        "gap".into(),
                        fresh.join("\n"),
                        "family",
                        7,
                    );
                    match store.create_local_task(&task, None) {
                        Ok(_) | Err(ouro_arc::ArcError::AlreadyExists { .. }) => Ok(()),
                        Err(error) => Err(error.to_string()),
                    }
                };
                if phase == "confirmed" {
                    tell_red(
                        root,
                        "peer",
                        &mut Doctor::default(),
                        std::slice::from_ref(&gap),
                        7,
                        &queue,
                    )
                    .unwrap();
                } else {
                    let interrupted = catch_unwind(AssertUnwindSafe(|| {
                        tell_red(
                            root,
                            "peer",
                            &mut Doctor::default(),
                            std::slice::from_ref(&gap),
                            7,
                            &|fresh, id| {
                                if delivered {
                                    queue(fresh, id).unwrap();
                                }
                                panic!("synthetic restart");
                            },
                        )
                        .unwrap();
                    }));
                    assert!(interrupted.is_err());
                }
                gap["problem"] = json!("missed relayed events at 7");
                let retried = Cell::new(0);
                tell_red(
                    root,
                    "peer",
                    &mut Doctor::default(),
                    std::slice::from_ref(&gap),
                    8,
                    &|fresh, id| {
                        retried.set(retried.get() + 1);
                        queue(fresh, id)
                    },
                )
                .unwrap();
                assert_eq!(retried.get(), usize::from(!delivered));
                assert_eq!(store.list_scheduled_tasks().unwrap().len(), 1);
                tell_red(root, "peer", &mut Doctor::default(), &[gap], 9, &|_, _| {
                    panic!("a delivered gap cannot wake again")
                })
                .unwrap();
                assert_eq!(
                    std::fs::metadata(doctor_said(root))
                        .unwrap()
                        .modified()
                        .unwrap(),
                    std::time::UNIX_EPOCH
                );
                let stop = (Mutex::new(false), Condvar::new());
                let called = Cell::new(false);
                watch_own(root, &stop, Duration::from_millis(1), &mut || {
                    called.set(true);
                    *stop.0.lock().unwrap() = true;
                });
                assert!(
                    called.get(),
                    "a peer-only receipt cannot postpone the own doctor"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_failed_gap_reconciliation_still_delivers_an_unrelated_alert() {
        use serde_json::json;
        use std::cell::RefCell;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(ouro_arc::bundle_db_path(root), "not a database").unwrap();
        let key = "peer events: missed relayed events at 7";
        std::fs::write(
            doctor_said(root),
            json!({key:{
                "pending":true,"wake":"synthetic","at_ms":7,"says":"dropped events"
            }})
            .to_string(),
        )
        .unwrap();
        let lines = [
            json!({"area":"events","ok":false,"problem":"missed relayed events at 7","says":"dropped events"}),
            json!({"area":"mail","ok":false,"says":"mail is off"}),
        ];
        let sent = RefCell::new(Vec::new());
        let error = tell_red(
            root,
            "peer",
            &mut Doctor::default(),
            &lines,
            8,
            &|fresh, _| {
                sent.borrow_mut().extend_from_slice(fresh);
                Ok(())
            },
        );
        assert!(error.is_err());
        assert_eq!(sent.borrow().len(), 1);
        assert!(sent.borrow()[0].contains("- mail:"));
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
    fn a_missed_events_gap_is_never_said_twice_for_having_been_in_hand() {
        let gap = [
            json!({"area": "events", "ok": false, "says": "dropped events",
            "problem": "missed relayed events at 7"}),
        ];
        let owners = json!([{"area": "events", "problem": "missed relayed events at 7",
            "ref": "ops/relay", "status": "open", "until": ouro_arc::format_iso8601_utc(100_000)}]);
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        let said = [1, 50_000, 110_000, due + 110_000]
            .map(|at| !turned_red(&mut seen, &gap, &owners, at).is_empty());
        assert_eq!(said, [true, false, false, false]);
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

    /// The quarter hours at which the watch, reading `at(quarter)`, wakes the agent. What it
    /// remembers is saved and read back in between, as the daemon does.
    fn wakes(quarters: u64, at: impl Fn(u64) -> Vec<Value>) -> Vec<u64> {
        wakes_after(Doctor::default(), 0, quarters, at)
    }

    fn wakes_after(
        mut seen: Doctor,
        from: u64,
        to: u64,
        at: impl Fn(u64) -> Vec<Value>,
    ) -> Vec<u64> {
        (from..=to)
            .filter(|q| {
                let now_ms = q * 15 * 60_000;
                let woke = !turned_red(&mut seen, &at(*q), &Value::Null, now_ms).is_empty();
                seen.read_ms = Some(now_ms);
                let saved = serde_json::to_string(&seen).unwrap();
                seen = serde_json::from_str(&saved).unwrap();
                woke
            })
            .collect()
    }

    fn red(problem: &str) -> Value {
        json!({"area": "memory", "ok": false, "says": "pressure critical", "problem": problem,
            "actor": "agent-runnable"})
    }

    #[test]
    fn a_peers_line_that_comes_and_goes_for_one_problem_wakes_once() {
        let comes_and_goes = |q: u64| match q {
            0 | 4 | 14 | 20 => vec![red("memory_pressure")],
            _ => vec![],
        };
        assert_eq!(wakes(20, comes_and_goes), [0]);
        let another = |q: u64| match q {
            0 | 4 => vec![red("memory_pressure")],
            5 => vec![red("memory_swap")],
            _ => vec![],
        };
        assert_eq!(wakes(6, another), [0, 5]);
    }

    /// Seen on 2027-01-01: red at 12:08Z, green minutes later, red at 13:40Z and green again.
    #[test]
    fn work_waiting_for_another_machine_that_comes_and_goes_wakes_once() {
        use crate::heart::copies::{COPY_UNREADABLE, NOTES_OUT_OF_REACH};
        let waiting = |task: &str, machine: &str, problem: &str| {
            json!({"area": "waiting", "ok": false, "actor": "agent-runnable", "problem": problem,
                "says": format!("task `{task}` of {machine} waiting: this copy can't reach the \
                    bundle's git remote for the notes of the agent's other copies")})
        };
        let first = waiting("Bins", "machine_0a1b", NOTES_OUT_OF_REACH);
        // The next task that is due, of another machine, waits for the same reason.
        let second = waiting("Post", "old-mac", NOTES_OUT_OF_REACH);
        let key = |l: &Value| {
            let text = |k: &str| l[k].as_str().unwrap();
            problem(text("area"), l["problem"].as_str(), text("says"))
        };
        assert_eq!(key(&first), key(&second));
        let line = |q: u64| match q {
            0 => vec![first.clone()],
            6 => vec![second.clone()],
            _ => vec![],
        };
        assert_eq!(wakes(7, line), [0]);
        let other = |q: u64| match q {
            0 => vec![first.clone()],
            6 => vec![waiting("Bins", "machine_0a1b", COPY_UNREADABLE)],
            _ => vec![],
        };
        assert_eq!(wakes(7, other), [0, 6]);
    }

    #[test]
    fn a_peers_line_that_stayed_green_is_news_when_it_turns_red_again() {
        let returns = |back: u64| {
            move |q: u64| match q {
                0 => vec![red("memory_pressure")],
                q if q == back => vec![red("memory_pressure")],
                _ => vec![],
            }
        };
        // Green from the first quarter, so three hours end at the thirteenth.
        assert_eq!(wakes(12, returns(12)), [0]);
        assert_eq!(wakes(13, returns(13)), [0, 13]);
    }

    #[test]
    fn a_peers_line_that_keeps_coming_back_still_gets_its_reminder() {
        // Green when the six hours end, at quarter 24, and red at the next read.
        let odd = |q: u64| match q == 0 || q % 2 == 1 {
            true => vec![red("memory_pressure")],
            false => vec![],
        };
        assert_eq!(wakes(49, odd), [0, 25, 49]);
        let mut seen = Doctor::default();
        let due = SAY_AGAIN.as_millis() as u64;
        turned_red(&mut seen, &odd(0), &Value::Null, 0);
        turned_red(&mut seen, &[], &Value::Null, due - 1);
        let again = turned_red(&mut seen, &odd(1), &Value::Null, due);
        assert_eq!(again, ["- memory: red again, pressure critical."]);
    }

    #[test]
    fn a_new_problem_is_reminded_of_by_its_own_time() {
        // The first cleared at quarter 1, and the second came at quarter 10.
        let line = |q: u64| match q {
            0 => vec![red("memory_pressure")],
            10.. => vec![red("memory_swap")],
            _ => vec![],
        };
        assert_eq!(wakes(34, line), [0, 10, 34]);
    }

    #[test]
    fn an_area_that_could_not_be_read_does_not_start_a_lines_three_green_hours() {
        let line = |q: u64| match q {
            0 | 14 => vec![red("memory_pressure")],
            1..=12 => vec![json!({"area": "memory", "ok": true, "unread": true})],
            _ => vec![],
        };
        assert_eq!(wakes(14, line), [0]);
        // It cleared first, and then its area couldn't be read.
        let cleared = |q: u64| match q {
            0 | 15 => vec![red("memory_pressure")],
            2..=14 => vec![json!({"area": "memory", "ok": true, "unread": true})],
            _ => vec![],
        };
        assert_eq!(wakes(15, cleared), [0]);
    }

    #[test]
    fn each_message_and_send_a_peer_left_undone_is_news() {
        for (problem, says) in [
            (Some("sense_message_unanswered"), "nothing went back"),
            (Some("sense_sends_unconfirmed"), "it may not have arrived"),
            (Some("imessage_send_failing"), "sends fail"),
            (
                None,
                "the latest message came in 16 min ago and has no reply; its turn is still running",
            ),
            (
                None,
                "1 reply was sent with no delivery receipt, so people may not have them",
            ),
            (
                None,
                "sense-imessage has 3 consecutive outbound send failure(s)",
            ),
            (
                None,
                "3 sends to Teams failed in a row, so people on Teams aren't hearing back",
            ),
            (
                None,
                "3 mail sends failed in a row, so people aren't getting replies",
            ),
            (
                None,
                "3 sends to other agents failed in a row, so they aren't hearing from you",
            ),
            (
                None,
                "the latest delivery from another agent was refused (bad signature), so they \
                 can't reach you",
            ),
        ] {
            let line = |q: u64| match q % 2 {
                0 => vec![json!({"area": "chat", "ok": false, "says": says, "problem": problem})],
                _ => vec![],
            };
            assert_eq!(wakes(4, line), [0, 2, 4], "{says}");
        }
    }

    #[test]
    fn what_the_version_before_this_saved_is_not_told_again_or_lost() {
        let hour = 60 * 60_000;
        let id = warning_id("", "memory: memory_pressure");
        for notices in [
            json!({"memory: memory_pressure":
                {"id": id, "local_ms": hour, "pending": null, "after_ms": null}}),
            // From before each line had its own time.
            json!({}),
        ] {
            let saved = json!({"tried_ms": hour, "read_ms": hour, "error": null,
                "red": ["memory: memory_pressure"], "said_ms": hour, "legacy_gap_said_ms": null,
                "notices": notices, "unread": {}});
            let old = || serde_json::from_value::<Doctor>(saved.clone()).unwrap();
            let stays = |_| vec![red("memory_pressure")];
            assert_eq!(wakes_after(old(), 5, 29, stays), [28]);
            let back = |q: u64| match q {
                5 | 6 => vec![],
                _ => vec![red("memory_pressure")],
            };
            assert_eq!(wakes_after(old(), 5, 29, back), [28]);
        }
    }

    #[test]
    fn a_line_another_copy_told_of_while_it_was_green_here_is_not_news_when_it_is_back() {
        let minute = 60_000;
        let told = 60 * minute;
        let green_read = told + 30 * minute;
        let say = |line: Value, key: &str, now_ms: u64| {
            let heard = BTreeMap::from([(warning_id("other", key), told)]);
            let mut seen = Doctor::default();
            assert!(
                red_notices(&mut seen, &[], &Value::Null, green_read, "other", &heard).is_empty()
            );
            seen.read_ms = Some(green_read);
            !red_notices(&mut seen, &[line], &Value::Null, now_ms, "other", &heard).is_empty()
        };
        let quiet = told + STAYS_GREEN.as_millis() as u64;
        let pressure = "memory: memory_pressure";
        assert!(!say(red("memory_pressure"), pressure, quiet - 1));
        assert!(say(red("memory_pressure"), pressure, quiet));
        assert!(say(red("memory_swap"), pressure, quiet - 1));
        let unanswered = json!({"area": "chat", "ok": false, "says": "nothing went back",
            "problem": "sense_message_unanswered"});
        assert!(say(unanswered, "chat: sense_message_unanswered", quiet - 1));
    }

    #[test]
    fn a_line_in_hand_that_clears_and_returns_is_quiet_until_its_day_and_then_said_once() {
        let hour = 60 * 60_000;
        let owners = json!([{"area": "memory", "problem": "memory_pressure", "ref": "ops/memory",
            "status": "open", "until": ouro_arc::format_iso8601_utc(10 * hour)}]);
        for actor in ["agent-runnable", "human-required"] {
            let mut line = red("memory_pressure");
            line["actor"] = json!(actor);
            let mut seen = Doctor::default();
            let mut say = |is_red: bool, at: u64| {
                let lines = if is_red { vec![line.clone()] } else { vec![] };
                turned_red(&mut seen, &lines, &owners, at * hour)
            };
            assert_eq!(say(true, 1).len(), 1);
            assert!(say(false, 7).is_empty() && say(true, 8).is_empty());
            // Its day comes while it is green.
            assert!(say(false, 9).is_empty() && say(false, 10).is_empty());
            assert!(say(true, 11)[0].starts_with("- memory: red again, "));
            assert!(say(false, 12).is_empty() && say(true, 13).is_empty());
        }
    }
}
