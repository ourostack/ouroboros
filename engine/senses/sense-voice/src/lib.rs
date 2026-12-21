//! Voice sense (`sense-voice`): phone calls over Twilio Media Streams, with OpenAI Realtime as
//! the call's ears and voice, built strictly on `ouro-sense-sdk` and `ouro-voice-sense`.
//!
//! Places calls (`voice_place_call`) that land on the same media path as incoming ones, wires
//! typed Sense Protocol host->plugin call-control frames (`voice_pass`, `voice_send_dtmf`,
//! `voice_end_call`, `response.cancel`), enforces PSTN caller-ID trust ceilings and single-use
//! call admission tokens, serves audio artifacts strictly path-confined with per-call HMAC auth,
//! and produces post-call transcript summaries.
//!
//! The sense is only as capable as its media actuator ([`CallControlSink`]). With a live one
//! ([`bridge::TwilioRealtimeBridge`]) it declares realtime voice and the call-control actions.
//! Without one ([`UnconfiguredCallControl`]) it declares neither, reports `needs_config` naming
//! what is missing, refuses incoming calls, and answers speech and call control with
//! `unavailable`.

pub mod bridge;
pub mod dial;
pub mod handler;
pub mod http;
pub mod media_stream;
pub mod realtime;
pub mod server;
pub mod twilio;

use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{Capabilities, ClientConfig, HealthStatus, SenseClient, now_ms};
use ouro_voice_sense::auth::PendingCallRegistry;
use ouro_voice_sense::control::voice_action_capabilities;
use ouro_voice_sense::floor::BargeInConfig;
use ouro_voice_sense::reconnect::ReconnectConfig;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub use handler::{
    ActiveCallState, CallControlSink, CallLeg, ModelEvents, NO_MEDIA_ACTUATOR, PromptDelivery,
    ShutdownSignal, TranscriptionRecovery, UnconfiguredCallControl, VoiceHandler,
    media_unavailable,
};
pub use server::VoiceHttpServer;

pub const SENSE_ID: &str = "voice";
pub const TRANSPORT_PSTN: &str = "voice_pstn";

/// How often an unconfigured sense re-asserts `needs_config`. The SDK reports `ready` after
/// every handshake; this corrects it long before the next heartbeat carries it to the host.
const HEALTH_UPKEEP_INTERVAL: Duration = Duration::from_millis(100);

/// What the sense promises the host. Realtime voice and the call-control actions are declared
/// only with a live media actuator, so the host is never offered what the sense cannot do.
pub fn capabilities(media_live: bool) -> Capabilities {
    Capabilities {
        threading: false,
        typing: false,
        reactions: false,
        streaming_edits: false,
        media_upload: false,
        voice_realtime: media_live,
        composed_ui: false,
        actions: if media_live {
            voice_action_capabilities()
        } else {
            Vec::new()
        },
    }
}

/// The health detail while no live media actuator is attached: what is missing (`reason`), and
/// what that means for callers and for the agent.
pub fn unconfigured_health_detail(reason: &str) -> String {
    format!("{reason}: calls are refused, and speech and call control return unavailable")
}

#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub agent_id: String,
    pub listen: String,
    pub public_base_url: String,
    pub twilio_auth_token: String,
    pub audio_root_dir: PathBuf,
    pub max_audio_bytes: usize,
    pub barge_in: BargeInConfig,
    pub reconnect: ReconnectConfig,
}

impl VoiceConfig {
    pub fn new(
        agent_id: &str,
        listen: &str,
        public_base_url: &str,
        twilio_auth_token: &str,
        audio_root_dir: PathBuf,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            listen: listen.into(),
            public_base_url: public_base_url.into(),
            twilio_auth_token: twilio_auth_token.into(),
            audio_root_dir,
            max_audio_bytes: 10 * 1024 * 1024,
            barge_in: BargeInConfig::default(),
            reconnect: ReconnectConfig::default(),
        }
    }
}

pub struct VoiceSense {
    client: Arc<SenseClient>,
    handler: Arc<VoiceHandler>,
    pending: Arc<PendingCallRegistry>,
    server: Option<VoiceHttpServer>,
    shutdown: Arc<ShutdownSignal>,
    health_upkeep: Option<JoinHandle<()>>,
}

impl VoiceSense {
    pub fn start(
        cfg: VoiceConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let media_live = control.media_actuator().is_some();
        let reason = control.unconfigured_reason();
        let pending = Arc::new(PendingCallRegistry::new(512));
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(VoiceHandler::new(
            &cfg.public_base_url,
            cfg.barge_in,
            cfg.reconnect,
            control,
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
        ));
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities(media_live)),
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        let server = VoiceHttpServer::start(
            cfg,
            Arc::clone(&pending),
            Arc::clone(&handler),
            Arc::clone(&client),
            Arc::clone(&telemetry),
        )?;
        let health_upkeep = (!media_live).then(|| {
            let detail = unconfigured_health_detail(&reason);
            telemetry.emit(
                TelemetryEvent::new("sense_voice", "media_unconfigured", Level::Warn, now_ms())
                    .attr("detail", detail.as_str()),
            );
            let client = Arc::downgrade(&client);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || hold_unconfigured_health(&client, &shutdown, &detail))
        });
        Ok(Self {
            client,
            handler,
            pending,
            server: Some(server),
            shutdown,
            health_upkeep,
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
        if let Some(t) = self.health_upkeep.take() {
            let _ = t.join();
        }
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.shutdown();
        }
    }
}

/// Keeps an unconfigured sense reporting `needs_config` with `detail` until shutdown, putting it
/// back after each (re)connection, which the SDK reports as `ready`.
fn hold_unconfigured_health(client: &Weak<SenseClient>, shutdown: &ShutdownSignal, detail: &str) {
    loop {
        let Some(c) = client.upgrade() else {
            return;
        };
        if c.health().0 == HealthStatus::Ready {
            c.set_health(HealthStatus::NeedsConfig, Some(detail));
        }
        drop(c);
        if shutdown.wait(HEALTH_UPKEEP_INTERVAL) {
            return;
        }
    }
}
