//! Authenticated Sense Protocol client: handshake, auto-reconnect with capped exponential
//! backoff, heartbeats, inbound backpressure credits, health status and structured telemetry.

use crate::gate::{ActionGate, Admission, ReplayGuard};
use crate::protocol::{
    A2aInboundStatusParams, A2aMessageStatus, ActionAuthorize, ActionCancel, ActionRequest,
    ActionResult, BargeIn, Capabilities, DeliveryReceipt, Frame, HandshakeParams, HandshakeResult,
    HealthReport, HealthStatus, HeartbeatAnswer, HostMeta, InboundAck, InboundParams,
    OutboundParams, PROTOCOL_VERSION, PauseParams, ReactionParams, RpcError, START_WITHIN,
    TakeOverParams, TypingParams, code, method,
};
use crate::transport::{Connection, Connector, FrameReader, FrameWriter, ReadError, lock};
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct ReconnectPolicy {
    pub base: Duration,
    pub max: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(250),
            // 1 s: ourostack/ouroboros#5962, 2026-12-31, asked for on #5945 so that people hardly
            // notice a restart. One try at a local socket costs next to nothing, and the same
            // failure is said only once; guess. It was 30 s.
            max: Duration::from_secs(1),
        }
    }
}

impl ReconnectPolicy {
    pub fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
        self.base.saturating_mul(factor).min(self.max)
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub sense_id: String,
    pub token: String,
    pub capabilities: Capabilities,
    pub max_inflight: u32,
    pub reconnect: ReconnectPolicy,
    pub request_timeout: Duration,
    /// Overrides the host's advertised heartbeat interval (tests).
    pub heartbeat_override: Option<Duration>,
    /// An older host can replay an in-flight send as an ordinary outbound request.
    pub require_outbound_recovery: bool,
    /// Each chat's messages are handled in order, beside other chats', so one chat's upload
    /// holds up no other. The handler is then called for several chats at once.
    pub chats_beside: bool,
}

impl ClientConfig {
    pub fn new(sense_id: &str, token: &str, capabilities: Capabilities) -> Self {
        Self {
            sense_id: sense_id.into(),
            token: token.into(),
            capabilities,
            max_inflight: 8,
            reconnect: ReconnectPolicy::default(),
            request_timeout: Duration::from_secs(30),
            heartbeat_override: None,
            require_outbound_recovery: false,
            chats_beside: false,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ClientError {
    #[error("not connected to the host")]
    NotConnected,
    #[error("host is saturated: no inbound credit free")]
    Backpressure,
    #[error("connection dropped before the host answered")]
    Disconnected,
    #[error("host did not answer in time")]
    Timeout,
    #[error("host rejected the request: {0}")]
    Rejected(RpcError),
    #[error("host sent an unexpected response: {0}")]
    BadResponse(String),
}

/// The plugin's side of every host-to-plugin frame. Handlers run in order on one thread
/// (outbound streaming edits must not reorder), so a slow one holds up those after it, and a
/// reconnect. With [`ClientConfig::chats_beside`] each chat has a line of its own instead, which
/// outlives the connection, so a send asked about again waits for the first try to end. Reading
/// goes on meanwhile, so answers and the connection's end still arrive.
pub trait SenseHandler: Send + Sync + 'static {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError>;

    fn recover_outbound(&self, _params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "cannot recover a send"))
    }

    /// Look up an existing send, without sending anything (including an unstarted tail).
    fn outbound_receipt(&self, _params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "cannot check a send"))
    }

    fn a2a_sent_status(
        &self,
        _params: OutboundParams,
    ) -> Result<Option<A2aMessageStatus>, RpcError> {
        Err(RpcError::new(
            code::UNSUPPORTED,
            "cannot check an A2A message",
        ))
    }

    fn typing(&self, _params: TypingParams) {}

    /// Learns a chat, and a message in it, from the plugin that had them on another machine.
    fn take_over(&self, _params: TakeOverParams) -> Result<(), RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "cannot take over a chat"))
    }

    fn reaction(&self, _params: ReactionParams) -> Result<DeliveryReceipt, RpcError> {
        Err(RpcError::new(
            code::UNSUPPORTED,
            "reactions are not supported",
        ))
    }

    fn pause(&self, _paused: bool) {}

    /// Runs on its own thread; consequential actions only arrive after authorization.
    fn execute_action(&self, request: &ActionRequest) -> ActionResult {
        ActionResult::error(
            &request.request_id,
            RpcError::new(code::UNSUPPORTED, "action is not implemented"),
        )
    }

    fn cancel_action(&self, _request_id: &str) {}

    /// [`HealthReport::cannot`], asked at each heartbeat.
    fn cannot(&self) -> Vec<String> {
        Vec::new()
    }

    /// [`HealthReport::addresses`], asked at each heartbeat.
    fn addresses(&self) -> Vec<String> {
        Vec::new()
    }

    /// [`HealthReport::live`], asked at each heartbeat.
    fn live(&self) -> usize {
        0
    }

    /// A live round trip to the plugin's service that messages no person (`doctor --probe`),
    /// answering in plain words what it proved. Senses without one keep this default.
    fn probe(&self) -> Result<String, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, crate::protocol::NO_PROBE))
    }

    /// Puts right the plugin's own wiring to its service (`doctor --fix`) and says what it
    /// changed, or `None` when nothing needed it. The daemon's doctor runs it every pass and wakes
    /// the agent with what it says. Senses without one keep this default.
    fn repair(&self) -> Result<Option<String>, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "nothing to repair"))
    }

    /// Whether the chat shows a message from the agent after `after_ms`, whichever machine sent
    /// it. Senses whose service can't tell keep this default.
    fn answered(&self, _conversation_id: &str, _after_ms: u64) -> Result<bool, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "can't read the chat back"))
    }

    /// The words of each message [`Self::answered`] would count, oldest first. Senses that can say
    /// only whether there is one keep this default.
    fn said_after(&self, _conversation_id: &str, _after_ms: u64) -> Result<Vec<String>, RpcError> {
        Err(RpcError::new(code::UNSUPPORTED, "can't read the chat back"))
    }

    fn shutdown(&self, _reason: &str) {}
}

type Waiting = HashMap<u64, Sender<Result<Value, RpcError>>>;

struct Conn {
    writer: Mutex<FrameWriter>,
    /// The requests waiting for an answer. `None` once the connection has ended, when no answer
    /// can come: a request then fails at once instead of waiting out its timeout.
    pending: Mutex<Option<Waiting>>,
    next_id: AtomicU64,
    closer: Arc<dyn Fn() + Send + Sync>,
    /// When the host last sent a frame, once it has answered a heartbeat. `None` until then: a
    /// daemon built before it answered them is never taken for a frozen one.
    heard: Mutex<Option<Instant>>,
}

impl Conn {
    fn send(&self, frame: &Frame) -> bool {
        lock(&self.writer).send(frame).is_ok()
    }

    /// Adds a request to those waiting, unless the connection has ended.
    fn wait_for(&self, id: u64, tx: Sender<Result<Value, RpcError>>) -> bool {
        let mut pending = lock(&self.pending);
        pending.as_mut().map(|p| p.insert(id, tx)).is_some()
    }

    fn take_waiting(&self, id: u64) -> Option<Sender<Result<Value, RpcError>>> {
        lock(&self.pending).as_mut()?.remove(&id)
    }

    fn ended(&self) -> bool {
        lock(&self.pending).is_none()
    }

    /// Fails every request still waiting, and any made from now on.
    fn end_pending(&self) {
        for (_, tx) in lock(&self.pending).take().into_iter().flatten() {
            let _ = tx.send(Err(RpcError::new(code::INTERNAL_ERROR, "disconnected")));
        }
    }
}

struct Shared {
    config: ClientConfig,
    handler: Arc<dyn SenseHandler>,
    telemetry: Arc<dyn TelemetrySink>,
    stop: AtomicBool,
    /// See [`SenseClient::hurry`].
    hurried: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
    counters: Mutex<BTreeMap<String, u64>>,
    lines: Lines,
}

type Job = Box<dyn FnOnce() + Send>;

/// The jobs waiting in each chat that has one running. A chat's thread ends with its last job.
#[derive(Default)]
struct Lines {
    waiting: Mutex<HashMap<String, VecDeque<Job>>>,
    /// Told when a chat's last job has ended.
    emptied: Condvar,
}

thread_local! {
    static IN_A_LINE: Cell<bool> = const { Cell::new(false) };
}

impl Lines {
    /// Runs `job` once every job already in `chat`'s line has ended.
    fn join(shared: &Arc<Shared>, chat: &str, job: Job) {
        let mut waiting = lock(&shared.lines.waiting);
        if let Some(line) = waiting.get_mut(chat) {
            line.push_back(job);
            return;
        }
        waiting.insert(chat.into(), VecDeque::from([job]));
        drop(waiting);
        let (shared, chat) = (Arc::clone(shared), chat.to_string());
        std::thread::spawn(move || {
            IN_A_LINE.set(true);
            loop {
                let mut waiting = lock(&shared.lines.waiting);
                let Some(job) = waiting.get_mut(&chat).and_then(VecDeque::pop_front) else {
                    waiting.remove(&chat);
                    shared.lines.emptied.notify_all();
                    return;
                };
                drop(waiting);
                job();
            }
        });
    }

    /// Waits for every line to end, for at most `limit`. Never waits for the line it is called from.
    fn wait_until_empty(&self, limit: Duration) {
        if IN_A_LINE.get() {
            return;
        }
        let waiting = lock(&self.waiting);
        drop(
            self.emptied
                .wait_timeout_while(waiting, limit, |w| !w.is_empty()),
        );
    }
}

/// How long stopping waits for sends still going. #5629, 2026-12-31: as long as the host waits
/// for one short message; a guess for long texts and uploads, where a restart can't confirm the
/// part that was on its way.
const STOP_WAITS: Duration = Duration::from_secs(15);

struct State {
    conn: Option<Arc<Conn>>,
    active_closer: Option<Arc<dyn Fn() + Send + Sync>>,
    health: HealthStatus,
    detail: Option<String>,
    /// The health the plugin last set itself, which a reconnect keeps rather than resetting
    /// to `ready`.
    reported: Option<(HealthStatus, Option<String>)>,
    credits: u32,
    inflight: u32,
    /// Refusals in the current uninterrupted spell without a credit, not the lifetime counter.
    busy: Option<(u64, u64)>,
    paused: bool,
    model_login_rejected: bool,
    handshake: Option<HandshakeResult>,
    /// Somebody is waiting for the host, so the next back-off is cut short.
    connect_now: bool,
}

impl Shared {
    fn emit(&self, name: &str, level: Level, attrs: &[(&str, Value)]) {
        let mut ev = TelemetryEvent::new("sense_sdk", name, level, now_ms())
            .attr("sense_id", self.config.sense_id.as_str());
        for (k, v) in attrs {
            ev = ev.attr(k, v.clone());
        }
        self.telemetry.emit(ev);
    }

    fn bump(&self, name: &str) {
        *lock(&self.counters).entry(name.into()).or_insert(0) += 1;
    }

    fn set_health(&self, status: HealthStatus, detail: Option<String>) {
        let mut st = lock(&self.state);
        st.health = status;
        st.detail = detail;
        self.changed.notify_all();
    }

    /// Waits out a back-off, and says whether somebody cut it short.
    fn back_off(&self, d: Duration) -> bool {
        let from = Instant::now();
        let mut st = lock(&self.state);
        while !self.stop.load(Ordering::SeqCst) {
            let now = Instant::now();
            if std::mem::take(&mut st.connect_now) {
                return true;
            }
            let wait = match self.hurried.load(Ordering::SeqCst) {
                true => d.min(self.config.reconnect.base),
                false => d,
            };
            let deadline = from + wait;
            if now >= deadline {
                return false;
            }
            st = match self.changed.wait_timeout(st, deadline - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        false
    }
}

pub struct SenseClient {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl SenseClient {
    pub fn start(
        config: ClientConfig,
        connector: Arc<dyn Connector>,
        handler: Arc<dyn SenseHandler>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> SenseClient {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                conn: None,
                active_closer: None,
                health: HealthStatus::NeedsConfig,
                detail: Some("connecting".into()),
                reported: None,
                credits: 0,
                inflight: 0,
                busy: None,
                paused: false,
                model_login_rejected: false,
                handshake: None,
                connect_now: false,
            }),
            changed: Condvar::new(),
            counters: Mutex::new(BTreeMap::new()),
            lines: Lines::default(),
            stop: AtomicBool::new(false),
            hurried: AtomicBool::new(false),
            config,
            handler,
            telemetry,
        });
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::spawn(move || supervise(&worker_shared, connector.as_ref()));
        SenseClient {
            shared,
            worker: Mutex::new(Some(worker)),
        }
    }

    /// Tries the host again now if it is out of reach, rather than when the back-off ends. For
    /// when somebody is waiting: after a long outage the back-off is half a minute.
    pub fn connect_now(&self) {
        let mut st = lock(&self.shared.state);
        if st.conn.is_none() {
            st.connect_now = true;
            self.shared.changed.notify_all();
        }
    }

    pub fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut st = lock(&self.shared.state);
        while st.conn.is_none() && !self.shared.stop.load(Ordering::SeqCst) {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = match self.shared.changed.wait_timeout(st, deadline - now) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        st.conn.is_some()
    }

    pub fn health(&self) -> (HealthStatus, Option<String>) {
        let st = lock(&self.shared.state);
        (st.health, st.detail.clone())
    }

    pub fn is_paused(&self) -> bool {
        lock(&self.shared.state).paused
    }

    /// Whether the host's last heartbeat answer said that the agent's model provider refuses its
    /// sign-in: messages sent in are taken and go unanswered.
    pub fn model_login_rejected(&self) -> bool {
        lock(&self.shared.state).model_login_rejected
    }

    pub fn handshake(&self) -> Option<HandshakeResult> {
        lock(&self.shared.state).handshake.clone()
    }

    pub fn counters(&self) -> BTreeMap<String, u64> {
        lock(&self.shared.counters).clone()
    }

    /// Reports health; the next heartbeat carries it to the host, and it stands across
    /// reconnects until the plugin sets another.
    pub fn set_health(&self, status: HealthStatus, detail: Option<&str>) {
        let detail = detail.map(str::to_string);
        lock(&self.shared.state).reported = Some((status, detail.clone()));
        self.shared.set_health(status, detail);
    }

    /// Sends one inbound event and returns the host's acknowledgement. Fails fast with
    /// `Backpressure` when the host's credit window is full; the caller may retry later with
    /// the same idempotency key.
    pub fn send_inbound(&self, params: &InboundParams) -> Result<InboundAck, ClientError> {
        let conn = {
            let mut st = lock(&self.shared.state);
            let conn = st.conn.clone().ok_or(ClientError::NotConnected)?;
            if st.credits == 0 {
                let (_, refused) = st.busy.get_or_insert_with(|| (now_ms(), 0));
                *refused = refused.saturating_add(1);
                self.shared.bump("backpressure");
                self.shared.emit(
                    "backpressure",
                    Level::Warn,
                    &[("inflight", Value::from(st.inflight))],
                );
                return Err(ClientError::Backpressure);
            }
            st.credits -= 1;
            st.inflight += 1;
            if st.credits == 0 {
                st.busy = Some((now_ms(), 0));
            }
            conn
        };
        let outcome = request(
            &conn,
            method::INBOUND,
            params,
            self.shared.config.request_timeout,
        );
        {
            let mut st = lock(&self.shared.state);
            if st
                .conn
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &conn))
            {
                st.credits += 1;
                st.inflight = st.inflight.saturating_sub(1);
                st.busy = None;
            }
        }
        self.shared.bump("inbound_sent");
        let value = outcome?;
        serde_json::from_value(value).map_err(|e| ClientError::BadResponse(e.to_string()))
    }

    /// Reads the receiving daemon without spending inbound credit or admitting a turn.
    pub fn a2a_inbound_status(
        &self,
        params: &A2aInboundStatusParams,
        timeout: Duration,
    ) -> Result<Option<A2aMessageStatus>, ClientError> {
        let conn = lock(&self.shared.state)
            .conn
            .clone()
            .ok_or(ClientError::NotConnected)?;
        let value = request(&conn, method::A2A_INBOUND_STATUS, params, timeout)?;
        serde_json::from_value(value).map_err(|e| ClientError::BadResponse(e.to_string()))
    }

    pub fn send_barge_in(&self, event: &BargeIn) -> Result<(), ClientError> {
        let conn = lock(&self.shared.state)
            .conn
            .clone()
            .ok_or(ClientError::NotConnected)?;
        if conn.send(&Frame::notification(method::BARGE_IN, event)) {
            Ok(())
        } else {
            Err(ClientError::Disconnected)
        }
    }

    /// Reconnects at the shortest wait from now on, also if a longer one has begun. For a sense that
    /// is about to stop and has something left to tell a host that may just have come back.
    pub fn hurry(&self) {
        let _state = lock(&self.shared.state);
        self.shared.hurried.store(true, Ordering::SeqCst);
        self.shared.changed.notify_all();
    }

    /// Stops reconnecting, closes the active connection and joins the worker.
    pub fn stop(&self) {
        self.stop_now();
    }

    /// Stops reconnecting, closes the connection and joins the worker.
    pub fn shutdown(&self) {
        self.stop_now();
    }

    fn stop_now(&self) {
        let closer = {
            let mut st = lock(&self.shared.state);
            self.shared.stop.store(true, Ordering::SeqCst);
            st.active_closer.take()
        };
        if let Some(close) = closer {
            close();
        }
        self.shared.changed.notify_all();
        if let Some(w) = lock(&self.worker).take()
            && w.thread().id() != std::thread::current().id()
        {
            let _ = w.join();
        }
        self.shared.lines.wait_until_empty(STOP_WAITS);
    }
}

impl Drop for SenseClient {
    fn drop(&mut self) {
        self.stop_now();
    }
}

fn request(
    conn: &Conn,
    method: &str,
    params: &impl serde::Serialize,
    timeout: Duration,
) -> Result<Value, ClientError> {
    let id = conn.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    if !conn.wait_for(id, tx) {
        return Err(ClientError::Disconnected);
    }
    if !conn.send(&Frame::request(id, method, params)) {
        conn.take_waiting(id);
        return Err(ClientError::Disconnected);
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) if e.message == "disconnected" && e.code == code::INTERNAL_ERROR => {
            Err(ClientError::Disconnected)
        }
        Ok(Err(e)) if e.code == code::BACKPRESSURE => Err(ClientError::Backpressure),
        Ok(Err(e)) => Err(ClientError::Rejected(e)),
        Err(_) => {
            conn.take_waiting(id);
            Err(ClientError::Timeout)
        }
    }
}

fn supervise(shared: &Arc<Shared>, connector: &dyn Connector) {
    let mut attempt = 0u32;
    // Said once for as long as it stays the same: a daemon can be down for days.
    let mut failure = None;
    while !shared.stop.load(Ordering::SeqCst) {
        if failure.is_none() {
            shared.emit(
                "connect_attempt",
                Level::Debug,
                &[("attempt", Value::from(attempt))],
            );
        }
        match connector.connect() {
            Ok(connection) => match run_connection(shared, connection, &mut failure) {
                ConnectionEnd::Established => attempt = 0,
                ConnectionEnd::Failed => attempt = attempt.saturating_add(1),
            },
            Err(e) => {
                let why = e.to_string();
                if failure.as_ref() != Some(&why) {
                    shared.emit(
                        "connect_failed",
                        Level::Warn,
                        &[("error", Value::from(why.clone()))],
                    );
                }
                failure = Some(why);
                shared.set_health(HealthStatus::Error, Some(format!("connect failed: {e}")));
                attempt = attempt.saturating_add(1);
            }
        }
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let delay = shared.config.reconnect.delay(attempt.saturating_sub(1));
        if failure.is_none() {
            shared.emit(
                "reconnect_backoff",
                Level::Info,
                &[(
                    "delay_ms",
                    Value::from(u64::try_from(delay.as_millis()).unwrap_or(0)),
                )],
            );
        }
        shared.bump("reconnects");
        if shared.back_off(delay) {
            attempt = 0;
        }
    }
}

enum ConnectionEnd {
    /// The handshake succeeded before the connection ended.
    Established,
    Failed,
}

/// `failure` is why the last try failed, which isn't said again.
fn run_connection(
    shared: &Arc<Shared>,
    connection: Connection,
    failure: &mut Option<String>,
) -> ConnectionEnd {
    let Connection {
        reader,
        writer,
        closer,
    } = connection;
    // Register the closer under `shared.state` before reading so `stop_now()` can interrupt a
    // connection even while the handshake is still in flight.
    {
        let mut st = lock(&shared.state);
        if shared.stop.load(Ordering::SeqCst) {
            drop(st);
            closer();
            return ConnectionEnd::Failed;
        }
        st.active_closer = Some(Arc::clone(&closer));
    }
    struct ActiveCloserGuard<'a>(&'a Shared);
    impl Drop for ActiveCloserGuard<'_> {
        fn drop(&mut self) {
            lock(&self.0.state).active_closer = None;
        }
    }
    let _closer_guard = ActiveCloserGuard(shared);
    let mut frames = FrameReader::new(reader, 4 * 1024 * 1024);
    let conn = Arc::new(Conn {
        writer: Mutex::new(FrameWriter::new(writer)),
        pending: Mutex::new(Some(HashMap::new())),
        next_id: AtomicU64::new(1),
        closer,
        heard: Mutex::new(None),
    });

    let hello = HandshakeParams {
        sense_id: shared.config.sense_id.clone(),
        protocol_version: PROTOCOL_VERSION.into(),
        capabilities: shared.config.capabilities.clone(),
        max_inflight: shared.config.max_inflight,
        token: shared.config.token.clone(),
    };
    if !conn.send(&Frame::request(0, method::HANDSHAKE, &hello)) {
        shared.set_health(HealthStatus::Error, Some("handshake write failed".into()));
        return ConnectionEnd::Failed;
    }
    let accepted = match frames.next_frame() {
        Ok(Some(Frame::Response {
            id: 0,
            outcome: Ok(v),
        })) => serde_json::from_value::<HandshakeResult>(v).map_err(|e| e.to_string()),
        Ok(Some(Frame::Response {
            id: 0,
            outcome: Err(e),
        })) => Err(e.to_string()),
        Ok(_) => Err("host did not answer the handshake".into()),
        Err(e) => Err(e.to_string()),
    };
    let result = match accepted {
        Ok(r) => r,
        Err(reason) => {
            if !shared.stop.load(Ordering::SeqCst) {
                if failure.as_ref() != Some(&reason) {
                    shared.emit(
                        "handshake_rejected",
                        Level::Error,
                        &[("reason", Value::from(reason.clone()))],
                    );
                }
                *failure = Some(reason.clone());
                shared.set_health(HealthStatus::Error, Some(format!("handshake: {reason}")));
            }
            (conn.closer)();
            return ConnectionEnd::Failed;
        }
    };
    *failure = None;
    let heartbeat = result.limits.heartbeat_interval_ms;
    let agent_id = result.agent_id.clone();
    let paused = result.paused;
    let guard = Mutex::new(ReplayGuard::new(&result.session_nonce));
    let was_paused;
    {
        let mut st = lock(&shared.state);
        if shared.stop.load(Ordering::SeqCst) {
            drop(st);
            (conn.closer)();
            return ConnectionEnd::Failed;
        }
        st.credits = shared.config.max_inflight.min(result.limits.max_inflight);
        st.inflight = 0;
        st.busy = None;
        was_paused = std::mem::replace(&mut st.paused, paused);
        st.conn = Some(Arc::clone(&conn));
        st.handshake = Some(result);
        (st.health, st.detail) = st.reported.clone().unwrap_or((HealthStatus::Ready, None));
        shared.changed.notify_all();
    }
    shared.emit(
        "handshake_ok",
        Level::Info,
        &[("agent_id", Value::from(agent_id))],
    );

    let beat_stop = Arc::new((Mutex::new(false), Condvar::new()));
    let interval = shared
        .config
        .heartbeat_override
        .unwrap_or(Duration::from_millis(heartbeat.max(1)));
    let beat = {
        let shared = Arc::clone(shared);
        let conn = Arc::clone(&conn);
        let stop = Arc::clone(&beat_stop);
        std::thread::spawn(move || heartbeat_loop(&shared, &conn, &stop, interval))
    };

    let (hand_over, to_handle) = mpsc::channel();
    {
        let shared = Arc::clone(shared);
        let conn = Arc::clone(&conn);
        let beat_stop = Arc::clone(&beat_stop);
        // Never joined: a transport whose closer does nothing can leave it waiting in a read.
        std::thread::spawn(move || {
            read_loop(&shared, &conn, &mut frames, &hand_over);
            connection_ended(&shared, &conn, &beat_stop);
        });
    }
    // A resume can come while the link is down, so the handler hears that too.
    let tell_pause = (paused || was_paused).then_some(paused);
    handle_loop(shared, &conn, &to_handle, &guard, tell_pause);
    connection_ended(shared, &conn, &beat_stop);
    let _ = beat.join();
    ConnectionEnd::Established
}

/// Fails what waits on `conn`, marks the sense disconnected and stops the heartbeat. The thread
/// that reads does this the moment the connection ends, even while a handler is busy.
fn connection_ended(shared: &Shared, conn: &Arc<Conn>, beat_stop: &(Mutex<bool>, Condvar)) {
    conn.end_pending();
    let (flag, cv) = beat_stop;
    *lock(flag) = true;
    cv.notify_all();
    {
        let mut st = lock(&shared.state);
        if !st.conn.as_ref().is_some_and(|now| Arc::ptr_eq(now, conn)) {
            return;
        }
        st.conn = None;
        if !shared.stop.load(Ordering::SeqCst) {
            st.health = HealthStatus::Error;
            st.detail = Some("disconnected".into());
        }
        shared.changed.notify_all();
    }
    shared.emit("disconnected", Level::Warn, &[]);
}

// 2 s: Slugger 12-31, between looks at whether a call began or ended, well inside the seconds an
// update takes from its last look at a daemon to restarting it; guess, not measured.
const LIVE_EVERY: Duration = Duration::from_secs(2);

fn heartbeat_loop(shared: &Shared, conn: &Conn, stop: &(Mutex<bool>, Condvar), interval: Duration) {
    // How many live calls the host knows of. It forgot the last report when this connection began.
    let mut told = 0;
    loop {
        // An update goes by the last report, so a call that begins or ends goes out at once.
        let began = Instant::now();
        while shared.handler.live() == told && began.elapsed() < interval {
            let left = interval.saturating_sub(began.elapsed());
            if !beat_due(stop, left.min(LIVE_EVERY)) {
                return;
            }
        }
        if !beat_due(stop, Duration::ZERO) {
            return;
        }
        let silent = lock(&conn.heard).map(|at| at.elapsed());
        if silent.is_some_and(|silent| silent > interval * crate::SILENT_BEATS) {
            // The socket is open and the daemon behind it is frozen: read as disconnected.
            shared.emit("host_silent", Level::Warn, &[]);
            (conn.closer)();
            return;
        }
        let cannot = shared.handler.cannot();
        let addresses = shared.handler.addresses();
        let live = shared.handler.live();
        told = live;
        let report = {
            let st = lock(&shared.state);
            let mut counters = lock(&shared.counters).clone();
            if let Some((since, refused)) = st.busy {
                counters.insert("inbound_busy_since_ms".into(), since);
                counters.insert("inbound_refused".into(), refused);
            }
            HealthReport {
                status: st.health,
                detail: st.detail.clone(),
                inflight: st.inflight,
                counters,
                cannot,
                addresses,
                live,
                commit: ouro_core::build::commit().into(),
                code: ouro_core::build::code().into(),
            }
        };
        if !conn.send(&Frame::notification(method::HEALTH, &report)) {
            return;
        }
        shared.bump("heartbeats");
    }
}

/// Waits out one heartbeat interval. `false` once the heartbeat is told to stop.
fn beat_due(stop: &(Mutex<bool>, Condvar), interval: Duration) -> bool {
    let (flag, cv) = stop;
    // A wakeup that is not a stop (a condvar may wake spuriously) goes back to waiting.
    let stopped = match cv.wait_timeout_while(lock(flag), interval, |stopped| !*stopped) {
        Ok((g, _)) => g,
        Err(e) => e.into_inner().0,
    };
    !*stopped
}

fn parse<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone())
        .map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))
}

/// Reads until the connection ends. Answers go straight to whoever waits for them; what the host
/// asks or tells the sense goes to [`handle_loop`].
fn read_loop(
    shared: &Shared,
    conn: &Conn,
    frames: &mut FrameReader,
    hand_over: &Sender<(Instant, Frame)>,
) {
    while !shared.stop.load(Ordering::SeqCst) {
        let frame = match frames.next_frame() {
            Ok(Some(f)) => f,
            Ok(None) => return,
            Err(ReadError::Frame(e)) => {
                shared.emit(
                    "frame_rejected",
                    Level::Warn,
                    &[("error", Value::from(e.to_string()))],
                );
                continue;
            }
            Err(_) => return,
        };
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let beat = matches!(&frame, Frame::Notification { method, .. } if method == method::HEALTH);
        {
            let mut heard = lock(&conn.heard);
            if beat || heard.is_some() {
                *heard = Some(Instant::now());
            }
        }
        match frame {
            Frame::Response { id, outcome } => {
                if let Some(tx) = conn.take_waiting(id) {
                    let _ = tx.send(outcome);
                }
            }
            // Read here, since a busy handler would let them pile up.
            Frame::Notification { params, .. } if beat => {
                if let Ok(answer) = parse::<HeartbeatAnswer>(&params) {
                    lock(&shared.state).model_login_rejected = answer.model_login_rejected;
                }
            }
            asked => {
                if hand_over.send((Instant::now(), asked)).is_err() {
                    return;
                }
            }
        }
    }
}

/// Tells the sense's handler of the pause or resume it starts with, if any, then runs it for each
/// frame, in the order the host sent them. Each comes with when it was read, since what this loop is
/// busy with counts towards how long a send waited.
fn handle_loop(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    to_handle: &Receiver<(Instant, Frame)>,
    guard: &Mutex<ReplayGuard>,
    tell_pause: Option<bool>,
) {
    /// Closes the connection when handling stops, even by a panic, so the host never keeps
    /// sending to a sense that no longer listens.
    struct CloseOnExit<'a>(&'a Conn);
    impl Drop for CloseOnExit<'_> {
        fn drop(&mut self) {
            (self.0.closer)();
        }
    }
    let _close = CloseOnExit(conn);
    if let Some(paused) = tell_pause {
        shared.handler.pause(paused);
    }
    let gate = Mutex::new(ActionGate::default());
    for (read_at, frame) in to_handle {
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        match frame {
            Frame::Response { .. } => {}
            Frame::Request { id, method, params } => {
                let fresh = guarded(shared, guard, &params);
                if fresh.is_ok()
                    && let Some(chat) = own_line(shared, &method, &params)
                {
                    let start_by = params[START_WITHIN]
                        .as_u64()
                        .map(|ms| read_at + Duration::from_millis(ms));
                    let job = in_line(shared, conn, move |shared, conn| {
                        let outcome = if start_by.is_some_and(|by| Instant::now() > by) {
                            shared.bump("waited_too_long");
                            Err(RpcError::too_late())
                        } else {
                            handle_request(shared, &method, &params)
                        };
                        answer(conn, id, outcome)
                    });
                    Lines::join(shared, &chat, job);
                    continue;
                }
                let outcome = fresh.and_then(|()| handle_request(shared, &method, &params));
                if !answer(conn, id, outcome) {
                    return;
                }
            }
            Frame::Notification { method, params } => {
                if guarded(shared, guard, &params).is_err() {
                    continue;
                }
                if let Some(chat) = own_line(shared, &method, &params) {
                    let job = in_line(shared, conn, move |shared, _| {
                        type_in(shared, &params);
                        true
                    });
                    Lines::join(shared, &chat, job);
                    continue;
                }
                if method == method::SHUTDOWN {
                    shared.lines.wait_until_empty(STOP_WAITS);
                }
                handle_notification(shared, conn, &gate, &method, &params);
            }
        }
    }
}

/// The line `method` waits in, when chats have their own. Typing has one beside its chat's, so a
/// slow typing call never makes a message miss its time.
fn own_line(shared: &Shared, method: &str, params: &Value) -> Option<String> {
    let of_a_chat = matches!(
        method,
        method::OUTBOUND
            | method::RECOVER_OUTBOUND
            | method::OUTBOUND_RECEIPT
            | method::REACTION
            | method::ANSWERED
            | method::TAKE_OVER
            | method::TYPING
    );
    if !shared.config.chats_beside || !of_a_chat {
        return None;
    }
    let chat = params["conversation_id"].as_str()?;
    let beside = if method == method::TYPING {
        "typing:"
    } else {
        "chat:"
    };
    Some(format!("{beside}{chat}"))
}

/// `run` as a job that is dropped if `conn` ends before its turn, since the host was told by then
/// that it failed. `run` says whether `conn` still takes answers.
fn in_line(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    run: impl FnOnce(&Arc<Shared>, &Conn) -> bool + Send + 'static,
) -> Job {
    let (shared, conn) = (Arc::clone(shared), Arc::clone(conn));
    Box::new(move || {
        if conn.ended() || shared.stop.load(Ordering::SeqCst) {
            return;
        }
        // A panic closes the connection, as it does outside a line, and frees the line.
        let ran = catch_unwind(AssertUnwindSafe(|| run(&shared, &conn)));
        if !ran.unwrap_or(false) {
            (conn.closer)();
        }
    })
}

fn answer(conn: &Conn, id: u64, outcome: Result<Value, RpcError>) -> bool {
    conn.send(&match outcome {
        Ok(v) => Frame::Response { id, outcome: Ok(v) },
        Err(e) => Frame::err(id, e),
    })
}

fn type_in(shared: &Shared, params: &Value) {
    if let Ok(p) = parse::<TypingParams>(params) {
        shared.handler.typing(p);
    }
}

fn guarded(shared: &Shared, guard: &Mutex<ReplayGuard>, params: &Value) -> Result<(), RpcError> {
    let meta: HostMeta = parse(params)
        .map_err(|_| RpcError::new(code::REPLAY, "host frame is missing its nonce and sequence"))?;
    let verdict = lock(guard).check(&meta);
    if let Err(e) = &verdict {
        shared.bump("replay_rejected");
        shared.emit(
            "replay_rejected",
            Level::Warn,
            &[("reason", Value::from(e.message.clone()))],
        );
    }
    verdict
}

fn handle_request(shared: &Shared, name: &str, params: &Value) -> Result<Value, RpcError> {
    let to_value = |r: Result<DeliveryReceipt, RpcError>| {
        r.and_then(|v| {
            serde_json::to_value(v).map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
        })
    };
    match name {
        method::OUTBOUND => {
            if shared.config.require_outbound_recovery
                && !lock(&shared.state)
                    .handshake
                    .as_ref()
                    .is_some_and(|h| h.outbound_recovery)
            {
                return Err(RpcError::new(
                    code::UNCONFIRMED,
                    "this host cannot distinguish a new send from a retry; update the daemon and check the chat",
                ));
            }
            let p: OutboundParams = parse(params)?;
            shared.bump("outbound");
            to_value(shared.handler.outbound(p))
        }
        method::RECOVER_OUTBOUND => to_value(shared.handler.recover_outbound(parse(params)?)),
        method::OUTBOUND_RECEIPT => to_value(shared.handler.outbound_receipt(parse(params)?)),
        method::TAKE_OVER => {
            (shared.handler.take_over(parse(params)?)).map(|()| json!({ "ok": true }))
        }
        method::A2A_SENT_STATUS => shared
            .handler
            .a2a_sent_status(parse(params)?)
            .and_then(|v| {
                serde_json::to_value(v)
                    .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
            }),
        method::REACTION => {
            let p: ReactionParams = parse(params)?;
            if !shared.config.capabilities.reactions {
                return Err(RpcError::new(code::UNSUPPORTED, "reactions not declared"));
            }
            to_value(shared.handler.reaction(p))
        }
        method::PROBE => shared.handler.probe().map(|says| json!({ "says": says })),
        method::ANSWERED => {
            let chat = params["conversation_id"].as_str().unwrap_or_default();
            let after = params["after_ms"].as_u64().unwrap_or_default();
            match shared.handler.said_after(chat, after) {
                Ok(said) => Ok(json!({ "answered": !said.is_empty(), "said": said })),
                Err(e) if e.code == code::UNSUPPORTED => {
                    let answered = shared.handler.answered(chat, after);
                    answered.map(|answered| json!({ "answered": answered }))
                }
                Err(e) => Err(e),
            }
        }
        method::REPAIR => shared.handler.repair().map(|says| json!({ "says": says })),
        other => Err(RpcError::new(
            code::METHOD_NOT_FOUND,
            format!("unknown method `{other}`"),
        )),
    }
}

fn handle_notification(
    shared: &Arc<Shared>,
    conn: &Arc<Conn>,
    gate: &Mutex<ActionGate>,
    name: &str,
    params: &Value,
) {
    match name {
        method::TYPING => type_in(shared, params),
        method::PAUSE => {
            if let Ok(p) = parse::<PauseParams>(params) {
                lock(&shared.state).paused = p.paused;
                shared.handler.pause(p.paused);
            }
        }
        method::SHUTDOWN => {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("host shutdown");
            shared.handler.shutdown(reason);
        }
        method::ACTION_REQUEST => {
            let Ok(req) = parse::<ActionRequest>(params) else {
                return;
            };
            let admission = lock(gate).admit(req.clone(), &shared.config.capabilities, now_ms());
            match admission {
                Admission::Execute(r) => run_action(shared, conn, r),
                Admission::AwaitAuthorization => {}
                Admission::Refuse(e) => send_result(conn, &ActionResult::error(&req.request_id, e)),
            }
        }
        method::ACTION_AUTHORIZE => {
            let Ok(auth) = parse::<ActionAuthorize>(params) else {
                return;
            };
            let verdict = lock(gate).authorize(&auth, now_ms());
            match verdict {
                Ok(r) => run_action(shared, conn, r),
                Err(e) => send_result(conn, &ActionResult::error(&auth.request_id, e)),
            }
        }
        method::ACTION_CANCEL => {
            let Ok(c) = parse::<ActionCancel>(params) else {
                return;
            };
            lock(gate).cancel(&c.request_id);
            shared.handler.cancel_action(&c.request_id);
            send_result(conn, &ActionResult::cancelled(&c.request_id));
        }
        _ => {}
    }
}

fn run_action(shared: &Arc<Shared>, conn: &Arc<Conn>, request: ActionRequest) {
    let shared = Arc::clone(shared);
    let conn = Arc::clone(conn);
    std::thread::spawn(move || {
        let result = shared.handler.execute_action(&request);
        send_result(&conn, &result);
    });
}

fn send_result(conn: &Conn, result: &ActionResult) {
    conn.send(&Frame::notification(method::ACTION_RESULT, result));
}

#[cfg(test)]
mod request_tests {
    use super::*;

    /// A connection whose writes always succeed, as they can for a while after its other end has
    /// gone, and what was written to it.
    fn connection() -> (Arc<Conn>, mpsc::Receiver<()>) {
        struct Takes(Sender<()>);
        impl std::io::Write for Takes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, written) = mpsc::channel();
        let conn = Conn {
            writer: Mutex::new(FrameWriter::new(Box::new(Takes(tx)))),
            pending: Mutex::new(Some(HashMap::new())),
            next_id: AtomicU64::new(1),
            closer: Arc::new(|| {}),
            heard: Mutex::new(None),
        };
        (Arc::new(conn), written)
    }

    /// The outcome of a request on `conn`, which would wait a minute for its answer.
    fn asked(conn: &Arc<Conn>) -> mpsc::Receiver<Result<Value, ClientError>> {
        let (tx, outcome) = mpsc::channel();
        let conn = Arc::clone(conn);
        std::thread::spawn(move || {
            let minute = Duration::from_secs(60);
            let _ = tx.send(request(&conn, method::INBOUND, &json!({}), minute));
        });
        outcome
    }

    const SOON: Duration = Duration::from_secs(20);

    #[test]
    fn a_request_made_after_the_connection_ended_fails_at_once() {
        let (conn, written) = connection();
        conn.end_pending();
        let outcome = asked(&conn).recv_timeout(SOON);
        assert_eq!(outcome, Ok(Err(ClientError::Disconnected)));
        assert!(written.try_recv().is_err(), "nothing was sent");
    }

    #[test]
    fn a_request_waiting_when_the_connection_ends_fails_at_once() {
        let (conn, written) = connection();
        let outcome = asked(&conn);
        written.recv_timeout(SOON).unwrap();
        conn.end_pending();
        assert_eq!(
            outcome.recv_timeout(SOON),
            Ok(Err(ClientError::Disconnected))
        );
    }
}

#[cfg(test)]
mod heartbeat_tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(60);

    fn waiting(interval: Duration) -> (Arc<(Mutex<bool>, Condvar)>, mpsc::Receiver<bool>) {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let (tx, rx) = mpsc::channel();
        let waiter = Arc::clone(&stop);
        std::thread::spawn(move || {
            let _ = tx.send(beat_due(&waiter, interval));
        });
        (stop, rx)
    }

    #[test]
    fn a_wake_that_is_not_a_stop_does_not_bring_the_beat_forward() {
        // Far longer than `WAIT`, so only the stop can end it in time.
        let (stop, beat) = waiting(Duration::from_secs(3600));
        // Wake the heartbeat again and again without stopping it, as a spurious wakeup would.
        let until = Instant::now() + Duration::from_millis(200);
        while Instant::now() < until {
            stop.1.notify_all();
            assert!(
                beat.try_recv().is_err(),
                "a beat went out before its interval"
            );
            std::thread::yield_now();
        }
        assert!(
            beat.try_recv().is_err(),
            "a beat went out before its interval"
        );

        // A stop still ends the wait at once, with no beat.
        *lock(&stop.0) = true;
        stop.1.notify_all();
        assert_eq!(beat.recv_timeout(WAIT), Ok(false));
    }

    #[test]
    fn a_beat_is_due_once_its_interval_passes() {
        let (_stop, beat) = waiting(Duration::from_millis(20));
        assert_eq!(beat.recv_timeout(WAIT), Ok(true));
    }

    #[test]
    fn a_stopped_heartbeat_never_waits() {
        let stop = (Mutex::new(true), Condvar::new());
        assert!(!beat_due(&stop, Duration::from_secs(60)));
    }
}
