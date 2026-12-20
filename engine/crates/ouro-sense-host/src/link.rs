//! The host side of one authenticated Sense Protocol connection. Every host-to-plugin frame
//! is stamped here with the connection's nonce and a strictly increasing sequence, under the
//! writer lock, so ordering on the wire is the order of sequence numbers.

use ouro_sense_sdk::transport::FrameWriter;
use ouro_sense_sdk::{Capabilities, Frame, HostMeta, Limits, RpcError};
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

struct Writer {
    out: FrameWriter,
    seq: u64,
}

type OnOkHook = Box<dyn FnOnce(&Value) + Send>;

struct PendingRequest {
    tx: Sender<Result<Value, RpcError>>,
    on_ok: Option<OnOkHook>,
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
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, PendingRequest { tx, on_ok });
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
        match rx.recv_timeout(timeout) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(LinkError::Rejected(e)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(LinkError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(LinkError::Disconnected),
        }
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
