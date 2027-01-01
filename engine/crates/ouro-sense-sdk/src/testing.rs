//! A scripted host for plugin tests: accepts the handshake, then lets a test push host frames
//! (with correct nonce and sequence) and observe what the plugin sends back.

use crate::protocol::{
    Frame, HandshakeParams, HandshakeResult, HostMeta, Limits, RpcError, code, method,
};
use crate::transport::{Connection, Connector, FrameReader, FrameWriter, duplex, lock};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long to wait for something that should happen: the same as `engine/test-support/patience.rs`,
/// which `tests/main.rs` checks. This module is built into the library, and a library can't include
/// a file from outside `crates`: the Docker image, installs and release builds don't have it.
pub const PATIENCE: Duration = Duration::from_secs(60);

pub const NONCE: &str = "test-nonce";

pub struct MockHost {
    to_plugin: Arc<Mutex<Option<FrameWriter>>>,
    seq: AtomicU64,
    frames: Mutex<Receiver<Frame>>,
    /// Frames read past while waiting for a response, handed out first by [`MockHost::recv`].
    held: Mutex<VecDeque<Frame>>,
    pub handshakes: Mutex<Receiver<HandshakeParams>>,
    /// Whether an ack says the host accepts the message, as it does until a test says otherwise.
    pub accepts: Arc<AtomicBool>,
}

pub struct MockConnector {
    host: Arc<MockHostInner>,
}

impl MockConnector {
    /// A second handle onto the same mock host, to hand to a client.
    pub fn share(&self) -> MockConnector {
        MockConnector {
            host: Arc::clone(&self.host),
        }
    }
}

struct MockHostInner {
    expected_token: String,
    limits: Limits,
    to_plugin: Arc<Mutex<Option<FrameWriter>>>,
    frames: Sender<Frame>,
    handshakes: Sender<HandshakeParams>,
    refuse: Mutex<u32>,
    auto_ack: bool,
    accepts: Arc<AtomicBool>,
    /// The messages it has had, across connections, so an ack says when one came before.
    keys: Mutex<HashSet<String>>,
    /// How many connections have shaken hands.
    served: AtomicU64,
}

impl Connector for MockConnector {
    fn connect(&self) -> io::Result<Connection> {
        {
            let mut refuse = lock(&self.host.refuse);
            if *refuse > 0 {
                *refuse -= 1;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "host down",
                ));
            }
        }
        let (plugin_end, host_end) = duplex();
        let inner = Arc::clone(&self.host);
        std::thread::spawn(move || serve(&inner, host_end));
        Ok(plugin_end)
    }
}

fn serve(inner: &MockHostInner, conn: Connection) {
    let Connection { reader, writer, .. } = conn;
    let mut frames = FrameReader::new(reader, 4 * 1024 * 1024);
    let mut writer = FrameWriter::new(writer);
    let Ok(Some(Frame::Request { id, params, .. })) = frames.next_frame() else {
        return;
    };
    let Ok(hello) = serde_json::from_value::<HandshakeParams>(params) else {
        let _ = writer.send(&Frame::err(
            id,
            RpcError::new(code::INVALID_PARAMS, "bad handshake"),
        ));
        return;
    };
    let _ = inner.handshakes.send(hello.clone());
    if hello.token != inner.expected_token {
        let _ = writer.send(&Frame::err(
            id,
            RpcError::new(code::UNAUTHENTICATED, "bad token"),
        ));
        return;
    }
    let result = HandshakeResult {
        agent_id: "mock-agent".into(),
        session_nonce: NONCE.into(),
        limits: inner.limits.clone(),
        paused: false,
        outbound_recovery: true,
    };
    let mine = {
        let mut to_plugin = lock(&inner.to_plugin);
        *to_plugin = Some(writer);
        inner.served.fetch_add(1, Ordering::SeqCst) + 1
    };
    if let Some(w) = lock(&inner.to_plugin).as_mut() {
        let _ = w.send(&Frame::ok(id, &result));
    }
    while let Ok(Some(frame)) = frames.next_frame() {
        if inner.auto_ack
            && let Frame::Request {
                id,
                method: m,
                params,
            } = &frame
            && m == method::INBOUND
            && let Some(w) = lock(&inner.to_plugin).as_mut()
        {
            let key = params["idempotency_key"].as_str().unwrap_or_default();
            let fresh = lock(&inner.keys).insert(key.to_string());
            let ack = serde_json::json!({"accepted": inner.accepts.load(Ordering::SeqCst), "duplicate": !fresh, "seq": 1});
            let _ = w.send(&Frame::ok(*id, &ack));
        }
        let _ = inner.frames.send(frame);
    }
    // A dropped connection can end after the one that replaced it began.
    let mut to_plugin = lock(&inner.to_plugin);
    if inner.served.load(Ordering::SeqCst) == mine {
        *to_plugin = None;
    }
}

impl MockHost {
    /// `auto_ack` answers every `sense.inbound` with an ack ([`MockHost::accepts`]).
    pub fn new(token: &str, limits: Limits, auto_ack: bool) -> (MockHost, MockConnector) {
        let (frames_tx, frames_rx) = mpsc::channel();
        let (hs_tx, hs_rx) = mpsc::channel();
        let to_plugin = Arc::new(Mutex::new(None));
        let accepts = Arc::new(AtomicBool::new(true));
        let inner = Arc::new(MockHostInner {
            expected_token: token.into(),
            limits,
            to_plugin: Arc::clone(&to_plugin),
            frames: frames_tx,
            handshakes: hs_tx,
            refuse: Mutex::new(0),
            auto_ack,
            accepts: Arc::clone(&accepts),
            keys: Mutex::default(),
            served: AtomicU64::new(0),
        });
        let host = MockHost {
            to_plugin,
            seq: AtomicU64::new(1),
            frames: Mutex::new(frames_rx),
            held: Mutex::new(VecDeque::new()),
            handshakes: Mutex::new(hs_rx),
            accepts,
        };
        (host, MockConnector { host: inner })
    }

    pub fn meta(&self) -> HostMeta {
        HostMeta {
            nonce: NONCE.into(),
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
        }
    }

    /// Sends a host frame whose params get the nonce and next sequence merged in.
    pub fn push(&self, method: &str, params: &impl Serialize, request_id: Option<u64>) -> bool {
        let mut value = serde_json::to_value(params).unwrap_or(Value::Null);
        self.stamp(&mut value, &self.meta());
        self.push_raw(method, value, request_id)
    }

    pub fn stamp(&self, value: &mut Value, meta: &HostMeta) {
        if let Value::Object(map) = value {
            map.insert("nonce".into(), Value::from(meta.nonce.clone()));
            map.insert("seq".into(), Value::from(meta.seq));
        }
    }

    pub fn push_raw(&self, method: &str, params: Value, request_id: Option<u64>) -> bool {
        let frame = match request_id {
            Some(id) => Frame::Request {
                id,
                method: method.into(),
                params,
            },
            None => Frame::Notification {
                method: method.into(),
                params,
            },
        };
        match lock(&self.to_plugin).as_mut() {
            Some(w) => w.send(&frame).is_ok(),
            None => false,
        }
    }

    /// Answers the plugin's request `id`, for a host made without `auto_ack`.
    pub fn answer(&self, id: u64, result: &impl Serialize) -> bool {
        match lock(&self.to_plugin).as_mut() {
            Some(w) => w.send(&Frame::ok(id, result)).is_ok(),
            None => false,
        }
    }

    /// Turns the plugin's request `id` down, for a host made without `auto_ack`.
    pub fn refuse(&self, id: u64, error: RpcError) -> bool {
        match lock(&self.to_plugin).as_mut() {
            Some(w) => w.send(&Frame::err(id, error)).is_ok(),
            None => false,
        }
    }

    /// The next frame the plugin sent, oldest first, passing heartbeats by: one can come at any
    /// moment on a busy machine. Waits [`PATIENCE`] for it, as do [`MockHost::next_method`] and
    /// [`MockHost::next_response`]: use these for what should come.
    /// The `recv` functions take a limit, for what should not come and for time that is measured.
    pub fn next(&self) -> Option<Frame> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let frame = self.recv(deadline.saturating_duration_since(Instant::now()))?;
            if frame_method(&frame) != Some(method::HEALTH) {
                return Some(frame);
            }
        }
    }

    /// [`MockHost::recv_method`] with [`PATIENCE`].
    pub fn next_method(&self, name: &str) -> Option<Frame> {
        self.recv_method(name, PATIENCE)
    }

    /// [`MockHost::recv_response`] with [`PATIENCE`].
    pub fn next_response(&self, id: u64) -> Option<Result<Value, RpcError>> {
        self.recv_response(id, PATIENCE)
    }

    /// The next frame the plugin sent, oldest first, including any [`MockHost::recv_response`]
    /// read past.
    pub fn recv(&self, timeout: Duration) -> Option<Frame> {
        if let Some(f) = lock(&self.held).pop_front() {
            return Some(f);
        }
        lock(&self.frames).recv_timeout(timeout).ok()
    }

    /// Waits for the plugin's response to request `id`. Every other frame that arrives first
    /// is kept for later `recv` calls, so a request the plugin sends before answering (such as
    /// the next queued `sense.inbound`) is not lost.
    pub fn recv_response(&self, id: u64, timeout: Duration) -> Option<Result<Value, RpcError>> {
        let deadline = Instant::now() + timeout;
        let mut passed = Vec::new();
        let found = loop {
            // Once time is up, what has already come still counts: a busy machine can stall here.
            let left = deadline.saturating_duration_since(Instant::now());
            let held_next = lock(&self.held).pop_front();
            let next = held_next.or_else(|| lock(&self.frames).recv_timeout(left).ok());
            match next {
                Some(Frame::Response { id: rid, outcome }) if rid == id => break Some(outcome),
                Some(other) => passed.push(other),
                None => break None,
            }
        };
        let mut held = lock(&self.held);
        for f in passed.into_iter().rev() {
            held.push_front(f);
        }
        found
    }

    /// Waits for a frame with this method, discarding others (such as heartbeats).
    pub fn recv_method(&self, name: &str, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.recv(left)? {
                f @ (Frame::Request { .. } | Frame::Notification { .. })
                    if frame_method(&f) == Some(name) =>
                {
                    return Some(f);
                }
                _ => {}
            }
        }
    }

    /// Hangs up on the plugin, as a crashed host would.
    pub fn drop_connection(&self) {
        *lock(&self.to_plugin) = None;
    }

    pub fn is_connected(&self) -> bool {
        lock(&self.to_plugin).is_some()
    }

    pub fn refuse_next(connector: &MockConnector, n: u32) {
        *lock(&connector.host.refuse) = n;
    }
}

pub fn frame_method(f: &Frame) -> Option<&str> {
    match f {
        Frame::Request { method, .. } | Frame::Notification { method, .. } => Some(method),
        Frame::Response { .. } => None,
    }
}
