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
use std::time::Duration;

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

pub struct SenseLink {
    pub sense_id: String,
    pub capabilities: Capabilities,
    pub limits: Limits,
    nonce: String,
    writer: Mutex<Writer>,
    closer: Arc<dyn Fn() + Send + Sync>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Sender<Result<Value, RpcError>>>>,
    open: AtomicBool,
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
        }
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
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, tx);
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
        drop(w);
        std::thread::sleep(std::time::Duration::from_millis(300)); // DEMO ONLY
        true
    }

    pub(crate) fn complete(&self, id: u64, outcome: Result<Value, RpcError>) {
        if let Some(tx) = lock(&self.pending).remove(&id) {
            let _ = tx.send(outcome);
        }
    }

    pub fn close(&self) {
        if self.open.swap(false, Ordering::SeqCst) {
            (self.closer)();
        }
        lock(&self.pending).clear();
    }
}
