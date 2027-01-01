//! `sense-ahp`: an Agent Host Protocol (AHP 1.0.0) server exposed as an Ouroboros sense.
//!
//! Clients such as the Copilot app connect over a loopback WebSocket (one JSON-RPC 2.0 message
//! per text frame). The sense lists one persistent primary session, "Ouroboros", plus task
//! sessions created through a client's `create_session` tool. Prompts arrive as
//! `dispatchAction` (`chat/turnStarted`, `chat/pendingMessageSet`) and are handed to the host
//! as Sense Protocol `sense.inbound` frames through [`ouro_sense_sdk::SenseClient`]; the host's
//! replies come back as `chat/responsePart`, `chat/delta` and `chat/turnComplete`. An approval
//! card becomes a tool call awaiting confirmation (`chat/toolCallStart` and
//! `chat/toolCallReady` with one option per card action), and the client's
//! `chat/toolCallConfirmed` returns as an `ApprovalAnswer` carrying the digest the host issued
//! for the option picked. The answered card ends its turn; Ouroboros's continued reply arrives
//! as its own turn, so a resume that says nothing never leaves a turn open.
//!
//! Output to each client goes through a bounded queue that never blocks the hub: deltas still
//! waiting for the same part merge, and a client too far behind is disconnected and catches
//! up from a fresh snapshot when it reconnects. `GET /health` on the same port answers with a
//! JSON health report (see [`Hub::health`]).
//!
//! The sense is a plain plugin: a sender is identified only by `transport = "ahp"` and the AHP
//! `clientId`. Peer envelopes (`copilot.modelText` with a `<cross_session_message>` wrapper)
//! are stripped to the clean body, and the peer's attribution rides in `transport_meta`.
//! [`PeerTools`] calls tools a client registers through `session/activeClientSet`.
//!
//! A steering message (`chat/pendingMessageSet` of kind steering) sent while a turn runs is
//! handed to the host with `transport_meta.mode = "steer"` ([`STEER_MODE`]), so the host adds
//! it to the running turn before its next model step. Every other prompt goes with
//! `transport_meta.mode = "queue"` ([`QUEUE_MODE`]): the host steers with a follow-up that sets
//! no mode, and a message the client queued must wait its turn. The host decides: plain text from the
//! client the turn is answering steers it; anything else (an attachment, another client, a
//! turn already ending) runs next as a turn of its own. The message stays the chat's pending
//! `steeringMessage` until the host acknowledges it, and only then is it removed
//! (`chat/pendingMessageRemoved`). When the host cannot take it before
//! [`AhpSenseConfig::delivery_timeout`], the running turn gets a `systemNotification` part
//! saying why, with `_meta["ouro.steering"]` naming the message (`id`, `pending`, `reason`).
//! It stays pending and runs as the next turn when the running one ends, unless the host
//! refused it for good. Sending it again (same id) tries again at once.
//!
//! Files a prompt carries inline (`embeddedResource` attachments) are staged in
//! [`HubConfig::staging_root`] and reach the host as `attachment:ahp:<hash>` handles with their
//! staged paths, which the host checks before the model sees them; a prompt can be a picture
//! alone. See [`Stager`] for the checks. Each attachment that is not forwarded (a link, another
//! kind, an unsupported type, no staging folder) is named in a line the model reads.
//!
//! A client's `chat/turnCancelled` ends the turn and asks the host to stop it with a Sense
//! Protocol barge-in, so the daemon stops the model instead of finishing a reply nobody will
//! see. A prompt cancelled before it reached the host is never sent, and the rest of a stream
//! the host had started for a cancelled turn is acknowledged without being shown.
//!
//! With [`HubConfig::state_file`] set, sessions, chats and finished turns are saved after every
//! change and restored at start, so session and chat URIs a client holds keep working and each
//! chat keeps reaching the same Ouroboros conversation across a restart.
//!
//! Scope and limitations:
//! - `ws://` on loopback only. Non-loopback binds are refused with
//!   [`ServerError::NonLoopbackWithoutTls`]; configuring TLS returns
//!   [`ServerError::TlsUnsupported`] because `wss://` is not implemented.
//! - No action replay log: `reconnect` always answers with fresh snapshots. A snapshot carries
//!   a chat's latest 50 finished turns after a restart; `fetchTurns` pages in older ones.
//! - A reply the host begins after a client cancels but before the barge-in reaches it can
//!   still arrive, as a separate agent turn. A client that disconnects does not stop the host.
//! - `chat/toolCallConfirmed` answers approval cards only; `chat/inputRequested` is not used.
//! - `chat/pendingMessageSet` of kind steering starts a turn when the chat is idle.
//! - Attachments sent as links (`resource`) are not fetched, and staged files are not cleaned
//!   up; a file sent again reuses its staged copy.
//! - A turn still running when the sense stops is saved as cancelled (a crash loses it), but
//!   queued and pending steering messages are restored and delivered with the same idempotency
//!   key. Each chat keeps its last 200 finished turns. Without a state file nothing is saved.

mod conn;
mod envelope;
mod error;
mod health;
mod hub;
mod outbox;
mod server;
mod util;

pub use envelope::{
    Attachments, CleanPrompt, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, MODEL_TEXT_META_KEY,
    PeerEnvelope, PromptSource, QUEUE_MODE, STEER_MODE, Skipped, Stager, clean_prompt, inbound_for,
    parse_peer_envelope,
};
pub use error::{AhpError, PeerToolError, ServerError};
pub use hub::{
    APPROVAL_TOOL, AdvertisedTool, Delivery, HostProbe, Hub, HubConfig, InboundJob, PeerToolCall,
    PeerTools, STATUS_IDLE, STATUS_IN_PROGRESS, STATUS_INPUT_NEEDED, TOOL_CREATE_SESSION,
    TOOL_GET_SESSIONS_STATUS, TOOL_LIST_SESSIONS, TOOL_SEND_SESSION_MESSAGE,
};
pub use server::{Server, ServerConfig, TlsConfig, check_bind};

use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, BargeIn, Capabilities, ClientConfig, ClientError,
    DeliveryReceipt, HealthStatus, OutboundParams, RpcError, SenseClient, SenseHandler,
    TelemetrySink, code,
};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The Sense Protocol transport name of every inbound message from this sense.
pub const TRANSPORT: &str = "ahp";
/// The sense id this plugin registers with the host.
pub const SENSE_ID: &str = "ahp";

/// Everything needed to start the sense.
#[derive(Debug, Clone)]
pub struct AhpSenseConfig {
    /// Token the host issued for [`SENSE_ID`].
    pub token: String,
    pub server: ServerConfig,
    pub hub: HubConfig,
    /// Overrides the host's heartbeat interval (tests).
    pub heartbeat_override: Option<Duration>,
    /// How long one message is retried while a retry may help (the host has no credit free,
    /// is not connected, or refuses it as retryable) before its turn fails or, for a steering
    /// message, the running turn is told it is still pending. An approval answer is retried
    /// until the host takes it, and the running turn is told after this long that it waits.
    pub delivery_timeout: Duration,
}

impl AhpSenseConfig {
    pub fn new(token: &str, listen: SocketAddr) -> Self {
        Self {
            token: token.into(),
            server: ServerConfig { listen, tls: None },
            hub: HubConfig::default(),
            heartbeat_override: None,
            delivery_timeout: Duration::from_secs(15),
        }
    }
}

/// The capabilities this sense declares to the host. `response.cancel` is how the host
/// answers the barge-in this sense sends when a client cancels a turn.
pub fn capabilities() -> Capabilities {
    Capabilities {
        streaming_edits: true,
        composed_ui: true,
        actions: vec![ActionName::ResponseCancel.as_str().into()],
        ..Capabilities::default()
    }
}

struct Bridge {
    hub: Arc<Hub>,
    shutdown_tx: Mutex<Sender<String>>,
}

impl SenseHandler for Bridge {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.hub.handle_outbound(params)
    }

    fn pause(&self, paused: bool) {
        self.hub.set_paused(paused);
    }

    /// The host asks for the reply in flight to stop after this sense's barge-in. Nothing is
    /// left to stop here: the client's cancel already ended the AHP turn, and the rest of its
    /// stream is dropped as it arrives.
    fn execute_action(&self, request: &ActionRequest) -> ActionResult {
        match request.action {
            ActionName::ResponseCancel => ActionResult::ok(
                &request.request_id,
                json!({"call_id": request.args.get("call_id"), "turn_ended": true}),
            ),
            other => ActionResult::error(
                &request.request_id,
                RpcError::new(
                    code::UNSUPPORTED,
                    format!("the AHP sense does not run `{}`", other.as_str()),
                ),
            ),
        }
    }

    fn shutdown(&self, reason: &str) {
        let _ = util::lock(&self.shutdown_tx).send(reason.into());
    }
}

/// A running AHP sense: the WebSocket server plus its Sense Protocol connection.
pub struct AhpSense {
    hub: Arc<Hub>,
    client: Arc<SenseClient>,
    server: Server,
    worker: Option<JoinHandle<()>>,
    shutdown_rx: Receiver<String>,
}

impl AhpSense {
    /// Binds the listener and connects to the host.
    pub fn start(
        cfg: AhpSenseConfig,
        connector: Arc<dyn Connector>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> Result<AhpSense, ServerError> {
        check_bind(&cfg.server)?;
        let (to_host, work) = mpsc::channel();
        let hub = Hub::open(cfg.hub.clone(), to_host)?;
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let mut client_cfg = ClientConfig::new(SENSE_ID, &cfg.token, capabilities());
        client_cfg.heartbeat_override = cfg.heartbeat_override;
        let bridge = Arc::new(Bridge {
            hub: Arc::clone(&hub),
            shutdown_tx: Mutex::new(shutdown_tx),
        });
        let client = Arc::new(SenseClient::start(client_cfg, connector, bridge, telemetry));
        let link = Arc::downgrade(&client);
        hub.set_host_probe(Box::new(move || {
            link.upgrade()
                .is_some_and(|c| c.wait_connected(Duration::ZERO))
        }));
        let server = Server::start(&cfg.server, Arc::clone(&hub))?;
        client.set_health(HealthStatus::Running, None);
        let worker = {
            let hub = Arc::clone(&hub);
            let client = Arc::clone(&client);
            let timeout = cfg.delivery_timeout;
            std::thread::spawn(move || deliver_loop(&hub, &client, &work, timeout))
        };
        Ok(AhpSense {
            hub,
            client,
            server,
            worker: Some(worker),
            shutdown_rx,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    pub fn peer_tools(&self) -> PeerTools {
        PeerTools::new(Arc::clone(&self.hub))
    }

    /// Waits up to `timeout` for the host to ask the plugin to shut down; returns the reason.
    pub fn wait_for_shutdown_request(&self, timeout: Duration) -> Option<String> {
        self.shutdown_rx.recv_timeout(timeout).ok()
    }

    /// Terminates open turns, stops the server and disconnects from the host.
    pub fn shutdown(mut self) {
        self.hub.shutdown();
        self.server.stop();
        self.client.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn deliver_loop(hub: &Hub, client: &SenseClient, work: &Receiver<Delivery>, timeout: Duration) {
    // The last prompt turn per chat that reached the host, and its message's key.
    let mut reached: HashMap<String, (String, String)> = HashMap::new();
    // Answers the host has yet to take. They wait here, so they never hold up other chats.
    let mut answers: Vec<Answer> = Vec::new();
    loop {
        let item = if answers.is_empty() {
            work.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            work.recv_timeout(ANSWER_RETRY)
        };
        answers.retain_mut(|answer| !answer.settle(hub, client, timeout));
        let item = match item {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match item {
            Delivery::Inbound(job) if job.approval.is_some() => {
                let mut answer = Answer {
                    job: *job,
                    since: Instant::now(),
                    told: false,
                };
                if !answer.settle(hub, client, timeout) {
                    answers.push(answer);
                }
            }
            Delivery::Inbound(job) => {
                let job = *job;
                if deliver(hub, client, &job, timeout)
                    && let Some(turn) = job.turn_id
                {
                    reached.insert(job.chat, (turn, job.params.idempotency_key));
                }
            }
            Delivery::Cancel {
                chat,
                turn_id,
                prompt,
            } => {
                // A prompt that never reached the host has nothing to stop. Any other turn is
                // the host's own output (or a tool call it made), so the host is running it.
                let stopped = reached.get(&chat).filter(|(turn, _)| *turn == turn_id);
                if !prompt || stopped.is_some() {
                    let message = stopped.map(|(_, key)| key.clone());
                    let _ = client.send_barge_in(&BargeIn {
                        transport: TRANSPORT.into(),
                        call_id: chat,
                        message,
                    });
                }
            }
            Delivery::Health(None) => client.set_health(HealthStatus::Running, None),
            Delivery::Health(Some(problem)) => {
                client.set_health(HealthStatus::Error, Some(&problem));
            }
        }
    }
}

/// How often a waiting answer is tried again. Chosen on 2026-12-31 for #5950, as a judgement:
/// soon enough to feel immediate once the host is back, and seldom enough not to flood it.
const ANSWER_RETRY: Duration = Duration::from_millis(250);

const NOT_ACCEPTED: &str = "the Ouroboros host did not accept it";

/// An approval answer on its way to the host.
struct Answer {
    job: InboundJob,
    since: Instant,
    /// The running turn was told that the answer waits.
    told: bool,
}

impl Answer {
    /// Tries once. True when nothing is left to do: the host took it or refused it for good,
    /// or its turn ended.
    fn settle(&mut self, hub: &Hub, client: &SenseClient, timeout: Duration) -> bool {
        let chat = &self.job.chat;
        let Some(id) = &self.job.approval else {
            return true;
        };
        if !hub.is_answer_wanted(chat, id) {
            return true;
        }
        match client.send_inbound(&self.job.params) {
            Ok(ack) if ack.accepted => hub.approval_delivered(chat, id),
            Ok(_) => hub.answer_refused(chat, id, NOT_ACCEPTED),
            Err(e) if !retry_may_help(&e) => hub.answer_refused(chat, id, &e.to_string()),
            Err(e) => {
                if !self.told && self.since.elapsed() >= timeout {
                    self.told = true;
                    hub.answer_waits(chat, id, &e.to_string());
                }
                return false;
            }
        }
        true
    }
}

/// Sends one message, trying again until `timeout` while a retry may help ([`retry_may_help`]).
/// A retry reuses the idempotency key, so the host never takes a message twice. True once the
/// host acknowledged it. A failure is never silent: a prompt's turn ends with `chat/error`,
/// and a steering message stays pending or is refused in the running turn (see
/// `Hub::steering_failed`). Nothing is sent once a client cancelled its turn or removed its
/// steering message.
fn deliver(hub: &Hub, client: &SenseClient, job: &InboundJob, timeout: Duration) -> bool {
    let wanted = || match (&job.steering, &job.pending, &job.turn_id) {
        (Some(id), _, _) => hub.is_steering_pending(&job.chat, id),
        (None, Some(id), _) => hub.is_pending_wanted(&job.chat, id),
        (None, None, Some(turn)) => hub.is_turn_open(&job.chat, turn),
        (None, None, None) => true,
    };
    let deadline = Instant::now() + timeout;
    let (failure, retry) = loop {
        if !wanted() {
            return false;
        }
        let error = match client.send_inbound(&job.params) {
            Ok(ack) if ack.accepted => {
                if let Some(id) = &job.steering {
                    hub.steering_delivered(&job.chat, id);
                } else if let Some(id) = &job.pending {
                    hub.pending_delivered(&job.chat, id);
                }
                return true;
            }
            Ok(_) => break (NOT_ACCEPTED.to_string(), false),
            Err(e) => e,
        };
        let retry = retry_may_help(&error);
        if !retry || Instant::now() >= deadline || hub.is_closed() {
            break (error.to_string(), retry);
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if let Some(id) = &job.steering {
        hub.steering_failed(&job.chat, id, &failure, retry);
    } else if let Some(turn) = &job.turn_id {
        hub.delivery_failed(&job.chat, turn, job.pending.as_deref(), &failure);
    }
    false
}

/// Whether sending the same inbound again may succeed: the host had no credit free, was not
/// connected, dropped the connection or did not answer (it may have the message, and the
/// idempotency key makes a second copy harmless), or refused it with a code that says a retry
/// can help (`RETRYABLE`, `BACKPRESSURE`).
fn retry_may_help(error: &ClientError) -> bool {
    match error {
        ClientError::NotConnected
        | ClientError::Backpressure
        | ClientError::Disconnected
        | ClientError::Timeout => true,
        ClientError::Rejected(e) => e.is_retryable(),
        ClientError::BadResponse(_) => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_sense_sdk::testing::MockHost;
    use ouro_sense_sdk::{Frame, Limits, NullSink, method};
    use serde_json::Value;
    use std::path::{Path, PathBuf};

    const T: Duration = Duration::from_secs(60);

    /// A hub with one initialized client subscribed to the primary chat, driven frame by frame.
    fn hub_with_client(cfg: HubConfig) -> (Arc<Hub>, Receiver<Delivery>, impl Fn(Value)) {
        let (to_host, work) = mpsc::channel();
        let hub = Hub::open(cfg, to_host).unwrap();
        let frames = outbox::Outbox::new();
        let conn = hub.register_conn(Arc::clone(&frames));
        let chat = hub.primary_chat_uri();
        let send = {
            let hub = Arc::clone(&hub);
            move |params: Value| {
                let method = if params.get("action").is_some() {
                    "dispatchAction"
                } else {
                    "subscribe"
                };
                let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
                hub.handle_text(conn, &frame.to_string());
                // Keep the connection's queue drained; replies are not under test here.
                while frames.pop().is_some() {}
            }
        };
        hub.handle_text(
            conn,
            &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "channel": "ahp-root://", "protocolVersions": ["1.0.0"], "clientId": "client-a"}})
            .to_string(),
        );
        send(json!({"channel": chat}));
        (hub, work, send)
    }

    fn turn(chat: &str, seq: u64, id: &str) -> Value {
        json!({"channel": chat, "clientSeq": seq, "action": {
            "type": "chat/turnStarted", "turnId": id, "startedAt": "2025-01-01T00:00:00.000Z",
            "message": {"text": "hello", "origin": {"kind": "user"}}}})
    }

    fn cancel(chat: &str, seq: u64, id: &str) -> Value {
        json!({"channel": chat, "clientSeq": seq, "action": {
            "type": "chat/turnCancelled", "turnId": id, "duration": 0}})
    }

    #[test]
    fn a_prompt_cancelled_before_it_reaches_the_host_is_never_sent_nor_barged_in() {
        let (hub, work, send) = hub_with_client(HubConfig::default());
        let chat = hub.primary_chat_uri();
        send(turn(chat, 1, "t1"));
        send(cancel(chat, 2, "t1"));
        send(turn(chat, 3, "t2"));

        // Only now does the host connection start draining what the hub queued.
        let (host, connector) = MockHost::new("tok", Limits::default(), true);
        let (stop, _stopped) = mpsc::channel();
        let bridge = Arc::new(Bridge {
            hub: Arc::clone(&hub),
            shutdown_tx: Mutex::new(stop),
        });
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, "tok", capabilities()),
            Arc::new(connector),
            bridge,
            Arc::new(NullSink),
        ));
        assert!(client.wait_connected(T));
        let worker = {
            let (hub, client) = (Arc::clone(&hub), Arc::clone(&client));
            std::thread::spawn(move || deliver_loop(&hub, &client, &work, T))
        };
        let first = loop {
            match host.recv(T).expect("a prompt reaches the host") {
                Frame::Notification { method: m, .. } if m == method::BARGE_IN => {
                    panic!("nothing was running to stop")
                }
                Frame::Request {
                    method: m, params, ..
                } if m == method::INBOUND => break params,
                _ => {}
            }
        };
        assert_eq!(first["idempotency_key"], format!("ahp:{chat}:t2"));
        hub.shutdown();
        worker.join().unwrap();
    }

    #[test]
    fn steering_asks_the_host_to_steer_only_while_a_turn_runs() {
        let (hub, work, send) = hub_with_client(HubConfig::default());
        let chat = hub.primary_chat_uri();
        let steering = |seq: u64, id: &str| {
            json!({"channel": chat, "clientSeq": seq, "action": {
                "type": "chat/pendingMessageSet", "kind": "steering", "id": id,
                "message": {"text": "shorter, please", "origin": {"kind": "user"}}}})
        };
        // While the chat is idle a steering message starts a turn of its own; once that turn
        // runs, the next one asks the host to add it to the running turn.
        send(steering(1, "s1"));
        send(steering(2, "s2"));
        let sent: Vec<(String, Option<String>, bool)> = work
            .try_iter()
            .filter_map(|d| match d {
                Delivery::Inbound(job) => Some((
                    job.params.idempotency_key.clone(),
                    job.params.transport_meta["mode"].as_str().map(String::from),
                    job.turn_id.is_some(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            sent,
            vec![
                (
                    format!("ahp:{chat}:pending:s1"),
                    Some(QUEUE_MODE.to_string()),
                    true
                ),
                (
                    format!("ahp:{chat}:pending:s2"),
                    Some(STEER_MODE.to_string()),
                    false
                ),
            ]
        );
        hub.shutdown();
    }

    #[test]
    fn a_message_is_sent_again_only_while_the_host_may_still_take_it() {
        let refused = |c: i64| ClientError::Rejected(RpcError::new(c, "refused"));
        for e in [
            ClientError::NotConnected,
            ClientError::Backpressure,
            ClientError::Disconnected,
            ClientError::Timeout,
            refused(code::RETRYABLE),
            refused(code::BACKPRESSURE),
        ] {
            assert!(retry_may_help(&e), "{e}");
        }
        for e in [
            refused(code::TERMINAL),
            refused(code::FORBIDDEN),
            ClientError::BadResponse("not an acknowledgement".into()),
        ] {
            assert!(!retry_may_help(&e), "{e}");
        }
    }

    #[test]
    fn attachments_stage_beside_the_state_file_unless_a_folder_is_named() {
        let cfg = |state: Option<&str>, staging: Option<&str>| HubConfig {
            state_file: state.map(PathBuf::from),
            staging_dir: staging.map(PathBuf::from),
            ..HubConfig::default()
        };
        let documented = "/b/state/senses/ahp/state.json";
        assert_eq!(
            cfg(Some(documented), None).staging_root(),
            Some(Path::new("/b/state/senses").join("ahp-staging"))
        );
        assert_eq!(
            cfg(Some("/x/ahp.json"), None).staging_root(),
            Some(Path::new("/x").join("ahp-staging"))
        );
        assert_eq!(
            cfg(Some(documented), Some("/s")).staging_root(),
            Some(PathBuf::from("/s"))
        );
        assert_eq!(
            cfg(None, Some("/s")).staging_root(),
            Some(PathBuf::from("/s"))
        );
        assert_eq!(cfg(None, None).staging_root(), None);
    }

    #[test]
    fn a_failed_save_is_reported_as_health_until_saving_works_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("ahp.json");
        let cfg = HubConfig {
            state_file: Some(state.clone()),
            ..HubConfig::default()
        };
        let (hub, work, send) = hub_with_client(cfg);
        let chat = hub.primary_chat_uri();
        assert!(state.is_file(), "the state file is written at start");
        let health = || -> Vec<Option<String>> {
            work.try_iter()
                .filter_map(|d| match d {
                    Delivery::Health(h) => Some(h),
                    _ => None,
                })
                .collect()
        };
        assert!(health().is_empty());

        std::fs::remove_file(&state).unwrap();
        std::fs::create_dir(&state).unwrap();
        send(turn(chat, 1, "t1"));
        let reported = health();
        assert_eq!(reported.len(), 1, "{reported:?}");
        let problem = reported[0].clone().unwrap();
        assert!(problem.contains(&state.display().to_string()), "{problem}");
        assert!(problem.contains("lost if the sense restarts"), "{problem}");

        std::fs::remove_dir(&state).unwrap();
        send(cancel(chat, 2, "t1"));
        assert_eq!(health(), [None], "recovery is reported once");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        assert_eq!(
            saved["sessions"][0]["chats"][0]["turns"][0]["state"],
            "cancelled"
        );
        hub.shutdown();
    }
}
