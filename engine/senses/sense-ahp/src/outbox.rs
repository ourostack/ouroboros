//! A connection's bounded output queue. The hub queues frames under its lock and never waits
//! on a socket; the connection thread takes them as the socket accepts data. While frames
//! wait, consecutive `chat/delta` actions for the same part merge into one, so a client that
//! reads slowly gets fewer, larger deltas instead of a growing backlog. A client that still
//! falls [`MAX_QUEUED_BYTES`] or [`MAX_QUEUED_FRAMES`] behind is disconnected: it reconnects
//! and catches up from a fresh snapshot.

use crate::util::lock;
use ahp_types::actions::{ActionEnvelope, StateAction};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Frames one connection may have waiting before it is disconnected as too slow.
pub(crate) const MAX_QUEUED_FRAMES: usize = 4096;
/// Bytes one connection may have waiting before it is disconnected as too slow.
pub(crate) const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

/// A `chat/delta` action waiting to be sent. Kept apart from other frames so the next delta
/// for the same part can be merged into it.
pub(crate) struct Delta {
    pub(crate) channel: String,
    pub(crate) turn_id: String,
    pub(crate) part_id: String,
    pub(crate) content: String,
    /// The `serverSeq` of the newest delta merged in.
    pub(crate) seq: u64,
}

impl Delta {
    fn same_part(&self, other: &Delta) -> bool {
        self.channel == other.channel
            && self.turn_id == other.turn_id
            && self.part_id == other.part_id
    }

    /// The `action` notification for this delta.
    fn line(&self) -> String {
        let action = json!({"type": "chat/delta", "turnId": self.turn_id,
            "partId": self.part_id, "content": self.content});
        let Ok(action) = serde_json::from_value::<StateAction>(action) else {
            return String::new();
        };
        let env = ActionEnvelope {
            channel: self.channel.clone(),
            action,
            server_seq: self.seq,
            origin: None,
            rejection_reason: None,
        };
        json!({"jsonrpc": "2.0", "method": "action", "params": env}).to_string()
    }
}

pub(crate) enum Frame {
    Text(String),
    Delta(Delta),
    Close,
}

impl Frame {
    fn len(&self) -> usize {
        match self {
            Frame::Text(t) => t.len(),
            Frame::Delta(d) => d.content.len() + d.part_id.len() + d.turn_id.len(),
            Frame::Close => 0,
        }
    }

    /// The text to write, or `None` for [`Frame::Close`].
    pub(crate) fn into_text(self) -> Option<String> {
        match self {
            Frame::Text(t) => Some(t),
            Frame::Delta(d) => Some(d.line()),
            Frame::Close => None,
        }
    }
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    bytes: usize,
    /// No more frames are taken: the connection is closing.
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Outbox {
    queue: Mutex<Queue>,
}

impl Outbox {
    pub(crate) fn new() -> Arc<Outbox> {
        Arc::new(Outbox::default())
    }

    /// Queues `frame`, merging a delta into a waiting delta for the same part. False once the
    /// connection is closing; a queue that grows past its bounds is cleared and closed.
    pub(crate) fn push(&self, frame: Frame) -> bool {
        let mut q = lock(&self.queue);
        if q.closed {
            return false;
        }
        let added = frame.len();
        if let Frame::Delta(new) = &frame
            && let Some(Frame::Delta(waiting)) = q.frames.back_mut()
            && waiting.same_part(new)
        {
            waiting.content.push_str(&new.content);
            waiting.seq = new.seq;
            q.bytes += new.content.len();
        } else {
            q.frames.push_back(frame);
            q.bytes += added;
        }
        if q.frames.len() > MAX_QUEUED_FRAMES || q.bytes > MAX_QUEUED_BYTES {
            q.frames.clear();
            q.bytes = 0;
            q.frames.push_back(Frame::Close);
            q.closed = true;
            return false;
        }
        true
    }

    /// Queues a close after the frames already waiting; nothing is taken after it.
    pub(crate) fn close(&self) {
        let mut q = lock(&self.queue);
        if !q.closed {
            q.frames.push_back(Frame::Close);
            q.closed = true;
        }
    }

    /// The next frame to write.
    pub(crate) fn pop(&self) -> Option<Frame> {
        let mut q = lock(&self.queue);
        let frame = q.frames.pop_front()?;
        q.bytes = q.bytes.saturating_sub(frame.len());
        Some(frame)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn delta(part: &str, content: &str, seq: u64) -> Frame {
        Frame::Delta(Delta {
            channel: "ahp-chat:/c".into(),
            turn_id: "t1".into(),
            part_id: part.into(),
            content: content.into(),
            seq,
        })
    }

    fn text(frame: Frame) -> Value {
        serde_json::from_str(&frame.into_text().unwrap()).unwrap()
    }

    #[test]
    fn waiting_deltas_for_one_part_merge_in_order_and_keep_the_newest_seq() {
        let out = Outbox::new();
        assert!(out.push(delta("p0", "Hel", 4)));
        assert!(out.push(delta("p0", "lo", 5)));
        assert!(out.push(delta("p1", "!", 6)));
        assert!(out.push(delta("p0", " again", 7)));
        let first = text(out.pop().unwrap());
        assert_eq!(first["method"], "action");
        assert_eq!(first["params"]["action"]["content"], "Hello");
        assert_eq!(first["params"]["serverSeq"], 5);
        assert_eq!(text(out.pop().unwrap())["params"]["action"]["partId"], "p1");
        assert_eq!(
            text(out.pop().unwrap())["params"]["action"]["content"],
            " again"
        );
        assert!(out.pop().is_none());
    }

    #[test]
    fn a_delta_never_merges_across_another_frame() {
        let out = Outbox::new();
        out.push(delta("p0", "a", 1));
        out.push(Frame::Text("{}".into()));
        out.push(delta("p0", "b", 3));
        assert_eq!(text(out.pop().unwrap())["params"]["action"]["content"], "a");
        assert_eq!(out.pop().unwrap().into_text().unwrap(), "{}");
        assert_eq!(text(out.pop().unwrap())["params"]["action"]["content"], "b");
    }

    #[test]
    fn a_queue_past_its_bound_is_dropped_for_a_close() {
        let out = Outbox::new();
        for i in 0..MAX_QUEUED_FRAMES {
            assert!(out.push(Frame::Text(format!("{i}"))));
        }
        assert!(!out.push(Frame::Text("one too many".into())));
        assert!(matches!(out.pop(), Some(Frame::Close)));
        assert!(out.pop().is_none());
        assert!(!out.push(Frame::Text("after".into())));
    }

    #[test]
    fn close_lets_waiting_frames_go_first() {
        let out = Outbox::new();
        out.push(Frame::Text("last words".into()));
        out.close();
        assert!(!out.push(Frame::Text("too late".into())));
        assert_eq!(out.pop().unwrap().into_text().unwrap(), "last words");
        assert!(matches!(out.pop(), Some(Frame::Close)));
        assert!(out.pop().is_none());
    }
}
