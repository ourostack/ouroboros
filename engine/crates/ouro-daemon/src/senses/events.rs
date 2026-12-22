//! The events sense: what happens elsewhere, heard as one line per event in the events log
//! ([`ouro_arc::events_log_path`]), which event monitors (`schedule_task` with `on_event`) read.
//! Nothing here starts a turn: an event wakes the agent only when a monitor it set matches it.
//!
//! Webhooks (GitHub, App Store Connect) reach the agent through the event relay, a Cloudflare
//! Worker in `ourostack/ouro-work-substrate` (`apps/event-relay`) that verifies each webhook and
//! holds it until the daemon takes it, so none is lost while the Mac sleeps or the daemon
//! restarts. [`spawn_relay`] long-polls it. Each pull acknowledges the ones before it, and the
//! cursor is kept in `ouro.db` only after the lines are written, so a crash between the two
//! repeats an event (skipped by its id) rather than losing it. App Store events are also kept in
//! `flight_events`, so the agent can look up an app's state instead of remembering it.
//!
//! `agent.json`: `"senses": {"events": {"enabled": true, "relay": "https://events.ouro.bot"}}`.
//! The pull token is read from `tokenFile`, by default `~/.ouro-cli/v2/<agent>/events-token`.
//!
//! With `"tailscale": true` it also follows the tailnet through `tailscale debug watch-ipn`, which
//! streams a netmap whenever one changes, and writes `tailscale <peer> online|offline` when a
//! peer's state flips. It keeps the last state it saw, so a change while the daemon was down is
//! still heard when it starts.

use crate::Daemon;
use ouro_core::telemetry::{Level, TelemetryEvent};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Where the relay cursor is kept in `ouro.db`.
const KIND_EVENT_RELAY: &str = "event_relay";
/// The events log is moved aside to `events.log.1` once it is this long.
const ROTATE_BYTES: u64 = 8 * 1024 * 1024;
/// How long one pull waits for an event before it asks again.
const PULL_WAIT_SECONDS: u64 = 25;
/// Event ids remembered, so an event pulled twice is written once.
const REMEMBERED_IDS: usize = 200;

/// Appends `lines` to the events log, one per line, moving a long log aside first.
pub fn append(bundle_root: &Path, lines: &[String]) -> std::io::Result<()> {
    let path = ouro_arc::events_log_path(bundle_root);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_BYTES) {
        std::fs::rename(&path, path.with_extension("log.1"))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let text: String = lines
        .iter()
        .map(|l| format!("{}\n", l.replace(['\n', '\r'], " ")))
        .collect();
    file.write_all(text.as_bytes())
}

fn s<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    path.iter()
        .try_fold(v, |v, key| v.get(*key))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// One readable line for a relayed event: `<source> <subject> <what happened>`.
pub fn line(event: &Value) -> String {
    let kind = s(event, &["type"]);
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let words = match s(event, &["source"]) {
        "github" => github(kind, payload),
        "appstore" => appstore(event, kind, payload),
        other => format!("{other} {kind}"),
    };
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn github(kind: &str, p: &Value) -> String {
    let repo = s(p, &["repository", "full_name"]);
    let action = s(p, &["action"]);
    let number = |v: &Value| v.get("number").and_then(Value::as_u64);
    // The pull requests a check or run belongs to, or else its branch.
    let on = |item: &Value| {
        let prs: Vec<String> = item
            .get("pull_requests")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(number)
                    .map(|n| format!("#{n}"))
                    .collect()
            })
            .unwrap_or_default();
        if prs.is_empty() {
            format!("{repo}@{}", s(item, &["head_branch"]))
        } else {
            format!("{repo}{}", prs.join(","))
        }
    };
    let outcome = |item: &Value| {
        let conclusion = s(item, &["conclusion"]);
        if conclusion.is_empty() {
            s(item, &["status"]).to_string()
        } else {
            conclusion.to_string()
        }
    };
    match kind {
        "pull_request" => {
            let pr = &p["pull_request"];
            let merged = pr.get("merged").and_then(Value::as_bool) == Some(true);
            let what = if action == "closed" && merged {
                "closed merged"
            } else {
                action
            };
            format!(
                "github {repo}#{} pull_request {what} \"{}\"",
                number(p).unwrap_or_default(),
                s(pr, &["title"])
            )
        }
        "check_suite" => {
            let suite = &p["check_suite"];
            format!(
                "github {} check_suite {action} {} {}",
                on(suite),
                outcome(suite),
                s(suite, &["app", "slug"])
            )
        }
        "check_run" => {
            let run = &p["check_run"];
            let suite = &run["check_suite"];
            let mut subject = on(run);
            if subject.ends_with('@') {
                subject = on(suite);
            }
            format!(
                "github {subject} check_run {action} {} \"{}\"",
                outcome(run),
                s(run, &["name"])
            )
        }
        "workflow_run" => {
            let run = &p["workflow_run"];
            format!(
                "github {} workflow_run {action} {} \"{}\"",
                on(run),
                outcome(run),
                s(run, &["name"])
            )
        }
        "pull_request_review" => format!(
            "github {repo}#{} pull_request_review {action} {} by {}",
            number(&p["pull_request"]).unwrap_or_default(),
            s(p, &["review", "state"]),
            s(p, &["review", "user", "login"])
        ),
        "issue_comment" | "issues" => format!(
            "github {repo}#{} {kind} {action} by {}",
            number(&p["issue"]).unwrap_or_default(),
            s(p, &["sender", "login"])
        ),
        "push" => format!(
            "github {repo}@{} push by {}",
            s(p, &["ref"]).trim_start_matches("refs/heads/"),
            s(p, &["pusher", "name"])
        ),
        _ => format!("github {repo} {kind} {action}"),
    }
}

fn appstore(event: &Value, kind: &str, p: &Value) -> String {
    let app = s(event, &["query", "app"]);
    // Apple names the states differently per event type: `newValue`, `newState`,
    // `newExternalBuildState`. Some events give only the new one, and some neither.
    let state = |prefix: &str| {
        p["data"]["attributes"]
            .as_object()
            .and_then(|attrs| attrs.iter().find(|(key, _)| key.starts_with(prefix)))
            .and_then(|(_, value)| value.as_str())
    };
    let change = state("new").map_or_else(String::new, |new| {
        format!("{} -> {new}", state("old").unwrap_or_default())
    });
    format!(
        "appstore {} {kind} {change}",
        if app.is_empty() { "app" } else { app }
    )
}

/// Where `agent.json` points the relay, and the token it pulls with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relay {
    pub url: String,
    pub agent: String,
    pub token_file: PathBuf,
}

impl Relay {
    /// The relay `daemon`'s bundle sets up, if the events sense is on and names one.
    pub fn of(daemon: &Daemon) -> Option<Self> {
        let agent = &daemon.bundle().agent;
        let sense = agent.senses.get("events").filter(|s| s.enabled)?;
        let url = sense.settings.get("relay")?.as_str()?.trim_end_matches('/');
        let token_file = match sense.settings.get("tokenFile").and_then(Value::as_str) {
            Some(path) => PathBuf::from(path),
            None => std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)?
                .join(".ouro-cli/v2")
                .join(&agent.name)
                .join("events-token"),
        };
        Some(Self {
            url: url.to_string(),
            agent: agent.name.clone(),
            token_file,
        })
    }
}

/// Takes the events waiting at the relay (holding up to `wait_seconds` for one), writes their
/// lines to the events log and keeps the cursor. Returns how many lines it wrote.
pub fn pull(daemon: &Daemon, relay: &Relay, wait_seconds: u64) -> Result<usize, String> {
    let token = std::fs::read_to_string(&relay.token_file)
        .map_err(|e| format!("events token `{}`: {e}", relay.token_file.display()))?;
    let arc = daemon.arc_store().map_err(|e| e.to_string())?;
    let record = arc
        .get_record(KIND_EVENT_RELAY, "cursor")
        .map_err(|e| e.to_string())?;
    let kept = record
        .as_ref()
        .map_or_else(|| json!({}), |r| r.body.clone());
    let after = kept["cursor"].as_u64().unwrap_or(0);
    let mut ids: Vec<String> = kept["ids"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let url = format!(
        "{}/v1/events/{}?after={after}&wait={wait_seconds}",
        relay.url, relay.agent
    );
    let body: Value = ureq::get(&url)
        .set("Authorization", &format!("Bearer {}", token.trim()))
        .timeout(Duration::from_secs(wait_seconds + 15))
        .call()
        .map_err(|e| format!("event relay: {e}"))?
        .into_string()
        .map_err(|e| format!("event relay: {e}"))
        .and_then(|text| serde_json::from_str(&text).map_err(|e| format!("event relay: {e}")))?;
    let events = body["events"].as_array().cloned().unwrap_or_default();
    let fresh: Vec<&Value> = events
        .iter()
        .filter(|e| !ids.iter().any(|id| Some(id.as_str()) == e["id"].as_str()))
        .collect();
    let lines: Vec<String> = fresh.iter().map(|e| line(e)).collect();
    append(daemon.bundle().root(), &lines).map_err(|e| format!("events log: {e}"))?;
    ids.extend(
        fresh
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_string)),
    );
    let over = ids.len().saturating_sub(REMEMBERED_IDS);
    ids.drain(..over);
    let cursor = body["cursor"].as_u64().unwrap_or(after).max(after);
    let body = json!({"cursor": cursor, "ids": ids});
    arc.transaction(|tx| {
        // App Store events are the only record of a state change, so they are kept in the flight
        // record, once: with the cursor, or not at all. GitHub's thousands a day are not.
        for (event, line) in fresh.iter().zip(&lines) {
            if event["source"] == "appstore" {
                let at_ms = event["received_at_ms"].as_u64().unwrap_or_default();
                tx.append_flight_event(
                    &ouro_arc::day_from_ms(at_ms),
                    &json!({"event": "appstore", "line": line, "id": event["id"], "at_ms": at_ms, "payload": event["payload"]}),
                )?;
            }
        }
        match &record {
            Some(r) => tx.cas_update(KIND_EVENT_RELAY, "cursor", r.generation, &body),
            None => tx.put_record(KIND_EVENT_RELAY, "cursor", &body),
        }
    })
    .map_err(|e| e.to_string())?;
    if !lines.is_empty() {
        let now_ms = daemon.clock().now_ms();
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("senses", "events_relayed", Level::Info, now_ms)
                .attr("count", lines.len()),
        );
    }
    Ok(lines.len())
}

/// Long-polls the relay on a thread of its own until `stop` is set, if the bundle sets one up.
/// A failed pull is reported once and tried again, waiting longer each time up to a minute.
pub fn spawn_relay(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let Some(relay) = Relay::of(&daemon) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("ouro-event-relay".into())
        .spawn(move || {
            let mut backoff = Duration::ZERO;
            let mut failing = false;
            loop {
                if wait_stopped(&stop, backoff) {
                    return;
                }
                match pull(&daemon, &relay, PULL_WAIT_SECONDS) {
                    Ok(_) => {
                        backoff = Duration::ZERO;
                        failing = false;
                    }
                    Err(error) => {
                        if !failing {
                            let now_ms = daemon.clock().now_ms();
                            daemon.telemetry_sink().emit(
                                TelemetryEvent::new(
                                    "senses",
                                    "events_relay_failed",
                                    Level::Warn,
                                    now_ms,
                                )
                                .attr("error", daemon.redactor().redact(&error)),
                            );
                        }
                        failing = true;
                        backoff =
                            (backoff * 2).clamp(Duration::from_secs(5), Duration::from_secs(60));
                    }
                }
            }
        });
}

/// The `tailscale` command the events sense runs, if `senses.events.tailscale` is on: `true`
/// runs `tailscale` from `PATH`, a string names the binary.
pub fn tailscale_command(daemon: &Daemon) -> Option<String> {
    let sense = daemon
        .bundle()
        .agent
        .senses
        .get("events")
        .filter(|s| s.enabled)?;
    match sense.settings.get("tailscale")? {
        Value::Bool(true) => Some("tailscale".to_string()),
        Value::String(path) if !path.is_empty() => Some(path.clone()),
        _ => None,
    }
}

/// The lines for the peers whose online state changed between `known` and the netmap in
/// `message` (a `tailscale debug watch-ipn` message), updating `known`. Peers seen for the first
/// time are only remembered: a first netmap is the starting point, not a change.
pub fn peer_changes(known: &mut BTreeMap<String, bool>, message: &Value) -> Vec<String> {
    let Some(peers) = message.pointer("/NetMap/Peers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for peer in peers {
        let name = s(peer, &["Name"]).split('.').next().unwrap_or_default();
        let Some(online) = peer.get("Online").and_then(Value::as_bool) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if known
            .insert(name.to_string(), online)
            .is_some_and(|was| was != online)
        {
            let state = if online { "online" } else { "offline" };
            lines.push(format!("tailscale {name} {state}"));
        }
    }
    lines
}

/// What a watch last saw, kept in `state/events/<name>.json`, so a daemon restart neither repeats
/// a change nor misses one that happened while it was down.
pub(crate) fn remembered<T: serde::de::DeserializeOwned + Default>(root: &Path, name: &str) -> T {
    std::fs::read_to_string(remembered_path(root, name))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Keeps what a watch saw, for [`remembered`].
pub(crate) fn remember(
    root: &Path,
    name: &str,
    seen: &impl serde::Serialize,
) -> std::io::Result<()> {
    let path = remembered_path(root, name);
    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    std::fs::write(path, serde_json::to_string(seen)?)
}

fn remembered_path(root: &Path, name: &str) -> PathBuf {
    root.join("state/events").join(format!("{name}.json"))
}

/// The tailnet watch's name for what it remembers: each peer's last online state.
pub(crate) const TAILNET: &str = "tailscale-peers";

/// Reads `tailscale debug watch-ipn` output from `from` until it ends, writing a line to the
/// events log for each peer that goes online or offline.
pub fn hear_tailscale(daemon: &Daemon, from: impl std::io::Read) -> std::io::Result<()> {
    let root = daemon.bundle().root();
    let mut reader = std::io::BufReader::new(from);
    // Tailscale says "Connected." on stderr before its JSON messages; a first line that isn't
    // JSON is dropped wherever it shows up.
    let mut first = String::new();
    std::io::BufRead::read_line(&mut reader, &mut first)?;
    if !first.trim_start().starts_with('{') {
        first.clear();
    }
    let reader = std::io::Read::chain(std::io::Cursor::new(first), reader);
    let mut known: BTreeMap<String, bool> = remembered(root, TAILNET);
    for message in serde_json::Deserializer::from_reader(reader).into_iter::<Value>() {
        let message = message.map_err(std::io::Error::other)?;
        let before = known.clone();
        let lines = peer_changes(&mut known, &message);
        append(root, &lines)?;
        if known != before {
            remember(root, TAILNET, &known)?;
        }
    }
    Ok(())
}

/// Runs `tailscale debug watch-ipn` on a thread of its own until `stop` is set, if the bundle
/// turns it on, starting it again five seconds after it ends.
pub fn spawn_tailscale(daemon: Arc<Daemon>, stop: Arc<(Mutex<bool>, Condvar)>) {
    let Some(command) = tailscale_command(&daemon) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("ouro-tailscale".into())
        .spawn(move || {
            let mut pause = Duration::ZERO;
            loop {
                if wait_stopped(&stop, pause) {
                    return;
                }
                pause = Duration::from_secs(5);
                let child = std::process::Command::new(&command)
                    .args(["debug", "watch-ipn", "--initial"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                let mut child = match child {
                    Ok(child) => child,
                    Err(error) => {
                        tailscale_failed(&daemon, &error.to_string());
                        continue;
                    }
                };
                let stdout = child.stdout.take();
                let reader = {
                    let daemon = Arc::clone(&daemon);
                    std::thread::spawn(move || {
                        stdout.map_or(Ok(()), |out| hear_tailscale(&daemon, out))
                    })
                };
                while !matches!(child.try_wait(), Ok(Some(_))) {
                    if wait_stopped(&stop, Duration::from_millis(500)) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
                if let Ok(Err(error)) = reader.join() {
                    tailscale_failed(&daemon, &error.to_string());
                }
            }
        });
}

fn tailscale_failed(daemon: &Daemon, error: &str) {
    let now_ms = daemon.clock().now_ms();
    daemon.telemetry_sink().emit(
        TelemetryEvent::new("senses", "events_tailscale_failed", Level::Warn, now_ms)
            .attr("error", daemon.redactor().redact(error)),
    );
}

/// Waits up to `wait` for `stop`, saying whether it was set.
pub(crate) fn wait_stopped(stop: &(Mutex<bool>, Condvar), wait: Duration) -> bool {
    let (lock, cvar) = stop;
    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    let (guard, _) = cvar
        .wait_timeout_while(guard, wait, |stopped| !*stopped)
        .unwrap_or_else(PoisonError::into_inner);
    *guard
}
