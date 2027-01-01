//! Voice sense (`sense-voice`): phone calls over Twilio Media Streams, with OpenAI Realtime as
//! the call's ears and, unless a speech model reads the replies, its voice, built strictly on `ouro-sense-sdk` and `ouro-voice-sense`.
//!
//! Places calls (`voice_place_call`) that land on the same media path as incoming ones, wires
//! typed Sense Protocol host->plugin call-control frames (`voice_pass`, `voice_send_dtmf`,
//! `voice_end_call`, `response.cancel`), enforces PSTN caller-ID trust ceilings and single-use
//! call admission tokens, and serves audio artifacts strictly path-confined with per-call HMAC
//! auth.
//!
//! The sense is only as capable as its media actuator ([`CallControlSink`]). With a live one
//! ([`bridge::TwilioRealtimeBridge`]) it declares realtime voice and the call-control actions.
//! Without one ([`UnconfiguredCallControl`]) it declares neither, reports `needs_config`, or
//! `error` when a service is out of reach, naming what is wrong, refuses incoming calls, and
//! answers speech and call control with `unavailable`.

pub mod bridge;
pub mod dial;
pub mod echo;
pub mod handler;
pub mod http;
pub mod media_stream;
mod numbers;
pub mod opening;
mod outbox;
pub mod realtime;
pub mod server;
pub mod speech;
mod talk;
pub mod twilio;

use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{ActionName, Capabilities, ClientConfig, HealthStatus, SenseClient, now_ms};
use ouro_voice_sense::auth::PendingCallRegistry;
use ouro_voice_sense::control::voice_action_capabilities;
use ouro_voice_sense::reconnect::ReconnectConfig;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

pub use handler::{
    ActiveCallState, CallControlSink, CallLeg, ModelEvents, NO_MEDIA_ACTUATOR, ShutdownSignal,
    UnconfiguredCallControl, VoiceHandler, media_unavailable,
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

/// [`capabilities`], with following a call when the model behind `control` may hold one by itself.
pub(crate) fn capabilities_of(control: &dyn CallControlSink) -> Capabilities {
    let mut can = capabilities(control.media_actuator().is_some());
    if control.talks() {
        // No call shows a card. The host only sends one, rather than words like any other, to a
        // sense that takes them, and then it can hear that nobody on this call could answer it.
        can.composed_ui = true;
        can.actions.push(ActionName::VoiceFollow.as_str().into());
    }
    can
}

/// Twilio sends sound all through a call, so this long without any is unusual. Chosen by the agent
/// on issue 5606 on 2026-12-31; a guess: long enough for a network to recover.
const LINE_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub agent_id: String,
    pub listen: String,
    pub public_base_url: String,
    pub twilio_auth_token: String,
    pub audio_root_dir: PathBuf,
    pub max_audio_bytes: usize,
    pub reconnect: ReconnectConfig,
    /// What a call to the agent is answered with, before any turn. Without it, a turn answers.
    pub greeting: Option<String>,
    /// How long a call's stream can bring nothing before it is asked whether it is still there,
    /// and then how long it has to answer.
    pub line_wait: Duration,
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
            reconnect: ReconnectConfig::default(),
            greeting: None,
            line_wait: LINE_WAIT,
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
        let listener = TcpListener::bind(&cfg.listen)
            .map_err(|e| std::io::Error::other(format!("bind {}: {e}", cfg.listen)))?;
        Self::start_on(listener, cfg, sense_token, host, control, telemetry)
    }

    /// Starts Voice on an already-bound listener.
    pub fn start_on(
        listener: TcpListener,
        cfg: VoiceConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<Self> {
        let media_live = control.media_actuator().is_some();
        let can = capabilities_of(&*control);
        // `/audio/` serves nothing but audio, and only by signed link.
        let unreached = cfg.audio_root_dir.join("unreached");
        let pending = Arc::new(PendingCallRegistry::new(512));
        let shutdown = Arc::new(ShutdownSignal::default());
        let handler = Arc::new(VoiceHandler::new(
            &cfg.public_base_url,
            cfg.reconnect,
            control,
            Arc::clone(&telemetry),
            Arc::clone(&shutdown),
        ));
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, can),
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        handler.belongs_to(&cfg.agent_id);
        if let Some(greeting) = &cfg.greeting {
            handler.get_ready(greeting);
        }
        // Before any call can come in, so that none of its words are only in memory.
        let left = handler.keep_in(unreached);
        let server = VoiceHttpServer::start_on(
            listener,
            cfg,
            Arc::clone(&pending),
            Arc::clone(&handler),
            Arc::clone(&client),
            Arc::clone(&telemetry),
        )?;
        handler.resume(&client, left);
        let health_upkeep = (!media_live).then(|| {
            let (status, detail) = handler.down_health();
            telemetry.emit(
                TelemetryEvent::new("sense_voice", "media_unconfigured", Level::Warn, now_ms())
                    .attr("detail", detail.as_str()),
            );
            let client = Arc::downgrade(&client);
            let shutdown = Arc::clone(&shutdown);
            std::thread::spawn(move || hold_down_health(&client, &shutdown, status, &detail))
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

    pub fn client(&self) -> &Arc<SenseClient> {
        &self.client
    }

    pub fn handler(&self) -> &Arc<VoiceHandler> {
        &self.handler
    }

    pub fn pending(&self) -> &Arc<PendingCallRegistry> {
        &self.pending
    }

    /// Waits up to `for_up_to` for the host to shut the sense down, and says whether it did.
    pub fn shut_down(&self, for_up_to: Duration) -> bool {
        self.shutdown.wait(for_up_to)
    }

    /// Runs until the host shuts the sense down, or whatever started this process ends it with a
    /// signal, as a restart does. Either way it stops as [`Self::stop`] does.
    pub fn run(self) {
        self.run_and_say(|| {});
    }

    /// [`Self::run`], calling `listening` as soon as a signal would stop it that way.
    pub fn run_and_say(self, listening: impl FnOnce()) {
        let told = signals::watch();
        listening();
        while !self.shutdown.wait(Duration::from_millis(100)) {
            if told.load(Ordering::SeqCst) != 0 {
                break;
            }
        }
        self.stop();
        signals::end_by(told.load(Ordering::SeqCst));
    }

    /// Ends the calls going on, each with a word to the caller, then the sense.
    pub fn stop(mut self) {
        // A restart brings the host back first, while the sense may still wait to try it again.
        self.client.hurry();
        self.handler.end_lines();
        if let Some(s) = self.server.take() {
            s.stop();
        }
        // While the host can still be told.
        self.handler.tell_every_end(&self.client);
        self.shutdown.trigger();
        if let Some(t) = self.health_upkeep.take() {
            let _ = t.join();
        }
        self.client.shutdown();
        self.handler.wait_delivered();
    }
}

/// The signals that ask the sense to end.
mod signals {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    /// Holds the signal once one came. A second one ends the process at once.
    pub fn watch() -> Arc<AtomicUsize> {
        let told = Arc::new(AtomicUsize::new(0));
        #[cfg(unix)]
        {
            use signal_hook::consts::{SIGINT, SIGTERM};
            use signal_hook::flag;
            let again = Arc::new(std::sync::atomic::AtomicBool::new(false));
            for signal in [SIGTERM, SIGINT] {
                // In this order, so the first one only sets the flag. One that can't be watched
                // ends the process as it would have.
                let _ = flag::register_conditional_default(signal, Arc::clone(&again))
                    .and_then(|_| flag::register(signal, Arc::clone(&again)))
                    .and_then(|_| {
                        flag::register_usize(
                            signal,
                            Arc::clone(&told),
                            signal.unsigned_abs() as usize,
                        )
                    });
            }
        }
        told
    }

    /// Ends the process by `signal`, so whoever sent it sees what it asked for.
    pub fn end_by(signal: usize) {
        #[cfg(unix)]
        if let Some(signal) = i32::try_from(signal).ok().filter(|signal| *signal != 0) {
            let _ = signal_hook::low_level::emulate_default_handler(signal);
        }
        #[cfg(not(unix))]
        let _ = signal;
    }
}

/// Keeps a sense with no media plane reporting `status` and `detail` until shutdown, putting them
/// back after each (re)connection, which the SDK reports as `ready`.
fn hold_down_health(
    client: &Weak<SenseClient>,
    shutdown: &ShutdownSignal,
    status: HealthStatus,
    detail: &str,
) {
    loop {
        let Some(c) = client.upgrade() else {
            return;
        };
        if c.health().0 == HealthStatus::Ready {
            c.set_health(status, Some(detail));
        }
        drop(c);
        if shutdown.wait(HEALTH_UPKEEP_INTERVAL) {
            return;
        }
    }
}
