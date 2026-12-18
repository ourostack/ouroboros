//! Maps a conversation and optional thread to the platform message a reply should answer.

use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThreadKey {
    pub conversation_id: String,
    pub thread_id: Option<String>,
}

/// Remembers the latest inbound message of each inline thread, bounded so it cannot grow forever.
/// Top-level messages are not remembered: a reply to one goes out top-level too.
#[derive(Debug)]
pub struct ReplyMap {
    capacity: usize,
    order: VecDeque<ThreadKey>,
    latest: HashMap<ThreadKey, String>,
}

impl ReplyMap {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            latest: HashMap::new(),
        }
    }

    pub fn observe(&mut self, key: ThreadKey, message_id: &str) {
        if key.thread_id.is_some() && self.latest.insert(key.clone(), message_id.into()).is_none() {
            self.order.push_back(key);
            while self.order.len() > self.capacity {
                if let Some(old) = self.order.pop_front() {
                    self.latest.remove(&old);
                }
            }
        }
    }

    /// The message an outbound reply answers: `None` for a top-level conversation, so the reply
    /// stays top-level; inside a thread, its latest inbound message, else the thread root itself.
    pub fn reply_to(&self, key: &ThreadKey) -> Option<String> {
        let thread = key.thread_id.as_ref()?;
        Some(self.latest.get(key).unwrap_or(thread).clone())
    }
}
