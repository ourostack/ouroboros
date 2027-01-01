//! Calls that must not happen twice (an order, a booking, a payment, a delete) and never got an
//! answer.
//!
//! Each is written down before it is sent and struck off once it is answered. So one that was cut
//! off is still there for the next try, in another turn or after a restart, with the number it
//! went out under. A `.lock` file beside it is held while the call runs, and that ends with the
//! process: a call whose lock nobody holds is one nobody is waiting on any more. One that is
//! answered after another conversation was shown it stays until that conversation knows, and any
//! answered one stays until its turn completes: a turn that fails or is cut off by a restart is
//! followed by one that may not have the answer. What a job that a chat handed off ordered is
//! shown to every turn and job that read the chat before it heard how a job that knew of it ended.
//!
//! They are this machine's: `state/` isn't synced, so a copy on another one doesn't know of them.

use crate::heart::hand_off::{job_in, of_wake};
use ouro_core::exec::{Answering, Ending, within};
use ouro_core::{Clock, SystemClock};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// Arguments services take as the number of one order, compared without case or punctuation.
const NUMBER_FIELDS: [&str; 5] = [
    "idempotencykey",
    "idempotencytoken",
    "clientrequestid",
    "clienttoken",
    "clientorderid",
];

fn letters(name: &str) -> String {
    let kept = name.chars().filter(char::is_ascii_alphanumeric);
    kept.map(|c| c.to_ascii_lowercase()).collect()
}

/// The argument in `schema` that takes a number of the caller's choosing for one order.
pub(super) fn number_field(schema: &Value) -> Option<String> {
    let properties = schema["properties"].as_object()?;
    let text = |field: &Value| match &field["type"] {
        Value::Null => true,
        Value::Array(any) => any.iter().any(|t| t == "string"),
        one => one == "string",
    };
    let mut fields = properties.iter();
    fields
        .find(|(name, field)| NUMBER_FIELDS.contains(&letters(name).as_str()) && text(field))
        .map(|(name, _)| name.clone())
}

/// Whether a tool that changes something, by its name, buys, books or orders.
pub(super) fn buys(name: &str) -> bool {
    let mut words = vec![String::new()];
    let mut lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() || (c.is_ascii_uppercase() && lower) {
            words.push(String::new());
        }
        lower = c.is_ascii_lowercase();
        if c.is_ascii_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.push(c.to_ascii_lowercase());
        }
    }
    words.retain(|w| !w.is_empty());
    let has = |any: &[&str]| words.iter().any(|w| any.contains(&w.as_str()));
    let undoes = [
        "cancel", "refund", "delete", "remove", "void", "update", "edit", "preview", "quote",
        "set", "sort", "change", "close", "link",
    ];
    // Not every server marks what only reads.
    let reads = [
        "get",
        "list",
        "find",
        "search",
        "show",
        "view",
        "read",
        "fetch",
        "check",
        "track",
        "status",
        "history",
        "details",
        "count",
        "estimate",
        "calculate",
        "validate",
        "reminder",
        "receipt",
    ];
    let makes = [
        "create", "place", "submit", "make", "confirm", "new", "add", "send", "commit", "complete",
    ];
    let things = [
        "order",
        "orders",
        "booking",
        "bookings",
        "reservation",
        "reservations",
        "payment",
        "payments",
    ];
    // Git checks things out too.
    let code = [
        "git", "branch", "commit", "repo", "ref", "tag", "file", "files", "worktree",
    ];
    let first = words.first().map(String::as_str);
    let last = words.last().map(String::as_str);
    !has(&undoes)
        && !has(&reads)
        && (has(&["buy", "purchase", "pay", "charge"])
            || (has(&["checkout"]) && !has(&code))
            || matches!(first, Some("book" | "order" | "reserve" | "rent"))
            || (!has(&makes) && matches!(last, Some("book" | "order" | "reserve" | "rent")))
            || (has(&makes) && has(&things)))
}

/// Whether a service's error leaves open that it did the thing: it lost touch with whoever does.
pub(super) fn leaves_open(error: &str) -> bool {
    let error = error.to_lowercase();
    let lost = [
        "timed out",
        "deadline exceeded",
        "timeout",
        "time-out",
        "etimedout",
        "esockettimedout",
        "connection reset",
        "connection closed",
        "connection was closed",
        "connection lost",
        "connection aborted",
        "connection error",
        "network error",
        "disconnected",
        "fetch failed",
        "failed to fetch",
        "operation was aborted",
        "other side closed",
        "unexpected eof",
        "closed the connection",
        "dropped the connection",
        "socket hang up",
        "econnreset",
        "broken pipe",
        "epipe",
        "bad gateway",
        "service unavailable",
        "internal server error",
        "without response",
        "without sending a response",
        "no response",
        "outcome unknown",
        "outcome is unknown",
    ];
    lost.iter().any(|words| error.contains(words)) || names_a_server_error(&error)
}

/// Whether `error` gives an HTTP status of 500 or more, as in "status code 503".
fn names_a_server_error(error: &str) -> bool {
    let words = error.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<_> = words.filter(|w| !w.is_empty()).collect();
    words.windows(2).any(|pair| {
        let status = pair[1].len() == 3 && pair[1].starts_with('5');
        status
            && pair[1].bytes().all(|b| b.is_ascii_digit())
            && ["status", "code", "http", "error"].contains(&pair[0])
    })
}

/// A conversation, and the message it was answering when it was shown a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Shown {
    session: String,
    #[serde(default)]
    message: Option<String>,
    /// That turn started afresh: the conversation keeps what it said, not what it was shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    afresh: bool,
}

/// When a chat was found to have been told of a call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ToldChat {
    chat: String,
    at_ms: u64,
}

/// How long a call answered to a job is kept after its chat was told of it, for work that read the
/// chat before that, as a job that waits for an approval or is told to go on much later. One the
/// chat wasn't told of is kept as long after it was answered. The agent that wrote this chose a
/// month on 2026-12-29, as a guess at the longest such wait: nobody has measured it. Longer costs a
/// small file for each order.
const KEPT_FOR_OLD_WORK_MS: u64 = 30 * 24 * 60 * 60 * 1_000;

/// Who a call is shown to.
#[derive(Clone, Copy)]
pub(super) struct Reader<'a> {
    pub session: &'a str,
    /// The message its turn answers. A call still open is shown again under the next one: by then
    /// asking for the same thing may mean another.
    pub message: Option<&'a str>,
    /// The model reply that made the call.
    pub reply: Option<u64>,
    pub turn: Option<&'a Arc<Answering>>,
}

/// A call sent once or more that nobody has an answer to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Unanswered {
    pub server: String,
    pub tool: String,
    /// Tells the same thing asked for again: a digest of the arguments without the number.
    thing: String,
    /// The arguments, with secrets left out.
    pub asked: String,
    /// The number the service was given, or the key in `_meta` when it takes none.
    pub number: String,
    /// The key sent in `_meta`.
    pub key: String,
    pub first_sent_ms: u64,
    /// When it was last sent again or answered.
    #[serde(default)]
    last_ms: u64,
    /// The conversation it was placed for.
    #[serde(default)]
    placed: String,
    /// The session that sent it first.
    #[serde(default)]
    sent_in: String,
    /// Who asked for it, and in which messages.
    #[serde(default)]
    asker: Option<String>,
    #[serde(default)]
    asked_in: Vec<String>,
    /// Who wrote those, when that is several people.
    #[serde(default)]
    askers: Vec<String>,
    /// Its tries that weren't turned down. None are left once it was answered, and then it is
    /// kept only for the conversations in `saw` and the turn in `heard`.
    #[serde(default)]
    open: u32,
    /// Who was shown it since it was last sent.
    #[serde(default)]
    shown: Vec<Shown>,
    /// Who was told since then only that there is one.
    #[serde(default)]
    noticed: Vec<Shown>,
    /// The conversations that placed it or were ever shown it unanswered, and don't know it was
    /// answered.
    #[serde(default)]
    saw: Vec<String>,
    /// The conversations whose saved history says it was answered: their later turns read that.
    #[serde(default)]
    known: Vec<String>,
    /// The jobs that completed a turn knowing it was answered, for the chat that handed them off.
    #[serde(default)]
    learned: Vec<String>,
    /// The chats that heard of it that way.
    #[serde(default)]
    told: Vec<ToldChat>,
    /// The turn that got its answer, until that turn completes.
    #[serde(default)]
    heard: Option<Shown>,
    /// The chat a job's turn got it for.
    #[serde(default)]
    heard_for: Option<String>,
    /// The other messages that turn answers.
    #[serde(default)]
    with: Vec<String>,
    /// The sessions that were shown it answered in a turn that then waited for an approval, each
    /// with that turn's reader.
    #[serde(default)]
    seen: Vec<Shown>,
    /// That turn waited for an approval next, and saved the answer for the turn that goes on: the
    /// one that is the same reader.
    #[serde(default)]
    kept: Option<String>,
    /// A turn that didn't learn of it replied to the message it was placed for, so no turn on that
    /// will tell whoever asked.
    #[serde(default)]
    passed: bool,
    /// Somebody is still waiting for its answer.
    #[serde(skip)]
    pub under_way: bool,
    /// Somebody else may have asked for it, so its details aren't for this guest.
    #[serde(skip)]
    pub withheld: bool,
    /// This guest's turn answers a message that asked for it.
    #[serde(skip)]
    pub carried: bool,
    #[serde(skip)]
    path: PathBuf,
}

impl Unanswered {
    /// It as a guest's turn in `session` on `message` may know it: whole if they asked for it, only
    /// that there is one if somebody else in the conversation did, and otherwise not at all.
    fn for_guest(mut self, session: &str, message: Option<&Arc<Answering>>) -> Option<Self> {
        self.withheld = match self.asker.as_deref() {
            // Any of several people may have asked, so it is for a turn on the same messages, and on
            // nobody else's.
            Some("") => !message.is_some_and(|m| {
                let theirs = |who: &String| self.askers.contains(who);
                self.asked_in.iter().all(|key| m.is_on(key)) && m.askers().iter().all(theirs)
            }),
            // A turn that answers others too writes to them as well.
            asker => asker != message.and_then(|m| m.asked_by()),
        };
        // The same job, or the wake that tells of it, does one piece of work for the same people.
        let work = |session| job_in(session).map(|id| of_wake(id).unwrap_or(id));
        if work(session).is_some_and(|its| work(&self.sent_in) == Some(its)) {
            self.withheld = false;
        }
        let asked =
            |m: &Arc<Answering>| self.was_for(m) || self.asked_in.iter().any(|key| m.is_on(key));
        self.carried = message.is_some_and(asked);
        self.placed_for(session, message).then_some(self)
    }

    /// When it last changed. An older version didn't write that down.
    fn last_ms(&self) -> u64 {
        self.first_sent_ms.max(self.last_ms)
    }

    /// It was answered, in another conversation or before a restart.
    pub fn answered(&self) -> bool {
        self.open == 0
    }

    /// `session`, or the conversation its turn on `message` is part of, placed it or was shown it
    /// unanswered, and may not know it was answered.
    pub fn answered_elsewhere(&self, session: &str, message: Option<&Arc<Answering>>) -> bool {
        self.answered() && self.owed(session, message).next().is_some()
    }

    /// Those of `saw` that a turn in `session` on `message` is, or is part of.
    fn owed<'a>(
        &'a self,
        session: &'a str,
        message: Option<&'a Arc<Answering>>,
    ) -> impl Iterator<Item = &'a String> {
        let home = home(session, message.map(Arc::as_ref));
        (self.saw.iter()).filter(move |s| *s == session || *s == home)
    }

    /// The conversation of a turn in `session` on `message` had been told of it when that turn read
    /// it.
    fn is_old_news_to(&self, session: &str, message: Option<&Arc<Answering>>) -> bool {
        let chat = home(session, message.map(Arc::as_ref));
        let knows_ms = message.map_or(0, |m| m.knows_ms());
        (self.told.iter()).any(|told| told.chat == chat && told.at_ms <= knows_ms)
    }

    /// Another session of the conversation that a turn in `session` on `message` is part of sent it,
    /// as when a chat hands the same thing to a second job in other words.
    pub fn sent_beside(&self, session: &str, message: Option<&Arc<Answering>>) -> bool {
        self.placed_for(session, message) && top(&self.sent_in) != top(session)
    }

    /// A job got its answer, or learned of it, for a chat that may have handed off others before.
    fn is_of_a_job(&self) -> bool {
        self.heard_for.is_some() || !self.learned.is_empty()
    }

    /// A turn of `job` in `session` completed knowing that it was answered. The job goes on from
    /// that, and the chat it is for hears of it when the job is over.
    fn learned_by(&mut self, job: &str, session: &str) {
        add(&mut self.known, top(session));
        add(&mut self.learned, job);
    }

    /// A turn in `session` on `message` reads in its conversation, or has read in the report of the
    /// sub-agent that got the answer, that it was answered. A sub-agent
    /// that placed it or was shown it may have been at work since before that.
    fn is_known_to(&self, session: &str, message: Option<&Arc<Answering>>) -> bool {
        let chat = top(session);
        let by = self.heard.as_ref().map(|by| &by.session);
        if message.is_some_and(|m| by.is_some_and(|by| m.has_read(session, by))) {
            return true;
        }
        message.is_some_and(|m| !m.is_afresh())
            && self.known.iter().any(|known| known == chat)
            && (session == chat || !self.saw.iter().any(|s| s == session))
    }

    /// Whoever the sub-agent that got its answer works for has its report.
    fn reported(&mut self) {
        if let Some(by) = &self.heard {
            self.saw.retain(|s| !within(&by.session, s));
        }
    }

    /// It was placed for the conversation of a turn in `session` on `message`.
    fn placed_for(&self, session: &str, message: Option<&Arc<Answering>>) -> bool {
        top(&self.placed) == home(session, message.map(Arc::as_ref))
    }

    /// A turn on one of the messages `message` is on got its answer, or one in the conversation that
    /// `session` is part of: they may ask for it again in a later message.
    fn heard_by_another(&self, message: &Answering, session: &str) -> bool {
        self.heard_in()
            .is_some_and(|place| self.was_for(message) || place == home(session, Some(message)))
    }

    /// A turn in `session` on `message` reads what the turn that got its answer saved: one that
    /// starts afresh is given nothing of the conversation.
    fn is_read_by(&self, message: &Answering, session: &str) -> bool {
        let by = self.heard.as_ref();
        !message.is_afresh() && by.is_some_and(|by| top(&by.session) == top(session))
    }

    /// The conversation of the turn that got its answer.
    fn heard_in(&self) -> Option<&str> {
        let by = self.heard.as_ref()?;
        Some(self.heard_for.as_deref().unwrap_or(top(&by.session)))
    }

    /// The turn that got its answer was on one of the messages `message` is on.
    fn was_for(&self, message: &Answering) -> bool {
        let own = self.heard.iter().filter_map(|by| by.message.as_ref());
        own.chain(&self.with).any(|key| message.is_on(key))
    }

    /// `who` was shown it, or if it was `withheld` only told that there is one.
    fn was_shown_to(&mut self, who: &Shown, withheld: bool) {
        let shown = if withheld {
            &mut self.noticed
        } else {
            &mut self.shown
        };
        shown.retain(|s| s.session != who.session);
        shown.push(who.clone());
    }

    /// Everyone it was shown to is shown it again.
    fn forget_shown(&mut self) -> Had {
        self.known.clear();
        self.learned.clear();
        self.told.clear();
        Had {
            shown: std::mem::take(&mut self.shown),
            noticed: std::mem::take(&mut self.noticed),
            told: Vec::new(),
        }
    }

    /// Nobody has its answer now.
    fn unhear(&mut self) {
        self.heard = None;
        self.heard_for = None;
        self.passed = false;
        self.with.clear();
        self.seen.clear();
        self.kept = None;
    }
}

/// The session a sub-agent in `session` works for in the end, or `session` itself.
fn top(session: &str) -> &str {
    session.split("/sub-").next().unwrap_or(session)
}

/// The conversation a turn in `session` on `message` is part of: for a job, the chat that handed it
/// off.
fn home<'a>(session: &'a str, message: Option<&'a Answering>) -> &'a str {
    message
        .and_then(Answering::chat)
        .unwrap_or_else(|| top(session))
}

/// The arguments without the number, so two tries of one thing are the same.
pub(super) fn thing(args: &Value, number_field: Option<&str>) -> String {
    let mut args = args.clone();
    if let (Some(map), Some(field)) = (args.as_object_mut(), number_field) {
        map.remove(field);
    }
    hex(&sorted(&args).to_string())
}

/// `value` with every object's keys in order, whatever order the model wrote them in.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.iter().collect();
            keys.sort_by_key(|(key, _)| *key);
            let pairs = keys.into_iter().map(|(k, v)| (k.clone(), sorted(v)));
            Value::Object(pairs.collect::<Map<_, _>>())
        }
        Value::Array(items) => items.iter().map(sorted).collect(),
        other => other.clone(),
    }
}

fn hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// `key` as a UUID, the form every service that takes a number accepts.
pub(super) fn number_from(key: &str) -> String {
    let h = hex(key);
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

/// A key for a call that nothing with a key of its own caused.
pub(crate) fn fresh_key() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let now = std::time::SystemTime::now();
        return hex(&format!("{now:?} {}", std::process::id()));
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A call on its way. Left alone, it stays written down as unanswered.
pub(super) struct Sent {
    call: Unanswered,
    session: String,
    had: Had,
    _under_way: Held,
}

/// Who had been shown the earlier try that another one repeats.
#[derive(Default)]
struct Had {
    shown: Vec<Shown>,
    noticed: Vec<Shown>,
    told: Vec<Told>,
}

/// A first try of something, about to be sent.
pub(super) struct New<'a> {
    pub server: &'a str,
    pub tool: &'a str,
    pub thing: &'a str,
    pub asked: String,
    pub number: &'a str,
    pub key: &'a str,
    pub now_ms: u64,
    pub session: &'a str,
    /// Someone below Family began the turn.
    pub guest: bool,
    pub message: Option<&'a Arc<Answering>>,
    /// The calls of the same thing this one was decided on.
    pub known: &'a [Unanswered],
}

/// Somebody sent the same thing, or had it answered, after this call was decided on.
#[derive(Debug)]
pub(super) struct Overtaken;

/// What a conversation was shown that the files alone don't say.
#[derive(Clone)]
struct Told {
    path: PathBuf,
    to: Shown,
    /// The model reply whose call it was shown to: the reply's other calls were written before.
    reply: Option<u64>,
    /// The file says it too.
    saved: bool,
    /// The turn that was shown it, which the file says only once that turn is saved.
    turn: Option<Weak<Answering>>,
    /// It was answered by then.
    answered: bool,
    /// Only that there is one, so nobody has learned what became of it.
    withheld: bool,
}

impl Told {
    /// It is of `call`, as much of it as `call` tells.
    fn is_of(&self, call: &Unanswered) -> bool {
        self.path == call.path && self.withheld == call.withheld
    }

    /// Only this says it. What a turn that is gone was shown may never have been saved with it, so
    /// that doesn't count.
    fn is_unsaved(&self) -> bool {
        !self.saved && !self.turn.as_ref().is_some_and(is_gone)
    }
}

/// `turn` is over, or was left behind for another attempt.
fn is_gone(turn: &Weak<Answering>) -> bool {
    turn.upgrade().is_none_or(|turn| turn.ending().left())
}

/// An answered call and the turn of this process that got the answer.
struct Heard {
    path: PathBuf,
    /// The conversation or sub-agent in that turn.
    session: String,
    turn: Weak<Answering>,
    reader: String,
    job: Option<String>,
    ending: Ending,
}

/// Nothing more will come of the turn that got the answer. When it is saved, a sub-agent's report
/// may still be read, in it or in a later turn.
fn is_over(heard: &Heard) -> bool {
    let ending = &heard.ending;
    if ending.completed() || ending.paused() {
        let settled = ending.completed() || is_gone(&heard.turn);
        return !heard.path.exists() || (settled && !ending.awaits(&heard.session));
    }
    is_gone(&heard.turn)
}

/// The bundle's `state/mcp/unanswered/`, a file for each call.
pub(super) struct Book {
    dir: PathBuf,
    told: Mutex<Vec<Told>>,
    heard: Mutex<Vec<Heard>>,
    /// The sub-agents at work that asked for a call, each with its turn's ending. A restart ends
    /// them.
    at_work: Mutex<Vec<(String, Ending)>>,
}

impl Book {
    pub fn new(bundle_root: &Path) -> Self {
        Self {
            dir: bundle_root.join("state").join("mcp").join("unanswered"),
            told: Mutex::default(),
            heard: Mutex::default(),
            at_work: Mutex::default(),
        }
    }

    /// Held while the files are read or written, by every `Book` of this bundle in any process.
    fn turn(&self) -> Option<Held> {
        let file = open_lock(&self.dir.join("book.lock"))?;
        file.lock().ok()?;
        Some(Held(file))
    }

    fn told(&self) -> std::sync::MutexGuard<'_, Vec<Told>> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn heard(&self) -> std::sync::MutexGuard<'_, Vec<Heard>> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn at_work(&self) -> std::sync::MutexGuard<'_, Vec<(String, Ending)>> {
        let mut at_work = (self.at_work.lock()).unwrap_or_else(PoisonError::into_inner);
        at_work.retain(|(session, ending)| ending.awaits(session));
        at_work
    }

    /// Settles the answered calls of turns that are gone. One whose turn neither completed nor
    /// waits for an approval stays written down for the turn that answers the message in its place.
    fn forget_heard(&self) {
        self.let_go(is_over);
    }

    /// Forgets the turns of the answered calls that are `done`, and writes down what is left to
    /// tell of each.
    fn let_go(&self, done: impl Fn(&Heard) -> bool) {
        let mut over = Vec::new();
        self.heard().retain(|heard| {
            let done = done(heard);
            if done && (heard.ending.completed() || heard.ending.paused()) {
                let (reader, ending) = (heard.reader.clone(), heard.ending.clone());
                let who = (heard.session.clone(), heard.job.clone());
                over.push((heard.path.clone(), who, reader, ending));
            }
            !done
        });
        for (path, (session, job), reader, ending) in over {
            let Some(mut call) = read(&path).filter(Unanswered::answered) else {
                continue;
            };
            match (ending.told("", &session), ending.completed()) {
                (true, true) => {
                    if let Some(job) = &job {
                        call.learned_by(job, &session);
                    }
                    call.reported();
                    call.unhear();
                }
                (true, false) => call.kept = Some(reader),
                // One of a sub-agent that never reported is still to be told.
                (false, _) => continue,
            }
            self.keep_answered(&call);
        }
    }

    /// `turn` completed or waits for an approval. That is written down at once, since a restart
    /// forgets how it ended. The calls of its sub-agents that haven't ended wait for those.
    pub fn ended(&self, turn: &Arc<Answering>) {
        let ending = turn.ending();
        if !(ending.completed() || ending.paused()) || !self.dir.is_dir() {
            return;
        }
        let _turn = self.turn();
        self.let_go(|heard| {
            is_over(heard)
                || (heard.turn.as_ptr() == Arc::as_ptr(turn) && !ending.awaits(&heard.session))
        });
        // What its sessions were shown, now that it is saved.
        let mut shown = Vec::new();
        for told in self.told().iter_mut().filter(|t| !t.saved) {
            if (told.turn.as_ref()).is_some_and(|t| t.as_ptr() == Arc::as_ptr(turn)) {
                told.saved = true;
                shown.push(told.clone());
            }
        }
        // What a sub-agent was shown and never reported isn't known to the turn.
        let knows = |session: &str| !ending.awaits(session) && ending.told("", session);
        let reader = turn.reader();
        // Later turns in the chat read what this one saved. Those that start afresh don't.
        let read = !turn.is_afresh();
        for mut call in self.every() {
            let mine: Vec<_> = shown.iter().filter(|t| t.path == call.path).collect();
            for told in &mine {
                call.was_shown_to(&told.to, told.withheld);
            }
            let mut changed = !mine.is_empty();
            if call.answered() {
                let news = (mine.iter()).filter(|t| t.answered && !t.withheld);
                let mut news: Vec<_> = (news.map(|t| t.to.session.clone()))
                    .filter(|session| knows(session))
                    .collect();
                if ending.paused() {
                    // It can still fail, and the one in its place reads nothing of this.
                    for session in &news {
                        let seen = Shown {
                            session: session.clone(),
                            message: Some(reader.into()),
                            afresh: turn.is_afresh(),
                        };
                        if !call.seen.contains(&seen) {
                            call.seen.push(seen);
                        }
                    }
                }
                let before = (call.seen.iter()).filter(|by| by.message.as_deref() == Some(reader));
                news.extend(before.map(|by| by.session.clone()));
                if ending.completed() {
                    // They can read of it from now on, as can those they reported to. Their
                    // sub-agents are over.
                    let at_work = self.at_work();
                    let over = |s: &str| {
                        !ending.awaits(s) && !at_work.iter().any(|(session, _)| session == s)
                    };
                    let knows = |s: &str| {
                        let mut news = news.iter();
                        news.any(|n| within(n, s) || (within(s, n) && over(s)))
                    };
                    // The jobs a chat handed off before this turn read it don't know.
                    let is_of_a_job = turn.job().is_none() && call.is_of_a_job();
                    let keeps = |s: &str| is_of_a_job && top(s) == s;
                    let kept: Vec<_> = (call.saw.iter().filter(|s| knows(s) && keeps(s)))
                        .cloned()
                        .collect();
                    call.saw.retain(|s| !knows(s) || kept.contains(s));
                    for chat in kept.into_iter().filter(|_| read) {
                        if !call.told.iter().any(|t| t.chat == chat) {
                            let at_ms = SystemClock.now_ms();
                            call.told.push(ToldChat { chat, at_ms });
                        }
                    }
                }
                let seen = !news.is_empty();
                for session in news.iter().filter(|_| read) {
                    add(&mut call.known, top(session));
                }
                changed |= seen;
                // Another conversation that learned of it told nobody in this one.
                let here = read && news.iter().any(|n| call.heard_in() == Some(top(n)));
                let own = (call.heard.iter())
                    .filter_map(|by| by.message.as_ref())
                    .any(|key| turn.is_on(key));
                let kept = call.kept.as_deref() == Some(reader);
                if let Some(job) = turn.job().filter(|_| ending.completed()) {
                    let own = call.heard.as_ref().filter(|_| kept).map(|by| &by.session);
                    if let Some(session) = own.or(news.first()).cloned() {
                        call.learned_by(job, &session);
                        changed = true;
                    }
                }
                // Any other turn that saw it may have been about something else and told nobody.
                if ending.completed() && (kept || (seen && (own || (call.passed && here)))) {
                    if kept {
                        call.reported();
                    }
                    call.unhear();
                    self.keep_answered(&call);
                    continue;
                }
                if ending.completed() && own && !call.passed {
                    call.passed = true;
                    let _ = write(&call);
                }
            }
            if changed {
                if call.answered() {
                    self.keep_answered(&call);
                } else {
                    let _ = write(&call);
                }
            }
        }
    }

    /// Notes at the start of a turn of `chat`, `now_ms`, which answered calls it was told of: `told`
    /// says whether it has heard how a job that knew of the call ended. This turn, and turns and
    /// jobs that read the chat after it, aren't shown those.
    pub fn chat_has_heard(&self, chat: &str, now_ms: u64, told: impl Fn(&str) -> bool) {
        if !self.dir.is_dir() {
            return;
        }
        let _turn = self.turn();
        self.forget_heard();
        let calls: Vec<_> = self.every().collect();
        for call in calls.iter().filter(|call| call.answered()) {
            let its = call.heard_in() == Some(chat);
            if !its && !call.saw.iter().any(|s| s == chat) {
                continue;
            }
            let mut call = call.clone();
            // A job that knew its answer and placed the same again meant both, and that one is still
            // shown.
            let followed = |job: &str| {
                calls.iter().any(|c| {
                    c.path != call.path
                        && job_in(&c.sent_in) == Some(job)
                        && c.first_sent_ms >= call.last_ms()
                        && (&c.server, &c.tool, &c.thing) == (&call.server, &call.tool, &call.thing)
                })
            };
            let before = call.told.iter().find(|t| t.chat == chat).map(|t| t.at_ms);
            let now = || (call.learned.iter()).any(|job| told(job) || followed(job));
            let told_ms = before.or_else(|| now().then_some(now_ms));
            // One the chat still isn't told of, as nobody may ever do that, is dropped too, or they
            // would pile up. Jobs shown it meanwhile don't keep it, and sending it again does.
            let untold_ms = call.is_of_a_job().then_some(call.last_ms());
            let old = |at_ms| now_ms.saturating_sub(at_ms) > KEPT_FOR_OLD_WORK_MS;
            if told_ms.or(untold_ms).is_some_and(old) {
                // Its jobs that saw it unanswered may never run again.
                call.saw.retain(|s| s != chat && job_in(s).is_none());
                if its {
                    call.unhear();
                }
                self.keep_answered(&call);
            } else if let Some(at_ms) = told_ms.filter(|_| before.is_none()) {
                call.told.push(ToldChat {
                    chat: chat.into(),
                    at_ms,
                });
                let _ = write(&call);
            }
        }
    }

    /// Whether whoever `to` is should know of `call`: it is open, or was answered without them
    /// learning of it.
    fn concerns(&self, call: &Unanswered, session: &str, message: Option<&Arc<Answering>>) -> bool {
        if call.answered() && call.is_old_news_to(session, message) {
            return false;
        }
        !call.answered()
            || (!call.is_known_to(session, message)
                && !self.got(call, session, message)
                && (call.owed(session, message)).any(|owed| !self.got(call, owed, message)))
            || self.lost_on(call, session, message)
    }

    /// Whether `session`, or a sub-agent that has reported to it, got the answer in the turn on
    /// `message`, or in what that turn goes on from or reads.
    fn got(&self, call: &Unanswered, session: &str, message: Option<&Arc<Answering>>) -> bool {
        let Some(message) = message else {
            return false;
        };
        let by = call.heard.as_ref();
        let kept = (call.kept.as_deref())
            .is_some_and(|reader| reader == message.reader() || call.is_read_by(message, session))
            && by.is_some_and(|by| within(&by.session, session));
        kept || self.heard().iter().any(|h| {
            h.path == call.path
                && h.turn.as_ptr() == Arc::as_ptr(message)
                && within(&h.session, session)
                && h.ending.reached(session, &h.session)
        })
    }

    /// Whether `call` was answered to an earlier turn in the conversation or on the same message, or
    /// to a sub-agent that never reported it, and `session` may not know.
    fn lost_on(&self, call: &Unanswered, session: &str, message: Option<&Arc<Answering>>) -> bool {
        let Some(by) = call.heard.as_ref().filter(|_| call.answered()) else {
            return false;
        };
        if call.is_known_to(session, message) {
            return false;
        }
        let known = |to_this_turn: &dyn Fn(&Heard) -> bool| {
            let heard = self.heard();
            let mut heard = heard.iter().filter(|h| h.path == call.path);
            // Sub-agents of one turn do different things side by side, so they don't wait for each
            // other's reports. One that a later turn starts may be there to do the same.
            let beside = |h: &Heard| {
                !within(&by.session, session)
                    && message.is_none_or(|m| h.turn.as_ptr() == Arc::as_ptr(m))
            };
            let told = |h: &Heard| {
                h.ending.told(session, &by.session)
                    && (beside(h) || h.ending.reached(session, &by.session))
            };
            heard.any(|h| to_this_turn(h) && told(h))
        };
        if let Some(message) = message.filter(|m| call.heard_by_another(m, session)) {
            // One that goes on after an approval has everything its first part saved, and a later
            // turn in the chat reads it.
            let reads = call.is_read_by(message, session);
            let saved = |h: &Heard| {
                (h.ending.paused() && (reads || h.reader == message.reader()))
                    || (h.ending.completed() && reads)
            };
            let kept = (call.kept.as_deref()).is_some_and(|by| reads || by == message.reader());
            return !kept && !known(&|h| h.turn.as_ptr() == Arc::as_ptr(message) || saved(h));
        }
        // Whichever message the conversation is on by now.
        let sub_agent_of = by.session.rsplit_once("/sub-").map(|(parent, _)| parent);
        sub_agent_of.is_some_and(|parent| within(session, parent))
            && call.kept.is_none()
            && !known(&|_| true)
    }

    /// The unanswered calls of `tool`, oldest first: of the same `thing`, and of others. Among
    /// the same are those that were answered without `session` learning of it, and among both those
    /// answered to an earlier turn or a sub-agent that this one may not know of.
    /// A guest's turn may not read other people's words, so it gets its own conversation's only.
    pub fn of(
        &self,
        server: &str,
        tool: &str,
        thing: &str,
        session: &str,
        guest: bool,
        message: Option<&Arc<Answering>>,
    ) -> (Vec<Unanswered>, Vec<Unanswered>) {
        let _turn = self.turn();
        self.forget_heard();
        if let Some(message) = message.filter(|m| m.ending().awaits(session)) {
            let mut at_work = self.at_work();
            if !at_work.iter().any(|(at, _)| at == session) {
                at_work.push((session.into(), message.ending()));
            }
        }
        let (same, mut others): (Vec<_>, Vec<_>) = self
            .all(server, tool)
            .into_iter()
            .filter_map(|u| {
                if guest {
                    u.for_guest(session, message)
                } else {
                    Some(u)
                }
            })
            .filter(|u| self.concerns(u, session, message))
            .partition(|u| u.thing == thing);
        // Of what a job got done, its chat has heard nothing yet, so it may ask in other words.
        others.retain(|u| {
            !u.answered() || !u.learned.is_empty() || self.lost_on(u, session, message)
        });
        (same, others)
    }

    /// Every call that is written down.
    fn every(&self) -> impl Iterator<Item = Unanswered> {
        let files = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        files
            .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
            .filter_map(|f| read(&f.path()))
    }

    fn all(&self, server: &str, tool: &str) -> Vec<Unanswered> {
        let mut found: Vec<_> = self
            .every()
            .filter(|u| u.server == server && u.tool == tool)
            .map(|u| Unanswered {
                under_way: under_way(&u.path),
                ..u
            })
            .collect();
        found.sort_by_key(|u| u.first_sent_ms);
        found
    }

    /// Whether `to` was shown `call` since it was last sent, in time for its reply to know.
    pub fn was_shown(&self, call: &Unanswered, to: Reader<'_>) -> bool {
        let told = self.told();
        let told = told
            .iter()
            .find(|t| t.is_of(call) && t.to.session == to.session);
        if told.is_some_and(|t| to.reply.is_some() && t.reply == to.reply) {
            return false;
        }
        let unsaved = told.filter(|t| t.is_unsaved()).map(|t| &t.to);
        let saved = if call.withheld {
            &call.noticed
        } else {
            &call.shown
        };
        let mut shown = saved.iter().chain(unsaved);
        shown.any(|s| {
            s.session == to.session
                && match to.message {
                    Some(message) => s.message.as_deref() == Some(message),
                    None => !s.afresh,
                }
        })
    }

    /// Notes that `to` is being shown `call`.
    pub fn show(&self, call: &Unanswered, to: Reader<'_>) {
        let session = to.session;
        let shown = Shown {
            session: session.into(),
            message: to.message.map(Into::into),
            afresh: to.turn.is_some_and(|turn| turn.is_afresh()),
        };
        let _turn = self.turn();
        if call.withheld {
            // Whoever asked for it still has to learn what became of it.
            let now = read(&call.path).filter(|_| to.turn.is_none());
            let saved = now.is_some_and(|mut now| {
                now.was_shown_to(&shown, true);
                write(&now).is_ok()
            });
            return self.tell(call, shown, to, saved);
        }
        let mut now = read(&call.path).unwrap_or_else(|| Unanswered {
            open: 0,
            shown: Vec::new(),
            noticed: Vec::new(),
            saw: Vec::new(),
            ..call.clone()
        });
        let late = now.answered() && !call.answered();
        if late {
            // Answered while it was being looked up, which this conversation has yet to learn.
            add(&mut now.saw, session);
        } else {
            if to.turn.is_none() {
                now.was_shown_to(&shown, false);
            }
            if !now.answered() {
                add(&mut now.saw, session);
            }
        }
        let saved = write(&now).is_ok() && (late || to.turn.is_none());
        self.tell(call, shown, to, saved);
    }

    fn tell(&self, call: &Unanswered, shown: Shown, to: Reader<'_>, saved: bool) {
        let mut told = self.told();
        told.retain(|t| !t.is_of(call) || t.to.session != shown.session);
        told.push(Told {
            path: call.path.clone(),
            to: shown,
            reply: to.reply,
            saved,
            turn: to.turn.map(Arc::downgrade),
            answered: call.answered(),
            withheld: call.withheld,
        });
    }

    fn forget_told(&self, path: &Path) -> Vec<Told> {
        self.told().extract_if(.., |t| t.path == path).collect()
    }

    /// Writes down another try of `call`, before it is sent. `None` when it can't be: the call
    /// goes anyway.
    pub fn again(
        &self,
        call: &Unanswered,
        session: &str,
        message: Option<&Arc<Answering>>,
    ) -> Result<Option<Sent>, Overtaken> {
        let _turn = self.turn();
        let now = read(&call.path);
        if (now.as_ref()).is_some_and(|n| n.answered() && self.concerns(n, session, message)) {
            return Err(Overtaken);
        }
        let told = self.forget_told(&call.path);
        let mut now = now.unwrap_or_else(|| Unanswered {
            open: 0,
            ..call.clone()
        });
        now.open += 1;
        now.last_ms = SystemClock.now_ms();
        now.unhear();
        self.heard().retain(|h| h.path != call.path);
        let had = Had {
            told,
            ..now.forget_shown()
        };
        Ok(sending(now, session, had))
    }

    /// Writes down a first try, before it is sent. `None` when it can't be: the call goes anyway.
    pub fn first(&self, new: New<'_>) -> Result<Option<Sent>, Overtaken> {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return Ok(None);
        }
        let _turn = self.turn();
        let mut all = self.all(new.server, new.tool);
        all.retain(|u| u.thing == new.thing);
        if new.guest {
            let theirs = |u: Unanswered| u.for_guest(new.session, new.message);
            all = all.into_iter().filter_map(theirs).collect();
        }
        all.retain(|u| self.concerns(u, new.session, new.message));
        let known = |u: &Unanswered| {
            let mut known = new.known.iter();
            known.any(|k| k.path == u.path && k.answered() == u.answered())
        };
        if !all.iter().all(known) {
            return Err(Overtaken);
        }
        // This conversation knows of these now. A turn says so once it is saved: this call can be
        // turned down, and the turn can fail too.
        let told = |u: &Unanswered| new.message.is_none() && u.answered() && !u.withheld;
        for mut answered in all.into_iter().filter(told) {
            answered.saw.retain(|s| !within(new.session, s));
            self.keep_answered(&answered);
        }
        let name = hex(&format!("{}\0{}\0{}", new.server, new.tool, new.key));
        let call = Unanswered {
            server: new.server.into(),
            tool: new.tool.into(),
            thing: new.thing.into(),
            asked: new.asked,
            number: new.number.into(),
            key: new.key.into(),
            first_sent_ms: new.now_ms,
            last_ms: 0,
            placed: home(new.session, new.message.map(Arc::as_ref)).into(),
            sent_in: new.session.into(),
            asker: new.message.and_then(|m| m.asked_by()).map(Into::into),
            asked_in: (new.message.iter())
                .flat_map(|m| std::iter::once(m.key()).chain(m.also().iter().map(String::as_str)))
                .map(Into::into)
                .collect(),
            askers: new.message.map_or_else(Vec::new, |m| m.askers().to_vec()),
            open: 1,
            shown: Vec::new(),
            noticed: Vec::new(),
            saw: vec![new.session.into()],
            known: Vec::new(),
            learned: Vec::new(),
            told: Vec::new(),
            heard: None,
            heard_for: None,
            with: Vec::new(),
            seen: Vec::new(),
            kept: None,
            under_way: false,
            passed: false,
            withheld: false,
            carried: false,
            path: self.dir.join(format!("{name}.json")),
        };
        Ok(sending(call, new.session, Had::default()))
    }

    /// Keeps an answered call for whoever may not know it was, if anyone.
    fn keep_answered(&self, call: &Unanswered) {
        if (call.saw.is_empty() && call.heard.is_none()) || write(call).is_err() {
            // Still there, it only shows the agent one call too many.
            let _ = std::fs::remove_file(&call.path);
            let _ = std::fs::remove_file(lock_path(&call.path));
        }
    }

    /// It was done: nothing is left open. `turn` is the one that got the answer.
    pub fn settle(&self, sent: &Sent, turn: Option<&Arc<Answering>>) {
        let _turn = self.turn();
        self.forget_heard();
        self.forget_told(&sent.call.path);
        let Some(mut now) = read(&sent.call.path) else {
            return;
        };
        now.open = 0;
        now.last_ms = SystemClock.now_ms();
        now.forget_shown();
        // The conversation that placed it hasn't heard, if this is another one.
        if !now.placed.is_empty() && now.placed != home(&sent.session, turn.map(Arc::as_ref)) {
            let placed = now.placed.clone();
            add(&mut now.saw, &placed);
        }
        // Nor has the chat that handed the job off.
        if let Some(chat) = turn.and_then(|t| t.chat()) {
            add(&mut now.saw, chat);
        }
        // A sub-agent tells whoever it works for, once they read its report. Without a turn nobody
        // would see that they did.
        if turn.is_some() {
            let mut session = sent.session.as_str();
            while let Some((parent, _)) = session.rsplit_once("/sub-") {
                add(&mut now.saw, parent);
                session = parent;
            }
        }
        let knows = |s: &str| match turn {
            Some(_) => s == sent.session,
            None => within(&sent.session, s),
        };
        now.saw.retain(|s| !knows(s));
        now.unhear();
        self.heard().retain(|h| h.path != now.path);
        if let Some(turn) = turn {
            now.heard = Some(Shown {
                session: sent.session.clone(),
                message: Some(turn.key().into()),
                afresh: turn.is_afresh(),
            });
            now.heard_for = turn.chat().map(Into::into);
            now.with = turn.also().to_vec();
            // A sub-agent's turn may have replied before it got this.
            now.passed = turn.ending().completed();
            self.heard().push(Heard {
                path: now.path.clone(),
                session: sent.session.clone(),
                turn: Arc::downgrade(turn),
                reader: turn.reader().into(),
                job: turn.job().map(Into::into),
                ending: turn.ending(),
            });
        }
        self.keep_answered(&now);
    }

    /// Nobody knows whether it took effect. Another try of it may have been answered, and struck
    /// it off, while this one was on its way.
    pub fn leave_open(&self, sent: &Sent) {
        let _turn = self.turn();
        let mut now = read(&sent.call.path).unwrap_or_else(|| Unanswered {
            open: 0,
            ..sent.call.clone()
        });
        if now.answered() {
            now.open = 1;
            now.forget_shown();
            now.unhear();
            self.heard().retain(|h| h.path != now.path);
            let _ = write(&now);
        }
    }

    /// This try was turned down, which says nothing about the others: with one of those left it
    /// stays open, and whoever had seen it needn't see it again.
    pub fn turned_down(&self, sent: &Sent) {
        let _turn = self.turn();
        let Some(mut now) = read(&sent.call.path) else {
            return;
        };
        if now.answered() {
            return;
        }
        now.open -= 1;
        if now.answered() {
            // Every try was turned down, so there is nothing to tell anyone.
            now.saw.clear();
            self.keep_answered(&now);
            return;
        }
        // Those whose turns go on may still be cut off, so theirs isn't written down yet.
        let mut told = self.told();
        for had in &sent.had.told {
            let since = |t: &Told| {
                (&t.path, t.withheld, &t.to.session) == (&had.path, had.withheld, &had.to.session)
            };
            if !told.iter().any(since) {
                told.push(had.clone());
            }
        }
        drop(told);
        for (had, shown) in [
            (&sent.had.shown, &mut now.shown),
            (&sent.had.noticed, &mut now.noticed),
        ] {
            for had in had {
                if !shown.iter().any(|s| s.session == had.session) {
                    shown.push(had.clone());
                }
            }
        }
        let _ = write(&now);
    }
}

fn add(sessions: &mut Vec<String>, session: &str) {
    if !sessions.iter().any(|s| s == session) {
        sessions.push(session.into());
    }
}

/// A lock that ends when this is dropped. Closing the file isn't enough: a program started at that
/// moment has a copy of it until it runs, and would keep the lock that long.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

fn open_lock(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options.open(path).ok()
}

/// Two tries of one call can be on their way at once, so each holds a share of the lock.
fn sending(call: Unanswered, session: &str, had: Had) -> Option<Sent> {
    let lock = open_lock(&lock_path(&call.path))?;
    lock.try_lock_shared().ok()?;
    let lock = Held(lock);
    if write(&call).is_err() {
        if !call.path.exists() {
            let _ = std::fs::remove_file(lock_path(&call.path));
        }
        return None;
    }
    Some(Sent {
        call,
        session: session.into(),
        had,
        _under_way: lock,
    })
}

fn under_way(path: &Path) -> bool {
    let Ok(file) = File::open(lock_path(path)) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            drop(Held(file));
            false
        }
        Err(why) => matches!(why, TryLockError::WouldBlock),
    }
}

fn read(path: &Path) -> Option<Unanswered> {
    let mut call: Unanswered = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    call.path = path.into();
    Some(call)
}

/// Under a name nobody reads first, so it is never seen half made.
fn write(call: &Unanswered) -> std::io::Result<()> {
    let making = call.path.with_extension(fresh_key());
    let made = make(&making, call).and_then(|()| std::fs::rename(&making, &call.path));
    if made.is_err() {
        let _ = std::fs::remove_file(&making);
    }
    made
}

fn make(path: &Path, call: &Unanswered) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(&serde_json::to_vec(call)?)?;
    // It has to outlast the machine going down, too.
    file.sync_data()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tool_that_buys_is_known_by_its_name() {
        for name in [
            "place_order",
            "createOrder",
            "buy",
            "book_table",
            "orderFood",
            "checkout",
            "create_checkout",
            "make-reservation",
            "flight_booking_create",
            "PayInvoice",
            "hotel_book",
            "pizza_order",
            "create_orders",
        ] {
            assert!(buys(name), "{name}");
        }
        for name in [
            "add_recipe_to_cookbook",
            "create_book",
            "cancel_order",
            "set_sort_order",
            "poke",
            "reorder_list",
            "preview_order",
            "update_booking",
            "git_checkout",
            "get_charge",
            "order_status",
            "listPurchases",
            "send_payment_reminder",
            "create_payment_link",
            "checkout-branch",
            "",
        ] {
            assert!(!buys(name), "{name}");
        }
    }

    #[test]
    fn the_same_thing_is_known_whatever_its_number_and_the_order_of_its_arguments() {
        let schema = json!({"properties": {"item": {}, "Idempotency-Key": {}}});
        let field = number_field(&schema);
        assert_eq!(field.as_deref(), Some("Idempotency-Key"));
        assert_eq!(number_field(&json!({"properties": {"item": {}}})), None);
        assert_eq!(number_field(&json!({})), None);
        let typed =
            |ty: Value| number_field(&json!({"properties": {"client_token": {"type": ty}}}));
        assert!(typed(json!("string")).is_some() && typed(json!(["string", "null"])).is_some());
        assert_eq!(typed(json!("integer")), None);
        let a = json!({"item": {"b": [1], "a": 2}, "Idempotency-Key": "1"});
        let b = json!({"item": {"a": 2, "b": [1]}, "Idempotency-Key": "2"});
        assert_eq!(thing(&a, field.as_deref()), thing(&b, field.as_deref()));
        assert_ne!(thing(&a, None), thing(&b, None));
        assert_ne!(
            thing(&json!({"n": [1, 2]}), None),
            thing(&json!({"n": [2, 1]}), None)
        );
    }

    #[test]
    fn a_number_is_a_uuid_and_a_fresh_key_is_new() {
        let number = number_from("k-1");
        assert_eq!(number, number_from("k-1"));
        assert_ne!(number, number_from("k-2"));
        let parts: Vec<_> = number.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_ne!(fresh_key(), fresh_key());
    }

    fn try_it(
        book: &Book,
        key: &str,
        session: &str,
        known: &[Unanswered],
    ) -> Result<Option<Sent>, Overtaken> {
        book.first(New {
            server: "shop",
            tool: "buy",
            thing: "t",
            asked: "{}".into(),
            number: key,
            key,
            now_ms: 1,
            session,
            guest: false,
            message: None,
            known,
        })
    }

    fn shop(book: &Book, key: &str) -> Option<Sent> {
        try_it(book, key, "a", &[]).unwrap()
    }

    fn again(book: &Book, call: &Unanswered, session: &str) -> Option<Sent> {
        book.again(call, session, None).unwrap()
    }

    fn left_to(book: &Book, session: &str) -> Vec<Unanswered> {
        book.of("shop", "buy", "t", session, false, None).0
    }

    fn left(book: &Book) -> Vec<Unanswered> {
        left_to(book, "a")
    }

    fn to(session: &str, reply: Option<u64>) -> Reader<'_> {
        Reader {
            session,
            message: None,
            reply,
            turn: None,
        }
    }

    #[test]
    fn an_error_that_lost_touch_is_told_from_one_that_says_no() {
        for lost in [
            "Server disconnected without sending a response.",
            "Remote end closed connection without response",
            "TypeError: fetch failed",
            "Request failed with status code 503",
            "HTTP 500",
        ] {
            assert!(leaves_open(lost), "{lost}");
        }
        for no in ["card declined", "status code 402", "over the limit of 500"] {
            assert!(!leaves_open(no), "{no}");
        }
    }

    #[test]
    fn a_call_is_under_way_until_nobody_waits_for_it_and_gone_once_settled() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        assert_eq!(left(&book), []);
        let sent = shop(&book, "k").unwrap();
        // Another `Book` of the same bundle sees it too.
        assert!(left(&Book::new(root.path()))[0].under_way);
        drop(sent);
        let open = left(&book);
        assert!(open.len() == 1 && !open[0].under_way);
        assert!(book.of("shop", "sell", "t", "a", false, None).0.is_empty());
        assert_eq!(book.of("shop", "buy", "other", "a", false, None).1, open);

        // Two tries of it at once, under its number: one is answered, the other never.
        let one = again(&book, &open[0], "a").unwrap();
        let two = again(&book, &open[0], "a").unwrap();
        book.settle(&one, None);
        assert_eq!(left(&book), []);
        book.leave_open(&two);
        drop((one, two));
        let left_open = left(&book).remove(0);
        assert!(left_open.open == 1 && left_open.path == open[0].path);
        book.settle(&again(&book, &open[0], "a").unwrap(), None);
        assert_eq!(left(&book), []);
    }

    /// Started while the call ran, a program has its open files for a moment.
    #[test]
    fn a_call_that_ended_is_not_under_way_for_a_program_that_was_just_started() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        let sent = shop(&book, "k").unwrap();
        let copy = sent._under_way.0.try_clone().unwrap();
        assert!(left(&book)[0].under_way);
        drop(sent);
        assert!(!left(&book)[0].under_way);
        drop(copy);
    }

    #[test]
    fn each_conversation_is_shown_a_call_once_for_every_time_it_is_sent() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        drop(shop(&book, "k"));
        let shown_to = |who: &str, reply| book.was_shown(&left(&book)[0], to(who, Some(reply)));
        book.show(&left(&book)[0], to("a", Some(1)));
        // The reply it was shown to had already written its other calls.
        assert!(!shown_to("a", 1));
        assert!(shown_to("a", 2) && !shown_to("b", 2));

        let again = again(&book, &left(&book)[0], "a").unwrap();
        assert!(!shown_to("a", 2));
        book.turned_down(&again);
        assert!(shown_to("a", 2) && !shown_to("b", 2));
    }

    #[test]
    fn a_conversation_that_saw_it_unanswered_is_told_it_was_answered() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        let sent = shop(&book, "k").unwrap();
        let open = left(&book).remove(0);
        book.show(&open, to("b", None));
        book.settle(&sent, None);
        // Answered while "c" was having it looked up.
        book.show(&open, to("c", None));
        assert_eq!(left(&book), []);
        for who in ["b", "c"] {
            let news = left_to(&book, who);
            assert!(news[0].answered() && !book.was_shown(&news[0], to(who, None)));
            book.show(&news[0], to(who, None));
            let news = left_to(&book, who);
            assert!(book.was_shown(&news[0], to(who, None)));
            // Its next one is a new call, and nothing of the first is left for it.
            book.settle(&try_it(&book, who, who, &news).unwrap().unwrap(), None);
            assert_eq!(left_to(&book, who), []);
        }
        let mut files = std::fs::read_dir(&book.dir).unwrap().flatten();
        assert!(!files.any(|f| f.path().extension().is_some_and(|e| e == "json")));
    }

    #[test]
    fn an_answered_call_is_kept_a_month_from_its_answer_or_from_when_the_chat_was_told() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        // First tried long ago, and never answered.
        book.leave_open(&shop(&book, "k").unwrap());
        let open = left(&book).remove(0);
        book.show(&open, to("chat", None));
        // A job sends it again today, and it is answered.
        book.settle(&again(&book, &open, "a").unwrap(), None);
        let mut call = read(&open.path).unwrap();
        call.learned_by("job", "a");
        write(&call).unwrap();
        let kept = || {
            book.chat_has_heard("chat", SystemClock.now_ms(), |_| false);
            read(&open.path).is_some()
        };
        assert!(kept());

        let ago = |days: u64| SystemClock.now_ms() - days * 24 * 60 * 60 * 1_000;
        call.last_ms = ago(29);
        write(&call).unwrap();
        assert!(kept());
        // The chat was told long after that.
        call.last_ms = ago(60);
        for (days, stays) in [(29, true), (31, false)] {
            call.told = vec![ToldChat {
                chat: "chat".into(),
                at_ms: ago(days),
            }];
            write(&call).unwrap();
            assert_eq!(kept(), stays, "told {days} days ago");
        }
        // It was told since the last turn that looked, though the answer is older.
        call.told.clear();
        call.last_ms = ago(31);
        write(&call).unwrap();
        let at = ago(2);
        book.chat_has_heard("chat", at, |job| job == "job");
        assert_eq!(read(&open.path).unwrap().told[0].at_ms, at);
        // Nobody could tell the chat, though a job learned of it today. Another that saw it
        // unanswered may never run again.
        call.saw.push("scheduled:handoff-1-a".into());
        write(&call).unwrap();
        assert!(!kept());
        // The job that got the answer failed before it could learn of it.
        call.learned.clear();
        call.heard = Some(Shown {
            session: "scheduled:handoff-2-b".into(),
            message: None,
            afresh: false,
        });
        call.heard_for = Some("chat".into());
        for (days, stays) in [(29, true), (31, false)] {
            call.last_ms = ago(days);
            write(&call).unwrap();
            assert_eq!(kept(), stays, "answered {days} days ago");
        }
    }

    #[test]
    fn only_an_order_placed_after_the_answer_passes_an_answered_one_on() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        book.leave_open(&shop(&book, "k").unwrap());
        let open = left(&book).remove(0);
        book.show(&open, to("chat", None));
        // It is sent again, and the job places another while that waits for its answer.
        let job = "scheduled:handoff-1-a";
        let known = left_to(&book, job);
        let sent = again(&book, &open, "a").unwrap();
        let other = try_it(&book, "other", job, &known).unwrap().unwrap();
        book.leave_open(&other);
        let mut other = read(&other.call.path).unwrap();
        other.first_sent_ms = sent.call.last_ms;
        write(&other).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        book.settle(&sent, None);
        let mut call = read(&open.path).unwrap();
        call.learned_by(job_in(job).unwrap(), "a");
        write(&call).unwrap();
        let told = || {
            book.chat_has_heard("chat", SystemClock.now_ms(), |_| false);
            !read(&open.path).unwrap().told.is_empty()
        };
        assert!(!told());
        // One it placed after that does.
        other.first_sent_ms = call.last_ms;
        write(&other).unwrap();
        assert!(told());
    }

    #[test]
    fn a_call_stays_open_until_every_try_of_it_is_turned_down() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        let first = shop(&book, "k").unwrap();
        let second = again(&book, &left(&book)[0], "b").unwrap();
        book.turned_down(&first);
        assert_eq!(left(&book).len(), 1);
        book.turned_down(&second);
        assert_eq!(left(&book), []);
    }

    #[test]
    fn a_first_try_is_not_sent_past_one_it_did_not_know_of() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        drop(shop(&book, "k"));
        assert!(try_it(&book, "other", "a", &[]).is_err());
        assert!(try_it(&book, "other", "a", &left(&book)).unwrap().is_some());
    }

    #[test]
    fn a_second_try_is_not_sent_once_the_first_was_answered_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        let first = shop(&book, "k").unwrap();
        let open = left_to(&book, "b").remove(0);
        book.show(&open, to("b", None));
        book.settle(&first, None);
        assert!(book.again(&open, "b", None).is_err());
        // It is told of the answer first.
        let news = left_to(&book, "b");
        assert!(news[0].answered() && !book.was_shown(&news[0], to("b", None)));
    }

    #[test]
    fn a_book_that_cannot_be_written_holds_nothing_back() {
        let root = tempfile::tempdir().unwrap();
        let taken = root.path().join("file");
        std::fs::write(&taken, "").unwrap();
        assert!(shop(&Book::new(&taken), "k").is_none());

        let book = Book::new(root.path());
        drop(shop(&book, "k"));
        std::fs::write(book.dir.join("bad.json"), "{").unwrap();
        let name = hex("shop\0buy\0blocked");
        std::fs::create_dir_all(book.dir.join(format!("{name}.json/in-the-way"))).unwrap();
        assert!(
            try_it(&book, "blocked", "a", &left(&book))
                .unwrap()
                .is_none()
        );
        assert_eq!(left(&book).len(), 1);
        let names = std::fs::read_dir(&book.dir).unwrap().flatten();
        let half_made = |name: String| ![".json", ".lock"].iter().any(|end| name.ends_with(end));
        let names: Vec<_> = names
            .map(|f| f.file_name().into_string().unwrap())
            .collect();
        assert!(!names.into_iter().any(half_made));
    }

    #[cfg(unix)]
    #[test]
    fn a_call_shown_when_that_cannot_be_saved_is_still_shown_only_once() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let book = Book::new(root.path());
        drop(shop(&book, "k"));
        let allow = |mode| {
            std::fs::set_permissions(&book.dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o500);
        let call = left(&book).remove(0);
        book.show(&call, to("a", None));
        let shown = book.was_shown(&left(&book)[0], to("a", None));
        allow(0o700);
        assert!(shown);
        again(&book, &call, "a").unwrap();
        assert!(!book.was_shown(&left(&book)[0], to("a", None)));
    }
}
