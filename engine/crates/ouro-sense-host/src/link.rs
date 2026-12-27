//! The host side of one authenticated Sense Protocol connection. Every host-to-plugin frame
//! is stamped here with the connection's nonce and a strictly increasing sequence, under the
//! writer lock, so ordering on the wire is the order of sequence numbers.

use ouro_sense_sdk::transport::FrameWriter;
use ouro_sense_sdk::{
    Capabilities, DeliveryReceipt, Frame, HostMeta, Limits, OutboundParams, RpcError, code, method,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum LinkError {
    #[error("sense connection is closed")]
    Disconnected,
    #[error("sense did not answer in time")]
    Timeout,
    #[error("sense refused: {0}")]
    Rejected(RpcError),
}

impl LinkError {
    pub(crate) fn imessage_refused(&self) -> bool {
        // `not_sent` on older senses describes just the last post, not the batch.
        matches!(self, Self::Rejected(r) if r.data.as_ref().is_some_and(|d| d["nothing_sent"] == true))
    }

    pub(crate) fn partial(&self) -> Option<&str> {
        match self {
            Self::Rejected(r) if r.data.as_ref().is_some_and(|d| d["partial"] == true) => {
                Some(&r.message)
            }
            _ => None,
        }
    }
}

struct Writer {
    out: FrameWriter,
    seq: u64,
}

type OnOkHook = Box<dyn FnOnce(&Value) + Send>;
type Reply = Result<Value, RpcError>;

/// The first text (or file) is primary. There can be more text bubbles,
/// but never fewer permanent message IDs than files plus a caption.
fn checked_receipt(params: &OutboundParams, value: Value) -> Result<Value, LinkError> {
    let invalid = || {
        LinkError::Rejected(RpcError::new(
            code::UNCONFIRMED,
            "incomplete iMessage receipt",
        ))
    };
    let receipt: DeliveryReceipt = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let mut ids = std::collections::HashSet::new();
    for id in std::iter::once(&receipt.external_message_id).chain(&receipt.other_message_ids) {
        if id.trim().is_empty() || id.trim() != id || id.starts_with("ouro:") || !ids.insert(id) {
            return Err(invalid());
        }
    }
    if ids.len() < params.attachments.len() + usize::from(!params.text.trim().is_empty()) {
        return Err(invalid());
    }
    Ok(value)
}

struct PendingRequest {
    tx: Sender<Reply>,
    on_ok: Option<OnOkHook>,
    checking_receipt: bool,
}

pub struct SenseLink {
    pub sense_id: String,
    pub capabilities: Capabilities,
    pub limits: Limits,
    nonce: String,
    writer: Mutex<Writer>,
    closer: Arc<dyn Fn() + Send + Sync>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PendingRequest>>,
    open: AtomicBool,
    born: Instant,
    /// When the plugin last sent a frame, in ms since `born`.
    heard_ms: AtomicU64,
}

impl SenseLink {
    pub(crate) fn new(
        sense_id: &str,
        capabilities: Capabilities,
        limits: Limits,
        nonce: String,
        out: FrameWriter,
        closer: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            sense_id: sense_id.into(),
            capabilities,
            limits,
            nonce,
            writer: Mutex::new(Writer { out, seq: 0 }),
            closer,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            open: AtomicBool::new(true),
            born: Instant::now(),
            heard_ms: AtomicU64::new(0),
        }
    }

    /// Notes that the plugin just sent a frame.
    pub(crate) fn heard(&self) {
        let ms = u64::try_from(self.born.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.heard_ms.store(ms, Ordering::SeqCst);
    }

    /// How long since the plugin last sent a frame (or connected).
    pub(crate) fn silent_for(&self) -> Duration {
        self.born
            .elapsed()
            .saturating_sub(Duration::from_millis(self.heard_ms.load(Ordering::SeqCst)))
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// An unstamped placeholder for typed params; the real nonce and sequence are written on
    /// the wire by [`SenseLink::request`] and [`SenseLink::notify`].
    pub fn blank_meta() -> HostMeta {
        HostMeta {
            nonce: String::new(),
            seq: 0,
        }
    }

    fn send_stamped(
        &self,
        build: impl FnOnce(&mut Value) -> Frame,
        params: Value,
    ) -> Result<(), LinkError> {
        if !self.is_open() {
            return Err(LinkError::Disconnected);
        }
        let mut params = params;
        let mut w = lock(&self.writer);
        w.seq += 1;
        if let Value::Object(map) = &mut params {
            map.insert("nonce".into(), Value::from(self.nonce.clone()));
            map.insert("seq".into(), Value::from(w.seq));
        }
        let frame = build(&mut params);
        if w.out.send(&frame).is_err() {
            drop(w);
            self.close();
            return Err(LinkError::Disconnected);
        }
        Ok(())
    }

    pub fn notify(&self, method: &str, params: &impl Serialize) -> Result<(), LinkError> {
        let value = serde_json::to_value(params).unwrap_or(Value::Null);
        let method = method.to_string();
        self.send_stamped(
            |p| Frame::Notification {
                method,
                params: p.take(),
            },
            value,
        )
    }

    pub fn request(
        &self,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        self.request_inner(method, params, timeout, None)
    }

    pub(crate) fn imessage_receipt(
        &self,
        params: &OutboundParams,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        self.request(method::OUTBOUND_RECEIPT, params, timeout)
            .and_then(|v| checked_receipt(params, v))
    }

    /// Keep the original response address live while checking the receipt. The
    /// SDK processes frames in order, so even an older sense can answer late.
    pub(crate) fn send_imessage(
        &self,
        params: &OutboundParams,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        let (id, rx) = self.begin_request(method::OUTBOUND, params, None)?;
        let receipt = |reply: Reply| {
            reply
                .map_err(LinkError::Rejected)
                .and_then(|v| checked_receipt(params, v))
        };
        let mut original = match rx.recv_timeout(timeout) {
            Ok(reply) => receipt(reply),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(LinkError::Disconnected),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(LinkError::Timeout),
        };
        if original.is_ok() || original.as_ref().is_err_and(|e| e.imessage_refused()) {
            return original;
        }
        let checked = self.imessage_receipt(params, timeout);
        lock(&self.pending).remove(&id);
        if let Ok(late) = rx.try_recv() {
            original = receipt(late);
        }
        let conflict = match (&original, &checked) {
            (Ok(a), Ok(b)) => a != b,
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => e.imessage_refused(),
            _ => false,
        };
        if conflict {
            return Err(LinkError::Rejected(RpcError::new(
                code::UNCONFIRMED,
                "conflicting iMessage receipts",
            )));
        }
        match (original, checked) {
            (Ok(v), _) | (_, Ok(v)) => Ok(v),
            (Err(_), Err(check)) if check.imessage_refused() => Err(check),
            (Err(first), Err(check)) if first.partial().is_none() && check.partial().is_some() => {
                Err(check)
            }
            (Err(first), _) => Err(first),
        }
    }

    /// Sends a request like [`Self::request`], running `on_ok` synchronously on the connection
    /// reader thread when a successful response arrives, BEFORE any subsequent inbound frame on
    /// this connection is processed.
    pub(crate) fn request_with_on_ok(
        &self,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
        on_ok: impl FnOnce(&Value) + Send + 'static,
    ) -> Result<Value, LinkError> {
        self.request_inner(method, params, timeout, Some(Box::new(on_ok)))
    }

    fn request_inner(
        &self,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
        on_ok: Option<OnOkHook>,
    ) -> Result<Value, LinkError> {
        let (id, rx) = self.begin_request(method, params, on_ok)?;
        match rx.recv_timeout(timeout) {
            Ok(reply) => reply.map_err(LinkError::Rejected),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(LinkError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(LinkError::Disconnected),
        }
    }

    fn begin_request(
        &self,
        method: &str,
        params: &impl Serialize,
        on_ok: Option<OnOkHook>,
    ) -> Result<(u64, mpsc::Receiver<Reply>), LinkError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = lock(&self.pending);
            // The sense processes requests serially. A second lookup could spend
            // its deadline in the queue and discard a refusal reported only once.
            let checking_receipt = method == method::OUTBOUND_RECEIPT;
            if checking_receipt && pending.values().any(|p| p.checking_receipt) {
                return Err(LinkError::Rejected(RpcError::new(
                    code::UNCONFIRMED,
                    "another iMessage receipt check is in progress",
                )));
            }
            pending.insert(
                id,
                PendingRequest {
                    tx,
                    on_ok,
                    checking_receipt,
                },
            );
        }
        let value = serde_json::to_value(params).unwrap_or(Value::Null);
        let method = method.to_string();
        if let Err(e) = self.send_stamped(
            |p| Frame::Request {
                id,
                method,
                params: p.take(),
            },
            value,
        ) {
            lock(&self.pending).remove(&id);
            return Err(e);
        }
        Ok((id, rx))
    }

    /// Replies to a plugin request (responses carry no host metadata).
    pub(crate) fn respond(&self, frame: &Frame) {
        let mut w = lock(&self.writer);
        if w.out.send(frame).is_err() {
            drop(w);
            self.close();
        }
    }

    /// Answers the handshake and makes the link findable as one step. `register` runs under the
    /// writer lock before the answer is written, so a host-to-plugin frame can neither be sent on
    /// a link a caller cannot yet find, nor overtake the handshake answer. False when the answer
    /// could not be written (the link is then closed).
    pub(crate) fn accept(&self, answer: &Frame, register: impl FnOnce()) -> bool {
        let mut w = lock(&self.writer);
        register();
        if w.out.send(answer).is_err() {
            drop(w);
            self.close();
            return false;
        }
        true
    }

    pub(crate) fn complete(&self, id: u64, outcome: Result<Value, RpcError>) {
        let pending = lock(&self.pending).remove(&id);
        if let Some(mut pending) = pending {
            if let Ok(ref value) = outcome
                && let Some(on_ok) = pending.on_ok.take()
            {
                on_ok(value);
            }
            let _ = pending.tx.send(outcome);
        }
    }

    pub fn close(&self) {
        if self.open.swap(false, Ordering::SeqCst) {
            (self.closer)();
        }
        lock(&self.pending).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_imessage_caption_and_file_need_two_distinct_permanent_ids() -> serde_json::Result<()> {
        let send = serde_json::from_value(json!({
            "nonce":"test", "seq":1, "idempotency_key":"send", "transport":"imessage",
            "conversation_id":"test", "kind":"message", "text":"Map attached.",
            "attachments":[{"handle":"map","mime":"text/plain","bytes":1}]
        }))?;
        let check = |others: Value| {
            checked_receipt(
                &send,
                json!({
                    "external_message_id":"caption", "delivered_at":1, "other_message_ids":others
                }),
            )
        };
        for ids in [
            json!([]),
            json!(["caption"]),
            json!(["ouro:temp"]),
            json!([" "]),
        ] {
            assert!(
                matches!(check(ids), Err(LinkError::Rejected(e)) if e.code == code::UNCONFIRMED)
            );
        }
        assert!(check(json!(["file"])).is_ok());
        Ok(())
    }
}
