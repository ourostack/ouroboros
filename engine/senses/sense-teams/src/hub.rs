//! State shared by the webhook (which learns conversations) and the outbound handler (which
//! replies into them). Everything is bounded so a busy tenant cannot grow it forever.

use crate::card::ApprovalChoice;
use crate::connector::ConversationRef;
use ouro_chat_sense::thread::{ReplyMap, ThreadKey};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn emit(
    sink: &dyn ouro_sense_sdk::telemetry::TelemetrySink,
    name: &str,
    level: ouro_sense_sdk::telemetry::Level,
    attrs: &[(&str, serde_json::Value)],
) {
    let mut ev = ouro_sense_sdk::telemetry::TelemetryEvent::new(
        "sense_teams",
        name,
        level,
        ouro_sense_sdk::now_ms(),
    );
    for (k, v) in attrs {
        ev = ev.attr(k, v.clone());
    }
    sink.emit(ev);
}

/// Insertion-ordered map that evicts the oldest entry past its capacity.
pub(crate) struct Bounded<T> {
    capacity: usize,
    order: VecDeque<String>,
    items: HashMap<String, T>,
}

impl<T> Bounded<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            items: HashMap::new(),
        }
    }

    pub fn insert(&mut self, key: &str, value: T) {
        if self.items.insert(key.to_string(), value).is_none() {
            self.order.push_back(key.to_string());
            while self.order.len() > self.capacity {
                if let Some(old) = self.order.pop_front() {
                    self.items.remove(&old);
                }
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&T> {
        self.items.get(key)
    }

    pub fn remove(&mut self, key: &str) -> Option<T> {
        let v = self.items.remove(key);
        if v.is_some() {
            self.order.retain(|k| k != key);
        }
        v
    }

    pub fn contains(&self, key: &str) -> bool {
        self.items.contains_key(key)
    }
}

pub struct Hub {
    conversations: Mutex<Bounded<ConversationRef>>,
    replies: Mutex<ReplyMap>,
    options: Mutex<Bounded<Vec<Option<ApprovalChoice>>>>,
    paused: AtomicBool,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        Self {
            conversations: Mutex::new(Bounded::new(4096)),
            replies: Mutex::new(ReplyMap::new(4096)),
            options: Mutex::new(Bounded::new(1024)),
            paused: AtomicBool::new(false),
        }
    }

    pub fn remember(&self, conv_id: &str, r: ConversationRef) {
        lock(&self.conversations).insert(conv_id, r);
    }

    pub fn conversation(&self, conv_id: &str) -> Option<ConversationRef> {
        lock(&self.conversations).get(conv_id).cloned()
    }

    pub fn observe_reply(&self, conv_id: &str, thread_id: Option<&str>, message_id: &str) {
        lock(&self.replies).observe(key(conv_id, thread_id), message_id);
    }

    /// The activity to reply to: the latest inbound of the thread, else the thread itself.
    pub fn reply_to(&self, conv_id: &str, thread_id: Option<&str>) -> Option<String> {
        lock(&self.replies)
            .target(&key(conv_id, thread_id), true)
            .reply_to
            .or_else(|| thread_id.map(str::to_string))
    }

    pub fn offer_options(&self, conv_id: &str, options: Vec<Option<ApprovalChoice>>) {
        lock(&self.options).insert(conv_id, options);
    }

    /// Consumes the numbered fallback option a user typed, if it names an answerable one.
    pub fn take_option(&self, conv_id: &str, number: usize) -> Option<ApprovalChoice> {
        let mut options = lock(&self.options);
        let choice = options.get(conv_id)?.get(number.checked_sub(1)?)?.clone()?;
        options.remove(conv_id);
        Some(choice)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

fn key(conv_id: &str, thread_id: Option<&str>) -> ThreadKey {
    ThreadKey {
        conversation_id: conv_id.into(),
        thread_id: thread_id.map(str::to_string),
    }
}
