//! Peers watch peers: every agent checks that the A2A peers in its peers file still answer, so
//! a machine that goes dark is noticed within minutes by an agent on another machine, not only
//! by checks that run on the dark machine itself.
//!
//! Each minute it asks every peer with a `url` for its agent card. A peer that misses
//! [`DARK_AFTER`] checks in a row is dark: the events log gets `a2a <peer> dark <machine>`, and the
//! agent is woken at once by a one-shot scheduled task that names the machine and how to bring
//! it back. When the peer answers again the log gets `a2a <peer> back <machine>`. What it last saw
//! is kept in `state/events/a2a-peers.json`, so a restart neither repeats a wake nor misses one.
//! It is on whenever the bundle has an A2A peers file; there is nothing to set.

use crate::Daemon;
use crate::senses::events::{TAILNET, append, remember, remembered};
use ouro_arc::ScheduledTask;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{OsRng, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often each peer is asked.
pub const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Missed checks in a row before a peer is dark: about three minutes.
pub const DARK_AFTER: u32 = 3;
/// What this watch remembers, beside the tailnet watch's.
const A2A: &str = "a2a-peers";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// The machine its last good card named.
    pub machine: Option<String>,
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

/// The peers in `<state>/senses/a2a/peers.json` that have a direct `url`. A peer reached only
/// through a relay has no machine of its own to check.
pub fn peers(bundle_root: &Path) -> Vec<Peer> {
    let path = bundle_root.join("state/senses/a2a/peers.json");
    let Some(value) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Vec::new();
    };
    let list = value.get("peers").unwrap_or(&value);
    let mut known: BTreeMap<String, Seen> = remembered(bundle_root, A2A);
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let raw = ["url", "directUrl", "direct_url"]
                .iter()
                .find_map(|k| p.get(*k).and_then(Value::as_str))?;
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

/// The event line for one check of `peer`, if its state flipped, updating `seen`.
pub fn observe(seen: &mut Seen, peer: &Peer, answered: bool) -> Option<String> {
    if answered {
        seen.misses = 0;
        return std::mem::take(&mut seen.dark)
            .then(|| format!("a2a {} back {}", peer.name, peer.host));
    }
    seen.misses = seen.misses.saturating_add(1);
    if seen.misses >= DARK_AFTER && !seen.dark {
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

/// [`has_kvm`] by this machine's `housesitter`: where its deploy puts it, since the scheduled
/// doctor's `PATH` lacks `~/.local/bin`, or else on `PATH`.
pub fn kvm_here(host: &str) -> bool {
    let deployed = std::env::home_dir().map(|h| h.join(".local/bin/housesitter"));
    let bin = deployed.filter(|p| p.exists());
    has_kvm(
        &bin.unwrap_or_else(|| "housesitter".into()),
        host,
        PROBE_TIMEOUT,
    )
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
            "{host} is still on the tailnet, so the machine is up and its agent is not: ssh in \
             and restart the agent's daemon."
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
         {url} still reaches them."
    )
}

/// What the agent is told when `peer` goes dark, with how to bring it back ([`recovery`]).
pub fn dark_prompt(peer: &Peer, why: &str, recovery: &str) -> String {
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
        mins = DARK_AFTER as u64 * CHECK_EVERY.as_secs() / 60,
        url = peer.card_url,
    )
}

/// Checks every peer once with `probe` (`Ok` when its card answered), writes the lines for
/// those that flipped, wakes the agent for each that went dark (`kvm` as in [`recovery`]) and
/// keeps what it saw. Returns the lines written.
pub fn check(
    daemon: &Daemon,
    probe: &dyn Fn(&Peer) -> Result<Value, String>,
    kvm: &dyn Fn(&str) -> bool,
) -> std::io::Result<Vec<String>> {
    let root = daemon.bundle().root();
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
        }
        let Some(line) = observe(seen, &peer, result.is_ok()) else {
            continue;
        };
        if seen.dark {
            let why = result.err().unwrap_or_default();
            let how = recovery(&peer.host, tailnet.get(&peer.host).copied(), kvm);
            wake(daemon, &peer, &why, &how)?;
        }
        lines.push(line);
    }
    append(root, &lines)?;
    if known != before {
        remember(root, A2A, &known)?;
    }
    Ok(lines)
}

fn wake(daemon: &Daemon, peer: &Peer, why: &str, how: &str) -> std::io::Result<()> {
    let now_ms = daemon.clock().now_ms();
    let task = ScheduledTask {
        id: format!("task-{now_ms}-{}", random_hex(&OsRng, 4)),
        title: format!("{} on {} is dark", peer.name, peer.host),
        prompt: dark_prompt(peer, &daemon.redactor().redact(why), how),
        schedule: ouro_arc::format_iso8601_utc(now_ms),
        next_run_ms: Some(now_ms),
        last_run_ms: None,
        enabled: true,
        one_shot: true,
        target_sense: None,
        target_conversation_id: None,
        created_by_session: None,
        status: "active".into(),
        claim_token: None,
        claimed_at_ms: None,
        created_at_ms: Some(now_ms),
        trust: Some("family".into()),
    };
    let arc = daemon.arc_store().map_err(std::io::Error::other)?;
    arc.create_scheduled_task(&task)
        .map_err(std::io::Error::other)?;
    daemon.mark_snapshots_dirty();
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("senses", "a2a_peer_dark", Level::Warn, now_ms)
            .attr("peer", peer.name.clone())
            .attr("host", peer.host.clone()),
    );
    Ok(())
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

/// Checks the peers every [`CHECK_EVERY`] on a thread of its own until `stop` is set.
pub fn spawn(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let _ = std::thread::Builder::new()
        .name("ouro-peer-watch".into())
        .spawn(move || {
            while !crate::senses::events::wait_stopped(&stop, CHECK_EVERY) {
                if let Err(error) = check(&daemon, &probe_card, &kvm_here) {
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
/// null when the card can't settle that, `error` says why a peer didn't answer and `fix` how to
/// bring back a dark one ([`recovery`]). `None` when the A2A sense is off, since then there are no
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
    let list: Vec<Value> = peers(root)
        .into_iter()
        .map(|p| {
            let dark = known.get(&p.name).is_some_and(|s| s.dark);
            let card = if dark { Ok(Value::Null) } else { probe(&p) };
            let there = card.as_ref().ok();
            let there = there.and_then(|c| c["metadata"]["ouro"]["machineId"].as_str());
            serde_json::json!({
                "name": p.name, "host": p.host, "dark": dark,
                "elsewhere": there.zip(here).map(|(there, here)| there != here),
                "fix": dark.then(|| recovery(&p.host, tailnet.get(&p.host).copied(), kvm)),
                "error": card.err().map(|e| daemon.redactor().redact(&e)),
            })
        })
        .collect();
    Some(serde_json::json!({ "peers": list }))
}
