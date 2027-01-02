//! BlueBubbles iMessage sense (`sense-imessage`): thin REST + webhook transport adapter built
//! strictly on `ouro-sense-sdk` and `ouro-chat-sense` with zero internal core imports.
//!
//! - Inbound webhooks verify a shared secret in constant time, ignore `isFromMe` echoes, map
//!   tapbacks through `ouro-chat-sense::reaction`, preserve `threadOriginatorGuid` threading and
//!   name the replied-to message in `transport_meta.reply_to`, stage attachments under a bounded
//!   directory, and report `(transport = "imessage", sender_external_id)` as evidence only (never
//!   claiming trust or friend identity). Messages the webhook never delivers are read from
//!   BlueBubbles instead ([`catch_up`]).
//! - Outbound replies go out once, whole, as plain messages (no streaming edits: an edit that
//!   fails mid-reply would leave a sentence cut off on screen), with `ouro-chat-sense` Markdown
//!   chunking, mobile formatting (real bold, italic, underline and strikethrough where the chat
//!   is iMessage, the same words plain on SMS), typing keepalives while the agent works, tapback reactions,
//!   attachments (images, with or without a caption) and idempotency-key deduplication.

pub mod api;
pub mod balloon;
pub mod catch_up;
mod delivery;
pub mod event;
pub mod find_my;
pub mod format;
pub mod health;
mod late_files;
mod names;
pub mod outbound;
#[cfg(unix)]
mod push;
mod sent_row;
pub mod server;
pub mod webhook;

use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{Capabilities, ClientConfig, HealthPublisher, SenseClient};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use api::{BlueBubblesApi, BlueBubblesConfig, is_loopback_http_url};
pub use catch_up::CatchUp;
pub use format::{Bubble, Style, StyleRange, chunk_imessage, format_for_imessage, render_imessage};
pub use health::{
    SendHealth, SendHealthSnapshot, UNHEALTHY_CONSECUTIVE_FAILURES, WebhookRejection,
};
pub use outbound::{IMessageHandler, OutboundConfig, ShutdownSignal};
pub use server::WebhookServer;
pub use webhook::{InboundSink, Webhook, WebhookConfig};

pub const SENSE_ID: &str = "imessage";
pub const TRANSPORT: &str = "imessage";
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: true,
        typing: true,
        reactions: true,
        // A reply is sent once, complete: the typing indicator shows the agent is working.
        streaming_edits: false,
        // Attachments go out through BlueBubbles' attachment upload, before any caption.
        media_upload: true,
        voice_realtime: false,
        composed_ui: false,
        actions: vec![
            "channel.react".into(),
            "channel.edit".into(),
            "person.locate".into(),
            "person.vouch".into(),
            "place.people".into(),
        ],
    }
}

#[derive(Debug, Clone)]
pub struct IMessageConfig {
    pub listen: String,
    pub server_url: String,
    pub password: String,
    pub webhook_secret: String,
    pub staging_dir: PathBuf,
    pub allow_loopback_http: bool,
    pub max_attachment_bytes: u64,
    pub request_timeout: Duration,
    pub catch_up_every: Duration,
    pub outbound: OutboundConfig,
}

impl IMessageConfig {
    pub fn new(
        listen: &str,
        server_url: &str,
        password: &str,
        webhook_secret: &str,
        staging_dir: PathBuf,
    ) -> Self {
        Self {
            listen: listen.into(),
            server_url: server_url.into(),
            password: password.into(),
            webhook_secret: webhook_secret.into(),
            staging_dir,
            allow_loopback_http: is_loopback_http_url(server_url),
            // A minute of iPhone video is tens of megabytes.
            max_attachment_bytes: 100 * 1024 * 1024,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            // #5198, 2026-12-29: 500 ms discovery plus the existing 1 s confirmation
            // leaves 500 ms of the 2 s arrival budget for requests and scheduling; estimate.
            catch_up_every: Duration::from_millis(500),
            outbound: OutboundConfig::default(),
        }
    }
}

pub struct IMessageSense {
    client: Arc<SenseClient>,
    server: Option<WebhookServer>,
    handler: Arc<IMessageHandler>,
    send_health: Arc<SendHealth>,
    shutdown: Arc<ShutdownSignal>,
    upkeep: Option<std::thread::JoinHandle<()>>,
    catch_up: Option<std::thread::JoinHandle<()>>,
    late_files: Option<std::thread::JoinHandle<()>>,
    #[cfg(unix)]
    local_push: bool,
}

/// The address BlueBubbles posts to: the webhook server's, on loopback when it listens on every
/// interface, with the shared secret.
fn webhook_url(addr: SocketAddr, secret: &str) -> String {
    let host = if addr.ip().is_unspecified() {
        SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), addr.port())
    } else {
        addr
    };
    let secret: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
    format!("http://{host}/webhook?secret={secret}")
}

impl IMessageSense {
    pub fn start(
        cfg: IMessageConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<IMessageSense> {
        let send_health = Arc::new(SendHealth::kept_in(
            cfg.staging_dir.join("send-health.json"),
        ));
        send_health.register_secret(&cfg.password);
        send_health.register_secret(&cfg.webhook_secret);
        let api = Arc::new(
            BlueBubblesApi::with_send_health(
                BlueBubblesConfig {
                    base_url: cfg.server_url.clone(),
                    password: cfg.password.clone(),
                    allow_loopback_http: cfg.allow_loopback_http,
                    timeout: cfg.request_timeout,
                },
                Arc::clone(&send_health),
            )
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
            .with_chat_names(cfg.staging_dir.join("chat-names.json")),
        );
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(
            IMessageHandler::new(
                Arc::clone(&api),
                cfg.outbound.clone(),
                Arc::clone(&telemetry),
                Arc::clone(&shutdown),
            )
            .with_delivery_dir(cfg.staging_dir.clone()),
        );
        handler.open_delivery_book();
        let mut client_config = ClientConfig::new(SENSE_ID, sense_token, capabilities());
        client_config.require_outbound_recovery = true;
        client_config.chats_beside = true;
        let client = Arc::new(SenseClient::start(
            client_config,
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        let webhook = Arc::new(Webhook::new(
            WebhookConfig {
                secret: cfg.webhook_secret.clone(),
                staging_dir: cfg.staging_dir.clone(),
                max_attachment_bytes: cfg.max_attachment_bytes,
            },
            api,
            Arc::clone(&client) as Arc<dyn InboundSink>,
            telemetry,
        ));
        let server =
            WebhookServer::start(&cfg.listen, Arc::clone(&webhook), Arc::clone(&send_health))?;
        handler.set_webhook_url(webhook_url(server.local_addr(), &cfg.webhook_secret));
        // On a thread of its own, so a slow download holds up nothing else.
        let late_files = {
            let webhook = Arc::clone(&webhook);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                // One file at a time, so a stop waits for one download at most.
                let mut pause = Duration::from_secs(1);
                while !shutdown.wait(pause) {
                    let more = webhook.fetch_late(ouro_sense_sdk::now_ms());
                    pause = Duration::from_secs(u64::from(!more));
                }
            })
        };
        let catch_up = {
            let mut catch_up = CatchUp::new(webhook);
            let shutdown = Arc::clone(&shutdown);
            let health = Arc::clone(&send_health);
            let publisher = HealthPublisher::new();
            publisher.attach(&client);
            std::thread::spawn(move || {
                let mut delay = cfg.catch_up_every;
                while !shutdown.wait(delay) {
                    delay = catch_up.poll(
                        ouro_sense_sdk::now_ms(),
                        cfg.catch_up_every,
                        health.apple_push() == Some("retrying"),
                    );
                    publisher.publish(|| catch_up.problem());
                }
            })
        };
        let upkeep = {
            let handler = Arc::clone(&handler);
            let shutdown = Arc::clone(&shutdown);
            let client_weak = Arc::downgrade(&client);
            std::thread::spawn(move || {
                let mut last_reconnects = 0u64;
                while !shutdown.wait(Duration::from_millis(500)) {
                    if let Some(c) = client_weak.upgrade() {
                        let reconnects = c.counters().get("reconnects").copied().unwrap_or(0);
                        // Not `health()`: a BlueBubbles problem is an error there too, and says
                        // nothing about the turn that is typing.
                        let connected = c.wait_connected(Duration::ZERO);
                        if !connected || reconnects > last_reconnects {
                            last_reconnects = reconnects;
                            handler.stop_all_typing();
                        }
                    }
                    handler.tick(ouro_sense_sdk::now_ms());
                }
            })
        };
        Ok(IMessageSense {
            client,
            server: Some(server),
            handler,
            send_health,
            shutdown,
            upkeep: Some(upkeep),
            catch_up: Some(catch_up),
            late_files: Some(late_files),
            #[cfg(unix)]
            local_push: cfg!(target_os = "macos") && is_loopback_http_url(&cfg.server_url),
        })
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().map(WebhookServer::local_addr)
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    pub fn handler(&self) -> &IMessageHandler {
        &self.handler
    }

    pub fn send_health(&self) -> &Arc<SendHealth> {
        &self.send_health
    }

    pub fn wait_for_shutdown(&self) {
        #[cfg(unix)]
        if self.local_push {
            push::monitor(&self.shutdown, &self.send_health);
            return;
        }
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    pub fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.stop();
        }
        find_my::stop();
        self.handler.stop_all_typing();
        self.handler.flush_all();
        self.shutdown.trigger();
        for t in [
            self.upkeep.take(),
            self.catch_up.take(),
            self.late_files.take(),
        ]
        .into_iter()
        .flatten()
        {
            let _ = t.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bluebubbles_posts_to_loopback_with_the_secret_encoded() {
        let any: std::net::SocketAddr = "0.0.0.0:18790".parse().unwrap();
        assert_eq!(
            super::webhook_url(any, "a b&c"),
            "http://127.0.0.1:18790/webhook?secret=a+b%26c"
        );
        let one: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(
            super::webhook_url(one, "s"),
            "http://127.0.0.1:9/webhook?secret=s"
        );
    }
}
