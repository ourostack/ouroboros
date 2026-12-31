//! What `ouro-v2 doctor` says about each enabled sense: is it working for the people who talk
//! to the agent through it?
//!
//! One source per fact, and no address to guess:
//!
//! - **Live, from the running daemon** (`GET /v1/senses`): whether the sense is connected, and
//!   the health it reported over the Sense Protocol. A sense's own checks (sends failing in a
//!   row, refused deliveries, failed mailbox reads) reach the daemon as `error` with a sentence
//!   saying why ([`ouro_sense_sdk::HealthPublisher`]).
//! - **Recorded, from `state/ouro.db`** (read-only): when messages came in on the sense,
//!   when the last reply on it was delivered, its sends with no delivery receipt since, and what
//!   happened to the turn for the latest message.
//!
//! Unusually long silences and too little history to judge them are unproven, not faults.
//!
//! A sense that isn't connected here but is on another live copy of the agent runs there, and is
//! green: `agent.json` is the same on every machine, so it can't say which one has the sense.
//!
//! A sense is red when the daemon isn't running or is paused, when the sense isn't connected,
//! when it reports `error` or `needs_config`, when its replies went out with no receipt (on Voice,
//! only while the call could still be up), or, on
//! a chat sense, when the latest message has waited [`UNANSWERED_AFTER_MS`] with no reply.

use crate::Daemon;
use ouro_arc::{QueryOptions, bundle_db_path, query_readonly_sql};
use ouro_core::redact::SecretRedactor;
use ouro_mind::{Bundle, Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::Path;

pub mod codes {
    /// The daemon isn't running, so no sense is answering.
    pub const DAEMON_NOT_RUNNING: &str = "daemon_not_running";
    /// The agent, or this sense, was paused on purpose.
    pub const SENSE_PAUSED: &str = "sense_paused";
    /// The sense is enabled but not connected to the daemon.
    pub const SENSE_DISCONNECTED: &str = "sense_disconnected";
    /// The sense told the daemon it is broken, or needs setting up.
    pub const SENSE_REPORTS_ERROR: &str = "sense_reports_error";
    pub const INTAKE_BUSY: &str = "intake_busy";
    /// Replies on the sense went out with no delivery receipt.
    pub const SENSE_SENDS_UNCONFIRMED: &str = "sense_sends_unconfirmed";
    /// The latest message on a chat sense has waited too long with no reply.
    pub const SENSE_MESSAGE_UNANSWERED: &str = "sense_message_unanswered";
}

/// How long the latest message on a chat sense may wait for a reply before it is red.
pub const UNANSWERED_AFTER_MS: u64 = 10 * 60 * 1_000;
/// A reply attempted this long ago with no receipt counts as unconfirmed.
const SEND_UNCONFIRMED_AFTER_MS: u64 = 5 * 60 * 1_000;
/// Twilio ends a phone call after 4 hours by default, so a reply older than this has no call left
/// to arrive on and nothing about it can still be fixed.
const CALL_OVER_AFTER_MS: u64 = 4 * 60 * 60 * 1_000;
/// Senses where a person writes and expects an answer. Agents, mail and calls don't always
/// need one, so silence there is not a fault.
const CHAT_SENSES: [&str; 4] = ["teams", "imessage", "bluebubbles", "telegram"];
/// Senses with no process of their own to connect.
const IN_PROCESS_SENSES: [&str; 2] = ["cli", "events"];

const DAY_MS: u64 = 24 * 3_600_000;
// 60 days: Claude 2026-12-27, long enough that nights, weekends and a holiday count as normal; guess.
const PATTERN_MS: u64 = 60 * DAY_MS;
// 64 messages: Copilot 2026-12-27, so rare mail is judged over a longer time than that; guess.
const PATTERN_MESSAGES: usize = 64;
// 7 days: Claude 2026-12-27, so a first weekend isn't news; derived from the length of a week.
const MIN_SPAN_MS: u64 = 7 * DAY_MS;
// 4 days with messages: Claude 2026-12-27, so one or two talks aren't a pattern: two that each
// run over a day's edge touch 3; derived.
const MIN_DAYS: usize = 4;
// 3 times: Copilot 2026-12-27, so one missed day or a long weekend isn't news; guess.
const QUIET_MULTIPLE: u64 = 3;

/// What `state/ouro.db` records about one sense.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenseActivity {
    /// When the latest message that wants an answer (not a reaction) came in.
    pub last_inbound_ms: Option<u64>,
    /// Time since the last external arrival. A journaled relay or transcript isn't a new one.
    pub incoming_gap_ms: Option<u64>,
    /// How long its silences get when all is well: the second longest between recent messages.
    /// None until there are enough days of them to tell.
    pub usual_gap_ms: Option<u64>,
    /// When the latest reply on the sense was delivered.
    pub last_reply_ms: Option<u64>,
    /// Replies since the last delivered one that never got a receipt.
    pub unconfirmed_sends: u64,
    /// Voice replies since the last delivered one that their call ended without.
    pub call_ended_replies: u64,
    /// The turn status for the latest message, or that of the running turn it waits behind or
    /// joined: `pending`, `running`, `completed`, `abandoned`,
    /// or `failed` (it completed with an error, so nothing was said).
    pub latest_turn: Option<String>,
    /// Why the rest couldn't be read. Its empty values then mean unknown, not none.
    pub unread: Option<String>,
}

impl SenseActivity {
    fn unusually_quiet(&self) -> Option<bool> {
        Some(self.incoming_gap_ms? > self.usual_gap_ms?.saturating_mul(QUIET_MULTIPLE))
    }
}

/// One sense's verdict: green or unproven with what it `says`, or red with the problem,
/// its fix and who makes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenseVerdict {
    pub sense: String,
    pub says: String,
    pub problem: Option<Problem>,
    pub activity: SenseActivity,
    /// The machine of another copy that had it last, when it isn't on here. Nothing here is to
    /// be asked, repaired or started: two copies could then answer the same person.
    pub runs_on: Option<String>,
    /// The daemon runs but didn't answer, so nothing says whether the sense works.
    pub unknown: bool,
    /// Connected, but whether it is paused couldn't be read. A paused sense answers nobody, so this
    /// isn't proof that it works.
    pub pause_unread: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub code: &'static str,
    pub fix: String,
    pub actor: RepairActor,
}

impl SenseVerdict {
    pub fn ok(&self) -> bool {
        self.problem.is_none()
    }

    pub fn to_json(&self) -> Value {
        let a = &self.activity;
        let incoming = (self.ok() && !self.unknown && self.runs_on.is_none()).then(|| {
            match a.unusually_quiet() {
                Some(true) => "quiet",
                Some(false) => "usual",
                None => "unproven",
            }
        });
        let mut shown = json!({
            "sense": self.sense,
            "ok": (!self.unknown).then_some(self.ok()),
            "says": self.says,
            "code": self.problem.as_ref().map(|p| p.code),
            "fix": self.problem.as_ref().map(|p| p.fix.as_str()),
            "actor": self.problem.as_ref().map(|p| p.actor),
            "last_inbound_ms": a.last_inbound_ms,
            "incoming_gap_ms": a.incoming_gap_ms,
            "usual_gap_ms": a.usual_gap_ms,
            "incoming": incoming,
            "last_reply_ms": a.last_reply_ms,
            "unconfirmed_sends": a.unread.is_none().then_some(a.unconfirmed_sends),
            "call_ended_replies": a.unread.is_none().then_some(a.call_ended_replies),
            "latest_turn": a.latest_turn,
            "activity_error": a.unread,
            "runs_on": self.runs_on,
        });
        if self.pause_unread {
            shown["unread"] = json!(true);
        }
        shown
    }

    /// The red verdict as a doctor finding.
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        let p = self.problem.as_ref()?;
        Some(Diagnostic::new(
            Severity::Warning,
            p.code,
            format!("{}: {}", self.sense, self.says),
            p.actor,
            p.fix.clone(),
        ))
    }
}

/// Checks every enabled sense of `daemon`'s bundle. `live` is the running daemon's
/// `GET /v1/senses` answer, `None` when no daemon is running.
pub fn check_senses(daemon: &Daemon, live: Option<&Value>) -> Vec<SenseVerdict> {
    check(
        daemon.bundle(),
        live,
        &bundle_db_path(daemon.bundle().root()),
        daemon.clock().now_ms(),
        &daemon.redactor(),
        &|| crate::heart::copies::report(daemon.bundle().root(), daemon.clock().now_ms()),
    )
}

/// The copy on another machine whose latest note has sense `id` connected, by its machine's name,
/// and whether it has been heard from lately. One that said it stopped has nothing.
pub fn copy_with(copies: &Value, id: &str) -> Option<(String, bool)> {
    let has = |c: &&Value| {
        let senses = c["senses"].as_array();
        c["here"] == false
            && c["stopped"] != true
            && senses.is_some_and(|all| all.iter().any(|s| s == id))
    };
    let having = copies.as_array()?.iter().filter(has);
    let found = having.max_by_key(|c| c["alive"] == true)?;
    Some((found["name"].as_str()?.into(), found["alive"] == true))
}

/// [`check_senses`] on its parts. `copies` reads the agent's copies, when a sense isn't here.
pub fn check(
    bundle: &Bundle,
    live: Option<&Value>,
    db: &Path,
    now_ms: u64,
    redactor: &SecretRedactor,
    copies: &dyn Fn() -> Value,
) -> Vec<SenseVerdict> {
    let copies = std::cell::LazyCell::new(copies);
    let restart = crate::heart::launchd::restart_command(bundle.root());
    let enabled = bundle
        .agent
        .senses
        .iter()
        .filter(|(id, sc)| sc.enabled && !IN_PROCESS_SENSES.contains(&id.as_str()));
    enabled
        .map(|(id, _)| {
            let activity = read_activity(db, id, now_ms);
            let found = verdict(id, live, &restart, activity, now_ms, redactor);
            // One connected here gets the messages that come here, even paused.
            let off_here = live.is_some_and(|live| {
                let entry = live_entry(live, id).unwrap_or(&Value::Null);
                live["paused"] != true && entry["connected"] != true && !unanswered(entry)
            });
            match off_here.then(|| copy_with(&copies, id)).flatten() {
                None => found,
                Some((machine, true)) => SenseVerdict {
                    says: format!("runs on {machine}, not here"),
                    problem: None,
                    runs_on: Some(machine),
                    ..found
                },
                // Not heard from is not gone: this machine may be the one that is cut off.
                Some((machine, false)) => SenseVerdict {
                    says: format!("ran on {machine}, which hasn't been heard from lately"),
                    problem: Some(Problem {
                        code: codes::SENSE_DISCONNECTED,
                        fix: format!(
                            "check that {machine} is up and both machines are online; start sense-{id} here only if it is gone from there, or two copies could answer the same person"
                        ),
                        actor: RepairActor::AgentRunnable,
                    }),
                    runs_on: Some(machine),
                    ..found
                },
            }
        })
        .collect()
}

fn live_entry<'a>(live: &'a Value, id: &str) -> Option<&'a Value> {
    live["senses"]
        .as_array()?
        .iter()
        .find(|s| s["id"].as_str() == Some(id))
}

fn oldest_turn(
    intake: &Value,
    sense: Option<&str>,
    now: u64,
    redactor: &SecretRedactor,
) -> Option<String> {
    let (started, turn) = intake["turns"]
        .as_array()?
        .iter()
        .filter(|t| sense.is_none_or(|id| t["sense"] == id))
        .filter_map(|t| Some((t["started_ms"].as_u64()?, t)))
        .filter(|(started, t)| {
            sense.is_none()
                || (now.saturating_sub(*started) >= UNANSWERED_AFTER_MS
                    && (t["joined"].as_u64() > Some(0) || t["queued"].as_u64() > Some(0)))
        })
        .min_by_key(|(started, _)| *started)?;
    Some(format!(
        "; {} running for {} ({} joined, {} waiting)",
        redactor.redact(turn["session"].as_str()?),
        age(now.saturating_sub(started)),
        turn["joined"],
        turn["queued"]
    ))
}

/// The chats of one sense with no room for more from people the agent doesn't know, whether any
/// of what waits there waits for a turn here, and whether any is kept for another copy of the
/// agent.
fn crowded(refused: &Value, now: u64, redactor: &SecretRedactor) -> Option<(String, bool, bool)> {
    let mut chats: Vec<_> = refused["chats"].as_array()?.iter().collect();
    chats.sort_by_key(|chat| chat["since_ms"].as_u64());
    let since = |chat: &Value, name: &str| Some(age(now.saturating_sub(chat[name].as_u64()?)));
    let held = |chat: &Value| chat["held"].as_u64().unwrap_or(0);
    let here = |chat: &Value| chat["waiting"].as_u64().unwrap_or(0) > held(chat);
    let first = chats.first()?;
    let turn = match since(first, "started_ms") {
        Some(age) => format!("behind a turn running for {age}"),
        None => "for a turn".into(),
    };
    let other = "to see whether another copy of the agent answers";
    let behind = match held(first) {
        0 => format!(" {turn}"),
        _ if !here(first) => format!(" {other}"),
        n => format!(" ({n} {other}, the rest {turn})"),
    };
    let more: u64 = (chats[1..].iter())
        .filter_map(|c| c["count"].as_u64())
        .sum();
    // What some wait for in the other chats and none here does.
    let too = if held(first) == 0 && chats.iter().any(|c| held(c) > 0) {
        format!(", where some wait {other}")
    } else if !here(first) && chats.iter().any(|c| here(c)) {
        ", where some wait for a turn".into()
    } else {
        String::new()
    };
    let others = match chats.len() - 1 {
        0 => String::new(),
        1 => format!(", and {more} in 1 more chat{too}"),
        n => format!(", and {more} in {n} more chats{too}"),
    };
    let says = format!(
        "{} busy for {}: {} messages from people it doesn't know waiting{behind}, {} more refused{others}; those from people it knows are kept",
        redactor.redact(first["chat"].as_str()?),
        since(first, "since_ms")?,
        first["waiting"],
        first["count"],
    );
    let (queued, kept) = (
        chats.iter().any(|c| here(c)),
        chats.iter().any(|c| held(c) > 0),
    );
    Some((says, queued, kept))
}

/// `ouro-v2 status` marks a sense this way when the daemon that knows about it didn't answer.
fn unanswered(entry: &Value) -> bool {
    entry["status"] == "unknown"
}

fn verdict(
    id: &str,
    live: Option<&Value>,
    restart: &str,
    activity: SenseActivity,
    now_ms: u64,
    redactor: &SecretRedactor,
) -> SenseVerdict {
    let red = |says: String, code, fix: String, actor| SenseVerdict {
        sense: id.to_string(),
        says,
        problem: Some(Problem { code, fix, actor }),
        activity: activity.clone(),
        runs_on: None,
        unknown: false,
        pause_unread: false,
    };
    let Some(live) = live else {
        return red(
            "the daemon isn't running, so nothing is answering here".into(),
            codes::DAEMON_NOT_RUNNING,
            format!("run {restart}, which also starts it, then check again"),
            RepairActor::AgentRunnable,
        );
    };
    let entry = live_entry(live, id).unwrap_or(&Value::Null);
    if live["paused"] == json!(true) || entry["paused"] == json!(true) {
        return red(
            "paused, so messages wait unanswered".into(),
            codes::SENSE_PAUSED,
            "run `ouro-v2 senses --resume` when the pause should end".into(),
            RepairActor::HumanChoice,
        );
    }
    if unanswered(entry) {
        return SenseVerdict {
            sense: id.to_string(),
            says: "the daemon is running but didn't answer, so whether this sense works is unknown"
                .into(),
            problem: None,
            activity,
            runs_on: None,
            unknown: true,
            pause_unread: false,
        };
    }
    if entry["connected"] != json!(true) {
        return red(
            format!("sense-{id} isn't connected to the daemon, so nothing arrives or leaves here"),
            codes::SENSE_DISCONNECTED,
            format!(
                "run `ouro-v2 doctor --fix`, which restarts sense-{id}'s launchd job. If it has no such job here, find out whether sense-{id} moved to another machine before you start it: if it did, leave it off here, or two copies could answer the same person. Otherwise start it by hand, and it reconnects by itself"
            ),
            RepairActor::AgentRunnable,
        );
    }
    let status = entry["health"]["status"].as_str().unwrap_or("ready");
    if matches!(status, "error" | "needs_config") {
        let detail = entry["health"]["detail"]
            .as_str()
            .map(|d| redactor.redact(d))
            .unwrap_or_else(|| format!("sense-{id} reports {status} and gives no reason"));
        let fix = if status == "needs_config" {
            format!(
                "set what that names in sense-{id}'s launchd job (`sense-{id} --help` lists its options), then run {restart}"
            )
        } else {
            format!("fix what sense-{id} names, then check again; its log has the details")
        };
        return red(
            detail,
            codes::SENSE_REPORTS_ERROR,
            fix,
            RepairActor::AgentRunnable,
        );
    }
    let intake = &live["intake"];
    let running = oldest_turn(intake, Some(id), now_ms, redactor).unwrap_or_default();
    if activity.unconfirmed_sends > 0 {
        return red(
            format!(
                "{} repl{} sent with no delivery receipt, so people may not have them{running}",
                activity.unconfirmed_sends,
                if activity.unconfirmed_sends == 1 {
                    "y was"
                } else {
                    "ies were"
                }
            ),
            codes::SENSE_SENDS_UNCONFIRMED,
            if id == "voice" {
                "check sense-voice's log to see whether the reply played during the call".into()
            } else {
                format!(
                    "read sense-{id}'s log for the failed sends, fix the cause, and resend what didn't arrive"
                )
            },
            RepairActor::AgentRunnable,
        );
    }
    let turned_away = &intake["refused_on"][id];
    let crowded = crowded(turned_away, now_ms, redactor);
    let full = intake["since_ms"].as_u64().map(|since| {
        format!(
            "daemon busy for {}: {} turns running, {} chats waiting, {} messages from people it doesn't know refused; those from people it knows are kept",
            age(now_ms.saturating_sub(since)),
            intake["running"],
            intake["waiting"],
            // This sense's own. A daemon that doesn't count by sense has only the total.
            match intake.get("refused_on") {
                Some(_) => turned_away["count"].as_u64().unwrap_or(0),
                None => intake["refused"].as_u64().unwrap_or(0),
            }
        )
    });
    // Every credit in use for a moment is ordinary; a message turned away is not.
    let window = &entry["health"]["inbound_busy"];
    let refusing = window["since_ms"]
        .as_u64()
        .filter(|_| window["refused"].as_u64() > Some(0));
    let busy = match refusing {
        Some(since) => Some(format!(
            "busy for {}: {} inbound messages awaiting acknowledgement, {} refused",
            age(now_ms.saturating_sub(since)),
            window["inflight"],
            window["refused"]
        )),
        None => (full.clone()).filter(|_| id == "a2a" || turned_away["count"].as_u64() > Some(0)),
    };
    let turn = || oldest_turn(intake, None, now_ms, redactor).unwrap_or_default();
    let busy = busy.map(|says| says + &turn());
    // Nothing here is slow when all that waits is kept for another copy of the agent.
    let (queued, kept) =
        (crowded.as_ref()).map_or((false, false), |(_, queued, kept)| (*queued, *kept));
    let mut fix = Vec::new();
    if busy.is_some() || queued {
        fix.push("check running turns with `ouro-v2 status`; run `ouro-v2 doctor` again when capacity returns");
    }
    if kept {
        fix.push("run `ouro-v2 doctor` on the agent's other computers, where the messages kept for another copy may be answered; this one takes them if the others stay silent");
    }
    let crowded = crowded.map(|(says, ..)| says);
    let busy: Vec<_> = busy.into_iter().chain(crowded.clone()).collect();
    if !busy.is_empty() {
        return red(
            busy.join("; "),
            codes::INTAKE_BUSY,
            fix.join(". Also "),
            RepairActor::AgentRunnable,
        );
    }
    let waited = activity
        .last_inbound_ms
        .filter(|&t| activity.last_reply_ms.is_none_or(|r| r < t))
        .map(|t| now_ms.saturating_sub(t));
    // A completed turn is an answer, even a deliberately silent one (`NO_REPLY`); one that
    // completed with an error is not.
    let turn = match activity.latest_turn.as_deref() {
        Some("completed" | "refused") => None,
        Some("failed") => Some("its turn failed (the `work` line has the error)"),
        Some("running") => Some("its turn is still running"),
        Some("pending") => Some("its turn is still waiting to run"),
        Some("abandoned") => Some("its turn failed and was given up on"),
        _ => Some("no turn started for it"),
    };
    if let Some(turn) = turn
        && CHAT_SENSES.contains(&id)
        && waited.is_some_and(|w| w >= UNANSWERED_AFTER_MS)
    {
        return red(
            format!(
                "the latest message came in {} ago and has no reply; {turn}{running}{}",
                age(waited.unwrap_or(0)),
                (full.or(crowded).map(|why| format!("; {why}"))).unwrap_or_default()
            ),
            codes::SENSE_MESSAGE_UNANSWERED,
            "read the turn in the daemon's log (`ouro-v2 status` shows what's running), fix what stopped it, and answer the person".into(),
            RepairActor::AgentRunnable,
        );
    }
    let mut says = connected_says(&activity, now_ms);
    says += &running;
    let pause_unread =
        live.get("paused") == Some(&Value::Null) || entry.get("paused") == Some(&Value::Null);
    if pause_unread {
        says += "; whether it is paused couldn't be read";
    }
    if let Some(detail) = entry["health"]["detail"].as_str() {
        says += &format!("; {}", redactor.redact(detail));
    }
    SenseVerdict {
        sense: id.to_string(),
        says,
        problem: None,
        activity,
        runs_on: None,
        unknown: false,
        pause_unread,
    }
}

fn connected_says(a: &SenseActivity, now_ms: u64) -> String {
    if let Some(why) = &a.unread {
        return format!("connected; its recent messages couldn't be read: {why}");
    }
    let reply = a.last_reply_ms.map_or_else(
        || "no replies yet".into(),
        |r| format!("last reply {} ago", age(now_ms.saturating_sub(r))),
    );
    let mut says = match (a.incoming_gap_ms, a.usual_gap_ms) {
        (Some(gap), Some(usual)) if a.unusually_quiet() == Some(true) => format!(
            "connected; unusually quiet: {} since the last incoming message, usually {} or less; {reply}. Check incoming delivery",
            age(gap),
            age(usual)
        ),
        (Some(gap), _) => format!("connected; last message {} ago, {reply}", age(gap)),
        (None, _) if a.last_inbound_ms.is_some_and(|t| t > now_ms) => {
            format!("connected; last message dated in the future, {reply}")
        }
        (None, _) if a.last_inbound_ms.is_some() => {
            format!("connected; nothing has come in here on its own yet, {reply}")
        }
        (None, _) if a.last_reply_ms.is_some() => format!("connected; {reply}"),
        (None, _) => "connected; nothing in or out yet".into(),
    };
    if a.usual_gap_ms.is_none() {
        says += "; too little history to tell how often messages arrive";
    }
    match a.call_ended_replies {
        0 => says,
        1 => format!("{says}; the call ended before 1 reply was confirmed spoken"),
        n => format!("{says}; calls ended before {n} replies were confirmed spoken"),
    }
}

/// A duration in its largest whole unit: `45 s`, `12 min`, `3 h`, `2 d`.
pub fn age(ms: u64) -> String {
    let secs = ms / 1_000;
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7_199 => format!("{} min", secs / 60),
        7_200..=172_799 => format!("{} h", secs / 3_600),
        _ => format!("{} d", secs / 86_400),
    }
}

/// Reads what `db` records about sense `id`. A missing database, or a sense id that isn't a plain
/// name, reads as no activity; a database that can't be read says why in `unread`.
pub fn read_activity(db: &Path, id: &str, now_ms: u64) -> SenseActivity {
    let plain = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !plain || !db.is_file() {
        return SenseActivity::default();
    }
    let cutoff = now_ms.saturating_sub(SEND_UNCONFIRMED_AFTER_MS);
    // A send stays unconfirmed for good, and is news for a day.
    let day_ago = now_ms.saturating_sub(DAY_MS);
    // Keys carry the sense id (`<id>:<transport>:...` in, `out:<id>:...` out); a payload's
    // `transport` need not be the id (sense-voice says `voice_pstn`). A `send_message` key names
    // the session that called it: one the latest message's own chat sent to itself answers it.
    let call_over = match id {
        "voice" => now_ms.saturating_sub(CALL_OVER_AFTER_MS),
        _ => 0,
    };
    let ours = format!("action = 'sense.outbound' AND idempotency_key GLOB 'out:{id}:*'");
    // A relay, a late transcript, a text another machine handed over and a call the agent placed
    // can have a turn to check, but none shows that messages still arrive here.
    // The usual silence is the second longest, so one earlier outage doesn't make the next look
    // normal. It is looked for over weeks: a busy chat's last messages are all from one evening.
    let sql = format!(
        "WITH messages AS NOT MATERIALIZED ( \
           SELECT seq, idempotency_key AS k, received_at_ms AS at, payload FROM inbound_journal \
           WHERE instr(idempotency_key, '{id}:') = 1 AND NOT EXISTS ( \
             SELECT 1 FROM json_each(COALESCE(json_extract(payload, '$.params.content_blocks'), '[]')) \
             WHERE json_extract(value, '$.kind') IN ('reaction', 'approval_answer')) \
         ), latest AS ( \
           SELECT k, at, json_extract(payload, '$.params.transport') AS tr, \
                  json_extract(payload, '$.params.conversation_id') AS conv \
           FROM messages ORDER BY seq DESC LIMIT 1 \
         ), arrivals AS NOT MATERIALIZED ( \
           SELECT seq, at FROM messages \
           WHERE COALESCE(json_extract(payload, '$.params.transport_meta.relay'), 0) = 0 \
             AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NOT 1 \
             AND json_extract(payload, '$.params.transport_meta.brought_by') IS NULL \
             AND (json_extract(payload, '$.params.conversation_id') IN ( \
               SELECT json_extract(payload, '$.params.conversation_id') FROM messages \
               WHERE json_extract(payload, '$.params.transport_meta.direction') = 'outbound')) IS NOT 1 \
         ), newest AS ( \
           SELECT at FROM arrivals ORDER BY seq DESC LIMIT 1 \
         ), recent AS MATERIALIZED ( \
           SELECT seq, at FROM arrivals \
           WHERE at >= (SELECT at FROM newest) - {PATTERN_MS} OR seq >= COALESCE( \
             (SELECT seq FROM arrivals ORDER BY seq DESC LIMIT 1 OFFSET {PATTERN_MESSAGES} - 1), 0) \
         ), pattern AS ( \
           SELECT COUNT(DISTINCT (n.at - r.at) / {DAY_MS}) >= {MIN_DAYS} \
             AND n.at - MIN(r.at) >= {MIN_SPAN_MS} AS known FROM recent r, newest n \
         ), reply AS ( \
           SELECT MAX(COALESCE(resolved_at_ms, attempted_at_ms)) AS at FROM side_effect_journal \
           WHERE {ours} AND status = 'receipt' \
         ), told AS ( \
           SELECT MAX(COALESCE(j.resolved_at_ms, j.attempted_at_ms)) AS at \
           FROM latest JOIN side_effect_journal j JOIN side_effect_payloads p USING (idempotency_key) \
           WHERE j.action = 'sense.outbound' AND j.status = 'receipt' \
             AND json_extract(p.payload, '$.conversation_id') = conv \
             AND instr(j.idempotency_key, 'tool:send_message:' || tr || ':' || conv || ':') = 1 \
         ), missed AS ( \
           SELECT status, attempted_at_ms AS at, resolved_at_ms AS settled FROM side_effect_journal \
           WHERE {ours} AND status <> 'receipt' AND attempted_at_ms > COALESCE((SELECT at FROM reply), 0) \
         ) \
         SELECT (SELECT at FROM latest) AS last_inbound_ms, \
                (SELECT at FROM newest) AS last_arrival_ms, \
                (SELECT gap FROM (SELECT at - lag(at) OVER (ORDER BY seq) AS gap FROM recent) \
                  WHERE (SELECT known FROM pattern) ORDER BY gap DESC LIMIT 1 OFFSET 1) \
                  AS usual_gap_ms, \
                (SELECT MAX(at) FROM (SELECT at FROM reply UNION ALL SELECT at FROM told)) \
                  AS last_reply_ms, \
                (SELECT CASE WHEN status = 'completed' AND EXISTS (SELECT 1 FROM control_flags f \
                    WHERE f.name = 'turn-refused:' || inbound_key AND f.value = 1) THEN 'refused' \
                  WHEN status = 'completed' AND last_error IS NOT NULL THEN 'failed' \
                  WHEN status = 'pending' AND EXISTS (SELECT 1 FROM turn_attempts r \
                    JOIN inbound_journal i ON i.idempotency_key = r.inbound_key, latest \
                    WHERE r.status = 'running' AND json_extract(i.payload, '$.params.transport') = tr \
                    AND json_extract(i.payload, '$.params.conversation_id') = conv) THEN 'running' \
                  ELSE status END FROM turn_attempts WHERE inbound_key = (SELECT k FROM latest)) \
                  AS latest_turn, \
                (SELECT COUNT(*) FROM missed WHERE at > {call_over} \
                  AND ((status = 'unknown' AND settled >= {day_ago}) OR (status = 'attempted' AND at <= {cutoff}))) \
                  AS unconfirmed_sends, \
                (SELECT COUNT(*) FROM missed WHERE '{id}' = 'voice' \
                  AND (status = 'cleared' OR at <= {call_over})) AS call_ended_replies"
    );
    let opts = QueryOptions {
        max_rows: 1,
        max_bytes: 16 * 1024,
    };
    let rows = match query_readonly_sql(db, &sql, opts) {
        Ok(result) => result.rows,
        Err(why) => {
            return SenseActivity {
                unread: Some(why.to_string()),
                ..SenseActivity::default()
            };
        }
    };
    let Some(row) = rows.first() else {
        return SenseActivity::default();
    };
    let ms = |k: &str| row[k].as_i64().and_then(|v| u64::try_from(v).ok());
    SenseActivity {
        last_inbound_ms: ms("last_inbound_ms"),
        incoming_gap_ms: ms("last_arrival_ms").and_then(|t| now_ms.checked_sub(t)),
        usual_gap_ms: ms("usual_gap_ms"),
        last_reply_ms: ms("last_reply_ms"),
        unconfirmed_sends: ms("unconfirmed_sends").unwrap_or(0),
        call_ended_replies: ms("call_ended_replies").unwrap_or(0),
        latest_turn: row["latest_turn"].as_str().map(str::to_string),
        unread: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ouro_arc::{ArcStore, InboundEvent, SideEffectAttempt};

    const NOW: u64 = 1_797_760_000_000;
    const MIN: u64 = 60_000;
    const DAY: u64 = 24 * 60 * MIN;

    fn bundle(dir: &Path, senses: Value) -> Bundle {
        let root = dir.join("probe.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "I answer.").unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "probe",
                "outward": {"provider": "synthetic", "model": "m1"},
                "inner": {"provider": "synthetic", "model": "m1"},
                "senses": senses,
            })
            .to_string(),
        )
        .unwrap();
        Bundle::load(&root).unwrap()
    }

    fn store(b: &Bundle) -> (ArcStore, std::path::PathBuf) {
        let db = bundle_db_path(b.root());
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        (ArcStore::open(&db).unwrap(), db)
    }

    fn inbound(arc: &ArcStore, transport: &str, key: &str, kind: &str, at: u64) {
        inbound_with_meta(arc, transport, key, kind, at, json!({}));
    }

    fn inbound_with_meta(
        arc: &ArcStore,
        transport: &str,
        key: &str,
        kind: &str,
        at: u64,
        meta: Value,
    ) {
        let payload = json!({"key": key,
            "params": {"transport_meta":meta, "content_blocks": [{"kind": kind, "text": "hi"}]}});
        arc.record_inbound(
            &InboundEvent {
                transport,
                idempotency_key: key,
                payload: &payload,
            },
            at,
        )
        .unwrap();
    }

    fn reply(arc: &ArcStore, key: &str, at: u64, delivered: bool) {
        arc.begin_side_effect(
            &SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: true,
                can_reconcile: false,
            },
            at,
        )
        .unwrap();
        if delivered {
            arc.record_receipt(key, &json!({"delivered_at": at}), at)
                .unwrap();
        }
    }

    fn live(senses: Value, paused: bool) -> Value {
        json!({"paused": paused, "senses": senses})
    }

    fn connected(id: &str) -> Value {
        json!({"id": id, "connected": true, "paused": false,
               "health": {"status": "running", "detail": null}})
    }

    fn run(b: &Bundle, db: &Path, l: Option<&Value>) -> Vec<SenseVerdict> {
        check(b, l, db, NOW, &SecretRedactor::new(), &|| Value::Null)
    }

    #[test]
    fn a_week_without_messages_is_unusual_for_daily_but_not_monthly_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(
            dir.path(),
            json!({"mail":{"enabled":true},"a2a":{"enabled":true}}),
        );
        let (arc, db) = store(&b);
        let l = live(json!([connected("mail"), connected("a2a")]), false);
        for (id, days, sent) in [("mail", 1, 8), ("a2a", 30, 4)] {
            for i in (0..sent).rev() {
                inbound(
                    &arc,
                    id,
                    &format!("{id}:{i}"),
                    "text",
                    NOW - (7 + i * days) * DAY,
                );
            }
        }
        reply(&arc, "out:mail:1", NOW - 3 * MIN, true);
        inbound(&arc, "mail", "mail:heart", "reaction", NOW - 2 * MIN);
        inbound(&arc, "mail", "mail:choice", "approval_answer", NOW - MIN);
        inbound(&arc, "Mail", "Mail:1", "text", NOW);
        reply(&arc, "out:Mail:1", NOW, true);

        let verdicts = run(&b, &db, Some(&l));
        let monthly = verdicts[0].to_json();
        assert_eq!(monthly["usual_gap_ms"], 30 * DAY);
        assert_eq!(monthly["incoming"], "usual");
        let daily = &verdicts[1];
        assert!(daily.ok() && daily.diagnostic().is_none());
        let report = daily.to_json();
        assert_eq!(report["incoming"], "quiet");
        assert_eq!(report["incoming_gap_ms"], 7 * DAY);
        assert_eq!(report["usual_gap_ms"], DAY);
        assert_eq!(
            daily.says,
            "connected; unusually quiet: 7 d since the last incoming message, usually 24 h or less; last reply 3 min ago. Check incoming delivery"
        );

        inbound(&arc, "mail", "mail:new", "text", NOW);
        let resumed = &run(&b, &db, Some(&l))[1];
        assert_eq!(resumed.to_json()["incoming"], "usual");
        assert_eq!(resumed.activity.usual_gap_ms, Some(DAY));
        assert!(!resumed.says.contains("quiet"));

        inbound(&arc, "mail", "mail:future", "text", NOW + MIN);
        let future = &run(&b, &db, Some(&l))[1];
        assert_eq!(future.to_json()["incoming"], "unproven");
        assert!(future.says.contains("dated in the future"));
    }

    /// `per_day` messages, ten minutes apart from 9:00, on each of `days` days before today.
    fn busy(arc: &ArcStore, days: impl Iterator<Item = u64>, per_day: u64) {
        for day in days {
            for i in 0..per_day {
                let at = NOW - day * DAY + i * 10 * MIN;
                inbound(arc, "mail", &format!("mail:{day}:{i}"), "text", at);
            }
        }
    }

    #[test]
    fn a_busy_senses_nights_and_weekends_are_usual_and_days_of_silence_are_not() {
        let l = live(json!([connected("mail")]), false);
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"mail":{"enabled":true}}));
        let (arc, db) = store(&b);
        // 80 a day, so the last 64 are all from one day. The last day is yesterday.
        busy(&arc, (1..=10).rev(), 80);
        let night = DAY - 79 * 10 * MIN;
        let v = &run(&b, &db, Some(&l))[0];
        assert_eq!(v.activity.usual_gap_ms, Some(night));
        assert_eq!(v.activity.incoming_gap_ms, Some(night));
        assert_eq!(v.to_json()["incoming"], "usual");
        let later = read_activity(&db, "mail", NOW + 3 * DAY);
        assert_eq!(later.unusually_quiet(), Some(true));

        // Weekdays only: a weekend is usual, a silent week more than that isn't.
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"mail":{"enabled":true}}));
        let (arc, db) = store(&b);
        busy(&arc, (3..=30).rev().filter(|day| day % 7 > 1), 80);
        let weekend = &run(&b, &db, Some(&l))[0];
        assert_eq!(weekend.to_json()["incoming"], "usual");
        assert!(weekend.activity.usual_gap_ms > Some(2 * DAY));
        let gone = read_activity(&db, "mail", NOW + 7 * DAY);
        assert_eq!(gone.unusually_quiet(), Some(true));
    }

    #[test]
    fn one_or_two_talks_or_a_first_busy_week_are_too_little_to_judge() {
        // Each message's age in minutes after the last one, oldest first.
        let two_talks = [8 * 1440 + 6, 8 * 1440 + 4, 8 * 1440 + 3, 6, 4, 3, 0];
        let working_week: Vec<u64> = (0..5).rev().map(|day| day * 1440).collect();
        for ages in [&[6, 4, 3, 0][..], &two_talks, &working_week] {
            let dir = tempfile::tempdir().unwrap();
            let b = bundle(dir.path(), json!({"mail":{"enabled":true}}));
            let (arc, db) = store(&b);
            for (i, age) in ages.iter().enumerate() {
                let at = NOW - 3 * DAY - age * MIN;
                inbound(&arc, "mail", &format!("mail:{i}"), "text", at);
            }
            let activity = read_activity(&db, "mail", NOW);
            assert_eq!(activity.incoming_gap_ms, Some(3 * DAY), "{ages:?}");
            assert_eq!(activity.unusually_quiet(), None, "{ages:?}");
        }
    }

    #[test]
    fn a_text_another_machine_handed_over_does_not_show_that_texts_arrive_here() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage":{"enabled":true}}));
        let (arc, db) = store(&b);
        for i in (0..8).rev() {
            let key = format!("imessage:imessage:{i}");
            inbound(&arc, "imessage", &key, "text", NOW - (7 + i) * DAY);
        }
        let meta = json!({"brought_by":"studio"});
        let only = tempfile::tempdir().unwrap();
        let (arc_only, db_only) = store(&bundle(only.path(), json!({"imessage":{"enabled":true}})));
        inbound_with_meta(
            &arc_only,
            "imessage",
            "imessage:imessage:new",
            "text",
            NOW,
            meta.clone(),
        );
        let says = connected_says(&read_activity(&db_only, "imessage", NOW), NOW);
        assert!(
            says.contains("nothing has come in here on its own yet, no replies yet"),
            "{says}"
        );
        inbound_with_meta(&arc, "imessage", "imessage:imessage:new", "text", NOW, meta);
        let activity = read_activity(&db, "imessage", NOW);
        assert_eq!(activity.last_inbound_ms, Some(NOW));
        assert_eq!(activity.incoming_gap_ms, Some(7 * DAY));
        assert_eq!(activity.unusually_quiet(), Some(true));
    }

    #[test]
    fn a_batch_and_two_earlier_messages_do_not_establish_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"mail":{"enabled":true}}));
        let (arc, db) = store(&b);
        let l = live(json!([connected("mail")]), false);
        for (i, ms) in [2 * DAY, DAY, 30, 20, 10, 0, 0].into_iter().enumerate() {
            inbound(
                &arc,
                "mail",
                &format!("mail:{i}"),
                "text",
                NOW - 60 * DAY - ms,
            );
        }
        let v = &run(&b, &db, Some(&l))[0];
        assert!(v.ok() && v.diagnostic().is_none());
        assert!(v.says.contains("too little history"));
        assert_eq!(v.to_json()["incoming"], "unproven");
        assert!(v.to_json()["usual_gap_ms"].is_null());
    }

    #[test]
    fn relays_late_transcripts_and_placed_calls_are_not_new_arrivals() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"voice":{"enabled":true}}));
        let (arc, db) = store(&b);
        for i in (1..8).rev() {
            inbound(
                &arc,
                "voice_pstn",
                &format!("voice:voice_pstn:{i}"),
                "text",
                NOW - (7 + i) * DAY,
            );
        }
        inbound_with_meta(
            &arc,
            "voice_pstn",
            "voice:voice_pstn:0",
            "text",
            NOW - 7 * DAY,
            json!({"direction":"inbound","late_transcript":false,"relay":null}),
        );
        for (key, meta) in [
            ("voice:voice_pstn:relay", json!({"relay":{"from":"local"}})),
            ("voice:voice_pstn:late", json!({"late_transcript":true})),
        ] {
            inbound_with_meta(&arc, "voice_pstn", key, "text", NOW, meta);
        }
        // Only a call's first event says who placed it, not what the other person says on it.
        for (said, meta) in [
            ("connected", json!({"direction":"outbound"})),
            ("tx", json!({})),
        ] {
            let payload = json!({"params": {"conversation_id":"call-1", "transport_meta":meta,
                "content_blocks": [{"kind": "text", "text": "hi"}]}});
            let event = InboundEvent {
                transport: "voice_pstn",
                idempotency_key: &format!("voice:voice_pstn:{said}:call-1"),
                payload: &payload,
            };
            arc.record_inbound(&event, NOW).unwrap();
        }
        let activity = read_activity(&db, "voice", NOW);
        assert_eq!(activity.incoming_gap_ms, Some(7 * DAY));
        assert_eq!(activity.unusually_quiet(), Some(true));
    }

    #[test]
    fn quiet_does_not_hide_a_known_fault_or_judge_a_remote_copy() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"mail":{"enabled":true}}));
        let (arc, db) = store(&b);
        for i in (0..4).rev() {
            inbound(
                &arc,
                "mail",
                &format!("mail:{i}"),
                "text",
                NOW - (60 + i) * DAY,
            );
        }
        let fault = live(
            json!([{"id":"mail","connected":true,
            "health":{"status":"error","detail":"mailbox reads failed"}}]),
            false,
        );
        let v = &run(&b, &db, Some(&fault))[0];
        assert_eq!(v.says, "mailbox reads failed");
        assert_eq!(v.diagnostic().unwrap().code, codes::SENSE_REPORTS_ERROR);
        assert!(v.to_json()["incoming"].is_null());
        let off = live(json!([]), false);
        let moved = check(
            &b,
            Some(&off),
            &db,
            NOW,
            &SecretRedactor::new(),
            &|| json!([{"name":"other","here":false,"alive":true,"senses":["mail"]}]),
        );
        assert_eq!(moved[0].says, "runs on other, not here");
        assert!(moved[0].to_json()["incoming"].is_null());
    }

    #[test]
    fn busy_names_the_running_chat_and_clears_without_another_message() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"a2a": {"enabled":true}}));
        let (_, db) = store(&b);
        let mut l = live(json!([connected("a2a")]), false);
        l["intake"] = json!({"since_ms": NOW - 2 * MIN, "running": 2, "refused": 3,
            "waiting": 1, "turns": [{"sense":"a2a", "session":"a2a:example",
                "started_ms": NOW - 180 * MIN, "joined": 100, "queued": 4}]});
        let v = &run(&b, &db, Some(&l))[0];
        assert!(!v.ok());
        for text in [
            "busy",
            "2 min",
            "3 messages from people it doesn't know refused",
            "a2a:example",
            "3 h",
            "100 joined",
            "4 waiting",
        ] {
            assert!(v.says.contains(text), "{}", v.says);
        }
        assert!(!v.problem.as_ref().unwrap().fix.contains("fix what sense-"));
        l["intake"]["since_ms"] = Value::Null;
        let v = &run(&b, &db, Some(&l))[0];
        assert!(v.ok() && v.says.contains("100 joined"), "{}", v.says);
        l["senses"][0]["health"]["inbound_busy"] = json!({"since_ms": NOW - MIN,
            "refused": 7, "inflight": 8});
        let v = &run(&b, &db, Some(&l))[0];
        assert!(!v.ok() && v.says.contains("7 refused") && v.says.contains("8 inbound"));
        l["senses"][0]["health"]["inbound_busy"]["refused"] = json!(0);
        let v = &run(&b, &db, Some(&l))[0];
        assert!(v.ok(), "nothing was turned away: {}", v.says);
        l["senses"][0] = connected("a2a");
        assert!(run(&b, &db, Some(&l))[0].ok());
    }

    #[test]
    fn a_chat_with_no_room_is_named_with_its_own_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"teams": {"enabled":true}}));
        let (_, db) = store(&b);
        let mut l = live(json!([connected("teams")]), false);
        let chat = |name: &str, since: u64, count: u64, started: Value, held: Value| {
            json!({"chat": name, "since_ms": NOW - since * MIN, "count": count, "waiting": 64,
                "started_ms": started, "held": held})
        };
        let hour = json!(NOW - 60 * MIN);
        let group = chat("teams:group", 5, 1, hour.clone(), Value::Null);
        l["intake"] = json!({"since_ms": null, "running": 2, "refused": 0, "waiting": 0,
            "refused_on": {"teams": {"count": 0, "chats": [group]}},
            "turns": [{"sense": "teams", "session": "teams:older",
                "started_ms": NOW - 180 * MIN, "joined": 0, "queued": 0}]});
        let check = |l: &Value, has: &[&str], lacks: &[&str]| {
            let v = &run(&b, &db, Some(l))[0];
            assert!(!v.ok(), "{}", v.says);
            for text in has {
                assert!(v.says.contains(text), "{text}: {}", v.says);
            }
            for text in lacks {
                assert!(!v.says.contains(text), "{text}: {}", v.says);
            }
            v.problem.as_ref().unwrap().fix.clone()
        };
        let one = [
            "teams:group busy for 5 min",
            "64 messages",
            "a turn running for 60 min",
            "1 more refused;",
        ];
        let fix = check(&l, &one, &["teams:older", "daemon busy", "more chat"]);
        assert!(fix.contains("ouro-v2 status"));

        // Every turn busy too, with nobody refused for that.
        l["intake"]["since_ms"] = json!(NOW - MIN);
        check(&l, &one, &["daemon busy"]);
        // And with some who were: each cause has its own count.
        l["intake"]["refused"] = json!(13);
        l["intake"]["refused_on"]["teams"]["count"] = json!(7);
        let both = ["daemon busy for 60 s", "7 messages", "teams:older"];
        check(&l, &[&both[..], &one[..]].concat(), &[]);
        l["intake"]["since_ms"] = Value::Null;
        l["intake"]["refused_on"]["teams"]["count"] = json!(0);

        let louder = chat("teams:louder", 1, 40, hour, Value::Null);
        l["intake"]["refused_on"]["teams"]["chats"] = json!([louder, group]);
        check(
            &l,
            &["teams:group", "1 more refused, and 40 in 1 more chat"],
            &[],
        );

        // Kept for another copy of the agent: no turn here has anything to do with it, even
        // while one is running.
        for started in [Value::Null, json!(NOW - 60 * MIN)] {
            let kept = chat("teams:group", 5, 1, started, json!(64));
            l["intake"]["refused_on"]["teams"]["chats"] = json!([kept]);
            let fix = check(&l, &["another copy of the agent"], &["running for"]);
            assert!(fix.contains("other computers") && !fix.contains("status"));
        }
        // One chat of each, in either order: the text gives both causes the advice covers.
        let queued = |since| chat("teams:queued", since, 2, json!(NOW - 60 * MIN), json!(0));
        let kept = |since| chat("teams:kept", since, 40, Value::Null, json!(64));
        for (chats, says) in [
            (
                json!([queued(9), kept(5)]),
                [
                    "waiting behind a turn running for 60 min",
                    "40 in 1 more chat, where some wait to see whether another copy",
                ],
            ),
            (
                json!([queued(5), kept(9)]),
                [
                    "waiting to see whether another copy",
                    "2 in 1 more chat, where some wait for a turn;",
                ],
            ),
        ] {
            l["intake"]["refused_on"]["teams"]["chats"] = chats;
            let fix = check(&l, &says, &[]);
            assert!(fix.contains("other computers") && fix.contains("status"));
        }
        // Some of each in one chat.
        let some = chat("teams:group", 5, 1, json!(NOW - 60 * MIN), json!(63));
        l["intake"]["refused_on"]["teams"]["chats"] = json!([some]);
        let both = [
            "(63 to see whether another copy of the agent answers, the rest behind a turn running for 60 min)",
        ];
        let fix = check(&l, &both, &[]);
        assert!(fix.contains("other computers") && fix.contains("status"));

        l["intake"]["refused_on"] = json!({"a2a": l["intake"]["refused_on"]["teams"]});
        assert!(run(&b, &db, Some(&l))[0].ok(), "another sense's refusals");
    }

    #[test]
    fn a_message_waiting_ten_minutes_on_teams_is_red_and_says_what_the_turn_did() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"teams": {"enabled": true}}));
        let (arc, db) = store(&b);
        inbound(&arc, "teams", "teams:1", "text", NOW - 30 * MIN);
        reply(&arc, "out:teams:1", NOW - 29 * MIN, true);
        // A late transcript still has a turn to finish even though it isn't new traffic.
        inbound_with_meta(
            &arc,
            "teams",
            "teams:2",
            "text",
            NOW - 16 * MIN,
            json!({"late_transcript":true}),
        );
        arc.begin_turn("teams:2", 3, NOW - 16 * MIN).unwrap();
        let l = live(json!([connected("teams")]), false);

        let v = &run(&b, &db, Some(&l))[0];
        assert_eq!(v.activity.incoming_gap_ms, Some(30 * MIN));
        let p = v.problem.as_ref().unwrap();
        assert_eq!(p.code, codes::SENSE_MESSAGE_UNANSWERED);
        assert_eq!(p.actor, RepairActor::AgentRunnable);
        assert_eq!(
            v.says,
            "the latest message came in 16 min ago and has no reply; its turn is still running"
        );
        assert_eq!(
            v.diagnostic().unwrap().code,
            codes::SENSE_MESSAGE_UNANSWERED
        );
        assert_eq!(v.to_json()["ok"], json!(false));
    }

    #[test]
    fn a_message_a_running_turn_answered_with_send_message_is_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let chat = "any;-;ari";
        for (key, at) in [("1", NOW - 23 * MIN), ("2", NOW - 11 * MIN)] {
            let payload = json!({"sense_id": "imessage", "params": {"transport": "imessage",
                "conversation_id": chat, "content_blocks": [{"kind": "text", "text": "hi"}]}});
            arc.record_inbound(
                &InboundEvent {
                    transport: "imessage",
                    idempotency_key: &format!("imessage:imessage:{key}"),
                    payload: &payload,
                },
                at,
            )
            .unwrap();
        }
        arc.begin_turn("imessage:imessage:1", 3, NOW - 23 * MIN)
            .unwrap();
        let l = live(json!([connected("imessage")]), false);
        let send = |session: &str, to: &str, at: u64| {
            let key = format!("tool:send_message:{session}:call-{at}:digest");
            arc.save_side_effect_payload(&key, &json!({"conversation_id": to}))
                .unwrap();
            reply(&arc, &key, at, true);
        };

        // Sent before the message, by another session, or to someone else: none answers it.
        send("imessage:any;-;ari", chat, NOW - 12 * MIN);
        send("scheduled:task-1", chat, NOW - 9 * MIN);
        send("imessage:any;-;ari", "any;-;jordan", NOW - 9 * MIN);
        let unanswered = &run(&b, &db, Some(&l))[0];
        assert_eq!(
            unanswered.says,
            "the latest message came in 11 min ago and has no reply; its turn is still running"
        );
        assert!(!unanswered.ok());

        send("imessage:any;-;ari", chat, NOW - 10 * MIN);
        let answered = &run(&b, &db, Some(&l))[0];
        assert!(answered.ok(), "{}", answered.says);
        assert_eq!(
            answered.says,
            "connected; last message 11 min ago, last reply 10 min ago; too little history to tell how often messages arrive"
        );
    }

    #[test]
    fn a_working_sense_adds_what_it_says_about_itself() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"a2a": {"enabled": true}}));
        let (_arc, db) = store(&b);
        let mut entry = connected("a2a");
        entry["health"]["detail"] = json!("collecting from the relay at https://r.example");
        let verdict = &run(&b, &db, Some(&live(json!([entry]), false)))[0];
        assert!(verdict.ok(), "{}", verdict.says);
        assert!(
            verdict
                .says
                .ends_with("; collecting from the relay at https://r.example"),
            "{}",
            verdict.says
        );
    }

    #[test]
    fn an_answered_chat_and_a_quiet_agent_sense_have_no_known_fault() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(
            dir.path(),
            json!({"cli": {"enabled": true}, "imessage": {"enabled": true},
                   "a2a": {"enabled": true}, "mail": {"enabled": false}}),
        );
        let (arc, db) = store(&b);
        inbound(
            &arc,
            "imessage",
            "imessage:imessage:1",
            "text",
            NOW - 30 * MIN,
        );
        reply(&arc, "out:imessage:imessage:1", NOW - 29 * MIN, true);
        // Another session's send_message answers nobody here.
        reply(&arc, "tool:send_message:imessage:x:1", NOW - 2 * MIN, true);
        // A heart on the reply wants no answer.
        inbound(
            &arc,
            "imessage",
            "imessage:imessage:2",
            "reaction",
            NOW - 20 * MIN,
        );
        // Another agent's FYI needs no answer either.
        inbound(&arc, "a2a", "a2a:a2a:1", "text", NOW - 60 * MIN);
        let l = live(json!([connected("imessage"), connected("a2a")]), false);

        let verdicts = run(&b, &db, Some(&l));
        let ids: Vec<&str> = verdicts.iter().map(|v| v.sense.as_str()).collect();
        assert_eq!(
            ids,
            ["a2a", "imessage"],
            "cli and disabled senses are skipped"
        );
        assert!(verdicts.iter().all(SenseVerdict::ok));
        assert_eq!(
            verdicts[0].says,
            "connected; last message 60 min ago, no replies yet; too little history to tell how often messages arrive"
        );
        assert_eq!(
            verdicts[1].says,
            "connected; last message 30 min ago, last reply 29 min ago; too little history to tell how often messages arrive"
        );
    }

    #[test]
    fn a_turn_that_chose_silence_is_answered_and_keys_not_transports_name_the_sense() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(
            dir.path(),
            json!({"teams": {"enabled": true}, "voice": {"enabled": true},
                   "a_b": {"enabled": true}}),
        );
        let (arc, db) = store(&b);
        // "thanks!" in a group chat: the turn completed with NO_REPLY, and that is an answer.
        inbound(&arc, "teams", "teams:teams:thanks", "text", NOW - 40 * MIN);
        arc.begin_turn("teams:teams:thanks", 3, NOW - 40 * MIN)
            .unwrap();
        arc.complete_turn("teams:teams:thanks").unwrap();
        // sense-voice records its calls under the transport `voice_pstn`.
        inbound(
            &arc,
            "voice_pstn",
            "voice:voice_pstn:call",
            "text",
            NOW - 5 * MIN,
        );
        // `_` in a sense id is literal: aXb's message is not a_b's.
        inbound(&arc, "aXb", "aXb:aXb:1", "text", NOW - 5 * MIN);
        let l = live(
            json!([connected("teams"), connected("voice"), connected("a_b")]),
            false,
        );

        let verdicts = run(&b, &db, Some(&l));
        let says: Vec<(&str, &str)> = verdicts
            .iter()
            .map(|v| (v.sense.as_str(), v.says.as_str()))
            .collect();
        assert!(verdicts.iter().all(SenseVerdict::ok), "{says:?}");
        assert_eq!(
            says,
            [
                (
                    "a_b",
                    "connected; nothing in or out yet; too little history to tell how often messages arrive"
                ),
                (
                    "teams",
                    "connected; last message 40 min ago, no replies yet; too little history to tell how often messages arrive"
                ),
                (
                    "voice",
                    "connected; last message 5 min ago, no replies yet; too little history to tell how often messages arrive"
                ),
            ]
        );
    }

    /// 2026-12-20: three iMessages to slugger each ended in a provider 400, completed with the
    /// error kept, and sent nothing. Completed with an error is not an answer.
    #[test]
    fn a_turn_that_completed_with_an_error_is_not_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        inbound(
            &arc,
            "imessage",
            "imessage:imessage:1",
            "text",
            NOW - 12 * MIN,
        );
        arc.begin_turn("imessage:imessage:1", 3, NOW - 12 * MIN)
            .unwrap();
        arc.note_turn_error("imessage:imessage:1", "HTTP 400: blank text block")
            .unwrap();
        arc.complete_turn("imessage:imessage:1").unwrap();
        let l = live(json!([connected("imessage")]), false);
        let verdicts = run(&b, &db, Some(&l));
        assert_eq!(
            verdicts[0].says,
            "the latest message came in 12 min ago and has no reply; its turn failed (the `work` line has the error)"
        );
        assert_eq!(
            verdicts[0].problem.as_ref().map(|p| p.code),
            Some(codes::SENSE_MESSAGE_UNANSWERED)
        );
    }

    #[test]
    fn refusal_is_not_a_broken_sense_but_an_unconfirmed_send_still_is() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage":{"enabled":true}}));
        let (arc, db) = store(&b);
        let key = "imessage:imessage:1";
        let at = NOW - 12 * MIN;
        inbound(&arc, "imessage", key, "text", at);
        arc.begin_turn(key, 3, at).unwrap();
        arc.refuse_turn(key, "safety", None, &[], &Default::default(), at)
            .unwrap();
        let l = live(json!([connected("imessage")]), false);
        let old = NOW - 2 * DAY;
        reply(&arc, "out:imessage:imessage:0:1", old, false);
        arc.quarantine_side_effect("out:imessage:imessage:0:1", old)
            .unwrap();
        assert!(run(&b, &db, Some(&l))[0].ok());
        reply(&arc, "out:imessage:imessage:1:1", at, false);
        assert_eq!(
            run(&b, &db, Some(&l))[0].problem.as_ref().map(|p| p.code),
            Some(codes::SENSE_SENDS_UNCONFIRMED)
        );
    }

    #[test]
    fn replies_without_a_receipt_are_red() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"a2a": {"enabled": true}}));
        let (arc, db) = store(&b);
        reply(&arc, "out:a2a:ok", NOW - 40 * MIN, true);
        reply(&arc, "out:a2a:lost1", NOW - 30 * MIN, false);
        reply(&arc, "out:a2a:lost2", NOW - 20 * MIN, false);
        reply(&arc, "out:a2a:fresh", NOW - MIN, false);
        let l = live(json!([connected("a2a")]), false);

        let v = &run(&b, &db, Some(&l))[0];
        assert_eq!(
            v.problem.as_ref().unwrap().code,
            codes::SENSE_SENDS_UNCONFIRMED
        );
        assert_eq!(
            v.says,
            "2 replies were sent with no delivery receipt, so people may not have them"
        );
    }

    /// 2026-12-20: a test call was hung up while slugger's last reply waited for the line, and
    /// doctor stayed red about it for a day, with no call left to fix.
    #[test]
    fn a_voice_reply_is_red_only_while_its_call_could_still_be_up() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"voice": {"enabled": true}}));
        let (arc, db) = store(&b);
        let l = live(json!([connected("voice")]), false);
        let check_at = |now| {
            check(&b, Some(&l), &db, now, &SecretRedactor::new(), &|| {
                Value::Null
            })
            .remove(0)
        };
        reply(&arc, "out:voice:ok", NOW - 40 * MIN, true);
        reply(&arc, "out:voice:lost", NOW - 30 * MIN, false);

        let during = check_at(NOW);
        assert_eq!(during.problem.unwrap().code, codes::SENSE_SENDS_UNCONFIRMED);

        let after = check_at(NOW + 4 * 60 * MIN);
        assert!(after.ok(), "{after:?}");
        assert_eq!(
            after.says,
            "connected; last reply 4 h ago; too little history to tell how often messages arrive; the call ended before 1 reply was confirmed spoken"
        );
        assert_eq!(after.to_json()["call_ended_replies"], 1);

        // One the sense says its call ended before is never red.
        reply(&arc, "out:voice:late", NOW + 4 * 60 * MIN, false);
        arc.record_refusal("out:voice:late", None, NOW + 4 * 60 * MIN)
            .unwrap();
        assert!(
            check_at(NOW + 4 * 60 * MIN)
                .says
                .ends_with("; calls ended before 2 replies were confirmed spoken")
        );

        // The next reply that plays closes the matter.
        reply(&arc, "out:voice:next", NOW + 5 * 60 * MIN, true);
        assert_eq!(
            check_at(NOW + 5 * 60 * MIN).says,
            "connected; last reply 0 s ago; too little history to tell how often messages arrive"
        );
    }

    #[test]
    fn daemon_down_pause_disconnect_and_reported_errors_are_red_with_who_fixes_them() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(
            dir.path(),
            json!({"teams": {"enabled": true}, "mail": {"enabled": true},
                   "a2a": {"enabled": true}, "voice": {"enabled": true}}),
        );
        let db = bundle_db_path(b.root());
        let redactor = SecretRedactor::new();
        redactor.add_vault_value("vault-secret-77");

        let check =
            |live: Option<&Value>| super::check(&b, live, &db, NOW, &redactor, &|| Value::Null);
        let down = check(None);
        assert!(
            down.iter()
                .all(|v| v.problem.as_ref().unwrap().code == codes::DAEMON_NOT_RUNNING)
        );

        let paused = check(Some(&live(json!([]), true)));
        assert_eq!(
            paused[0].problem.as_ref().unwrap().actor,
            RepairActor::HumanChoice
        );

        let l = live(
            json!([
                {"id": "teams", "connected": false},
                {"id": "mail", "connected": true,
                 "health": {"status": "error", "detail": "2 mailbox reads failed (token vault-secret-77)"}},
                {"id": "a2a", "connected": true, "health": {"status": "needs_config", "detail": null}},
                {"id": "voice", "connected": true, "paused": true},
            ]),
            false,
        );
        let v = check(Some(&l));
        let by = |id: &str| v.iter().find(|x| x.sense == id).unwrap();
        assert_eq!(
            by("teams").problem.as_ref().unwrap().code,
            codes::SENSE_DISCONNECTED
        );
        assert_eq!(
            by("mail").says,
            "2 mailbox reads failed (token [REDACTED:vault])"
        );
        assert!(!by("mail").says.contains("vault-secret-77"));
        assert_eq!(
            by("a2a").says,
            "sense-a2a reports needs_config and gives no reason"
        );
        assert!(
            by("a2a")
                .problem
                .as_ref()
                .unwrap()
                .fix
                .contains("`sense-a2a --help`")
        );
        assert_eq!(
            by("voice").problem.as_ref().unwrap().code,
            codes::SENSE_PAUSED
        );
    }

    #[test]
    fn a_sense_that_moved_to_another_live_copy_is_green_and_says_where_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let db = bundle_db_path(b.root());
        let off = live(json!([{"id": "imessage", "connected": false}]), false);
        let run = |live: Option<&Value>, here: bool, alive: bool, senses: Value| {
            let copies = json!([
                {"name": "old-mac", "here": true, "alive": true, "senses": []},
                {"name": "new-mac", "here": here, "alive": alive, "stopped": !alive, "senses": senses},
            ]);
            check(&b, live, &db, NOW, &SecretRedactor::new(), &|| {
                copies.clone()
            })
            .remove(0)
        };
        let moved = run(Some(&off), false, true, json!(["mail", "imessage"]));
        assert!(moved.ok() && moved.diagnostic().is_none());
        assert_eq!(moved.says, "runs on new-mac, not here");
        assert_eq!(moved.to_json()["runs_on"], "new-mac");

        // Nobody has it: that copy is gone, or hasn't got it either, or is this one's old note.
        for nobody in [
            run(Some(&off), false, false, json!(["imessage"])),
            run(Some(&off), false, true, json!(["mail"])),
            run(Some(&off), true, true, json!(["imessage"])),
        ] {
            let problem = nobody.problem.unwrap();
            assert_eq!(problem.code, codes::SENSE_DISCONNECTED);
            // Following this on the machine it moved from must not start a second copy.
            assert!(problem.fix.contains("two copies could answer"));
            assert_eq!(nobody.runs_on, None);
        }
        // Paused, it is off here too, unless it is still connected: messages may come only here.
        let held = |connected: bool, all: bool| {
            let sense = json!([{"id": "imessage", "connected": connected, "paused": true}]);
            run(Some(&live(sense, all)), false, true, json!(["imessage"]))
        };
        assert!(held(false, false).ok());
        for red in [held(true, false), held(false, true)] {
            assert_eq!(red.problem.unwrap().code, codes::SENSE_PAUSED);
        }

        // Unheard of, it is red, and still not this machine's to start.
        let copies = json!([{"name": "new-mac", "here": false, "alive": false, "stopped": false,
                             "senses": ["imessage"]}]);
        let unheard = check(&b, Some(&off), &db, NOW, &SecretRedactor::new(), &|| {
            copies.clone()
        });
        assert!(!unheard[0].ok());
        assert_eq!(unheard[0].runs_on.as_deref(), Some("new-mac"));

        // Connected here, or with no daemon here, it is judged as before.
        let on = live(json!([connected("imessage")]), false);
        assert_eq!(
            run(Some(&on), false, true, json!(["imessage"])).runs_on,
            None
        );
        let down = run(None, false, true, json!(["imessage"]));
        assert_eq!(down.problem.unwrap().code, codes::DAEMON_NOT_RUNNING);
    }

    #[test]
    fn activity_and_pauses_that_were_not_read_are_named_not_shown_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"mail": {"enabled": true}}));
        let (arc, db) = store(&b);
        inbound(&arc, "mail", "mail:known", "text", NOW - MIN);
        let mut l = live(json!([connected("mail")]), false);
        l["paused"] = Value::Null;
        let v = {
            let _budget = ouro_arc::ReadBudget::enter(std::time::Duration::ZERO, || false);
            run(&b, &db, Some(&l)).remove(0)
        };
        let shown = v.to_json();
        assert_eq!(shown["ok"], true, "connected, so not a fault: {shown}");
        assert_eq!(shown["unread"], true, "nor proof that it works: {shown}");
        assert!(shown["unconfirmed_sends"].is_null(), "{shown}");
        assert!(
            shown["activity_error"]
                .as_str()
                .unwrap()
                .contains("deadline")
        );
        assert!(
            v.says.contains("couldn't be read") && v.says.contains("paused"),
            "{}",
            v.says
        );
        assert!(!v.says.contains("nothing in or out"), "{}", v.says);

        let read = run(&b, &db, Some(&l)).remove(0);
        assert_eq!(read.activity.last_inbound_ms, Some(NOW - MIN));
        assert_eq!(read.to_json()["unconfirmed_sends"], 0);
    }

    #[test]
    fn activity_reads_nothing_from_a_missing_db_or_an_odd_sense_id() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none.db");
        assert_eq!(
            read_activity(&missing, "teams", NOW),
            SenseActivity::default()
        );
        let b = bundle(dir.path(), json!({}));
        let (_arc, db) = store(&b);
        assert_eq!(read_activity(&db, "te'ams", NOW), SenseActivity::default());
        assert_eq!(read_activity(&db, "", NOW), SenseActivity::default());
        assert_eq!(
            connected_says(
                &SenseActivity {
                    last_reply_ms: Some(NOW - 3 * MIN),
                    ..Default::default()
                },
                NOW
            ),
            "connected; last reply 3 min ago; too little history to tell how often messages arrive"
        );
        assert_eq!(
            connected_says(&SenseActivity::default(), NOW),
            "connected; nothing in or out yet; too little history to tell how often messages arrive"
        );
        assert_eq!(age(3 * 3_600_000), "3 h");
        assert_eq!(age(3 * 86_400_000), "3 d");
    }
}
