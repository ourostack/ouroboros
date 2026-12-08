//! Voice sense (`sense-voice`): thin Twilio Media Streams and OpenAI Realtime SIP transport
//! adapter built strictly on `ouro-sense-sdk` and `ouro-voice-sense`.
//!
//! Wires typed Sense Protocol host->plugin call-control frames (`voice_pass`, `voice_send_dtmf`,
//! `voice_end_call`, `response.cancel`), enforces PSTN caller-ID trust ceilings and single-use
//! call admission tokens, serves audio artifacts strictly path-confined with per-call HMAC auth,
//! and produces post-call transcript summaries.

pub mod handler;
pub mod server;
pub mod sip;
pub mod twilio;

use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{Capabilities, ClientConfig, SenseClient};
use ouro_voice_sense::auth::PendingCallRegistry;
use ouro_voice_sense::control::voice_action_capabilities;
use ouro_voice_sense::floor::BargeInConfig;
use ouro_voice_sense::reconnect::ReconnectConfig;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use handler::{
    ActiveCallState, CallControlSink, NullCallControl, ShutdownSignal, VoiceHandler,
};
pub use server::VoiceHttpServer;

pub const SENSE_ID: &str = "voice";
pub const TRANSPORT_PSTN: &str = "voice_pstn";
pub const TRANSPORT_SIP: &str = "voice_sip";

pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: false,
        typing: false,
        reactions: false,
        streaming_edits: false,
        media_upload: false,
        voice_realtime: true,
        composed_ui: false,
        actions: voice_action_capabilities(),
    }
}

#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub agent_id: String,
    pub listen: String,
    pub public_base_url: String,
    pub twilio_auth_token: String,
    pub openai_webhook_secret: String,
    pub audio_root_dir: PathBuf,
    pub max_audio_bytes: usize,
    pub barge_in: BargeInConfig,
    pub reconnect: ReconnectConfig,
    pub sip_uri: Option<String>,
}

impl VoiceConfig {
    pub fn new(
        agent_id: &str,
        listen: &str,
        public_base_url: &str,
        twilio_auth_token: &str,
        openai_webhook_secret: &str,
        audio_root_dir: PathBuf,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            listen: listen.into(),
            public_base_url: public_base_url.into(),
            twilio_auth_token: twilio_auth_token.into(),
            openai_webhook_secret: openai_webhook_secret.into(),
            audio_root_dir,
            max_audio_bytes: 10 * 1024 * 1024,
            barge_in: BargeInConfig::default(),
            reconnect: ReconnectConfig::default(),
            sip_uri: None,
        }
    }
}

pub struct VoiceSense {
    client: Arc<SenseClient>,
    handler: Arc<VoiceHandler>,
    pending: Arc<PendingCallRegistry>,
    server: Option<VoiceHttpServer>,
    shutdown: Arc<ShutdownSignal>,
}

impl VoiceSense {
    pub fn start(
        cfg: VoiceConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let pending = Arc::new(PendingCallRegistry::new(512));
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(VoiceHandler::new(
            cfg.barge_in,
            cfg.reconnect,
            control,
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
        ));
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        let server = VoiceHttpServer::start(
            cfg,
            Arc::clone(&pending),
            Arc::clone(&handler),
            Arc::clone(&client),
            telemetry,
        )?;
        Ok(Self {
            client,
            handler,
            pending,
            server: Some(server),
            shutdown,
        })
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.server.as_ref().map(VoiceHttpServer::local_addr)
    }

    pub fn client(&self) -> &SenseClient {
        &self.client
    }

    pub fn handler(&self) -> &Arc<VoiceHandler> {
        &self.handler
    }

    pub fn pending(&self) -> &Arc<PendingCallRegistry> {
        &self.pending
    }

    pub fn wait_for_shutdown(&self) {
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    pub fn stop(mut self) {
        if let Some(s) = self.server.take() {
            s.stop();
        }
        self.shutdown.trigger();
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}
