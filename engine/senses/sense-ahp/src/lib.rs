//! `sense-ahp`: an Agent Host Protocol (AHP 1.0.0) server exposed as an Ouroboros sense.
//!
//! Clients such as the Copilot app connect over a loopback WebSocket (one JSON-RPC 2.0 message
//! per text frame). The sense lists one persistent primary session, "Ouroboros", plus task
//! sessions created through a client's `create_session` tool. Prompts arrive as
//! `dispatchAction` (`chat/turnStarted`, `chat/pendingMessageSet`) and are handed to the host
//! as Sense Protocol `sense.inbound` frames through [`ouro_sense_sdk::SenseClient`]; the host's
//! replies come back as `chat/responsePart`, `chat/delta` and `chat/turnComplete`. Approval
//! cards become `chat/inputRequested`, and the client's answer returns as an
//! `ApprovalAnswer` carrying the host's digest unchanged.
//!
//! The sense is a plain plugin: a sender is identified only by `transport = "ahp"` and the AHP
//! `clientId`. Peer envelopes (`copilot.modelText` with a `<cross_session_message>` wrapper)
//! are stripped to the clean body, and the peer's attribution rides in `transport_meta`.
//! [`PeerTools`] calls tools a client registers through `session/activeClientSet`.
//!
//! Scope and limitations:
//! - `ws://` on loopback only. Non-loopback binds are refused with
//!   [`ServerError::NonLoopbackWithoutTls`]; configuring TLS returns
//!   [`ServerError::TlsUnsupported`] because `wss://` is not implemented.
//! - No action replay log: `reconnect` always answers with fresh snapshots.
//! - `chat/turnCancelled` is local only (the Sense Protocol cannot cancel a running host turn)
//!   and `chat/toolCallConfirmed` is rejected.
//! - `chat/pendingMessageSet` of kind steering starts a turn when the chat is idle.
//! - Chat state is kept in memory; it is not persisted across restarts.

mod conn;
mod envelope;
mod error;
mod hub;
mod server;
mod util;

pub use envelope::{
    CleanPrompt, MODEL_TEXT_META_KEY, PeerEnvelope, PromptSource, clean_prompt, inbound_for,
    parse_peer_envelope,
};
pub use error::{AhpError, PeerToolError, ServerError};
pub use hub::{
    AdvertisedTool, Hub, HubConfig, InboundJob, PeerToolCall, PeerTools, STATUS_IDLE,
    STATUS_IN_PROGRESS, STATUS_INPUT_NEEDED, TOOL_CREATE_SESSION, TOOL_GET_SESSIONS_STATUS,
    TOOL_LIST_SESSIONS, TOOL_SEND_SESSION_MESSAGE,
};
pub use server::{Server, ServerConfig, TlsConfig, check_bind};

use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ClientError, DeliveryReceipt, HealthStatus, OutboundParams,
    RpcError, SenseClient, SenseHandler, TelemetrySink,
};
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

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
    /// How long one prompt is retried against host backpressure before the turn fails.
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

/// The capabilities this sense declares to the host.
pub fn capabilities() -> Capabilities {
    Capabilities {
        streaming_edits: true,
        composed_ui: true,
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
        let (inbound_tx, inbound_rx) = mpsc::channel();
        let hub = Hub::new(cfg.hub.clone(), inbound_tx);
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let mut client_cfg = ClientConfig::new(SENSE_ID, &cfg.token, capabilities());
        client_cfg.heartbeat_override = cfg.heartbeat_override;
        let bridge = Arc::new(Bridge {
            hub: Arc::clone(&hub),
            shutdown_tx: Mutex::new(shutdown_tx),
        });
        let client = Arc::new(SenseClient::start(client_cfg, connector, bridge, telemetry));
        let server = Server::start(&cfg.server, Arc::clone(&hub))?;
        client.set_health(HealthStatus::Running, None);
        let worker = {
            let hub = Arc::clone(&hub);
            let client = Arc::clone(&client);
            let timeout = cfg.delivery_timeout;
            std::thread::spawn(move || deliver_loop(&hub, &client, &inbound_rx, timeout))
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
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}

fn deliver_loop(hub: &Hub, client: &SenseClient, jobs: &Receiver<InboundJob>, timeout: Duration) {
    while let Ok(job) = jobs.recv() {
        let deadline = std::time::Instant::now() + timeout;
        let failure = loop {
            match client.send_inbound(&job.params) {
                Ok(_) => break None,
                Err(ClientError::Backpressure | ClientError::NotConnected)
                    if std::time::Instant::now() < deadline && !hub.is_closed() =>
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => break Some(e.to_string()),
            }
        };
        if let (Some(reason), Some(turn)) = (failure, job.turn_id.as_deref()) {
            hub.delivery_failed(&job.chat, turn, &reason);
        }
    }
}
