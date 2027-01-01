//! Telegram Bot API sense (`sense-telegram`): thin webhook / long-polling transport adapter
//! built strictly on `ouro-sense-sdk` and `ouro-chat-sense` with zero internal core imports.

pub mod api;
pub mod files;
pub mod outbound;
mod sent;
pub mod update;
pub mod webhook;

use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{Capabilities, ClientConfig, HealthPublisher, OffsetFile, SenseClient};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub use api::{TelegramApi, TelegramApiConfig};
pub use outbound::{OutboundConfig, ShutdownSignal, TelegramHandler};
pub use webhook::{InboundSink, Webhook, WebhookServer};

pub const SENSE_ID: &str = "telegram";
pub const TRANSPORT: &str = "telegram";
pub const DEFAULT_API_ROOT: &str = "https://api.telegram.org";

pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: true,
        typing: true,
        reactions: true,
        streaming_edits: true,
        media_upload: true,
        voice_realtime: false,
        composed_ui: true,
        actions: vec![
            "channel.react".into(),
            "channel.edit".into(),
            "channel.delete".into(),
            "channel.pin".into(),
        ],
    }
}

#[derive(Debug, Clone)]
pub enum IngressMode {
    Webhook {
        listen: String,
        webhook_secret: String,
    },
    LongPoll {
        offset_file: PathBuf,
        poll_timeout_secs: u64,
    },
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub api_root: String,
    pub mode: IngressMode,
    pub allow_loopback_http: bool,
    /// Where files people send are kept: under the agent's `state/senses`, or the host won't open
    /// them. `staging` beside the offset file without it.
    pub staging_dir: Option<PathBuf>,
    pub outbound: OutboundConfig,
}

impl TelegramConfig {
    pub fn webhook(bot_token: &str, listen: &str, webhook_secret: &str) -> Self {
        Self {
            bot_token: bot_token.into(),
            api_root: DEFAULT_API_ROOT.into(),
            mode: IngressMode::Webhook {
                listen: listen.into(),
                webhook_secret: webhook_secret.into(),
            },
            allow_loopback_http: false,
            staging_dir: None,
            outbound: OutboundConfig::default(),
        }
    }

    pub fn long_poll(bot_token: &str, offset_file: PathBuf) -> Self {
        Self {
            bot_token: bot_token.into(),
            api_root: DEFAULT_API_ROOT.into(),
            mode: IngressMode::LongPoll {
                offset_file,
                poll_timeout_secs: 20,
            },
            allow_loopback_http: false,
            staging_dir: None,
            outbound: OutboundConfig::default(),
        }
    }
}

pub struct TelegramSense {
    client: Arc<SenseClient>,
    server: Option<WebhookServer>,
    poller: Option<std::thread::JoinHandle<()>>,
    poll_stop: Arc<AtomicBool>,
    handler: Arc<TelegramHandler>,
    shutdown: Arc<ShutdownSignal>,
    upkeep: Option<std::thread::JoinHandle<()>>,
}

impl TelegramSense {
    pub fn start(
        cfg: TelegramConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<TelegramSense> {
        let api = Arc::new(
            TelegramApi::new(TelegramApiConfig {
                api_root: cfg.api_root.clone(),
                bot_token: cfg.bot_token.clone(),
                allow_loopback_http: cfg.allow_loopback_http,
                timeout: Duration::from_secs(30),
            })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?,
        );
        let shutdown = Arc::new(ShutdownSignal::default());
        let mut outbound = cfg.outbound.clone();
        if let (None, IngressMode::LongPoll { offset_file, .. }) = (&outbound.sent_file, &cfg.mode)
        {
            outbound.sent_file = Some(sent::beside(offset_file));
        }
        if outbound.sent_file.is_none() {
            telemetry.emit(
                TelemetryEvent::new(
                    "sense_telegram",
                    "sent_not_kept",
                    Level::Warn,
                    ouro_sense_sdk::now_ms(),
                )
                .attr(
                    "fix",
                    "pass --sent-file, or a restart can send a message twice",
                ),
            );
        }
        let staging_dir = cfg.staging_dir.clone().or(match &cfg.mode {
            IngressMode::LongPoll { offset_file, .. } => Some(files::beside(offset_file)),
            IngressMode::Webhook { .. } => None,
        });
        let handler = Arc::new(TelegramHandler::new(
            Arc::clone(&api),
            outbound,
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
        ));
        let mut client_cfg = ClientConfig::new(SENSE_ID, sense_token, capabilities());
        client_cfg.chats_beside = true;
        let client = Arc::new(SenseClient::start(
            client_cfg,
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        let poll_stop = Arc::new(AtomicBool::new(false));
        let files = files::Files::new(
            Arc::clone(&api),
            staging_dir,
            Arc::clone(&telemetry),
            Arc::clone(&poll_stop),
        );
        let (server, poller) = match cfg.mode {
            IngressMode::Webhook {
                listen,
                webhook_secret,
            } => {
                let hook = Arc::new(Webhook::new(
                    webhook_secret,
                    Arc::clone(&api),
                    Arc::clone(&handler),
                    files,
                    Arc::clone(&client) as Arc<dyn InboundSink>,
                    Arc::clone(&telemetry),
                ));
                (Some(WebhookServer::start(&listen, hook)?), None)
            }
            IngressMode::LongPoll {
                offset_file,
                poll_timeout_secs,
            } => {
                let store = OffsetFile::new(offset_file);
                let stop_flag = Arc::clone(&poll_stop);
                let sink = Arc::clone(&client) as Arc<dyn InboundSink>;
                let api_p = Arc::clone(&api);
                let handler_p = Arc::clone(&handler);
                let tele_p = Arc::clone(&telemetry);
                let health = HealthPublisher::new();
                health.attach(&client);
                let thread = std::thread::spawn(move || {
                    webhook::run_poll_loop(
                        &stop_flag,
                        &store,
                        &api_p,
                        &handler_p,
                        &files,
                        &sink,
                        &tele_p,
                        poll_timeout_secs,
                        &|problem| health.publish(|| problem),
                    );
                });
                (None, Some(thread))
            }
        };
        let upkeep = {
            let handler = Arc::clone(&handler);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || {
                while !shutdown.wait(Duration::from_millis(500)) {
                    handler.tick(ouro_sense_sdk::now_ms());
                }
            })
        };
        Ok(TelegramSense {
            client,
            server,
            poller,
            poll_stop,
            handler,
            shutdown,
            upkeep: Some(upkeep),
        })
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().map(WebhookServer::local_addr)
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    pub fn handler(&self) -> &TelegramHandler {
        &self.handler
    }

    pub fn wait_for_shutdown(&self) {
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    pub fn stop(mut self) {
        self.poll_stop.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            server.stop();
        }
        if let Some(poller) = self.poller.take() {
            let _ = poller.join();
        }
        self.handler.flush_all();
        self.shutdown.trigger();
        if let Some(t) = self.upkeep.take() {
            let _ = t.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}
