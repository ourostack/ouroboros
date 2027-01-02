//! What `ouro-v2 doctor` says about each enabled sense: is it working for the people who talk
//! to the agent through it?
//!
//! One source per fact, and no address to guess:
//!
//! - **Live, from the running daemon** (`GET /v1/status`): whether the sense is connected, how
//!   its running turns get on, and the health it reported over the Sense Protocol. A sense's own checks (sends failing in a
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
//! The daemon says when it turns a sense away because its channel moved, or may have.
//!
//! A sense is red when the daemon isn't running, when the sense isn't connected, when it reports
//! `error` or `needs_config`, when it or the agent is paused (said only when nothing else is
//! wrong, since a paused agent still answers), when its replies went out with no receipt (on
//! Voice, only while the call could still be up), or, on
//! a chat sense, when the latest message has waited [`UNANSWERED_AFTER_MS`] with no reply and no
//! running turn that has read it is still making progress, or, where replies are sent whole, when
//! people usually waited over [`SLOW_ANSWERS_MS`] for one in the last day.

use crate::Daemon;
use crate::nerves::imessage_health::SelfHealingThresholds;
use ouro_arc::{QueryOptions, bundle_db_path, query_readonly_sql};
use ouro_core::ouro_cli::agent_word;
use ouro_core::redact::SecretRedactor;
use ouro_core::waiting::BESIDE;
use ouro_mind::{Bundle, Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::Path;

pub mod codes {
    /// The daemon isn't running, so no sense is answering.
    pub const DAEMON_NOT_RUNNING: &str = "daemon_not_running";
    /// The daemon runs and didn't answer in time, so nothing is known of its senses.
    pub const DAEMON_NOT_ANSWERING: &str = "daemon_not_answering";
    /// The agent, or this sense, was paused on purpose.
    pub const SENSE_PAUSED: &str = "sense_paused";
    /// The sense is enabled but not connected to the daemon.
    pub const SENSE_DISCONNECTED: &str = "sense_disconnected";
    /// The daemon runs with no socket for senses, so none of them can connect until it restarts.
    pub const DAEMON_HAS_NO_SENSE_SOCKET: &str = "daemon_has_no_sense_socket";
    /// The sense told the daemon it is broken, or needs setting up.
    pub const SENSE_REPORTS_ERROR: &str = "sense_reports_error";
    pub const INTAKE_BUSY: &str = "intake_busy";
    /// The model provider refuses the agent's sign-in, so the sense's messages go unanswered.
    pub const SENSE_MODEL_REJECTED: &str = "sense_model_rejected";
    /// Replies on the sense went out with no delivery receipt.
    pub const SENSE_SENDS_UNCONFIRMED: &str = "sense_sends_unconfirmed";
    /// The latest message on a chat sense has waited too long with no reply.
    pub const SENSE_MESSAGE_UNANSWERED: &str = "sense_message_unanswered";
    /// People on a chat sense usually wait too long before they hear anything back.
    pub const SENSE_ANSWERS_SLOW: &str = "sense_answers_slow";
}

/// How long the latest message on a chat sense may wait for a reply before it is red.
pub const UNANSWERED_AFTER_MS: u64 = 10 * 60 * 1_000;
// 45 s: Slugger 2026-12-31, from one agent's iMessages: the usual wait was 14 to 37 s on ten good days,
// then 71 to 122 s on three slow ones; one agent, a guess for others.
pub const SLOW_ANSWERS_MS: u64 = 45 * 1_000;
// 10 answers: Slugger 2026-12-31, so a slow answer or two isn't a slow day; guess.
const SLOW_ANSWERS_OF: u64 = 10;
/// Chat senses that send a reply once, whole, so its send is when the person first hears something.
/// Teams and Telegram show a reply as it is written, and only the finished one is recorded.
const WHOLE_REPLY_SENSES: [&str; 2] = ["imessage", "bluebubbles"];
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

/// A local console or a connection to other agents alone can't take people's messages.
pub fn reaches_people(id: &str) -> bool {
    CHAT_SENSES.contains(&id) || matches!(id, "mail" | "voice" | "pstn")
}

/// What `state/ouro.db` records about one sense.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenseActivity {
    /// When the latest message that wants an answer came in: not a reaction, nor what another of
    /// the agent's sessions handed to this chat.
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
    /// `failed` (it completed with an error, so nothing was said), or `unresolved` (its reader
    /// is missing or its reader links cycle).
    pub latest_turn: Option<String>,
    /// The transport and conversation the latest message came in on.
    pub latest_chat: Option<(String, String)>,
    /// The journal key, to match a live recovery's explicit list of messages it read.
    pub latest_inbound_key: Option<String>,
    /// Whether a running turn has read the latest message: it opened with it, or took it in.
    pub turn_read_it: bool,
    /// Whether a side turn, which older versions ran beside a busy one, read it and rested.
    pub side_rested: bool,
    /// When the agent last wrote in that conversation, from any session, with a receipt.
    pub last_wrote_there_ms: Option<u64>,
    /// The answers of the last day: each send that a message was waiting for, in its own chat.
    /// `None` on a sense where that isn't measured.
    pub answered: Option<u64>,
    /// How long people usually waited for one, from the first message it followed: the middle wait.
    pub usual_wait_ms: Option<u64>,
    /// Why the rest couldn't be read. Its empty values then mean unknown, not none.
    pub unread: Option<String>,
    /// Why the answer counts and waits couldn't be read after the earlier activity succeeded.
    pub answer_waits_unread: Option<String>,
}

/// How the turn running in one conversation gets on, as the daemon reports it.
#[derive(Debug, Clone, Copy)]
struct TurnProgress {
    since_ms: u64,
    stuck: bool,
    /// It only waits for something outside it.
    waits: bool,
}

impl TurnProgress {
    fn at_work(self) -> bool {
        !self.stuck && !self.waits
    }
}

/// What to do about a late message while a turn runs in its chat, `read` by it or not. The line
/// itself says only that the turn is still running: its words are what identify a problem, so a
/// change here is not told as a new one.
fn running_fix(read: bool, progress: Option<TurnProgress>) -> String {
    let unread = if read { "" } else { " and hasn't read it" };
    let Some(p) = progress else {
        let what = if read {
            "is starting or has stopped"
        } else {
            "is starting or has stopped, and hasn't read it"
        };
        return format!("the turn in its chat {what}: {MEND}");
    };
    if p.waits {
        return format!(
            "its turn only waits for something outside it, such as a sign-in{unread}. `ouro-v2 status` shows what. It goes on by itself once that works again, so put that right; if the person can't wait, answer them with `send_message`"
        );
    }
    if p.stuck {
        return format!(
            "the turn has made no progress for {}{unread}: {MEND}",
            age(p.since_ms)
        );
    }
    "nothing has stopped: the turn at work in its chat hasn't read it, and it or the one after it takes the message. `ouro-v2 status` shows what's running; if the person can't wait, answer them with `send_message`".into()
}

const MEND: &str = "read the turn in the daemon's log (`ouro-v2 status` shows what's running), fix what stopped it, and answer the person";

/// The turn whose model loop runs in the latest message's conversation, if `turns` (the status's
/// `active_turns`) lists one. One still starting, or told to stop, isn't at work on it.
fn turn_progress(turns: &Value, activity: &mut SenseActivity) -> Option<TurnProgress> {
    let (transport, conversation) = activity.latest_chat.as_ref()?;
    let turn = turns.as_array()?.iter().find(|t| {
        t["transport"] == transport.as_str()
            && t["conversation_id"] == conversation.as_str()
            && t["steerable"] == true
    })?;
    let limit = SelfHealingThresholds::default().stuck_turn_after_ms;
    let still = turn["still_ms"].as_u64()?;
    if activity.latest_inbound_key.as_ref().is_some_and(|key| {
        turn["recovery_reads"]
            .as_array()
            .is_some_and(|read| read.iter().any(|read| read.as_str() == Some(key)))
    }) {
        activity.turn_read_it = true;
        activity.latest_turn = Some("running".into());
    }
    Some(TurnProgress {
        // A daemon from before this field says only how long it has stood still.
        since_ms: turn["since_progress_ms"].as_u64().unwrap_or(still),
        stuck: still >= limit,
        waits: turn["waits"] == true,
    })
}

impl SenseActivity {
    pub fn read_error(&self) -> Option<&str> {
        self.unread
            .as_deref()
            .or(self.answer_waits_unread.as_deref())
    }

    /// The usual wait and the number of answers, when that wait is too long and there were enough
    /// answers to say so.
    fn slow_answers(&self) -> Option<(u64, u64)> {
        self.usual_wait_ms
            .zip(self.answered)
            .filter(|&(wait, answers)| wait > SLOW_ANSWERS_MS && answers >= SLOW_ANSWERS_OF)
    }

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
    /// It is off here, and the other machines' notes couldn't be read, so one of them may have it.
    /// Nothing here is to be started then either.
    pub may_run_elsewhere: bool,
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

    pub fn known_ok(&self) -> Option<bool> {
        let ok = self.ok();
        if self.unknown || self.pause_unread || (ok && self.activity.read_error().is_some()) {
            None
        } else {
            Some(ok)
        }
    }

    pub fn unread(&self) -> bool {
        self.unknown
            || self.pause_unread
            || self.activity.read_error().is_some()
            || self
                .problem
                .as_ref()
                .is_some_and(|p| p.code == codes::DAEMON_NOT_ANSWERING)
    }

    pub fn to_json(&self) -> Value {
        let a = &self.activity;
        let incoming = (self.known_ok() == Some(true) && self.runs_on.is_none()).then(|| {
            match a.unusually_quiet() {
                Some(true) => "quiet",
                Some(false) => "usual",
                None => "unproven",
            }
        });
        json!({
            "sense": self.sense,
            "ok": self.known_ok(),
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
            "answered": a.answered,
            "usual_wait_ms": a.usual_wait_ms,
            "runs_on": self.runs_on,
            // An earlier fault has not cleared when nothing could be asked about it.
            "unread": self.unread(),
            "activity_error": a.read_error(),
        })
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
/// `GET /v1/status` answer, `None` when no daemon is running.
pub fn check_senses(daemon: &Daemon, live: Option<&Value>) -> Vec<SenseVerdict> {
    check(
        daemon.bundle(),
        live.map(|status| &status["senses"]),
        live.map_or(&Value::Null, |status| &status["active_turns"]),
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

/// The copy on another machine that the record of channel `id` names. By its machine's id, since
/// a name can change or be on two.
fn owner_of<'a>(copies: &'a Value, id: &str) -> Option<&'a Value> {
    copies.as_array()?.iter().find(|c| {
        let channels = c["channels"].as_array();
        c["here"] == false && channels.is_some_and(|all| all.iter().any(|s| s == id))
    })
}

/// [`check_senses`] on its parts: `live` is the status's `senses` and `turns` its
/// `active_turns`. `copies` reads the agent's copies, when a sense isn't here.
pub fn check(
    bundle: &Bundle,
    live: Option<&Value>,
    turns: &Value,
    db: &Path,
    now_ms: u64,
    redactor: &SecretRedactor,
    copies: &dyn Fn() -> Value,
) -> Vec<SenseVerdict> {
    let copies = std::cell::LazyCell::new(copies);
    let provider = bundle.agent.outward.provider.as_deref();
    let renew = crate::providers::sign_in(
        &ouro_core::ouro_cli::agent_word(bundle.root()),
        provider.unwrap_or("<provider>"),
    );
    let restart = crate::heart::launchd::restart_command(bundle.root());
    // Its record, since a file at the socket's path can be left from a daemon before.
    // Unix only: a Windows that has no such sockets gives no daemon one, however often it restarts.
    let socketless = cfg!(unix)
        && crate::read_descriptor(bundle.root()).is_some_and(|d| d.sense_socket.is_none());
    let enabled = bundle
        .agent
        .senses
        .iter()
        .filter(|(id, sc)| sc.enabled && !IN_PROCESS_SENSES.contains(&id.as_str()));
    enabled
        .map(|(id, _)| {
            let mut activity = read_activity(db, id, now_ms);
            let progress = turn_progress(turns, &mut activity);
            let mut found = verdict(id, live, (&restart, &renew), activity, progress, now_ms, redactor);
            if let Some(problem) = &mut found.problem
                && problem.code == codes::SENSE_DISCONNECTED
                && socketless
            {
                found.says = "the daemon runs with no socket for its senses, so none of them can connect and nothing arrives or leaves here".into();
                *problem = Problem {
                    code: codes::DAEMON_HAS_NO_SENSE_SOCKET,
                    fix: "run `ouro-v2 doctor --fix`, which restarts the daemon, since only a new one makes that socket; if it stays red, read in the daemon's log what it said when it started".into(),
                    actor: RepairActor::AgentRunnable,
                };
            }
            // One connected here gets the messages that come here, even paused.
            let off_here = live.is_some_and(|live| {
                let entry = live_entry(live, id).unwrap_or(&Value::Null);
                live["daemon_silent"] != true && entry["connected"] != true && !unanswered(entry)
            });
            // Several machines may run these, and their address picks one.
            let one_address = live.is_some() && ["teams", "voice"].contains(&id.as_str());
            let brought = one_address.then(|| owner_of(&copies, id)).flatten();
            let found = match brought.and_then(|c| c["name"].as_str()) {
                None => found,
                Some(machine) => SenseVerdict {
                    says: format!(
                        "{}; it was last brought to {machine}, and only the machine its address leads to gets what people send",
                        found.says
                    ),
                    ..found
                },
            };
            if !off_here {
                return found;
            }
            let entry = live.and_then(|live| live_entry(live, id));
            let entry = entry.unwrap_or(&Value::Null);
            let running = copy_with(&copies, id);
            if let Some(machine) = entry["moved_to"].as_str()
                && !running.as_ref().is_some_and(|(_, alive)| *alive)
            {
                let word = agent_word(bundle.root());
                let owner = owner_of(&copies, id);
                let machine = owner.and_then(|c| c["name"].as_str()).unwrap_or(machine);
                // One that said it stopped may be back by now, where this one can't hear it.
                // 20 min: Claude 12-30, as long as a channel's claim keeps others off; a guess.
                let lately = |c: &Value| c["seen_s_ago"].as_u64().is_some_and(|s| s < 20 * 60);
                let heard = owner
                    .is_some_and(|c| c["alive"] == true || (c["stopped"] == true && lately(c)));
                let (says, fix) = match heard {
                    true => (
                        format!("moved to {machine}, where it isn't connected now"),
                        format!(
                            "start the agent on {machine} and run `ouro-v2 doctor` there; to have the channel here instead, run `ouro-v2 senses --bring --agent {word}` here once the agent no longer runs there"
                        ),
                    ),
                    // It may be working there: this machine may be the one that is cut off.
                    false => (
                        format!("moved to {machine}, which hasn't been heard from lately"),
                        format!(
                            "check that {machine} is up and both machines are online; run `ouro-v2 senses --bring --agent {word}` here only if {machine} is gone for good, or two copies could answer the same person"
                        ),
                    ),
                };
                return SenseVerdict {
                    says,
                    problem: Some(Problem {
                        code: codes::SENSE_DISCONNECTED,
                        fix,
                        actor: RepairActor::AgentRunnable,
                    }),
                    runs_on: Some(machine.into()),
                    ..found
                };
            }
            if entry["may_have_moved"] == true {
                return SenseVerdict {
                    says: "off here until this computer, which was away, has read whether another took the channel".into(),
                    problem: Some(Problem {
                        code: codes::SENSE_DISCONNECTED,
                        fix: "it comes back by itself within a minute or two of reading the bundle's git remote; if it doesn't, check that this computer is online and can fetch from that remote".into(),
                        actor: RepairActor::AgentRunnable,
                    }),
                    ..found
                };
            }
            let disconnected =
                matches!(&found.problem, Some(p) if p.code == codes::SENSE_DISCONNECTED);
            if disconnected
                && let Some(why) = copies["unread"].as_str()
            {
                return SenseVerdict {
                    says: format!(
                        "{}, and the notes that say whether another machine runs it can't be read from here ({why})",
                        found.says
                    ),
                    problem: Some(Problem {
                        code: codes::SENSE_DISCONNECTED,
                        fix: format!(
                            "do what the `copies` line says, then run doctor again: it may be fine on another machine. Start sense-{id} here only once you know no other machine runs it, or two copies could answer the same person"
                        ),
                        actor: RepairActor::AgentRunnable,
                    }),
                    may_run_elsewhere: true,
                    ..found
                };
            }
            match running {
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
    (restart, renew): (&str, &str),
    activity: SenseActivity,
    progress: Option<TurnProgress>,
    now_ms: u64,
    redactor: &SecretRedactor,
) -> SenseVerdict {
    let red = |says: String, code, fix: String, actor| SenseVerdict {
        sense: id.to_string(),
        says,
        problem: Some(Problem { code, fix, actor }),
        activity: activity.clone(),
        runs_on: None,
        may_run_elsewhere: false,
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
    if live["daemon_silent"] == true {
        return red(
            "the daemon is running but didn't answer in time, so whether this sense works isn't known"
                .into(),
            codes::DAEMON_NOT_ANSWERING,
            format!(
                "run `ouro-v2 doctor` again in a few minutes: a busy machine's daemon answers late. Only if it still doesn't answer and the machine isn't busy, run {restart}, which cuts off any reply it is writing"
            ),
            RepairActor::AgentRunnable,
        );
    }
    let entry = live_entry(live, id).unwrap_or(&Value::Null);
    if unanswered(entry) {
        return SenseVerdict {
            sense: id.to_string(),
            says: "the daemon is running but didn't answer, so whether this sense works is unknown"
                .into(),
            problem: None,
            activity,
            runs_on: None,
            may_run_elsewhere: false,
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
    // Only for Teams so far (ourostack/ouroboros#3266): it answers every message with HTTP 200, so
    // nobody there can tell that none is answered.
    let refused = id == "teams" && entry["model_login_rejected"] == true;
    const REFUSED: &str = "the model provider refuses the agent's sign-in, so messages are taken in and go unanswered";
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
            if refused {
                format!("{detail}; also, {REFUSED}")
            } else {
                detail
            },
            codes::SENSE_REPORTS_ERROR,
            fix,
            RepairActor::AgentRunnable,
        );
    }
    if refused {
        return red(
            format!("connected, but {REFUSED}"),
            codes::SENSE_MODEL_REJECTED,
            format!(
                "sign in again: {renew}; a message that still waits is answered after that. `ouro-v2 doctor --probe` asks every configured model, in case another one's sign-in is the lost one"
            ),
            RepairActor::AgentRunnable,
        );
    }
    let all_paused = live["paused"] == json!(true);
    let paused = all_paused || entry["paused"] == json!(true);
    let resume = if all_paused {
        "`ouro-v2 senses --resume`".to_string()
    } else {
        // That command ends only the whole agent's pause.
        format!("the control action `set_sense_paused` with `senseId` `{id}` and `paused` false")
    };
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
    // A side turn's silence leaves the message with its own turn, unless that one is over.
    let own_over = matches!(
        activity.latest_turn.as_deref(),
        Some("failed" | "abandoned")
    );
    let read = activity.turn_read_it || (activity.side_rested && !own_over);
    // A completed turn is an answer, even a deliberately silent one (`NO_REPLY`); one that
    // completed with an error is not.
    let turn = match activity.latest_turn.as_deref() {
        Some("completed" | "refused") => None,
        Some("failed") => Some("its turn failed (the `work` line has the error)"),
        Some("running") => Some("its turn is still running"),
        Some("pending") => Some("its turn is still waiting to run"),
        Some("abandoned") => Some("its turn failed and was given up on"),
        Some("unresolved") => Some("the turn that read it is missing or cannot be resolved"),
        _ => Some("no turn started for it"),
    };
    let late =
        waited.filter(|&w| w >= UNANSWERED_AFTER_MS && turn.is_some() && CHAT_SENSES.contains(&id));
    let working = progress.filter(|p| read && p.at_work());
    if let Some(turn) = turn
        && let Some(late) = late
        && working.is_none()
    {
        return red(
            format!(
                "the latest message came in {} ago and has no reply; {turn}{running}{}{}",
                age(late),
                // A try that failed is made again only after the resume.
                if paused { "; it is paused" } else { "" },
                (full.or(crowded).map(|why| format!("; {why}"))).unwrap_or_default()
            ),
            codes::SENSE_MESSAGE_UNANSWERED,
            if activity.latest_turn.as_deref() == Some("running") {
                running_fix(read, progress)
            } else if paused {
                format!(
                    "read the turn in the daemon's log and fix what stopped it. The pause holds a new try and a message the agent starts, so its answer comes once they write again, or after the resume, which is for a person to decide: {resume}"
                )
            } else {
                MEND.into()
            },
            RepairActor::AgentRunnable,
        );
    }
    if let Some((wait, answers)) = activity.slow_answers() {
        return red(
            format!(
                "in the last day people usually waited {} for an answer, across {answers} answers",
                age(wait)
            ),
            codes::SENSE_ANSWERS_SLOW,
            "find which part is slow and fix its cause: for turns that start late, `SELECT ts_ms, preparation FROM daemon_events WHERE preparation IS NOT NULL ORDER BY ts_ms DESC` with `arc_query` has how long the recent ones took to get ready, step by step. It stays red until most of the last day's answers are quick, and a quiet day can clear it too".into(),
            RepairActor::AgentRunnable,
        );
    }
    if paused {
        return red(
            if id == "ahp" && all_paused {
                "paused: the Copilot app's messages are refused until the resume".into()
            } else {
                "paused: whoever writes is answered, and what the agent starts itself, such as check-ins and reminders, waits".into()
            },
            codes::SENSE_PAUSED,
            format!("when the pause should end, use {resume}"),
            RepairActor::HumanChoice,
        );
    }
    let mut says = match (late, working) {
        (Some(late), Some(p)) => working_says(&activity, late, p, now_ms),
        _ => connected_says(&activity, now_ms),
    };
    says += &running;
    if let Some(peers) = entry["busy_peers"].as_array().filter(|p| !p.is_empty()) {
        let names = peers
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        says += &format!(
            "; busy peers: {}; retrying automatically",
            redactor.redact(&names)
        );
    }
    if let Some(error) = entry["busy_peers"]["error"].as_str() {
        says += &format!("; {}", redactor.redact(error));
    }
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
        may_run_elsewhere: false,
        unknown: false,
        pause_unread,
    }
}

/// A late message its turn has read and is at work on: no fault, but whoever reads the line sees
/// that someone waits.
fn working_says(a: &SenseActivity, late: u64, turn: TurnProgress, now_ms: u64) -> String {
    let wrote = a.last_wrote_there_ms.map_or_else(
        || "nothing written to them yet".into(),
        |t| format!("last wrote to them {} ago", age(now_ms.saturating_sub(t))),
    );
    let read = if a.turn_read_it {
        "its turn has read it and is working"
    } else {
        "a side turn read it and said nothing; the running turn is working"
    };
    let mut says = format!(
        "connected; the latest message came in {} ago and has no reply yet; {read}, last progress {} ago; {wrote}",
        age(late),
        age(turn.since_ms)
    );
    if let (Some(true), Some(gap), Some(usual)) =
        (a.unusually_quiet(), a.incoming_gap_ms, a.usual_gap_ms)
    {
        says += &format!(
            "; unusually quiet: {} since a message last came in here on its own, usually {} or less. Check incoming delivery",
            age(gap),
            age(usual)
        );
    }
    if a.usual_gap_ms.is_none() {
        says += TOO_LITTLE_HISTORY;
    }
    says
}

const TOO_LITTLE_HISTORY: &str = "; too little history to tell how often messages arrive";

fn connected_says(a: &SenseActivity, now_ms: u64) -> String {
    if let Some(why) = a.read_error() {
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
        says += TOO_LITTLE_HISTORY;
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
    // the session that called it: one the latest message's own chat sent to itself answers it. So does
    // one from the side turn an older version ran beside a busy one there. Either way that turn
    // answers only the messages it was given (`beside:<message>\n<side turn>`), not one that came
    // while it ran. Which those were is forgotten after a week, and unknown from an older version. Then they
    // answer whatever came before they were sent.
    let call_over = match id {
        "voice" => now_ms.saturating_sub(CALL_OVER_AFTER_MS),
        _ => 0,
    };
    let ours = format!(
        "action = 'sense.outbound' AND (idempotency_key GLOB 'out:{id}:*' \
         OR (idempotency_key GLOB 'out:owed:*' AND instr( \
           substr(idempotency_key, 10 + instr(substr(idempotency_key, 10), ':')), '{id}:') = 1))"
    );
    // A late transcript, a text another machine handed over and a call the agent placed can have a
    // turn to check, but none shows that messages still arrive here. A relay is neither: another of
    // the agent's sessions wrote it.
    // The usual silence is the second longest, so one earlier outage doesn't make the next look
    // normal. It is looked for over weeks: a busy chat's last messages are all from one evening.
    let sql = format!(
        "WITH RECURSIVE messages AS NOT MATERIALIZED ( \
           SELECT seq, idempotency_key AS k, received_at_ms AS at, payload FROM inbound_journal \
           WHERE instr(idempotency_key, '{id}:') = 1 AND NOT EXISTS ( \
             SELECT 1 FROM json_each(COALESCE(json_extract(payload, '$.params.content_blocks'), '[]')) \
             WHERE json_extract(value, '$.kind') IN ('reaction', 'approval_answer')) \
         ), latest AS ( \
           SELECT k, at, json_extract(payload, '$.params.transport') AS tr, \
                  json_extract(payload, '$.params.conversation_id') AS conv \
           FROM messages \
           WHERE COALESCE(json_extract(payload, '$.params.transport_meta.relay'), 0) = 0 \
           ORDER BY seq DESC LIMIT 1 \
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
         ), wrote AS ( \
           SELECT j.idempotency_key AS sent, COALESCE(j.resolved_at_ms, j.attempted_at_ms) AS at \
           FROM latest JOIN side_effect_journal j JOIN side_effect_payloads p USING (idempotency_key) \
           WHERE j.action = 'sense.outbound' AND j.status = 'receipt' \
             AND json_extract(p.payload, '$.conversation_id') = conv \
         ), own AS ( \
           SELECT k AS key FROM latest UNION ALL SELECT 'back:' || k FROM latest \
         ), readers(key) AS ( \
           SELECT k FROM latest UNION \
           SELECT substr(f.name, instr(f.name, char(10)) + 1) FROM readers r JOIN control_flags f \
             ON f.value = 1 AND ( \
               (f.name > 'joined:' || r.key || char(10) AND f.name < 'joined:' || r.key || char(11)) \
               OR (f.name > 'waited:' || r.key || char(10) AND f.name < 'waited:' || r.key || char(11))) \
         ), reader AS ( \
           SELECT key FROM readers r WHERE NOT EXISTS (SELECT 1 FROM control_flags f \
             WHERE f.value = 1 AND ( \
               (f.name > 'joined:' || r.key || char(10) AND f.name < 'joined:' || r.key || char(11)) \
               OR (f.name > 'waited:' || r.key || char(10) AND f.name < 'waited:' || r.key || char(11)))) \
         ), told AS ( \
           SELECT MAX(wrote.at) AS at FROM wrote, latest \
           WHERE instr(sent, 'tool:send_message:' || tr || ':' || conv || ':') = 1 \
             OR (instr(sent, 'tool:send_message:' || tr || ':' || conv || '{BESIDE}:') = 1 \
               AND (EXISTS (SELECT 1 FROM own JOIN control_flags f \
                   ON f.name > 'beside:' || key || char(10) AND f.name < 'beside:' || key || char(11) \
                   AND f.value = 1 AND f.changed_at_ms <= wrote.at) \
                 OR NOT EXISTS (SELECT 1 FROM control_flags f \
                   WHERE f.name > 'beside:' AND f.name < 'beside;' AND f.changed_at_ms <= wrote.at))) \
             OR ((instr(sent, 'side:{id}:') = 1 OR instr(sent, 'side:back:{id}:') = 1) \
               AND (EXISTS (SELECT 1 FROM own JOIN control_flags f \
                   ON f.name = 'beside:' || key || char(10) || sent AND f.value = 1) \
                 OR NOT EXISTS (SELECT 1 FROM control_flags f \
                   WHERE f.name > 'beside:' AND f.name < 'beside;' \
                     AND substr(f.name, instr(f.name, char(10)) + 1) = sent))) \
         ), missed AS ( \
           SELECT status, attempted_at_ms AS at, resolved_at_ms AS settled FROM side_effect_journal \
           WHERE {ours} AND status <> 'receipt' AND attempted_at_ms > COALESCE((SELECT at FROM reply), 0) \
             AND NOT EXISTS (SELECT 1 FROM control_flags WHERE name = 'peer-busy:' || idempotency_key AND value = 1) \
         ) \
         SELECT (SELECT at FROM latest) AS last_inbound_ms, \
                (SELECT at FROM newest) AS last_arrival_ms, \
                (SELECT gap FROM (SELECT at - lag(at) OVER (ORDER BY seq) AS gap FROM recent) \
                  WHERE (SELECT known FROM pattern) ORDER BY gap DESC LIMIT 1 OFFSET 1) \
                  AS usual_gap_ms, \
                (SELECT MAX(at) FROM (SELECT at FROM reply UNION ALL SELECT at FROM told)) \
                  AS last_reply_ms, \
                COALESCE((SELECT CASE WHEN status = 'completed' AND EXISTS (SELECT 1 FROM control_flags f \
                    WHERE f.name = 'turn-refused:' || inbound_key AND f.value = 1) THEN 'refused' \
                  WHEN status = 'completed' AND last_error IS NOT NULL THEN 'failed' \
                  WHEN status = 'pending' AND EXISTS (SELECT 1 FROM turn_attempts r \
                    JOIN inbound_journal i ON i.idempotency_key = r.inbound_key, latest \
                    WHERE r.status = 'running' AND json_extract(i.payload, '$.params.transport') = tr \
                    AND json_extract(i.payload, '$.params.conversation_id') = conv) THEN 'running' \
                  ELSE status END FROM turn_attempts WHERE inbound_key IN (SELECT key FROM reader) \
                  ORDER BY status = 'completed', inbound_key LIMIT 1), \
                  CASE WHEN EXISTS (SELECT 1 FROM turn_attempts WHERE inbound_key = (SELECT k FROM latest)) \
                    THEN 'unresolved' END) \
                  AS latest_turn, \
                (SELECT k FROM latest) AS latest_inbound_key, \
                (SELECT tr FROM latest) AS transport, (SELECT conv FROM latest) AS conversation, \
                (SELECT MAX(at) FROM wrote) AS last_wrote_there_ms, \
                EXISTS (SELECT 1 FROM turn_attempts r, own WHERE r.status = 'running' \
                  AND (r.inbound_key IN (SELECT key FROM readers) OR r.inbound_key = key \
                    OR EXISTS (SELECT 1 FROM control_flags f WHERE f.value = 1 \
                    AND f.name IN ('joined:' || key || char(10) || r.inbound_key, \
                                   'waited:' || key || char(10) || r.inbound_key)))) \
                  AS turn_read_it, \
                EXISTS (SELECT 1 FROM side_effect_journal, latest WHERE idempotency_key IN ( \
                  'rest:side:' || k, 'rest:' || (SELECT json_extract(payload, '$.side_turn') \
                    FROM inbound_journal WHERE idempotency_key = 'back:' || k))) \
                OR EXISTS (SELECT 1 FROM side_effect_journal, own \
                  WHERE idempotency_key > 'rest:side:' || key || '@' \
                    AND idempotency_key < 'rest:side:' || key || 'A') AS side_rested, \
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
        latest_chat: (row["transport"].as_str().map(str::to_string))
            .zip(row["conversation"].as_str().map(str::to_string)),
        latest_inbound_key: row["latest_inbound_key"].as_str().map(str::to_string),
        turn_read_it: ms("turn_read_it") == Some(1),
        side_rested: ms("side_rested") == Some(1),
        last_wrote_there_ms: ms("last_wrote_there_ms"),
        ..waits(db, id, now_ms)
    }
}

/// The answers people on sense `id` got in the last day, by whichever session, and how long they
/// usually waited. What the agent chose to leave ends a wait with no answer.
fn waits(db: &Path, id: &str, now_ms: u64) -> SenseActivity {
    if !WHOLE_REPLY_SENSES.contains(&id) {
        return SenseActivity::default();
    }
    let day_ago = now_ms.saturating_sub(DAY_MS);
    // Each answer or rest closes a stretch of its chat, whose wait runs from the first message in it.
    // A message that another copy of the agent answered has a finished turn that never ran here, and
    // its answer isn't here either. A notice from the daemon is no answer.
    let sql = format!(
        "WITH events AS ( \
           SELECT 'heard' AS kind, received_at_ms AS at, \
                  json_extract(payload, '$.params.transport') AS tr, \
                  json_extract(payload, '$.params.conversation_id') AS conv \
           FROM inbound_journal \
           WHERE received_at_ms BETWEEN {day_ago} AND {now_ms} AND instr(idempotency_key, '{id}:') = 1 \
             AND json_extract(payload, '$.params.transport_meta.relay') IS NULL \
             AND json_extract(payload, '$.params.transport_meta.late_transcript') IS NULL \
             AND json_extract(payload, '$.params.transport_meta.edited') IS NOT 1 \
             AND NOT EXISTS ( \
               SELECT 1 FROM turn_attempts t \
               WHERE t.inbound_key = idempotency_key AND t.status = 'completed' AND t.attempts = 0 \
                 AND NOT EXISTS (SELECT 1 FROM control_flags f \
                   WHERE (f.name > 'joined:' || t.inbound_key || char(10) \
                          AND f.name < 'joined:' || t.inbound_key || char(11)) \
                      OR (f.name > 'waited:' || t.inbound_key || char(10) \
                          AND f.name < 'waited:' || t.inbound_key || char(11)))) \
             AND NOT EXISTS ( \
               SELECT 1 FROM json_each(COALESCE(json_extract(payload, '$.params.content_blocks'), '[]')) \
               WHERE json_extract(value, '$.kind') IN ('reaction', 'approval_answer')) \
           UNION ALL \
           SELECT 'said', j.attempted_at_ms, json_extract(p.payload, '$.transport'), \
                  json_extract(p.payload, '$.conversation_id') \
           FROM side_effect_journal j JOIN side_effect_payloads p USING (idempotency_key) \
           WHERE j.action = 'sense.outbound' AND j.status = 'receipt' \
             AND j.idempotency_key NOT GLOB 'notice:*' \
             AND j.attempted_at_ms BETWEEN {day_ago} AND {now_ms} \
             AND (trim(COALESCE(json_extract(p.payload, '$.text'), '')) <> '' \
                  OR json_array_length(p.payload, '$.attachments') > 0) \
           UNION ALL \
           SELECT 'left', r.attempted_at_ms, json_extract(i.payload, '$.params.transport'), \
                  json_extract(i.payload, '$.params.conversation_id') \
           FROM side_effect_journal r JOIN inbound_journal i \
             ON i.idempotency_key = substr(r.idempotency_key, instr(r.idempotency_key, ':') + 1) \
           WHERE r.action = 'rest' AND r.attempted_at_ms BETWEEN {day_ago} AND {now_ms} \
         ), stretches AS ( \
           SELECT kind, at, tr, conv, count(*) FILTER (WHERE kind <> 'heard') OVER ( \
             PARTITION BY tr, conv ORDER BY at, kind \
             ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS n FROM events \
         ), waits AS ( \
           SELECT max(at) FILTER (WHERE kind = 'said') - min(at) FILTER (WHERE kind = 'heard') AS wait \
           FROM stretches GROUP BY tr, conv, n \
         ) \
         SELECT count(wait) AS answered, \
                (SELECT wait FROM waits WHERE wait IS NOT NULL ORDER BY wait \
                  LIMIT 1 OFFSET (SELECT count(wait) / 2 FROM waits)) AS usual_wait_ms FROM waits"
    );
    let opts = QueryOptions {
        max_rows: 1,
        max_bytes: 1024,
    };
    let rows = match query_readonly_sql(db, &sql, opts) {
        Ok(result) => result.rows,
        Err(why) => {
            return SenseActivity {
                answer_waits_unread: Some(format!("answer waits couldn't be read: {why}")),
                ..SenseActivity::default()
            };
        }
    };
    let row = rows.into_iter().next();
    let ms = |k: &str| {
        row.as_ref()?[k]
            .as_i64()
            .and_then(|v| u64::try_from(v).ok())
    };
    SenseActivity {
        answered: ms("answered"),
        usual_wait_ms: ms("usual_wait_ms"),
        ..SenseActivity::default()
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

    fn check_with(b: &Bundle, l: Option<&Value>, turns: &Value, db: &Path) -> Vec<SenseVerdict> {
        check(b, l, turns, db, NOW, &SecretRedactor::new(), &|| {
            Value::Null
        })
    }

    fn run(b: &Bundle, db: &Path, l: Option<&Value>) -> Vec<SenseVerdict> {
        check_with(b, l, &Value::Null, db)
    }

    /// A message in `chat` of `sense` at `at`.
    fn heard(arc: &ArcStore, sense: &str, chat: &str, key: &str, at: u64) {
        let params = json!({"transport": sense, "conversation_id": chat,
            "content_blocks": [{"kind": "text", "text": "hi"}]});
        let event = InboundEvent {
            transport: sense,
            idempotency_key: &format!("{sense}:{key}"),
            payload: &json!({"params": params}),
        };
        arc.record_inbound(&event, at).unwrap();
    }

    /// `text` sent in `chat` of `sense` at `at`.
    fn said(arc: &ArcStore, sense: &str, chat: &str, text: &str, at: u64) {
        let key = format!("out:{sense}:{chat}:{at}");
        let attempt = SideEffectAttempt {
            idempotency_key: &key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        };
        let said = json!({"transport": sense, "conversation_id": chat, "text": text});
        arc.begin_side_effect_with_payload(&attempt, &said, None, at)
            .unwrap();
        arc.record_receipt(&key, &json!({}), at).unwrap();
    }

    #[test]
    fn a_chat_where_people_usually_wait_too_long_is_red_though_each_was_answered() {
        let dir = tempfile::tempdir().unwrap();
        let on = json!({"enabled": true});
        let b = bundle(dir.path(), json!({"imessage": on, "teams": on}));
        let (arc, db) = store(&b);
        let l = live(json!([connected("imessage"), connected("teams")]), false);
        let sense = |id: &str| {
            let all = run(&b, &db, Some(&l));
            all.into_iter().find(|v| v.sense == id).unwrap()
        };
        let slow = SLOW_ANSWERS_MS + 1;
        let at = |n: u64| NOW - 20 * 60 * MIN + n * 30 * MIN;
        let answer = |id: &str, n: u64, at: u64, waited: u64| {
            heard(&arc, id, "c", &n.to_string(), at);
            said(&arc, id, "c", "hello", at + waited);
        };
        for n in 0..12 {
            // Too old to count, and a sense that shows a reply before it is finished.
            answer("imessage", 100 + n, NOW - 3 * DAY + n * MIN, slow);
            answer("teams", n, at(n), slow);
        }
        // Many messages before one answer are one wait, from the first. An empty send isn't one.
        for n in 0..12 {
            heard(
                &arc,
                "imessage",
                "c",
                &format!("burst:{n}"),
                at(0) + n * 1_000,
            );
        }
        said(&arc, "imessage", "c", " ", at(0) + 13_000);
        said(&arc, "imessage", "c", "hello", at(0) + slow);
        assert_eq!(sense("imessage").activity.answered, Some(1));
        assert_eq!(sense("imessage").activity.usual_wait_ms, Some(slow));
        // One rest leaves every message before it, and another chat's answer ends no wait here.
        heard(&arc, "imessage", "c", "left:1", at(1));
        heard(&arc, "imessage", "c", "left:2", at(1) + 1_000);
        arc.record_rest("imessage:left:1", &json!({"session": "s"}), at(1) + MIN)
            .unwrap();
        said(&arc, "imessage", "other", "hello", at(1) + 2 * MIN);
        // Another copy of the agent answered this one, so what is said here later isn't its answer.
        heard(&arc, "imessage", "elsewhere", "copy", at(1));
        arc.complete_turn("imessage:copy").unwrap();
        said(&arc, "imessage", "elsewhere", "later", at(9));
        for n in 2..10 {
            answer("imessage", n, at(n), slow);
        }
        assert_eq!(sense("imessage").activity.answered, Some(9));
        assert!(sense("imessage").ok(), "too few to say");

        answer("imessage", 10, at(10), slow);
        let red = sense("imessage");
        let code = red.problem.as_ref().map(|p| p.code);
        assert_eq!(code, Some(codes::SENSE_ANSWERS_SLOW));
        assert_eq!(
            red.says,
            "in the last day people usually waited 45 s for an answer, across 10 answers"
        );
        assert!(sense("teams").ok());
        assert_eq!(sense("teams").activity.answered, None);

        for n in 11..23 {
            answer("imessage", n, at(n), 5_000);
        }
        let quick = sense("imessage");
        assert!(quick.ok(), "{quick:?}");
        assert_eq!(quick.activity.usual_wait_ms, Some(5_000));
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
            &Value::Null,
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
    fn a_message_answered_while_its_turn_runs_is_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let chat = "any;-;ari";
        let came = |key: &str, at: u64| {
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
        };
        came("1", NOW - 23 * MIN);
        came("2", NOW - 11 * MIN);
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
        // A paused agent should have answered too, so that is said before the pause.
        let on_hold = live(json!([connected("imessage")]), true);
        let unanswered = run(&b, &db, Some(&on_hold)).remove(0);
        assert_eq!(
            unanswered.says,
            "the latest message came in 11 min ago and has no reply; its turn is still running; it is paused"
        );
        assert_eq!(
            unanswered.problem.unwrap().code,
            codes::SENSE_MESSAGE_UNANSWERED
        );

        send("imessage:any;-;ari", chat, NOW - 10 * MIN - 30_000);
        let answered = &run(&b, &db, Some(&l))[0];
        assert!(answered.ok(), "{}", answered.says);
        let held = run(&b, &db, Some(&on_hold)).remove(0);
        assert_eq!(held.problem.unwrap().code, codes::SENSE_PAUSED);
        assert_eq!(
            answered.says,
            "connected; last message 11 min ago, last reply 10 min ago; too little history to tell how often messages arrive"
        );

        // What a side turn of another chat wrote answers nobody here.
        came("3", NOW - 10 * MIN - 20_000);
        let side = |to: &str, answers: &str, at: u64| {
            let key = format!("side:imessage:imessage:{to}@{at}");
            arc.answer_beside(&key, &format!("imessage:imessage:{answers}"), at)
                .unwrap();
            arc.save_side_effect_payload(&key, &json!({"conversation_id": to}))
                .unwrap();
            reply(&arc, &key, at, true);
        };
        side("any;-;jordan", "9", NOW - 9 * MIN);
        assert!(!run(&b, &db, Some(&l))[0].ok());

        // 2026-12-28: a side turn had answered in this one, and doctor still called it unanswered.
        // One that was already running when this came in was answering an earlier message.
        side(chat, "2", NOW - 10 * MIN - 15_000);
        assert!(!run(&b, &db, Some(&l))[0].ok());
        side(chat, "3", NOW - 10 * MIN - 10_000);
        let answered = &run(&b, &db, Some(&l))[0];
        assert!(answered.ok(), "{}", answered.says);

        // One can also answer with `send_message`, from its own session.
        came("4", NOW - 10 * MIN);
        assert!(!run(&b, &db, Some(&l))[0].ok());
        send("imessage:any;-;ari#side", chat, NOW - 8 * MIN);
        // It was writing about an earlier message when this one came.
        assert!(!run(&b, &db, Some(&l))[0].ok());
        arc.answer_beside(
            "side:imessage:imessage:4",
            "imessage:imessage:4",
            NOW - 7 * MIN,
        )
        .unwrap();
        assert!(!run(&b, &db, Some(&l))[0].ok(), "given it after it wrote");
        arc.answer_beside(
            "side:imessage:imessage:3",
            "imessage:imessage:4",
            NOW - 9 * MIN,
        )
        .unwrap();
        let answered = &run(&b, &db, Some(&l))[0];
        assert!(answered.ok(), "{}", answered.says);

        // One that follows up on a message a side turn gave back has a key of its own.
        came("5", NOW - 11 * MIN);
        let back = |key: &str, to: &str, received: bool| {
            let back = format!("back:imessage:imessage:{key}");
            let key = format!("side:{back}@7");
            arc.answer_beside(&key, &back, NOW - 7 * MIN).unwrap();
            arc.save_side_effect_payload(&key, &json!({"conversation_id": to}))
                .unwrap();
            reply(&arc, &key, NOW - 7 * MIN, received);
        };
        // The earlier replies are newer than this message, so look at the last of them only.
        let last = |a: &SenseActivity| a.last_reply_ms;
        let before = last(&run(&b, &db, Some(&l))[0].activity);
        back("3", "any;-;jordan", true);
        back("4", chat, true);
        assert_eq!(last(&run(&b, &db, Some(&l))[0].activity), before);
        back("5", chat, true);
        let answered = last(&run(&b, &db, Some(&l))[0].activity);
        assert_eq!(answered, Some(NOW - 7 * MIN));
    }

    /// 2026-12-27: three emoji a long turn had already read turned the chat red, and the fix said
    /// to mend what had stopped it.
    #[test]
    fn a_late_message_is_red_unless_a_turn_that_read_it_still_makes_progress() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let chat = "any;-;ari";
        let (opening, latest) = ("imessage:imessage:1", "imessage:imessage:2");
        for (key, at) in [(opening, NOW - 40 * MIN), (latest, NOW - 19 * MIN)] {
            let payload = json!({"sense_id": "imessage", "params": {"transport": "imessage",
                "conversation_id": chat, "content_blocks": [{"kind": "text", "text": "🎉"}]}});
            let event = InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &payload,
            };
            arc.record_inbound(&event, at).unwrap();
        }
        arc.begin_turn(opening, 3, NOW - 40 * MIN).unwrap();
        let wrote = "tool:send_message:imessage:any;-;ari:call-1:digest";
        arc.save_side_effect_payload(wrote, &json!({"conversation_id": chat}))
            .unwrap();
        reply(&arc, wrote, NOW - 21 * MIN, true);
        let l = live(json!([connected("imessage")]), false);
        let turn = |conversation: &str, still_ms: u64, since_ms: u64, steerable: bool| {
            json!([{"transport": "imessage", "conversation_id": conversation,
                "still_ms": still_ms, "since_progress_ms": since_ms, "steerable": steerable}])
        };
        let check = |turns: &Value| check_with(&b, Some(&l), turns, &db).remove(0);
        let moving = turn(chat, 12_000, 12_000, true);

        // The turn is at work but never got the message.
        let unread = check(&moving);
        assert_eq!(
            unread.says,
            "the latest message came in 19 min ago and has no reply; its turn is still running"
        );
        assert!(!unread.ok());
        let fix = unread.problem.unwrap().fix;
        assert!(fix.starts_with("nothing has stopped"), "{fix}");
        let stopped = check(&turn(chat, 16 * MIN, 16 * MIN, true));
        assert_eq!(
            stopped.says,
            "the latest message came in 19 min ago and has no reply; its turn is still running"
        );
        let fix = stopped.problem.unwrap().fix;
        assert!(
            fix.starts_with("the turn has made no progress for 16 min and hasn't read it: read"),
            "{fix}"
        );

        // Nor has it when a side turn took the message, until that one says what it made of it.
        let taken = json!({"side_turn": "side:imessage:imessage:0"});
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: "back:imessage:imessage:2",
            payload: &taken,
        };
        arc.record_inbound(&event, NOW - 18 * MIN).unwrap();
        assert!(!check(&moving).ok());
        // Silence answers nobody, so it is no fault only while the running turn is at work.
        arc.record_rest("side:imessage:imessage:0", &json!({}), NOW - 17 * MIN)
            .unwrap();
        let rested = check(&moving);
        assert!(rested.ok(), "{}", rested.says);
        assert!(
            rested.says.contains(
                "has no reply yet; a side turn read it and said nothing; the running turn is working, last progress 12 s ago"
            ),
            "{}",
            rested.says
        );
        assert!(!check(&turn(chat, 16 * MIN, 16 * MIN, true)).ok());
        // Nor is a turn on something else at work on one whose own turn is over.
        for over in ["failed", "abandoned"] {
            let mut activity = SenseActivity {
                latest_turn: Some(over.into()),
                ..rested.activity.clone()
            };
            let progress = turn_progress(&moving, &mut activity);
            assert!(progress.is_some_and(TurnProgress::at_work));
            let found = verdict(
                "imessage",
                Some(&l),
                ("", ""),
                activity,
                progress,
                NOW,
                &SecretRedactor::new(),
            );
            assert!(!found.ok(), "{}", found.says);
        }

        // It read it, and is still at work: the line shows the wait and wakes nobody.
        arc.join_turn(opening, latest, NOW - 18 * MIN).unwrap();
        let working = check(&moving);
        assert_eq!(
            working.says,
            "connected; the latest message came in 19 min ago and has no reply yet; its turn has read it and is working, last progress 12 s ago; last wrote to them 21 min ago; too little history to tell how often messages arrive"
        );
        assert!(working.ok() && working.diagnostic().is_none());
        assert_eq!(working.to_json()["incoming"], "unproven");
        // A message another machine handed over doesn't hide that none come in here.
        let quiet = SenseActivity {
            incoming_gap_ms: Some(7 * DAY),
            usual_gap_ms: Some(DAY),
            ..SenseActivity::default()
        };
        let progress = TurnProgress {
            since_ms: 12_000,
            stuck: false,
            waits: false,
        };
        let says = working_says(&quiet, 19 * MIN, progress, NOW);
        assert!(
            says.ends_with("unusually quiet: 7 d since a message last came in here on its own, usually 24 h or less. Check incoming delivery"),
            "{says}"
        );
        // So is one inside a tool call that said it may be silent for this long.
        let long_call = check(&turn(chat, 0, 17 * MIN, true));
        assert!(long_call.ok(), "{}", long_call.says);
        assert!(long_call.says.contains("last progress 17 min ago"));

        // One that only waits for a sign-in beats all the while, and gets nowhere.
        let mut signed_out = moving.clone();
        signed_out[0]["waits"] = json!(true);
        let waits = check(&signed_out);
        assert_eq!(
            waits.says,
            "the latest message came in 19 min ago and has no reply; its turn is still running"
        );
        assert!(waits.problem.unwrap().fix.contains("put that right"));
        // A daemon from before `since_progress_ms` still says that it is at work.
        let mut older = moving.clone();
        older[0]
            .as_object_mut()
            .unwrap()
            .remove("since_progress_ms");
        assert!(check(&older).ok());

        // It read it, and stopped getting anywhere.
        let stopped = check(&turn(chat, 16 * MIN, 16 * MIN, true));
        assert_eq!(
            stopped.says,
            "the latest message came in 19 min ago and has no reply; its turn is still running"
        );
        let fix = stopped.problem.unwrap().fix;
        assert!(
            fix.starts_with("the turn has made no progress for 16 min: read"),
            "{fix}"
        );
        // Nor is it at work when the daemon runs no such turn, or was told to stop it.
        for turns in [
            json!([]),
            turn("any;-;jordan", 0, 0, true),
            turn(chat, 0, 0, false),
        ] {
            assert!(!check(&turns).ok(), "{turns}");
        }

        // What another session handed to the chat is no message of theirs.
        let relay = json!({"params": {"transport": "imessage", "conversation_id": chat,
            "transport_meta": {"relay": {"from": "cli"}},
            "content_blocks": [{"kind": "text", "text": "tell them"}]}});
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: "imessage:imessage:relay:1",
            payload: &relay,
        };
        arc.record_inbound(&event, NOW - 11 * MIN).unwrap();
        let handed = check(&moving);
        assert!(handed.ok(), "{}", handed.says);
        assert_eq!(handed.activity.last_inbound_ms, Some(NOW - 19 * MIN));
    }

    /// Another session's note isn't a person waiting, and sending it answers no person.
    #[test]
    fn another_sessions_note_is_neither_a_waiting_person_nor_their_answer() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let came = |key: &str, meta: Value, at: u64| {
            let payload = json!({"sense_id": "imessage", "params": {"transport": "imessage",
                "conversation_id": "any;-;jordan", "transport_meta": meta,
                "content_blocks": [{"kind": "text", "text": "hi"}]}});
            let event = InboundEvent {
                transport: "imessage",
                idempotency_key: key,
                payload: &payload,
            };
            arc.record_inbound(&event, at).unwrap();
        };
        let l = live(json!([connected("imessage")]), false);
        let look = || run(&b, &db, Some(&l)).remove(0);
        let relayed = || json!({"relay": {"from": "mcp:desk"}});

        // Their text was answered, and a note then waits its turn.
        came("imessage:imessage:1", json!({}), NOW - 60 * MIN);
        arc.begin_turn("imessage:imessage:1", 3, NOW - 60 * MIN)
            .unwrap();
        reply(&arc, "out:imessage:imessage:1:0", NOW - 59 * MIN, true);
        arc.complete_turn("imessage:imessage:1").unwrap();
        came("imessage:imessage:relay:a", relayed(), NOW - 58 * MIN);
        let waiting = look();
        assert!(waiting.ok(), "{}", waiting.says);

        // Their next text is given up on. A later note is sent, under the key of the session that
        // wrote it, and its turn completes.
        came("imessage:imessage:2", json!({}), NOW - 40 * MIN);
        arc.begin_turn("imessage:imessage:2", 1, NOW - 40 * MIN)
            .unwrap();
        arc.fail_turn("imessage:imessage:2", "it stood still", 1)
            .unwrap();
        let sent = "tool:send_message:mcp:desk:b";
        let note = format!("imessage:imessage:relay:{sent}");
        came(&note, relayed(), NOW - 30 * MIN);
        arc.begin_turn(&note, 3, NOW - 30 * MIN).unwrap();
        arc.save_side_effect_payload(sent, &json!({"conversation_id": "any;-;jordan"}))
            .unwrap();
        reply(&arc, sent, NOW - 29 * MIN, true);
        arc.complete_turn(&note).unwrap();
        assert_eq!(
            look().says,
            "the latest message came in 40 min ago and has no reply; its turn failed and was given up on"
        );
    }

    /// A side turn took a message and failed. What came back is that message, whoever reads it.
    #[test]
    fn a_message_a_side_turn_gave_back_is_read_when_the_one_that_came_back_is() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let (opening, latest) = ("imessage:imessage:1", "imessage:imessage:2");
        for (key, ago) in [(opening, 40), (latest, 19)] {
            inbound(&arc, "imessage", key, "text", NOW - ago * MIN);
        }
        arc.begin_turn(opening, 3, NOW - 40 * MIN).unwrap();
        let read = || {
            let found = read_activity(&db, "imessage", NOW);
            (found.turn_read_it, found.side_rested)
        };
        assert_eq!(read(), (false, false));
        arc.record_rest("side:imessage:imessage:20@7", &json!({}), NOW)
            .unwrap();
        assert_eq!(read(), (false, false), "that one was on another message");
        arc.record_rest("side:back:imessage:imessage:2@7", &json!({}), NOW)
            .unwrap();
        assert_eq!(read(), (false, true));
        arc.join_turn(opening, "back:imessage:imessage:2", NOW)
            .unwrap();
        assert_eq!(read(), (true, true));
    }

    #[test]
    fn recovery_work_on_a_given_up_message_is_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let chat = "any;-;jordan";
        let opening = "imessage:imessage:1";
        let latest = "imessage:imessage:2";
        for (key, ago) in [(opening, 40), (latest, 19)] {
            heard(
                &arc,
                "imessage",
                chat,
                &key["imessage:".len()..],
                NOW - ago * MIN,
            );
            arc.begin_turn(key, 1, NOW - ago * MIN).unwrap();
        }
        arc.join_turn(opening, latest, NOW - 18 * MIN).unwrap();
        arc.leave_turn(opening, latest).unwrap();
        for key in [opening, latest] {
            arc.fail_turn(key, "failed", 1).unwrap();
        }
        let l = live(json!([connected("imessage")]), false);
        let mut turns = json!([{"transport": "imessage", "conversation_id": chat,
            "still_ms": 12_000, "since_progress_ms": 12_000, "steerable": true,
            "recovery_reads": [opening, latest]}]);
        let look = |turns: &Value| check_with(&b, Some(&l), turns, &db).remove(0);
        let working = look(&turns);
        assert!(working.ok(), "{}", working.says);
        assert!(working.activity.turn_read_it);
        assert!(working.says.contains("has read it and is working"));
        let mut older = turns.clone();
        older[0].as_object_mut().unwrap().remove("recovery_reads");
        assert!(
            !look(&older).ok(),
            "an older daemon gives no proof of recovery reads"
        );
        turns[0]["steerable"] = json!(false);
        assert!(!look(&turns).ok(), "a cancelled recovery is not at work");
        turns[0]["steerable"] = json!(true);
        turns[0]["waits"] = json!(true);
        let waiting = look(&turns);
        assert!(!waiting.ok());
        assert!(waiting.problem.unwrap().fix.contains("only waits"));
        turns[0]["waits"] = json!(false);
        turns[0]["still_ms"] = json!(16 * MIN);
        assert!(!look(&turns).ok());
        turns[0]["still_ms"] = json!(0);
        turns[0]["recovery_reads"] = json!([opening]);
        assert!(
            !look(&turns).ok(),
            "a recovery on another message is no reader"
        );
        turns[0]["recovery_reads"] = json!([latest]);
        turns[0]["transport"] = json!("teams");
        assert!(!look(&turns).ok());
        assert!(!look(&json!([])).ok(), "the recovery has ended");
    }

    #[test]
    fn a_folded_message_follows_its_reader_not_its_completed_row() {
        for resent in [false, true] {
            for outcome in [
                "running",
                "waiting",
                "stopped",
                "failed",
                "abandoned",
                "completed",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
                let (arc, db) = store(&b);
                let chat = "any;-;jordan";
                let reader = "imessage:imessage:1";
                let member = "imessage:imessage:2";
                for (key, ago) in [(reader, 40), (member, 19)] {
                    let payload = json!({"message": "hi", "params": {
                        "transport": "imessage", "conversation_id": chat,
                        "content_blocks": [{"kind": "text", "text": "hi"}]}});
                    arc.record_inbound(
                        &InboundEvent {
                            transport: "imessage",
                            idempotency_key: key,
                            payload: &payload,
                        },
                        NOW - ago * MIN,
                    )
                    .unwrap();
                }
                if resent {
                    arc.begin_turn(reader, 1, NOW - 18 * MIN).unwrap();
                    arc.join_resent(reader, NOW - 18 * MIN).unwrap();
                } else {
                    assert_eq!(
                        arc.wait_together(reader, &[member], NOW - 18 * MIN)
                            .unwrap(),
                        [member]
                    );
                    arc.begin_turn(reader, 1, NOW - 18 * MIN).unwrap();
                }
                assert_eq!(
                    arc.turn_attempt(member).unwrap().unwrap().status,
                    ouro_arc::TurnStatus::Completed
                );
                match outcome {
                    "failed" => {
                        arc.note_turn_error(reader, "failed").unwrap();
                        arc.complete_turn(reader).unwrap();
                    }
                    "abandoned" => {
                        arc.fail_turn(reader, "failed", 1).unwrap();
                    }
                    "completed" => {
                        arc.complete_turn(reader).unwrap();
                    }
                    _ => {}
                }
                let turns = json!([{"transport": "imessage", "conversation_id": chat,
                    "still_ms": if outcome == "stopped" {16 * MIN} else {12_000},
                    "since_progress_ms": 12_000, "steerable": true,
                    "waits": outcome == "waiting"}]);
                let l = live(json!([connected("imessage")]), false);
                let found = check_with(&b, Some(&l), &turns, &db).remove(0);
                assert_eq!(
                    found.ok(),
                    matches!(outcome, "running" | "completed"),
                    "resent={resent}, {outcome}: {}",
                    found.says
                );
            }
        }
    }

    #[test]
    fn an_owed_replay_reply_counts_only_once_it_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let key = "imessage:imessage:1";
        heard(
            &arc,
            "imessage",
            "any;-;jordan",
            "imessage:1",
            NOW - 40 * MIN,
        );
        arc.begin_turn(key, 1, NOW - 40 * MIN).unwrap();
        arc.fail_turn(key, "failed", 1).unwrap();
        let l = live(json!([connected("imessage")]), false);
        let look = || run(&b, &db, Some(&l)).remove(0);
        reply(
            &arc,
            "out:owed:old:imessage:imessage:1:0",
            NOW - 41 * MIN,
            true,
        );
        reply(&arc, "out:owed:build:teams:teams:1:0", NOW - 30 * MIN, true);
        assert!(!look().ok());
        let sent = "out:owed:build:imessage:imessage:1:0";
        reply(&arc, sent, NOW - 20 * MIN, false);
        let unconfirmed = look();
        assert!(!unconfirmed.ok());
        assert_eq!(unconfirmed.activity.unconfirmed_sends, 1);
        arc.record_receipt(sent, &json!({}), NOW - 19 * MIN)
            .unwrap();
        let answered = look();
        assert!(answered.ok(), "{}", answered.says);
        assert_eq!(answered.activity.last_reply_ms, Some(NOW - 19 * MIN));
        assert_eq!(answered.activity.latest_turn.as_deref(), Some("abandoned"));
        heard(
            &arc,
            "imessage",
            "any;-;jordan",
            "imessage:2",
            NOW - 11 * MIN,
        );
        assert!(
            !look().ok(),
            "the old replay does not answer a newer message"
        );
    }

    #[test]
    fn folded_readers_can_be_nested_but_missing_or_cyclic_readers_are_not_answers() {
        for broken in [None, Some("missing"), Some("cycle")] {
            let dir = tempfile::tempdir().unwrap();
            let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
            let (arc, db) = store(&b);
            let root = "imessage:imessage:1";
            let middle = "imessage:imessage:2";
            let member = "imessage:imessage:3";
            for key in [root, middle, member] {
                heard(
                    &arc,
                    "imessage",
                    "any;-;jordan",
                    &key["imessage:".len()..],
                    NOW - 19 * MIN,
                );
                if key != root || broken.is_some() {
                    arc.complete_turn(key).unwrap();
                }
            }
            arc.join_turn(middle, member, NOW).unwrap();
            let reader = if broken == Some("missing") {
                "missing"
            } else {
                root
            };
            arc.join_turn(reader, middle, NOW).unwrap();
            if broken == Some("cycle") {
                arc.join_turn(member, root, NOW).unwrap();
            } else if broken.is_none() {
                arc.begin_turn(root, 3, NOW).unwrap();
            }
            let l = live(json!([connected("imessage")]), false);
            let turns = json!([{"transport": "imessage", "conversation_id": "any;-;jordan",
                "still_ms": 12_000, "since_progress_ms": 12_000, "steerable": true}]);
            let found = check_with(&b, Some(&l), &turns, &db).remove(0);
            assert_eq!(found.ok(), broken.is_none(), "{broken:?}: {}", found.says);
            if broken.is_some() {
                assert!(found.says.contains("missing or cannot be resolved"));
            }
        }
    }

    /// 2026-12-30: a side turn's answer was delivered, then the chat's own turn was given up on,
    /// and doctor still said that the message had no reply.
    #[test]
    fn a_message_a_side_turn_answered_is_no_fault_when_its_own_turn_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        let (chat, key) = ("any;-;jordan", "imessage:imessage:1");
        let payload = json!({"sense_id": "imessage", "params": {"transport": "imessage",
            "conversation_id": chat, "content_blocks": [{"kind": "text", "text": "hi"}]}});
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: key,
            payload: &payload,
        };
        arc.record_inbound(&event, NOW - 40 * MIN).unwrap();
        arc.begin_turn(key, 1, NOW - 40 * MIN).unwrap();
        arc.fail_turn(key, "it stood still", 1).unwrap();
        let l = live(json!([connected("imessage")]), false);
        let look = || run(&b, &db, Some(&l)).remove(0);

        // Written but never delivered, it answers nobody.
        let side = format!("side:{key}");
        arc.answer_beside(&side, key, NOW - 39 * MIN).unwrap();
        arc.save_side_effect_payload(&side, &json!({"conversation_id": chat}))
            .unwrap();
        reply(&arc, &side, NOW - 35 * MIN, false);
        let unanswered = look();
        assert!(!unanswered.ok());
        assert_eq!(
            unanswered.activity.latest_turn.as_deref(),
            Some("abandoned")
        );

        arc.record_receipt(&side, &json!({}), NOW - 35 * MIN)
            .unwrap();
        let answered = look();
        assert!(answered.ok(), "{}", answered.says);
        assert_eq!(answered.activity.latest_turn.as_deref(), Some("abandoned"));

        // Nor does it go red once nobody remembers which messages that side turn had.
        arc.forget_answers(NOW).unwrap();
        assert!(look().ok());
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
            check(
                &b,
                Some(&l),
                &Value::Null,
                &db,
                now,
                &SecretRedactor::new(),
                &|| Value::Null,
            )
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

        let check = |live: Option<&Value>| {
            super::check(&b, live, &Value::Null, &db, NOW, &redactor, &|| Value::Null)
        };
        let down = check(None);
        assert!(
            down.iter()
                .all(|v| v.problem.as_ref().unwrap().code == codes::DAEMON_NOT_RUNNING)
        );

        for v in check(Some(&json!({"daemon_silent": true}))) {
            assert_eq!(
                v.to_json()["unread"],
                true,
                "an earlier fault has not cleared"
            );
            let slow = v.problem.unwrap();
            assert_eq!(slow.code, codes::DAEMON_NOT_ANSWERING);
            // One that hangs has a way out, after a second look.
            let (look, restart) = slow.fix.split_once("Only if").unwrap();
            assert!(look.contains("again in a few minutes"), "{}", slow.fix);
            assert!(restart.contains("ouro-v2 restart"), "{}", slow.fix);
        }

        // A paused agent still answers, so a sense that is down says so first.
        let down = check(Some(&live(json!([]), true)));
        assert_eq!(
            down[0].problem.as_ref().unwrap().code,
            codes::SENSE_DISCONNECTED
        );
        let every: Vec<_> = (down.iter())
            .map(|v| json!({"id": v.sense, "connected": true}))
            .collect();
        let paused = check(Some(&live(json!(every), true)));
        assert_eq!(
            paused[0].problem.as_ref().unwrap().code,
            codes::SENSE_PAUSED
        );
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
        // Only its own pause is on, which the command that resumes the agent doesn't end.
        let fix = &by("voice").problem.as_ref().unwrap().fix;
        assert!(fix.contains("`senseId` `voice`"), "{fix}");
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

    #[cfg(unix)]
    #[test]
    fn a_daemon_with_no_sense_socket_is_told_from_a_sense_that_dropped_off() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"teams": {"enabled": true}}));
        let db = bundle_db_path(b.root());
        std::fs::create_dir_all(b.root().join("state")).unwrap();
        // Left by a daemon before, so it proves nothing.
        std::fs::write(b.root().join("state/sense.sock"), "").unwrap();
        let code = |socket: Value, connected: bool| {
            let record = json!({"pid": 1, "addr": "127.0.0.1:1", "token": "t", "agent": "a",
                "started_at_ms": 1, "sense_socket": socket});
            std::fs::write(b.root().join("state/daemon.json"), record.to_string()).unwrap();
            let l = live(json!([{"id": "teams", "connected": connected}]), false);
            run(&b, &db, Some(&l))[0].problem.as_ref().map(|p| p.code)
        };
        let here = json!(b.root().join("state/sense.sock"));
        assert_eq!(
            code(Value::Null, false),
            Some(codes::DAEMON_HAS_NO_SENSE_SOCKET)
        );
        assert_eq!(code(here, false), Some(codes::SENSE_DISCONNECTED));
        // One that runs senses in its own process needs no socket for them.
        assert_eq!(code(Value::Null, true), None);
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
            check(
                &b,
                live,
                &Value::Null,
                &db,
                NOW,
                &SecretRedactor::new(),
                &|| copies.clone(),
            )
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
        // The daemon turned it away: its record says where it went, even while nobody has it.
        let refused = |why: &str, says: Value, copy: Value| {
            let mut sense = json!({"id": "imessage", "connected": false});
            sense[why] = says;
            let live = live(json!([sense]), false);
            check(
                &b,
                Some(&live),
                &Value::Null,
                &db,
                NOW,
                &SecretRedactor::new(),
                &|| json!([copy]),
            )
            .remove(0)
        };
        // It was called something else when it took the channel.
        let from = |alive: bool, stopped_s_ago: Option<u64>, senses: Value| {
            let copy = json!({"name": "new-mac", "here": false, "alive": alive, "senses": senses,
                "channels": ["imessage"], "stopped": stopped_s_ago.is_some(),
                "seen_s_ago": stopped_s_ago.unwrap_or(5)});
            refused("moved_to", json!("its-old-name"), copy)
        };
        let to = |alive: bool, senses: Value| from(alive, None, senses);
        assert_eq!(
            to(true, json!(["imessage"])).says,
            "runs on new-mac, not here"
        );
        let silent = "moved to new-mac, which hasn't been heard from lately";
        for (moved, says) in [
            (
                to(true, json!([])),
                "moved to new-mac, where it isn't connected now",
            ),
            (to(false, json!(["imessage"])), silent),
            (to(false, json!([])), silent),
            (
                from(false, Some(300), json!([])),
                "moved to new-mac, where it isn't connected now",
            ),
            (from(false, Some(86_400), json!([])), silent),
        ] {
            assert_eq!(moved.says, says);
            assert_eq!(moved.runs_on.as_deref(), Some("new-mac"));
            let fix = moved.problem.unwrap().fix;
            assert_eq!(fix.contains("two copies could answer"), says == silent);
        }
        // Another machine with the owner's name says nothing about the owner.
        let namesake = json!({"name": "new-mac", "here": false, "alive": true, "senses": []});
        assert_eq!(refused("moved_to", json!("new-mac"), namesake).says, silent);
        let unsure = refused("may_have_moved", json!(true), json!({}));
        assert!(unsure.says.contains("has read whether another"));
        assert!(!unsure.ok());
        // Paused, it is off here too, unless it is still connected: messages may come only here.
        let held = |connected: bool, all: bool| {
            let sense = json!([{"id": "imessage", "connected": connected, "paused": true}]);
            run(Some(&live(sense, all)), false, true, json!(["imessage"]))
        };
        assert!(held(false, false).ok() && held(false, true).ok());
        for red in [held(true, false), held(true, true)] {
            assert_eq!(red.problem.unwrap().code, codes::SENSE_PAUSED);
        }

        // Unheard of, it is red, and still not this machine's to start.
        let copies = json!([{"name": "new-mac", "here": false, "alive": false, "stopped": false,
                             "senses": ["imessage"]}]);
        let unheard = check(
            &b,
            Some(&off),
            &Value::Null,
            &db,
            NOW,
            &SecretRedactor::new(),
            &|| copies.clone(),
        );
        assert!(!unheard[0].ok());
        assert_eq!(unheard[0].runs_on.as_deref(), Some("new-mac"));

        // Notes that couldn't be read are not word that no other machine has it.
        let unsure = |live: &Value| {
            let unread = json!({"unread": "git: gone", "no_git": true});
            let (none, clean) = (Value::Null, SecretRedactor::new());
            check(&b, Some(live), &none, &db, NOW, &clean, &|| unread.clone()).remove(0)
        };
        let unread = unsure(&off);
        assert!(unread.says.contains("can't be read from here (git: gone)"));
        assert!(unread.may_run_elsewhere && !unread.ok());

        // Connected here, or with no daemon here, it is judged as before.
        let on = live(json!([connected("imessage")]), false);
        assert_eq!(
            run(Some(&on), false, true, json!(["imessage"])).runs_on,
            None
        );
        assert!(!unsure(&on).may_run_elsewhere && !unsure(&on).says.contains("notes"));
        let down = run(None, false, true, json!(["imessage"]));
        assert_eq!(down.problem.unwrap().code, codes::DAEMON_NOT_RUNNING);
    }

    #[test]
    fn teams_says_when_the_model_refuses_the_sign_in_and_still_shows_a_failing_connector() {
        let dir = tempfile::tempdir().unwrap();
        let senses = json!({"teams": {"enabled": true}, "mail": {"enabled": true}});
        let b = bundle(dir.path(), senses);
        let db = bundle_db_path(b.root());
        let with = |health: Option<Value>| {
            let entries = ["teams", "mail"].map(|id| {
                let mut entry = connected(id);
                entry["model_login_rejected"] = json!(true);
                if let Some(health) = &health {
                    entry["health"] = health.clone();
                }
                entry
            });
            let all = run(&b, &db, Some(&live(json!(entries), false)));
            let teams = all.iter().find(|v| v.sense == "teams").unwrap().clone();
            let mail = all.iter().find(|v| v.sense == "mail").unwrap().clone();
            (teams, mail)
        };
        let (teams, mail) = with(None);
        let problem = teams.problem.unwrap();
        assert_eq!(problem.code, codes::SENSE_MODEL_REJECTED);
        assert_eq!(
            teams.says,
            "connected, but the model provider refuses the agent's sign-in, so messages are taken in and go unanswered"
        );
        assert!(problem.fix.contains("--provider "), "{}", problem.fix);
        assert!(
            problem.fix.contains(
                "; a message that still waits is answered after that. `ouro-v2 doctor --probe` asks"
            ),
            "{}",
            problem.fix
        );
        assert!(mail.ok());

        let mut entry = connected("teams");
        entry["model_login_rejected"] = json!(true);
        let paused = run(&b, &db, Some(&live(json!([entry]), true)));
        let teams = paused.iter().find(|v| v.sense == "teams").unwrap();
        assert_eq!(
            teams.problem.as_ref().unwrap().code,
            codes::SENSE_MODEL_REJECTED,
            "pausing still answers people, so it cannot hide a refused sign-in"
        );

        let failing = json!({"status": "error", "detail": "3 sends to Teams failed in a row"});
        let (teams, _) = with(Some(failing));
        assert_eq!(teams.problem.unwrap().code, codes::SENSE_REPORTS_ERROR);
        assert!(teams.says.starts_with("3 sends to Teams failed in a row"));
        assert!(teams.says.contains("refuses the agent's sign-in"));
    }

    #[test]
    fn a_phone_line_that_was_brought_elsewhere_says_so_on_or_off() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"voice": {"enabled": true}}));
        let on = live(json!([connected("voice")]), false);
        let off = live(json!([{"id": "voice", "connected": false}]), false);
        let copies = json!([{"name": "new-mac", "here": false, "channels": ["voice"]}]);
        let db = bundle_db_path(b.root());
        for (live, ok) in [(&on, true), (&off, false)] {
            let found = check(
                &b,
                Some(live),
                &Value::Null,
                &db,
                NOW,
                &SecretRedactor::new(),
                &|| copies.clone(),
            );
            assert_eq!(found[0].ok(), ok);
            assert!(found[0].says.contains("last brought to new-mac"));
        }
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
        assert!(shown["ok"].is_null(), "not certified: {shown}");
        assert!(shown["code"].is_null(), "nor an observed fault: {shown}");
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
    fn unread_answer_waits_keep_prior_activity_and_name_the_failed_measurement() {
        let dir = tempfile::tempdir().unwrap();
        let b = bundle(dir.path(), json!({"imessage": {"enabled": true}}));
        let (arc, db) = store(&b);
        inbound(&arc, "imessage", "imessage:known", "text", NOW - MIN);
        let read = read_activity(&db, "imessage", NOW);
        assert_eq!(read.last_inbound_ms, Some(NOW - MIN));
        assert_eq!(read.answered, Some(0));
        assert!(read.unread.is_none());

        {
            let _budget = ouro_arc::ReadBudget::enter(std::time::Duration::ZERO, || false);
            let stopped = waits(&db, "imessage", NOW);
            assert!(stopped.answered.is_none());
            assert!(stopped.read_error().unwrap().contains("deadline expired"));
        }

        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("ALTER TABLE turn_attempts DROP COLUMN attempts")
            .unwrap();
        let unread = read_activity(&db, "imessage", NOW);
        assert_eq!(unread.last_inbound_ms, read.last_inbound_ms);
        assert_eq!(unread.unconfirmed_sends, read.unconfirmed_sends);
        assert!(unread.answered.is_none() && unread.usual_wait_ms.is_none());
        assert!(
            unread
                .read_error()
                .unwrap()
                .contains("no such column: t.attempts")
        );
        let l = live(json!([connected("imessage")]), false);
        let v = run(&b, &db, Some(&l)).remove(0);
        let shown = v.to_json();
        assert_eq!(shown["unread"], true, "{shown}");
        assert_eq!(
            shown["unconfirmed_sends"], read.unconfirmed_sends,
            "{shown}"
        );
        assert_eq!(
            shown["call_ended_replies"], read.call_ended_replies,
            "{shown}"
        );
        assert!(shown["incoming"].is_null(), "{shown}");
        assert!(
            v.says.contains("answer waits couldn't be read"),
            "{}",
            v.says
        );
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
