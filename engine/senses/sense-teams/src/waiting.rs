//! Messages Teams got its 200 for that the host doesn't have yet, each in a file of its own.
//!
//! Teams sends nothing again once it has a 200, so the file is written before that answer and
//! goes only when the host has the message. A message waits as long as the host is away. If the
//! sense stops between the host's answer and the file going, the next one hands the message over
//! again under the same key, and the host's journal knows it.

use crate::hub::{lock, write_atomic};
use ouro_sense_sdk::{AttachmentRef, InboundParams};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

/// The first wait before a message is tried again; each one after is twice as long, up to the
/// limit its try calls for.
const FIRST_WAIT_MS: u64 = 250;

/// Most messages kept at once, and most from one person in one chat, so nobody takes up all the
/// room. Past either, Teams is asked to try again. Both set by the agent that wrote this on
/// 2026-12-31, guesses at far more than people send in an outage.
const MOST: usize = 2048;
const MOST_FROM_ONE: usize = 256;

/// Most messages handed to the host at once. It takes more at a time than this, so one that
/// comes in while a backlog empties still gets through.
const SENDS: usize = 4;

/// Most messages whose files are fetched at once, and most of those from one person in one chat:
/// a download can hang for a minute, and must leave workers for everybody else.
const FETCHES: usize = 12;
const FETCHES_FOR_ONE: usize = 4;

/// How long a message waits before it is reported, once. An ordinary restart is shorter.
const TELL_AFTER_MS: u64 = 3 * 60 * 1000;

/// One message, as its file keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Message {
    /// Its idempotency key.
    pub key: String,
    /// Its chat and who sent it: what one person writes in a chat goes to the host in order,
    /// except that words don't wait for a file still being fetched.
    pub line: String,
    pub received_ms: u64,
    /// As Teams posted it, for one whose files are to be fetched.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub activity: String,
    /// Ready for the host, its files fetched: Teams' links to them stop working after a while.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<InboundParams>,
    /// When this process first tried it, by the clock [`WaitingRoom::take`] is given.
    #[serde(skip)]
    pub since_ms: Option<u64>,
    /// The files fetched so far, by their place in the message.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fetched: BTreeMap<usize, AttachmentRef>,
    /// How often trying it hit a bug here.
    #[serde(skip)]
    pub panics: u32,
}

struct Waiting {
    message: Message,
    next_ms: u64,
    wait_ms: u64,
    /// A worker has it.
    taken: bool,
    told: bool,
}

#[derive(Default)]
struct State {
    /// Oldest first.
    messages: Vec<Waiting>,
    workers: usize,
    stopped: bool,
}

/// What a worker does next.
#[derive(Debug, PartialEq)]
enum Next {
    Try(Box<Message>),
    Wait(u64),
    /// What waits can't go before something changes.
    Blocked,
    /// Another worker has each message there is. Only then may a worker end, so there are always
    /// as many as there are messages, up to the most there may be.
    Done,
}

impl State {
    /// The next message to try. Files are fetched side by side. What is ready for the host goes
    /// one at a time in each line, oldest first, so none overtakes another.
    fn next(&mut self, now_ms: u64) -> Next {
        let (mut sends, mut fetches, mut fetches_of) = (0, 0, HashMap::new());
        for w in self.messages.iter().filter(|w| w.taken) {
            match w.message.ready {
                Some(_) => sends += 1,
                None => {
                    fetches += 1;
                    *fetches_of.entry(w.message.line.clone()).or_insert(0) += 1;
                }
            }
        }
        let mut lines = HashSet::new();
        let mut soonest: Option<u64> = None;
        for w in &mut self.messages {
            let ready = w.message.ready.is_some();
            if ready && !lines.insert(w.message.line.clone()) || w.taken {
                continue;
            }
            let of_one = fetches_of.get(&w.message.line).copied().unwrap_or(0);
            let room = match ready {
                true => sends < SENDS,
                false => fetches < FETCHES && of_one < FETCHES_FOR_ONE,
            };
            if !room {
                continue;
            }
            if w.next_ms > now_ms {
                let left = w.next_ms - now_ms;
                soonest = Some(soonest.map_or(left, |s| s.min(left)));
            } else {
                w.taken = true;
                w.message.since_ms.get_or_insert(now_ms);
                return Next::Try(Box::new(w.message.clone()));
            }
        }
        match soonest {
            Some(ms) => Next::Wait(ms),
            None if self.messages.iter().all(|w| w.taken) => Next::Done,
            None => Next::Blocked,
        }
    }

    /// Whether it has waited long enough to say so, the first time it has.
    fn put_back(&mut self, message: &Message, now_ms: u64, limit_ms: u64) -> bool {
        let mut held = self.messages.iter_mut();
        let Some(w) = held.find(|w| w.message.key == message.key) else {
            return false;
        };
        w.message = message.clone();
        w.taken = false;
        w.wait_ms = w.wait_ms.min(limit_ms);
        w.next_ms = now_ms.saturating_add(w.wait_ms);
        w.wait_ms = w.wait_ms.saturating_mul(2);
        let since = w.message.since_ms.unwrap_or(now_ms);
        let tell = !w.told && now_ms.saturating_sub(since) >= TELL_AFTER_MS;
        w.told |= tell;
        tell
    }

    fn add(&mut self, message: Message) {
        self.messages.push(Waiting {
            message,
            next_ms: 0,
            wait_ms: FIRST_WAIT_MS,
            taken: false,
            told: false,
        });
    }
}

pub(crate) struct WaitingRoom {
    dir: PathBuf,
    state: Mutex<State>,
    changed: Condvar,
}

impl WaitingRoom {
    /// Takes up what an earlier process left in `dir`, oldest first, and says which files it
    /// could not read. Those stay where they are.
    pub fn open(dir: PathBuf) -> (Self, Vec<(PathBuf, io::Error)>) {
        let mut left = Vec::new();
        let mut unread = Vec::new();
        match std::fs::read_dir(&dir) {
            Ok(files) => {
                for path in files.flatten().map(|f| f.path()) {
                    if path.extension().is_none_or(|e| e != "json") {
                        // Half of a write a stopped process never finished. What it was to replace, if
                        // anything, is still whole.
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    let message = std::fs::read(&path)
                        .and_then(|b| serde_json::from_slice::<Message>(&b).map_err(Into::into));
                    match message {
                        Ok(message) => left.push(message),
                        Err(e) => unread.push((path, e)),
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => unread.push((dir.clone(), e)),
        }
        left.sort_by_key(|m| m.received_ms);
        let mut state = State::default();
        for message in left {
            state.add(message);
        }
        let room = Self {
            dir,
            state: Mutex::new(state),
            changed: Condvar::new(),
        };
        (room, unread)
    }

    pub fn keys(&self) -> Vec<String> {
        let state = lock(&self.state);
        state
            .messages
            .iter()
            .map(|w| w.message.key.clone())
            .collect()
    }

    /// Whether a message in `line` waits only for the host, so a newer one goes behind it.
    pub fn holds_up(&self, line: &str) -> bool {
        let state = lock(&self.state);
        let mut messages = state.messages.iter().map(|w| &w.message);
        messages.any(|m| m.line == line && m.ready.is_some())
    }

    /// Keeps `message`, on disk once this returns. One already here is left as it is.
    pub fn keep(&self, mut message: Message) -> io::Result<()> {
        let mut state = lock(&self.state);
        if state.messages.iter().any(|w| w.message.key == message.key) {
            return Ok(());
        }
        if state.messages.len() >= MOST {
            return Err(io::Error::other(format!("{MOST} messages already wait")));
        }
        let from_one = state
            .messages
            .iter()
            .filter(|w| w.message.line == message.line);
        if from_one.count() >= MOST_FROM_ONE {
            let why =
                format!("{MOST_FROM_ONE} messages from this person already wait in this chat");
            return Err(io::Error::other(why));
        }
        // The next start sorts by this, so two never share it and a clock set back changes nothing.
        let newest = state.messages.iter().map(|w| w.message.received_ms).max();
        let after = newest.map_or(0, |newest| newest.saturating_add(1));
        message.received_ms = message.received_ms.max(after);
        self.write(&message)?;
        state.add(message);
        self.changed.notify_all();
        Ok(())
    }

    /// Puts back `message`, which the caller took and made ready, to go to the host in its turn.
    pub fn ready(&self, message: &Message) -> io::Result<()> {
        let mut state = lock(&self.state);
        let held = state.messages.iter_mut();
        for w in held.filter(|w| w.message.key == message.key) {
            w.message = message.clone();
            w.taken = false;
            w.next_ms = 0;
            w.wait_ms = FIRST_WAIT_MS;
        }
        self.changed.notify_all();
        self.write(message)
    }

    /// Forgets `key`: the host has it, or never will.
    pub fn done(&self, key: &str) -> io::Result<()> {
        let mut state = lock(&self.state);
        state.messages.retain(|w| w.message.key != key);
        self.changed.notify_all();
        match std::fs::remove_file(self.file(key)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Leaves `key` for the next start, so that it holds up no other message until then.
    pub fn set_aside(&self, key: &str) {
        lock(&self.state).messages.retain(|w| w.message.key != key);
        self.changed.notify_all();
    }

    /// Puts `message`, which the caller took, back to be tried again within `limit_ms`. True the
    /// one time it is to be reported.
    pub fn put_back(&self, message: &Message, now_ms: u64, limit_ms: u64) -> bool {
        let tell = lock(&self.state).put_back(message, now_ms, limit_ms);
        self.changed.notify_all();
        tell
    }

    /// Counts in a new worker, unless enough of them work already.
    pub fn wants_worker(&self, most: usize) -> bool {
        let mut state = lock(&self.state);
        let wanted = !state.stopped && state.workers < most.min(state.messages.len());
        if wanted {
            state.workers += 1;
        }
        wanted
    }

    /// Counts out a worker that could not start.
    pub fn no_worker(&self) {
        lock(&self.state).workers -= 1;
    }

    /// The next message for a worker, once one is due. `None` ends the worker.
    pub fn take(&self, now_ms: impl Fn() -> u64) -> Option<Box<Message>> {
        let mut state = lock(&self.state);
        loop {
            let next = match state.stopped {
                true => Next::Done,
                false => state.next(now_ms()),
            };
            match next {
                Next::Try(message) => return Some(message),
                Next::Done => {
                    state.workers -= 1;
                    return None;
                }
                Next::Blocked => {
                    let waited = self.changed.wait(state);
                    state = waited.unwrap_or_else(PoisonError::into_inner);
                }
                Next::Wait(ms) => {
                    let waited = self.changed.wait_timeout(state, Duration::from_millis(ms));
                    state = waited.unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
    }

    /// Ends the workers. What waits stays on disk for the next start.
    pub fn stop(&self) {
        lock(&self.state).stopped = true;
        self.changed.notify_all();
    }

    fn file(&self, key: &str) -> PathBuf {
        let hash = Sha256::digest(key.as_bytes());
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(format!("{name}.json"))
    }

    fn write(&self, message: &Message) -> io::Result<()> {
        write_atomic(&self.file(&message.key), &serde_json::to_vec(message)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(key: &str, line: &str) -> Message {
        let ready = json!({
            "idempotency_key": key, "transport": "teams", "conversation_id": "chat",
            "sender_external_id": "someone", "sent_at": 0, "content_blocks": [],
        });
        Message {
            key: key.into(),
            line: line.into(),
            received_ms: 0,
            activity: String::new(),
            ready: Some(serde_json::from_value(ready).unwrap()),
            since_ms: None,
            fetched: BTreeMap::new(),
            panics: 0,
        }
    }

    fn tried(state: &mut State, now_ms: u64) -> Option<String> {
        match state.next(now_ms) {
            Next::Try(m) => Some(m.key),
            _ => None,
        }
    }

    #[test]
    fn a_day_without_a_host_gives_up_no_message_and_says_so_once() {
        let mut state = State::default();
        state.add(message("a", "line"));
        let (mut now, mut tries, mut told) = (0, 0, vec![]);
        while now < 24 * 60 * 60 * 1000 {
            match state.next(now) {
                Next::Try(m) => {
                    tries += 1;
                    if state.put_back(&m, now, 5_000) {
                        told.push(now);
                    }
                }
                Next::Wait(ms) => {
                    assert!(ms <= 5_000, "still soon after the host is back");
                    now += ms;
                }
                end => panic!("{end:?} after {tries} tries"),
            }
        }
        assert!(tries > 10_000, "{tries}");
        assert_eq!(told.len(), 1);
        assert!((TELL_AFTER_MS..TELL_AFTER_MS + 5_000).contains(&told[0]));
    }

    #[test]
    fn a_line_keeps_its_order_and_holds_up_no_other() {
        let mut state = State::default();
        for (key, line) in [("a1", "a"), ("a2", "a"), ("b1", "b")] {
            state.add(message(key, line));
        }
        assert_eq!(tried(&mut state, 0).as_deref(), Some("a1"));
        assert_eq!(tried(&mut state, 0).as_deref(), Some("b1"));
        assert_eq!(state.next(0), Next::Blocked, "a2 goes after a1");
        let a1 = state.messages[0].message.clone();
        state.put_back(&a1, 0, 5_000);
        assert_eq!(state.next(0), Next::Wait(FIRST_WAIT_MS));
        assert_eq!(tried(&mut state, FIRST_WAIT_MS).as_deref(), Some("a1"));
        state.messages.retain(|w| w.message.key != "a1");
        assert_eq!(tried(&mut state, FIRST_WAIT_MS).as_deref(), Some("a2"));
    }

    #[test]
    fn files_are_fetched_side_by_side_and_sends_leave_the_host_room() {
        let mut state = State::default();
        for i in 0..SENDS + 2 {
            state.add(message(&format!("ready{i}"), &format!("line{i}")));
        }
        for (line, files) in [("one", FETCHES_FOR_ONE + 2), ("two", 2)] {
            for i in 0..files {
                state.add(Message {
                    ready: None,
                    ..message(&format!("{line}{i}"), line)
                });
            }
        }
        let taken: Vec<_> = std::iter::from_fn(|| tried(&mut state, 0)).collect();
        assert_eq!(taken[..SENDS], ["ready0", "ready1", "ready2", "ready3"]);
        assert_eq!(
            taken[SENDS..],
            ["one0", "one1", "one2", "one3", "two0", "two1"]
        );
        for i in 0..FETCHES {
            state.add(Message {
                ready: None,
                ..message(&format!("more{i}"), &format!("more{i}"))
            });
        }
        let more = std::iter::from_fn(|| tried(&mut state, 0)).count();
        assert_eq!(more, FETCHES - 6);
        assert_eq!(state.next(0), Next::Blocked, "a worker stays for the rest");
        // One that is done makes room for the next.
        state.messages.retain(|w| w.message.key != "one0");
        assert_eq!(tried(&mut state, 0).as_deref(), Some("one4"));
    }

    #[test]
    fn one_person_cannot_take_all_the_room() {
        let dir = tempfile::tempdir().unwrap();
        let (room, _) = WaitingRoom::open(dir.path().join("new"));
        for i in 0..MOST_FROM_ONE {
            lock(&room.state).add(message(&i.to_string(), "line"));
        }
        room.keep(message("one more", "line")).unwrap_err();
        room.keep(message("someone else", "other")).unwrap();
    }

    #[test]
    fn a_restart_keeps_the_order_even_when_the_clock_was_set_back() {
        let dir = tempfile::tempdir().unwrap();
        let (room, _) = WaitingRoom::open(dir.path().join("new"));
        for (key, received_ms) in [("first", 9), ("second", 9), ("third", 2)] {
            room.keep(Message {
                received_ms,
                ..message(key, "line")
            })
            .unwrap();
        }
        let half = dir.path().join("new").join(".half.json.tmp.1");
        std::fs::write(&half, "{").unwrap();
        let (room, unread) = WaitingRoom::open(dir.path().join("new"));
        assert!(unread.is_empty());
        assert_eq!(room.keys(), ["first", "second", "third"]);
        assert!(!half.exists());
    }

    #[test]
    fn a_damaged_file_is_named_and_costs_no_other_message() {
        let dir = tempfile::tempdir().unwrap();
        let (room, unread) = WaitingRoom::open(dir.path().join("new"));
        assert!(unread.is_empty());
        room.keep(message("a", "chat")).unwrap();
        let damaged = dir.path().join("new").join("damaged.json");
        std::fs::write(&damaged, "{").unwrap();
        let (room, unread) = WaitingRoom::open(dir.path().join("new"));
        assert_eq!(room.keys(), ["a"]);
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].0, damaged);
        assert!(damaged.is_file());
    }
}
