//! Maps a conversation and optional thread to the reply target a platform needs.

use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThreadKey {
    pub conversation_id: String,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyTarget {
    pub conversation_id: String,
    pub thread_id: Option<String>,
    /// Platform message to reply to, when the platform threads by reply.
    pub reply_to: Option<String>,
}

/// Remembers the latest inbound message of each thread, bounded so it cannot grow forever.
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
        if self.latest.insert(key.clone(), message_id.into()).is_none() {
            self.order.push_back(key);
            while self.order.len() > self.capacity {
                if let Some(old) = self.order.pop_front() {
                    self.latest.remove(&old);
                }
            }
        }
    }

    /// Reply target for an outbound message; platforms without threading reply in-line.
    pub fn target(&self, key: &ThreadKey, threading: bool) -> ReplyTarget {
        ReplyTarget {
            conversation_id: key.conversation_id.clone(),
            thread_id: if threading {
                key.thread_id.clone()
            } else {
                None
            },
            reply_to: if threading {
                self.latest.get(key).cloned()
            } else {
                None
            },
        }
    }
}
