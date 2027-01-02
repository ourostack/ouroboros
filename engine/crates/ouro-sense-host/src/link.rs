//! The host side of one authenticated Sense Protocol connection. Every host-to-plugin frame
//! is stamped here with the connection's nonce and a strictly increasing sequence, under the
//! writer lock, so ordering on the wire is the order of sequence numbers.

use ouro_sense_sdk::transport::FrameWriter;
use ouro_sense_sdk::{
    Capabilities, DeliveryReceipt, Frame, HostMeta, Limits, OutboundParams, PauseParams, RpcError,
    START_WITHIN, code, method,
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
    #[error("sense connection closed before the request was written")]
    BeforeWrite,
    #[error("sense connection is closed")]
    Disconnected,
    #[error("sense did not answer in time")]
    Timeout,
    #[error("sense refused: {0}")]
    Rejected(RpcError),
}

impl LinkError {
    pub(crate) fn delivery_unconfirmed(&self) -> bool {
        match self {
            Self::BeforeWrite => false,
            Self::Rejected(r) => {
                [code::UNCONFIRMED, code::INTERNAL_ERROR].contains(&r.code)
                    || r.data
                        .as_ref()
                        .is_some_and(|d| d["may_have_arrived"] == true || d["partial"] == true)
                    || !([code::TERMINAL, code::UNSUPPORTED].contains(&r.code)
                        || r.data.as_ref().is_some_and(|d| {
                            d["verdict"] == "refused"
                                || d["may_have_arrived"] == false
                                || d["nothing_sent"] == true
                        }))
            }
            _ => true,
        }
    }

    /// Nothing was sent, and the same message may well go out on another try.
    pub(crate) fn may_go_later(&self) -> bool {
        !self.delivery_unconfirmed()
            && match self {
                Self::BeforeWrite => true,
                Self::Rejected(r) => r.is_nothing_sent() || r.is_retryable(),
                _ => false,
            }
    }

    pub(crate) fn imessage_refused(&self) -> bool {
        // `not_sent` on older senses describes just the last post, not the batch.
        matches!(self, Self::Rejected(r) if r.code != code::UNCONFIRMED
            && r.is_nothing_sent() && self.partial().is_none())
    }

    /// Nothing was sent, only because the message it is for couldn't be looked up just then.
    pub(crate) fn target_not_looked_up(&self) -> bool {
        self.imessage_refused()
            && matches!(self, Self::Rejected(r) if r.code == code::RETRYABLE
                && r.data.as_ref().is_some_and(|d| d["target_not_looked_up"] == true))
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

/// The first text (or file) is primary, and every message ID is permanent and listed once.
/// Files can share a message with their text, so only the sense can tell whether one is missing.
fn checked_receipt(value: Value) -> Result<Value, LinkError> {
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
    Ok(value)
}

struct PendingRequest {
    tx: Sender<Reply>,
    on_ok: Option<OnOkHook>,
    /// The chat whose line in the sense it waits in.
    chat: Option<String>,
    until: Instant,
}

/// How far into a send's own wait it may still be started. #5629, 2026-12-31: what is left of the
/// host's 15 s after the 10 s an iMessage may take (`VERDICT_BY`).
const LATEST_START: Duration = Duration::from_secs(5);

/// The chat whose messages `method` keeps its place among. The sense handles those in order.
fn chat_of(method: &str, params: &Value) -> Option<String> {
    let waits = matches!(
        method,
        method::OUTBOUND
            | method::RECOVER_OUTBOUND
            | method::OUTBOUND_RECEIPT
            | method::REACTION
            | method::ANSWERED
    );
    let chat = params["conversation_id"].as_str().filter(|_| waits);
    chat.map(str::to_string)
}

fn left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now())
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
    /// The pause or resume the plugin was last told, starting with its handshake's.
    told_paused: Mutex<bool>,
    /// Told of a resume since [`Self::take_resumed`] last asked.
    resumed: AtomicBool,
    /// Whether another computer has the channel by now, so nothing may go out here.
    refused: Box<dyn Fn() -> bool + Send + Sync>,
}

impl SenseLink {
    pub(crate) fn new(
        sense_id: &str,
        capabilities: Capabilities,
        limits: Limits,
        nonce: String,
        out: FrameWriter,
        closer: Arc<dyn Fn() + Send + Sync>,
        paused: bool,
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
            told_paused: Mutex::new(paused),
            resumed: AtomicBool::new(false),
            refused: Box::new(|| false),
        }
    }

    pub(crate) fn refused_when(self, refused: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            refused: Box::new(refused),
            ..self
        }
    }

    /// Tells the plugin what `now` reads, if it was last told otherwise. `now` is read under the
    /// pause-state lock, so an older reading never follows a newer choice.
    pub(crate) fn catch_up_pause(&self, now: impl FnOnce() -> Option<bool>) {
        let mut told = lock(&self.told_paused);
        if let Some(paused) = now().filter(|paused| *paused != *told) {
            *told = paused;
            self.notify_pause(paused);
        }
    }

    /// Whether the plugin was told of a resume since this was last asked, so what the pause held
    /// can have its turn.
    pub(crate) fn take_resumed(&self) -> bool {
        self.resumed.swap(false, Ordering::SeqCst)
    }

    fn notify_pause(&self, paused: bool) {
        self.resumed.store(!paused, Ordering::SeqCst);
        let meta = Self::blank_meta();
        let _ = self.notify(method::PAUSE, &PauseParams { meta, paused });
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

    /// Stands in for the connection of a sense that is away: what goes through it is left for the
    /// sense's next one.
    pub(crate) fn gone(sense_id: &str) -> Self {
        let out = FrameWriter::new(Box::new(std::io::sink()));
        let (can, limits) = (Capabilities::default(), Limits::default());
        let link = Self::new(
            sense_id,
            can,
            limits,
            String::new(),
            out,
            Arc::new(|| {}),
            false,
        );
        link.close();
        link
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
        build: impl FnOnce(&mut Value) -> Result<Frame, LinkError>,
        params: Value,
    ) -> Result<(), LinkError> {
        // A computer that slept can wake in the middle of an answer.
        if (self.refused)() {
            self.close();
        }
        let mut w = lock(&self.writer);
        if !self.is_open() {
            return Err(LinkError::BeforeWrite);
        }
        let mut params = params;
        if let Value::Object(map) = &mut params {
            map.insert("nonce".into(), Value::from(self.nonce.clone()));
            map.insert("seq".into(), Value::from(w.seq + 1));
        }
        let frame = build(&mut params)?;
        w.seq += 1;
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
            |p| {
                Ok(Frame::Notification {
                    method,
                    params: p.take(),
                })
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
        self.request_inner(method, params, timeout, None, None)
    }

    pub(crate) fn imessage_receipt(
        &self,
        params: &OutboundParams,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        self.request(method::OUTBOUND_RECEIPT, params, timeout)
            .and_then(checked_receipt)
    }

    /// Keep the original response address live while checking the receipt. The
    /// SDK processes a chat's frames in order, so even an older sense can answer late.
    pub(crate) fn send_imessage(
        &self,
        params: &OutboundParams,
        timeout: Duration,
    ) -> Result<Value, LinkError> {
        let (id, rx, until) = self.begin_request(method::OUTBOUND, params, timeout, None, None)?;
        let receipt = |reply: Reply| reply.map_err(LinkError::Rejected).and_then(checked_receipt);
        let mut original = match rx.recv_timeout(left(until)) {
            Ok(reply) => receipt(reply),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(LinkError::Disconnected),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(LinkError::Timeout),
        };
        if original.is_ok() || original.as_ref().is_err_and(|e| e.imessage_refused()) {
            return original;
        }
        let checking = Instant::now();
        let checked = self
            .request_inner(method::OUTBOUND_RECEIPT, params, timeout, None, Some(id))
            .and_then(checked_receipt);
        // Even if another request prevented the lookup, give the original send
        // the rest of that same wait to return its one-shot refusal.
        if matches!(original, Err(LinkError::Timeout))
            && let Ok(late) = rx.recv_timeout(timeout.saturating_sub(checking.elapsed()))
        {
            original = receipt(late);
        }
        lock(&self.pending).remove(&id);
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
            (Err(first), Err(check))
                if first.partial().is_none()
                    && (check.imessage_refused() || check.partial().is_some()) =>
            {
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
        self.request_inner(method, params, timeout, Some(Box::new(on_ok)), None)
    }

    fn request_inner(
        &self,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
        on_ok: Option<OnOkHook>,
        original: Option<u64>,
    ) -> Result<Value, LinkError> {
        let (id, rx, until) = self.begin_request(method, params, timeout, on_ok, original)?;
        match rx.recv_timeout(left(until)) {
            Ok(reply) => reply.map_err(LinkError::Rejected),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(LinkError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(LinkError::Disconnected),
        }
    }

    /// Also returns when to give up on the answer: `timeout` after its turn, which comes no later
    /// than the host gives up on what it already asked for in the same chat.
    fn begin_request(
        &self,
        method: &str,
        params: &impl Serialize,
        timeout: Duration,
        on_ok: Option<OnOkHook>,
        original: Option<u64>,
    ) -> Result<(u64, mpsc::Receiver<Reply>, Instant), LinkError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        let value = serde_json::to_value(params).unwrap_or(Value::Null);
        let chat = chat_of(method, &value);
        let mut until = Instant::now() + timeout;
        self.send_stamped(
            |p| {
                // Admit under the writer lock so another request can't jump the
                // queue and make a one-shot refusal outlive the receipt waiter.
                let mut pending = lock(&self.pending);
                if !self.is_open() {
                    return Err(LinkError::BeforeWrite);
                }
                if method == method::OUTBOUND_RECEIPT
                    && pending
                        .iter()
                        .any(|(id, ahead)| Some(*id) != original && ahead.chat == chat)
                {
                    return Err(LinkError::Rejected(RpcError::new(
                        code::UNCONFIRMED,
                        format!("the {} sense is busy", self.sense_id),
                    )));
                }
                let ahead = pending
                    .values()
                    .filter(|p| chat.is_some() && p.chat == chat);
                let now = Instant::now();
                let turn = ahead.map(|p| p.until).fold(now, Instant::max);
                until = turn + timeout;
                // Only what starts something new: a lookup or a recovery is of use however late.
                if matches!(method, method::OUTBOUND | method::REACTION)
                    && let Value::Object(map) = &mut *p
                {
                    let start_within = turn - now + LATEST_START.min(timeout / 3);
                    let ms = u64::try_from(start_within.as_millis()).unwrap_or(u64::MAX);
                    map.insert(START_WITHIN.into(), Value::from(ms));
                }
                let waiting = PendingRequest {
                    tx,
                    on_ok,
                    chat,
                    until,
                };
                pending.insert(id, waiting);
                Ok(Frame::Request {
                    id,
                    method: method.into(),
                    params: p.take(),
                })
            },
            value,
        )?;
        Ok((id, rx, until))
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
    fn a_timeout_is_uncertain_but_an_explicit_refusal_is_not() {
        assert!(LinkError::Timeout.delivery_unconfirmed());
        assert!(LinkError::Disconnected.delivery_unconfirmed());
        assert!(!LinkError::BeforeWrite.delivery_unconfirmed());
        for (code, data, uncertain) in [
            (code::UNCONFIRMED, None, true),
            (code::INTERNAL_ERROR, None, true),
            (code::RETRYABLE, None, true),
            (
                code::RETRYABLE,
                Some(json!({"may_have_arrived":true})),
                true,
            ),
            (
                code::RETRYABLE,
                Some(json!({"may_have_arrived":false})),
                false,
            ),
            (code::RETRYABLE, Some(json!({"verdict":"refused"})), false),
            (code::TERMINAL, None, false),
            (
                code::TERMINAL,
                Some(json!({"partial":true,"verdict":"refused","nothing_sent":true})),
                true,
            ),
            (code::UNSUPPORTED, None, false),
        ] {
            let mut error = RpcError::new(code, "synthetic outcome");
            error.data = data;
            assert_eq!(LinkError::Rejected(error).delivery_unconfirmed(), uncertain);
        }
    }

    #[test]
    fn only_a_send_that_certainly_left_nothing_may_go_later() {
        assert!(LinkError::BeforeWrite.may_go_later());
        assert!(!LinkError::Timeout.may_go_later());
        assert!(!LinkError::Disconnected.may_go_later());
        for (code, data, later) in [
            (code::RETRYABLE, None, false),
            (code::TERMINAL, None, false),
            (code::TERMINAL, Some(json!({"nothing_sent":true})), true),
            (code::UNCONFIRMED, Some(json!({"nothing_sent":true})), false),
            (
                code::RETRYABLE,
                Some(json!({"may_have_arrived":false})),
                true,
            ),
            (
                code::RETRYABLE,
                Some(json!({"partial":true,"nothing_sent":true})),
                false,
            ),
        ] {
            let mut error = RpcError::new(code, "synthetic outcome");
            error.data = data;
            assert_eq!(LinkError::Rejected(error).may_go_later(), later, "{code}");
        }
    }

    #[test]
    fn a_receipt_check_rechecks_admission_at_dispatch_after_a_concurrent_upload()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Delayed(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl Serialize for Delayed {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.send(()).map_err(serde::ser::Error::custom)?;
                self.1
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(serde::ser::Error::custom)?;
                json!({}).serialize(serializer)
            }
        }
        let link = SenseLink::new(
            "imessage",
            Capabilities::default(),
            Limits::default(),
            "test".into(),
            FrameWriter::new(Box::new(std::io::sink())),
            Arc::new(|| {}),
            false,
        );
        let (started, preparing) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let link = &link;
            let lookup = scope.spawn(move || {
                link.begin_request(
                    method::OUTBOUND_RECEIPT,
                    &Delayed(started, wait),
                    Duration::from_secs(5),
                    None,
                    None,
                )
            });
            preparing.recv_timeout(Duration::from_secs(5))?;
            let (upload, _waiter, _) = link.begin_request(
                method::OUTBOUND,
                &json!({}),
                Duration::from_secs(5),
                None,
                None,
            )?;
            release.send(())?;
            assert!(matches!(lookup.join(), Ok(Err(LinkError::Rejected(_)))));
            link.complete(upload, Ok(json!({})));
            assert!(lock(&link.pending).is_empty());
            assert_eq!(lock(&link.writer).seq, 1);
            Ok(())
        })
    }

    #[test]
    fn a_send_says_how_soon_it_must_start_and_a_recovery_does_not()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Wire(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Wire {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let wire = Arc::new(Mutex::new(Vec::new()));
        let link = SenseLink::new(
            "telegram",
            Capabilities::default(),
            Limits::default(),
            "test".into(),
            FrameWriter::new(Box::new(Wire(Arc::clone(&wire)))),
            Arc::new(|| {}),
            false,
        );
        let asked = |method: &str| {
            lock(&wire).clear();
            let send = json!({"conversation_id": "c1"});
            link.begin_request(method, &send, Duration::from_secs(60), None, None)?;
            Ok::<_, LinkError>(String::from_utf8_lossy(&lock(&wire)).contains(START_WITHIN))
        };
        assert!(asked(method::OUTBOUND)?);
        assert!(!asked(method::RECOVER_OUTBOUND)?);
        Ok(())
    }

    #[test]
    fn a_busy_imessage_connection_preserves_the_original_late_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let link = SenseLink::new(
            "imessage",
            Capabilities::default(),
            Limits::default(),
            "test".into(),
            FrameWriter::new(Box::new(std::io::sink())),
            Arc::new(|| {}),
            false,
        );
        let send: OutboundParams = serde_json::from_value(json!({
            "nonce":"test","seq":1,"idempotency_key":"text","transport":"imessage",
            "conversation_id":"test","kind":"message","text":"Where?"
        }))?;
        let wait = Duration::from_millis(500);
        let (upload, _waiter, first) =
            link.begin_request(method::OUTBOUND, &send, wait, None, None)?;
        // What waits behind it has that much longer. Another chat has nothing ahead of it.
        let (behind, _, second) = link.begin_request(method::OUTBOUND, &send, wait, None, None)?;
        assert_eq!(second, first + wait);
        link.complete(behind, Ok(json!({})));
        let mut elsewhere = send.clone();
        elsewhere.conversation_id = "another chat".into();
        let looked = link.imessage_receipt(&elsewhere, Duration::ZERO);
        assert!(matches!(looked, Err(LinkError::Timeout)));
        assert!(matches!(
            link.imessage_receipt(&send, wait),
            Err(LinkError::Rejected(_))
        ));
        let text = link.next_id.load(Ordering::SeqCst);
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| link.send_imessage(&send, wait));
            // Wait until the original wait elapsed and the fallback was admitted or deferred.
            let end = Instant::now() + wait * 4;
            while link.next_id.load(Ordering::SeqCst) < text + 2 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(link.next_id.load(Ordering::SeqCst), text + 2);
            let mut refused = RpcError::new(code::RETRYABLE, "nothing went");
            refused.data = Some(json!({"nothing_sent": true}));
            link.complete(text, Err(refused));
            assert!(matches!(sending.join(), Ok(Err(e)) if e.imessage_refused()));
        });
        link.complete(upload, Ok(json!({})));
        assert!(lock(&link.pending).is_empty());
        Ok(())
    }

    #[test]
    fn an_imessage_receipt_needs_distinct_permanent_ids() {
        let check = |others: Value| {
            checked_receipt(json!({
                "external_message_id":"caption", "delivered_at":1, "other_message_ids":others
            }))
        };
        for ids in [json!(["caption"]), json!(["ouro:temp"]), json!([" "])] {
            assert!(
                matches!(check(ids), Err(LinkError::Rejected(e)) if e.code == code::UNCONFIRMED)
            );
        }
        assert!(check(json!(["file"])).is_ok());
        assert!(check(json!([])).is_ok());
    }
}
