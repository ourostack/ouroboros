//! The events sense: what happens elsewhere, heard as one line per event in the events log
//! ([`ouro_arc::events_log_path`]), which event monitors (`schedule_task` with `on_event`) read.
//! Nothing here starts a turn: an event wakes the agent only when a monitor it set matches it.
//!
//! Webhooks (GitHub, App Store Connect) reach the agent through the event relay, a Cloudflare
//! Worker in `ourostack/ouro-work-substrate` (`apps/event-relay`) that verifies each webhook and
//! keeps it for days, so none is lost while the Mac sleeps or the daemon restarts.
//! [`spawn_relay`] long-polls it. Each machine the agent runs on has a cursor of its own, so each
//! hears every event. The cursor is kept in `ouro.db` only after the lines are written, so a crash
//! between the two repeats an event (skipped by its id) rather than losing it. An event that comes
//! late says when the relay got it ([`undated`]), and wakes only monitors that were set by then.
//! App Store events are also kept in `flight_events`, so the agent can look up an app's state
//! instead of remembering it. A monitor due to expire waits until this machine has heard
//! everything up to its expiry, unless pulls keep failing. [`doctor`] turns red when they do.
//!
//! `agent.json`: `"senses": {"events": {"enabled": true, "relay": "https://events.ouro.bot"}}`.
//! The pull token is read from `tokenFile`, by default `~/.ouro-cli/v2/<agent>/events-token`.
//!
//! With `"tailscale": true` it also follows the tailnet through `tailscale debug watch-ipn`, which
//! streams a netmap whenever one changes, and writes `tailscale <peer> online|offline` when a
//! peer's state flips. It keeps the last state it saw, so a change while the daemon was down is
//! still heard when it starts.

use crate::Daemon;
use ouro_arc::{ArcStore, format_iso8601_utc, parse_iso8601_utc_ms};
use ouro_core::telemetry::{Level, TelemetryEvent};
use regex_syntax::hir::{Hir, HirKind, Look, literal::Extractor};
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
// 10 s: every-mac-hears-events lane 2026-12-23, over the seconds a live event takes and the two
// clocks may differ by; guess.
/// An event the relay got longer ago than this is marked late in the events log.
const LATE_MS: u64 = 10_000;
// 10 min: every-mac-hears-events lane 2026-12-23, ten of the longest waits between failed pulls,
// so a short network drop alarms nobody; guess.
/// When pulls have failed for this long, [`doctor`] says this machine is deaf.
const DEAF_AFTER_MS: u64 = 10 * 60_000;
// 3 min: every-mac-hears-events lane 2026-12-23, over the 100 s a pull and the wait before it can
// take; guess.
/// Failed pulls further apart than this are two failures, with sleep or a stopped daemon between.
const ONE_FAILURE_MS: u64 = 3 * 60_000;
// 1 day: every-mac-hears-events lane 2026-12-23, so a gap found overnight is still there to read
// in the morning; guess.
/// How long [`doctor`] tells of events the relay dropped before this machine asked for them.
const GAP_TOLD_MS: u64 = 24 * 60 * 60_000;
pub const MISSED_EVENTS: &str = "missed relayed events";

/// A historical loss, not an outage that another reminder can repair.
pub fn is_gap(area: &str, problem: Option<&str>) -> bool {
    area == "events"
        && problem
            .is_some_and(|p| p == MISSED_EVENTS || p.starts_with(&format!("{MISSED_EVENTS} at ")))
}
/// What a late event's line ends with, before the time the relay got it.
const LATE: &str = " (late, from ";

/// Appends `lines` to the events log, one per line, moving a long log aside first.
pub fn append(bundle_root: &Path, lines: &[String]) -> std::io::Result<()> {
    let path = ouro_arc::events_log_path(bundle_root);
    if let Some(dir) = path.parent() {
        ouro_core::private_files::create_dir(dir)?;
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_BYTES) {
        std::fs::rename(&path, path.with_extension("log.1"))?;
    }
    let mut file = ouro_core::private_files::options()
        .create(true)
        .append(true)
        .open(&path)?;
    let text: String = lines
        .iter()
        .map(|l| format!("{}\n", l.replace(['\n', '\r'], " ")))
        .collect();
    file.write_all(text.as_bytes())
}

// 16 MiB: twice ROTATE_BYTES, chosen with the Node program's `ouro event submit`, so this only happens
// where the daemon writes no events itself and the two never move the log at the same moment.
/// [`add_once`] moves the log aside once it is this long.
const SUBMITTED_ROTATE_BYTES: u64 = 2 * ROTATE_BYTES;

/// An event somebody submitted, as one line. One that ends like a late event would wake no watch
/// set since, so it can't.
pub fn submitted(text: &str) -> String {
    let mut line = String::new();
    let mut gap = false;
    for c in text.chars() {
        // What JavaScript's \s matches: the Node program writes the same line for a retry.
        let space = (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
        if !space {
            line.push(c);
        } else if !gap {
            line.push(' ');
        }
        gap = space;
    }
    line.replace("(late, from ", "(late from ")
}

/// Adds `line` to the events log unless it is already there, also in the one moved aside, as after
/// a retry; says whether it was added. It needs no daemon: one that is down reads it when it starts.
pub fn add_once(bundle_root: &Path, line: &str) -> std::io::Result<bool> {
    let path = ouro_arc::events_log_path(bundle_root);
    let aside = path.with_extension("log.1");
    let read = |file: &Path| match std::fs::read(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        read => read,
    };
    let current = read(&path)?;
    // The last piece has no line end, so it is only half a line.
    let has = |log: &[u8]| {
        let mut lines: Vec<_> = log.split(|b| *b == b'\n').collect();
        lines.pop();
        lines.contains(&line.as_bytes())
    };
    if has(&current) || has(&read(&aside)?) {
        return Ok(false);
    }
    if let Some(dir) = path.parent() {
        ouro_core::private_files::create_dir(dir)?;
    }
    if current.len() as u64 >= SUBMITTED_ROTATE_BYTES {
        std::fs::rename(&path, &aside)?;
    }
    // A crash can leave half a line, which would swallow this one.
    let half = !current.is_empty() && !current.ends_with(b"\n");
    let text = format!("{}{line}\n", if half { "\n" } else { "" });
    ouro_core::private_files::options()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(text.as_bytes())?;
    Ok(true)
}

fn stored_gaps(kept: &Value) -> Vec<Value> {
    kept["gaps"].as_array().cloned().unwrap_or_else(|| {
        kept["gap"]
            .is_object()
            .then(|| kept["gap"].clone())
            .into_iter()
            .collect()
    })
}

/// All visible losses, so two gaps between doctor reads are both noticed.
pub fn doctor_lines(report: &Value) -> Vec<Value> {
    let mut lines = Vec::new();
    if !is_gap("events", report["problem"].as_str()) {
        let mut current = report.clone();
        if let Some(current) = current.as_object_mut() {
            current.remove("gaps");
        }
        lines.push(current);
    }
    lines.extend(report["gaps"].as_array().into_iter().flatten().cloned());
    // Reports from versions before gaps were listed still carry their one gap.
    if lines.is_empty() {
        lines.push(report.clone());
    }
    lines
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

/// The pull token. One that can't go in a header is refused here, because the HTTP client would
/// print it in its error.
fn token(relay: &Relay) -> Result<String, String> {
    let file = relay.token_file.display();
    let text = std::fs::read_to_string(&relay.token_file)
        .map_err(|e| format!("events token `{file}`: {e}"))?;
    let token = text.trim();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "events token `{file}`: it isn't one word of plain characters"
        ));
    }
    Ok(token.to_string())
}

/// Asks the relay for the events after `after`, holding up to `wait_seconds` for one.
fn ask(relay: &Relay, after: u64, wait_seconds: u64) -> Result<Value, String> {
    let url = format!(
        "{}/v1/events/{}?after={after}&wait={wait_seconds}",
        relay.url, relay.agent
    );
    relay_get(&url, &token(relay)?, Duration::from_secs(wait_seconds + 15))
}

fn relay_get(url: &str, token: &str, timeout: Duration) -> Result<Value, String> {
    ureq::get(url)
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(timeout)
        .call()
        .map_err(|e| format!("event relay: {e}"))?
        .into_string()
        .map_err(|e| format!("event relay: {e}"))
        .and_then(|text| serde_json::from_str(&text).map_err(|e| format!("event relay: {e}")))
}

const RELAY_SOURCES: [&str; 3] = ["github", "appstore", "desk"];

fn repository_name(name: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    name.split_once('/')
        .is_some_and(|(owner, repo)| part(owner) && part(repo))
}

/// A prefix like `github org/app` could also match `org/app-tools`. Require the end of
/// the repository field on every branch, before a PR or issue, a ref, or the event kind.
fn github_repository(starts: &[regex_syntax::hir::literal::Literal]) -> Option<String> {
    let mut names = starts.iter().map(|start| {
        let (_, subject) = std::str::from_utf8(start.as_bytes())
            .ok()?
            .split_once(' ')?;
        let name = &subject[..subject.find(['#', '@', ' '])?];
        repository_name(name).then_some(name)
    });
    let name = names.next()??;
    names
        .all(|n| n.is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .then(|| name.to_owned())
}

/// `line` joins fields with one space. For prefix extraction only, `\s` and `\s+` at a
/// field boundary therefore mean the same thing as a space. Optional separators don't.
fn joined_fields(hir: &Hir, whitespace: &Hir) -> Hir {
    let join = |part: &Hir| joined_fields(part, whitespace);
    match hir.kind() {
        HirKind::Class(_) if hir == whitespace => Hir::literal(*b" "),
        HirKind::Capture(group) => join(&group.sub),
        HirKind::Concat(parts) => Hir::concat(parts.iter().map(join).collect()),
        HirKind::Alternation(parts) => Hir::alternation(parts.iter().map(join).collect()),
        HirKind::Repetition(rep) if rep.min == 1 => {
            let unit = join(&rep.sub);
            if unit == Hir::literal(*b" ") {
                unit
            } else {
                Hir::repetition(rep.with(unit))
            }
        }
        _ => hir.clone(),
    }
}

/// The relay source whose lines `pattern` is for: the one name that all it can match begins with.
/// `desk` can also be a machine or a word in a subject, so it counts only at the line's start.
pub(crate) fn relay_source(pattern: &str) -> Option<(&'static str, Option<String>)> {
    // Names are compared without case below. Spelled out, `(?i)` is too many literals to read.
    let hir = regex_syntax::parse(pattern.trim_start_matches("(?i)")).ok()?;
    let anchored = hir.properties().look_set_prefix().contains(Look::Start);
    let starts = Extractor::new().extract(&hir);
    let starts = starts.literals()?;
    let mut sources = starts.iter().map(|start| {
        let start = std::str::from_utf8(start.as_bytes()).ok()?;
        let name = start.split(' ').next()?.to_ascii_lowercase();
        RELAY_SOURCES.into_iter().find(|s| *s == name)
    });
    let source = sources.next()??;
    if !sources.all(|s| s == Some(source)) || (!anchored && source == "desk") {
        return None;
    }
    let repository = if source == "github" {
        github_repository(starts).or_else(|| {
            let fields = joined_fields(&hir, &regex_syntax::parse(r"\s").ok()?);
            github_repository(Extractor::new().extract(&fields).literals()?)
        })
    } else {
        None
    };
    Some((source, repository))
}

#[derive(Debug, PartialEq)]
pub(crate) enum Coverage {
    Ready,
    MissingSource,
    UnknownRepositories,
    MissingRepository(String),
}

fn listed(relay: &Relay, token: &str, name: &str, timeout: Duration) -> Option<bool> {
    let url = format!("{}/v1/agents/{}/sources", relay.url, relay.agent);
    lists(&relay_get(&url, token, timeout).ok()?, &relay.agent, name)
}

/// Only a complete list for this agent can rule out a repository. Older relays have no route.
fn lists(reply: &Value, agent: &str, name: &str) -> Option<bool> {
    if reply["agent"].as_str()? != agent || reply["github"]["configured"] != true {
        return None;
    }
    let mut found = false;
    for entry in reply["github"]["repositories"].as_array()? {
        let repo = entry.as_str().filter(|r| repository_name(r))?;
        found |= repo.eq_ignore_ascii_case(name);
    }
    Some(found)
}

/// Whether the relay takes `source` webhooks for this agent. A pull doesn't say, but the webhook
/// address does: a request with no signature is never stored, and gets 401 when the agent has a
/// secret for that source and 404 when it has none (docs/event-relay.md in ouro-work-substrate).
/// Any other answer settles nothing.
pub(crate) fn coverage(
    relay: &Relay,
    arc: &ArcStore,
    source: &str,
    repository: Option<String>,
) -> Result<Coverage, &'static str> {
    // Watch setup, 2026-12-27: allow a round trip but don't stall a turn on a sick relay; estimate.
    // `ureq` doesn't count the name lookup.
    const TIMEOUT: Duration = Duration::from_secs(2);
    let token = token(relay).map_err(|_| "its events token can't be read")?;
    // The relay taking a source is no use to a machine that isn't getting its events.
    match arc.get_record(KIND_EVENT_RELAY, "cursor").ok().flatten() {
        None => {
            return Err("this machine hasn't pulled from the relay yet");
        }
        Some(kept) if kept.body["failing"].is_object() => {
            return Err("this machine's last pull from the relay failed");
        }
        Some(_) => {}
    }
    let url = format!("{}/v1/hooks/{}/{source}", relay.url, relay.agent);
    let started = std::time::Instant::now();
    let asked = ureq::post(&url).timeout(TIMEOUT).send_string("{}");
    let (status, reply) = refused(asked).ok_or(UNSETTLED)?;
    settle(source, repository, status, &reply, |name| {
        let remaining = TIMEOUT.checked_sub(started.elapsed())?;
        listed(relay, &token, name, remaining)
    })
}

/// The status and body of an answer that refuses the request, as every telling one does.
fn refused(asked: Result<ureq::Response, ureq::Error>) -> Option<(u16, Value)> {
    let Err(ureq::Error::Status(status, reply)) = asked else {
        return None;
    };
    let text = reply.into_string().ok()?;
    Some((status, serde_json::from_str(&text).ok()?))
}

/// What the relay's answer about `source` means, asking `listed` only when a repository matters.
fn settle(
    source: &str,
    repository: Option<String>,
    status: u16,
    reply: &Value,
    listed: impl FnOnce(&str) -> Option<bool>,
) -> Result<Coverage, &'static str> {
    if !source_reply(source, status, reply)? {
        return Ok(Coverage::MissingSource);
    }
    if source != "github" {
        return Ok(Coverage::Ready);
    }
    let Some(name) = repository else {
        return Ok(Coverage::UnknownRepositories);
    };
    Ok(match listed(&name) {
        Some(true) => Coverage::Ready,
        Some(false) => Coverage::MissingRepository(name),
        None => Coverage::UnknownRepositories,
    })
}

const UNSETTLED: &str = "the relay check failed";

/// Whether the relay takes `source`, when its answer says so by name.
fn source_reply(source: &str, status: u16, reply: &Value) -> Result<bool, &'static str> {
    let why = reply["error"].as_str().unwrap_or_default();
    match status {
        401 if why.contains(&format!("{source} signature")) => Ok(true),
        404 if why.contains(&format!("takes no {source} webhooks")) => Ok(false),
        _ => Err(UNSETTLED),
    }
}

/// What this machine keeps about the relay: its cursor, and when it last heard it or failed to.
fn kept(daemon: &Daemon) -> Value {
    let arc = daemon.arc_store().ok();
    arc.and_then(|arc| arc.get_record(KIND_EVENT_RELAY, "cursor").ok()?)
        .map_or(Value::Null, |record| record.body)
}

/// Why pulls fail, when they have for [`DEAF_AFTER_MS`] and still do.
fn deaf(kept: &Value, now_ms: u64) -> Option<&str> {
    let failing = &kept["failing"];
    let since = |at: &Value| at.as_u64().map(|at| now_ms.saturating_sub(at));
    let still = since(&failing["tried_ms"])? < ONE_FAILURE_MS;
    (still && since(&failing["since_ms"])? >= DEAF_AFTER_MS).then(|| failing["why"].as_str())?
}

/// The time up to which this machine has heard the relay's events, when it hears a relay. An
/// event from before then has been written to the events log; a later one may still be coming.
pub(crate) fn heard_to_ms(daemon: &Daemon) -> Option<u64> {
    let relay = Relay::of(daemon)?;
    let kept = kept(daemon);
    let hears = relay.token_file.exists() && deaf(&kept, daemon.clock().now_ms()).is_none();
    hears.then(|| kept["heard_to_ms"].as_u64().unwrap_or(0))
}

/// Doctor's `events` line, if the bundle sets up a relay. It is red when the token is missing,
/// when pulls have failed for [`DEAF_AFTER_MS`], and for a day after this machine was away so long
/// that the relay dropped events it never got. A last pull long ago proves nothing either way:
/// the machine may just have woken.
pub fn doctor(daemon: &Daemon) -> Option<Value> {
    let relay = Relay::of(daemon)?;
    let kept = kept(daemon);
    let now_ms = daemon.clock().now_ms();
    let since = |at: &Value| at.as_u64().map(|at| now_ms.saturating_sub(at));
    let gaps: Vec<Value> = stored_gaps(&kept).iter()
        .filter(|gap| since(&gap["at_ms"]).is_some_and(|ms| ms < GAP_TOLD_MS))
        .map(|gap| json!({
            "ok":false, "actor":"agent-runnable",
            "problem":format!("{MISSED_EVENTS} at {}", gap["id"].as_str().map(str::to_string)
                .unwrap_or_else(|| gap["since_ms"].as_u64().or(gap["at_ms"].as_u64()).unwrap_or_default().to_string())),
            "says":format!("the relay had dropped {} events before this machine asked for them, found at {}",
                gap["missed"], format_iso8601_utc(gap["at_ms"].as_u64().unwrap_or_default())),
            "fix":"look up on GitHub or App Store Connect whatever you were waiting to hear about; those events can't be had again. This gap is told once; the line stays visible for a day"
        })).collect();
    let red = |says: String, fix: String, problem: &str| {
        Some(
            json!({"ok": false, "says": says, "fix": fix, "actor": "agent-runnable", "problem": problem, "gaps":gaps}),
        )
    };
    let why = match token(&relay) {
        Err(why) => Some(why),
        Ok(_) => deaf(&kept, now_ms).map(str::to_string),
    };
    if let Some(why) = why {
        let fix = if why.starts_with("events token") || why.contains("status code 401") {
            format!(
                "copy `{}` from another machine this agent runs on, or from its vault (mode 600); the daemon reads it within a minute, with no restart",
                relay.token_file.display()
            )
        } else {
            format!("check that this machine reaches {}/health", relay.url)
        };
        return red(
            format!("hears no GitHub or App Store events: {why}"),
            fix,
            "hears no relayed events",
        );
    }
    if let Some(gap) = gaps.last() {
        let mut report = gap.clone();
        report["gaps"] = json!(gaps);
        return Some(report);
    }
    let heard = since(&kept["at_ms"]);
    let says = match heard {
        Some(ms) => format!("last asked the relay {} ago", ouro_mind::now::ago(ms)),
        None => {
            "the relay hasn't been asked yet; the daemon reads this setting when it starts".into()
        }
    };
    let unread = heard.is_none_or(|ms| ms >= DEAF_AFTER_MS);
    Some(json!({"ok": true, "says": says, "unread": unread}))
}

/// Keeps that a pull failed, and since when they have.
fn keep_failure(daemon: &Daemon, why: &str) -> Result<(), crate::DaemonError> {
    let arc = daemon.arc_store()?;
    let now_ms = daemon.clock().now_ms();
    let record = arc.get_record(KIND_EVENT_RELAY, "cursor")?;
    let mut body = record.as_ref().map_or(json!({}), |r| r.body.clone());
    let failing = &body["failing"];
    let since = failing["tried_ms"]
        .as_u64()
        .filter(|tried| now_ms < tried + ONE_FAILURE_MS)
        .and_then(|_| failing["since_ms"].as_u64())
        .unwrap_or(now_ms);
    body["failing"] = json!({"since_ms": since, "tried_ms": now_ms, "why": why});
    arc.transaction(|tx| match &record {
        Some(r) => tx.cas_update(KIND_EVENT_RELAY, "cursor", r.generation, &body),
        None => tx.put_record(KIND_EVENT_RELAY, "cursor", &body),
    })?;
    Ok(())
}

/// `line` as the events log keeps it: with the time the relay got it when that was over
/// [`LATE_MS`] before `now_ms`.
fn dated(line: &str, received_ms: Option<u64>, now_ms: u64) -> String {
    match received_ms.filter(|at| at.saturating_add(LATE_MS) < now_ms) {
        Some(at) => format!("{line}{LATE}{})", format_iso8601_utc(at)),
        None => line.to_string(),
    }
}

/// A line of the events log without its late mark, and when the relay got the event if it has one.
pub(crate) fn undated(line: &str) -> (&str, Option<u64>) {
    line.strip_suffix(')')
        .and_then(|l| l.rsplit_once(LATE))
        .and_then(|(said, at)| Some((said, Some(parse_iso8601_utc_ms(at).ok()?))))
        .unwrap_or((line, None))
}

/// Takes the events waiting at the relay (holding up to `wait_seconds` for one), writes their
/// lines to the events log and keeps the cursor. Returns how many lines it wrote.
pub fn pull(daemon: &Daemon, relay: &Relay, wait_seconds: u64) -> Result<usize, String> {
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
    let asked_ms = daemon.clock().now_ms();
    let body = ask(relay, after, wait_seconds)?;
    let now_ms = daemon.clock().now_ms();
    let events = body["events"].as_array().cloned().unwrap_or_default();
    let fresh: Vec<&Value> = events
        .iter()
        .filter(|e| !ids.iter().any(|id| Some(id.as_str()) == e["id"].as_str()))
        .collect();
    let lines: Vec<String> = fresh.iter().map(|e| line(e)).collect();
    let heard: Vec<String> = fresh
        .iter()
        .zip(&lines)
        .map(|(e, line)| dated(line, e["received_at_ms"].as_u64(), now_ms))
        .collect();
    append(daemon.bundle().root(), &heard).map_err(|e| format!("events log: {e}"))?;
    ids.extend(
        fresh
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_string)),
    );
    let over = ids.len().saturating_sub(REMEMBERED_IDS);
    ids.drain(..over);
    let cursor = body["cursor"].as_u64().unwrap_or(after).max(after);
    // The relay numbers events one by one, so a hole is events it dropped for age or number
    // before this machine asked. A first pull has no place to have missed them from.
    let missed = (cursor - after).saturating_sub(events.len() as u64);
    let mut gaps = stored_gaps(&kept);
    let gap = gaps.last().cloned().unwrap_or(Value::Null);
    if after > 0 && missed > 0 {
        // One absence is caught up over several pulls.
        let older = events
            .first()
            .and_then(|event| event["received_at_ms"].as_u64())
            .zip(kept["at_ms"].as_u64().or_else(|| gap["at_ms"].as_u64()))
            .is_none_or(|(received, asked)| received < asked);
        let same = older
            && (kept["catching_up"] == true || (kept["catching_up"].is_null() && gap.is_object()));
        let before = gap["missed"].as_u64().filter(|_| same).unwrap_or(0);
        let since_ms = same
            .then(|| gap["since_ms"].as_u64().or(gap["at_ms"].as_u64()))
            .flatten()
            .unwrap_or(now_ms);
        if same {
            gaps.pop();
        }
        let id = gap["id"]
            .as_str()
            .filter(|_| same)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if same {
                    since_ms.to_string()
                } else {
                    format!("{since_ms}-{after}")
                }
            });
        gaps.push(
            json!({"missed": before + missed, "at_ms": now_ms, "since_ms": since_ms, "id":id}),
        );
        daemon.telemetry_sink().emit(
            TelemetryEvent::new("senses", "events_missed", Level::Warn, now_ms)
                .attr("count", missed),
        );
    }
    // With nothing more waiting, this machine was up to date when it asked. It may have slept since.
    let last = events.last().and_then(|e| e["received_at_ms"].as_u64());
    let catching_up = !events.is_empty()
        && last.is_none_or(|received| received < asked_ms)
        && ((after > 0 && missed > 0)
            || kept["catching_up"] == true
            || (kept["catching_up"].is_null() && gap.is_object()));
    let active = catching_up.then(|| gaps.pop()).flatten();
    gaps.retain(|gap| {
        gap["at_ms"]
            .as_u64()
            .is_some_and(|at| now_ms.saturating_sub(at) < GAP_TOLD_MS)
    });
    gaps.extend(active);
    let body = json!({"cursor": cursor, "ids": ids, "at_ms": now_ms, "heard_to_ms": last.unwrap_or(asked_ms), "gaps": gaps, "catching_up": catching_up});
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
                        let error = daemon.redactor().redact(&error);
                        let _ = keep_failure(&daemon, &error);
                        if !failing {
                            let now_ms = daemon.clock().now_ms();
                            daemon.telemetry_sink().emit(
                                TelemetryEvent::new(
                                    "senses",
                                    "events_relay_failed",
                                    Level::Warn,
                                    now_ms,
                                )
                                .attr("error", error),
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
    ouro_core::private_files::create_dir(path.parent().unwrap_or(root))?;
    ouro_core::private_files::write(&path, serde_json::to_string(seen)?)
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

#[cfg(test)]
mod source_reply_tests {
    use super::*;

    #[test]
    fn only_a_named_source_answer_establishes_acceptance_or_refusal() {
        assert_eq!(
            source_reply(
                "desk",
                404,
                &json!({"error": "this agent takes no desk webhooks"})
            ),
            Ok(false)
        );
        assert_eq!(
            source_reply(
                "github",
                401,
                &json!({"error": "the github signature does not match this agent's secret"})
            ),
            Ok(true)
        );
        for (status, reply) in [
            (404, json!({"error": "this agent takes no github webhooks"})),
            (401, json!({"error": "private diagnostic"})),
            (404, json!("private diagnostic")),
            (202, json!({"accepted": true})),
        ] {
            assert_eq!(
                source_reply("desk", status, &reply),
                Err("the relay check failed"),
                "{status}: {reply}"
            );
        }
    }

    #[test]
    fn a_refusal_stays_a_refusal_and_an_unclear_answer_stays_unknown() {
        let taken = (
            401,
            json!({"error": "the github signature does not match this agent's secret"}),
        );
        let refused = (404, json!({"error": "this agent takes no github webhooks"}));
        let unclear = (500, json!({"error": "private diagnostic"}));
        let name = || Some("example/project".to_string());
        let unasked = |_: &str| -> Option<bool> { panic!("asked for the list") };
        let ask = |(status, reply): &(u16, Value), list: Option<bool>| {
            settle("github", name(), *status, reply, |asked| {
                assert_eq!(asked, "example/project");
                list
            })
        };
        assert_eq!(ask(&taken, Some(true)), Ok(Coverage::Ready));
        assert_eq!(
            ask(&taken, Some(false)),
            Ok(Coverage::MissingRepository("example/project".into()))
        );
        assert_eq!(ask(&taken, None), Ok(Coverage::UnknownRepositories));
        assert_eq!(
            settle("github", None, taken.0, &taken.1, unasked),
            Ok(Coverage::UnknownRepositories)
        );
        assert_eq!(
            settle("github", name(), refused.0, &refused.1, unasked),
            Ok(Coverage::MissingSource)
        );
        assert_eq!(
            settle("github", name(), unclear.0, &unclear.1, unasked),
            Err("the relay check failed")
        );
        let desk = json!({"error": "the desk signature does not match this agent's secret"});
        assert_eq!(
            settle("desk", None, 401, &desk, unasked),
            Ok(Coverage::Ready)
        );
    }

    /// The checks through a stand-in relay accept an unknown answer, since a slow one gives it.
    /// So this shows that the relay's own responses do settle the question.
    #[test]
    fn the_relays_own_responses_settle_whether_it_takes_a_source() {
        let answer = |status: u16, body: &str| ureq::Response::new(status, "", body).unwrap();
        let read = |status: u16, body: &str| {
            let asked = Err(ureq::Error::Status(status, answer(status, body)));
            let (status, reply) = refused(asked).ok_or(UNSETTLED)?;
            settle("desk", None, status, &reply, |_| None)
        };
        assert_eq!(
            read(401, r#"{"error":"missing desk signature"}"#),
            Ok(Coverage::Ready)
        );
        assert_eq!(
            read(404, r#"{"error":"this agent takes no desk webhooks"}"#),
            Ok(Coverage::MissingSource)
        );
        assert_eq!(read(404, "not found"), Err(UNSETTLED));
        assert_eq!(refused(Ok(answer(202, "{}"))), None);
    }

    #[test]
    fn only_a_complete_list_for_this_agent_rules_out_a_repository() {
        let answer = |agent: &str, repositories: Value| {
            let reply = json!({"agent": agent, "github": {"configured": true, "repositories": repositories}});
            lists(&reply, "watcher", "example/project")
        };
        assert_eq!(answer("watcher", json!(["Example/Project"])), Some(true));
        for others in [
            json!([]),
            json!(["another/project", "example/project-tools"]),
        ] {
            assert_eq!(answer("watcher", others), Some(false));
        }
        for unclear in [Value::Null, json!(["not a repository"]), json!([false])] {
            assert_eq!(answer("watcher", unclear), None);
        }
        assert_eq!(answer("another", json!([])), None);
        assert_eq!(
            lists(&json!({"error": "not found"}), "watcher", "a/b"),
            None
        );
    }
}
