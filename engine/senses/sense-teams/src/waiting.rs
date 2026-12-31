//! Messages Teams got its 200 for that the host doesn't have yet, each in a file of its own.
//!
//! Teams sends nothing again once it has a 200, so the file is written before that answer and
//! goes only when the host has the message. A message waits as long as the host is away. If the
//! sense stops between the host's answer and the file going, the next one hands the message over
//! again under the same key, and the host's journal knows it.

use crate::hub::{lock, write_atomic};
use ouro_sense_sdk::InboundParams;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

/// The first wait before a message is tried again; each one after is twice as long, up to the
/// limit its try calls for.
const FIRST_WAIT_MS: u64 = 250;

/// Most messages kept at once, so a flood can't fill the disk. Past it Teams is asked to try
/// again. Set by the agent that wrote this on 2026-12-31, a guess at far more than people send
/// in an outage.
const MOST: usize = 2048;

/// One message, as its file keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Message {
    /// Its idempotency key.
    pub key: String,
    /// Its conversation.
    pub chat: String,
    pub received_ms: u64,
    /// As Teams posted it, while its files are still to be fetched.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub activity: Value,
    /// Ready for the host, its files fetched: Teams' links to them stop working after a while.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<InboundParams>,
}

struct Waiting {
    message: Message,
    next_ms: u64,
    wait_ms: u64,
    tries: u32,
    /// A worker has it.
    taken: bool,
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
    /// Nothing waits that another worker doesn't already have.
    Done,
}

impl State {
    /// The next message to try. A chat's messages go one at a time, oldest first, so none
    /// overtakes another.
    fn next(&mut self, now_ms: u64) -> Next {
        let mut chats = HashSet::new();
        let mut soonest: Option<u64> = None;
        for w in &mut self.messages {
            if !chats.insert(w.message.chat.clone()) || w.taken {
                continue;
            }
            if w.next_ms <= now_ms {
                w.taken = true;
                return Next::Try(Box::new(w.message.clone()));
            }
            let left = w.next_ms - now_ms;
            soonest = Some(soonest.map_or(left, |s| s.min(left)));
        }
        soonest.map_or(Next::Done, Next::Wait)
    }

    fn put_back(&mut self, key: &str, now_ms: u64, limit_ms: u64) -> u32 {
        let Some(w) = self.messages.iter_mut().find(|w| w.message.key == key) else {
            return 0;
        };
        w.taken = false;
        w.wait_ms = w.wait_ms.min(limit_ms);
        w.next_ms = now_ms.saturating_add(w.wait_ms);
        w.wait_ms = w.wait_ms.saturating_mul(2);
        w.tries = w.tries.saturating_add(1);
        w.tries
    }

    fn add(&mut self, message: Message) {
        self.messages.push(Waiting {
            message,
            next_ms: 0,
            wait_ms: FIRST_WAIT_MS,
            tries: 0,
            taken: false,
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
                let paths = files.flatten().map(|f| f.path());
                for path in paths.filter(|p| p.extension().is_some_and(|e| e == "json")) {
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

    /// Whether a message of `chat` waits only for the host, so a newer one goes behind it.
    pub fn holds_up(&self, chat: &str) -> bool {
        let state = lock(&self.state);
        let mut messages = state.messages.iter().map(|w| &w.message);
        messages.any(|m| m.chat == chat && m.ready.is_some())
    }

    /// Keeps `message`, on disk once this returns. One already here is left as it is.
    pub fn keep(&self, message: Message) -> io::Result<()> {
        let mut state = lock(&self.state);
        if state.messages.iter().any(|w| w.message.key == message.key) {
            return Ok(());
        }
        if state.messages.len() >= MOST {
            return Err(io::Error::other(format!("{MOST} messages already wait")));
        }
        self.write(&message)?;
        state.add(message);
        self.changed.notify_all();
        Ok(())
    }

    /// Notes that `message`, which the caller took, is ready for the host.
    pub fn ready(&self, message: &Message) -> io::Result<()> {
        let mut state = lock(&self.state);
        let held = state.messages.iter_mut();
        for w in held.filter(|w| w.message.key == message.key) {
            w.message = message.clone();
        }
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

    /// Puts `key` back to be tried again within `limit_ms`, and says how often it was tried.
    pub fn put_back(&self, key: &str, now_ms: u64, limit_ms: u64) -> u32 {
        let tries = lock(&self.state).put_back(key, now_ms, limit_ms);
        self.changed.notify_all();
        tries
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

    fn message(key: &str, chat: &str) -> Message {
        Message {
            key: key.into(),
            chat: chat.into(),
            received_ms: 0,
            activity: Value::Null,
            ready: None,
        }
    }

    fn tried(state: &mut State, now_ms: u64) -> Option<String> {
        match state.next(now_ms) {
            Next::Try(m) => Some(m.key),
            _ => None,
        }
    }

    #[test]
    fn a_day_without_a_host_gives_up_no_message() {
        let mut state = State::default();
        state.add(message("a", "chat"));
        let (mut now, mut tries) = (0, 0);
        while now < 24 * 60 * 60 * 1000 {
            match state.next(now) {
                Next::Try(m) => tries = state.put_back(&m.key, now, 5_000),
                Next::Wait(ms) => {
                    assert!(ms <= 5_000, "still soon after the host is back");
                    now += ms;
                }
                Next::Done => panic!("given up after {tries} tries"),
            }
        }
        assert!(tries > 10_000, "{tries}");
    }

    #[test]
    fn a_chat_keeps_its_order_and_holds_up_no_other() {
        let mut state = State::default();
        for (key, chat) in [("a1", "a"), ("a2", "a"), ("b1", "b")] {
            state.add(message(key, chat));
        }
        assert_eq!(tried(&mut state, 0).as_deref(), Some("a1"));
        assert_eq!(tried(&mut state, 0).as_deref(), Some("b1"));
        assert_eq!(state.next(0), Next::Done, "a2 goes after a1");
        state.put_back("a1", 0, 5_000);
        assert_eq!(state.next(0), Next::Wait(FIRST_WAIT_MS));
        assert_eq!(tried(&mut state, FIRST_WAIT_MS).as_deref(), Some("a1"));
        state.messages.retain(|w| w.message.key != "a1");
        assert_eq!(tried(&mut state, FIRST_WAIT_MS).as_deref(), Some("a2"));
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
