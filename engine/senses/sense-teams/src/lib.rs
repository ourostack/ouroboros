//! Microsoft Teams sense: a Bot Framework webhook and outbound client that speak Sense
//! Protocol v1, so Teams reaches the agent exactly like any other sense.
//!
//! # Scope
//!
//! * **Inbound.** `POST /api/messages` verifies the Bot Framework JWT (RS256 against an
//!   injectable [`jwt::KeySource`]; `iss`, `aud`, `exp`/`nbf` with leeway, and the `serviceurl`
//!   claim must equal the activity's `serviceUrl`), optionally checks the tenant, then turns
//!   the activity into an `InboundParams`: text with the bot's own mention stripped, reactions
//!   as `Reaction` blocks, card button presses as `ApprovalAnswer` blocks (checked against the
//!   card this sense sent, so the answer is the button's own), and file/image attachments
//!   staged to disk (size cap, media-type allowlist, never a raw URL forwarded). Identity is
//!   only `transport = "teams"` plus the sender's AAD object id (or Teams user id); the sense
//!   never claims trust or a friend.
//! * **Threads.** A channel post belongs to the thread of its root message
//!   (`channelData.replyChain.id`, else `replyToId`). A chat, one-on-one or group, is one
//!   conversation: a quoted or in-thread reply stays in it and carries the message it answers
//!   as `transport_meta.reply_to` (id, and for a quote its text and author), so quoting never
//!   starts a new session.
//! * **Outbound.** Messages are Markdown-chunked for Teams. A reply is streamed the way
//!   Teams streams: `streaminfo` activities that each repeat what is on screen and add to it,
//!   about one a second, then the finished message. Words on screen never change; if Teams
//!   refuses or ends a stream, the final text still arrives whole. Composed UI becomes an
//!   Adaptive Card 1.5 sent on its own (numbered plain-text options as its `fallbackText`, a
//!   one-line `summary`, and typing a number still answers). A replay returns the original
//!   receipt or resumes after the last confirmed part. A lost answer to a new post leaves it
//!   `UNCONFIRMED`: the host tells the agent instead of retrying or posting the whole reply.
//!   Only the part carrying a card is shown again in doubt. A lost stream opening stops
//!   further previews in this process. If it matches the first part of the final exactly,
//!   the agent hears of the uncertainty instead of a repeat or an orphaned continuation.
//!   A restart before the final loses a preview without an id; the answer still goes out.
//! * **Pictures.** Each goes out as its own message under the text, inside the request, made
//!   small enough for Teams to show (see `picture.rs`). Teams splits a message with words and a
//!   picture in two anyway, and this way a refused picture takes no words with it.
//! * **Retries.** DNS and connection setup failures precede submission. HTTP 408 means an
//!   incomplete request (RFC 9110, 15.5.9), 425 refuses early data (RFC 8470, 5.2), and 429
//!   throttles. These stay retryable, unlike a timeout waiting for a response.
//!   [Teams' retry guidance](https://learn.microsoft.com/en-us/microsoftteams/platform/bots/how-to/rate-limit)
//!   includes 502/504 but does not guarantee the post was not applied. A gateway can lose
//!   the answer after acceptance. `Retry-After` says when, not whether, to retry. Treat every
//!   5xx on creation as uncertain (RFC 9110, 9.2.2), giving up automatic recovery from a
//!   genuine 503 to avoid duplicates. Edits and closes name an existing id and keep their retries.
//! * **Backpressure.** A saturated host answers Teams with 429 and `Retry-After`.
//! * **Nothing answered 200 is lost.** Teams sends nothing again after a 200, and
//!   [doesn't promise to after a 503](https://learn.microsoft.com/en-us/azure/reliability/reliability-ai-bot-service),
//!   so a message with files, and any message while the host is away, is on disk before its 200
//!   (`<staging>/.waiting/`). It stays there until the host has it or refuses it for good,
//!   however long that takes, and the next start takes up what is left. The host's journal knows
//!   a message handed over twice. A file that can't be fetched is asked for again for up to a
//!   minute.
//! * **Health.** `GET /health`, for callers on this machine only, reports whether the host link
//!   is up, how many conversation references persist, consecutive send failures, when a send
//!   last worked and when Teams last got through, and how many webhook deliveries were turned
//!   away with the last one's status, path and reason, scrubbed of secrets. `200` while the link
//!   is up, sends work and the model provider doesn't refuse the agent's sign-in, `503`
//!   otherwise. It also names the bot app id the sense serves and the latest nonces sent with
//!   `X-Ouro-Probe` on a `GET` of the webhook, so the daemon can prove its public address reaches
//!   this sense before it points the bot there.
//!
//! * **Who is let in.** With `--allowed-tenant` set, Teams is a closed channel: someone the agent
//!   has no record of is an acquaintance once this sense vouches for them (`person.vouch`),
//!   which it does for a one-on-one chat in an allowed tenant, and in a group chat or channel
//!   for a sender Teams says is a member from an allowed tenant. Anyone else, and everyone when
//!   no tenant is set, is a stranger, whose messages start no turn. The host answers them with
//!   one fixed line, once, when they write to the agent directly or address it in a group.
//!
//! # Limitations
//!
//! * What Teams reports as a guest's or an outside member's `tenantId` is not documented, so
//!   guests are told apart by `userRole` as well; neither has been seen on live traffic.
//! * A conversation's `serviceUrl` is learned from verified inbound activities. The references
//!   persist atomically to `--conversations-file`, or by default to
//!   `<state>/senses/teams/conversations.json`, `<state>` being `--state-dir` or the bundle
//!   state directory recognised from the daemon's canonical token or socket path (see
//!   [`resolve_conversations_file`]), and load on startup, so proactive messages work right
//!   after a restart. With no state location at all they stay in memory and the sense logs
//!   `conversations_not_persisted`.
//! * No outbound reactions (Bot Framework offers none for Teams), and no files but pictures: a
//!   file goes out only after the person accepts it on a consent card, which isn't built. A file
//!   that can't go is named with its type and size in a note under the text, and the agent is
//!   told which and why.
//! * Whether every Teams client shows a card message's `summary` in its notification is
//!   unverified.
//! * In a chat the agent answers at the top level unless it names a message, which posts to
//!   that message's `/activities/{id}`. Whether Teams shows that in the person's thread, for a
//!   reply's id as for the root's, is unverified.
//! * Redirects on attachment downloads are not followed, and removed reactions are ignored.
//! * Single process, in-memory dedupe: a restart forgets which webhook deliveries it has
//!   seen; the host's idempotency journal still dedupes them.
//! * While the sense itself restarts nothing listens, so a message sent in those moments
//!   arrives only if Teams sends it again.
//! * Bot Framework signing keys are verified by key id; per-channel endorsements are not
//!   checked.
//!
//! The plugin is configured only by arguments and files (see the `sense-teams` binary); it
//! reads no environment variables.

pub mod activity;
pub mod card;
pub mod connector;
mod emoji;
pub mod health;
pub mod hub;
pub mod inbound;
pub mod jwt;
mod ledger;
pub mod markdown;
pub mod outbound;
mod picture;
pub mod server;
mod smiley;
pub mod token;
mod waiting;
pub mod webhook;

use ouro_sense_sdk::telemetry::TelemetrySink;
use ouro_sense_sdk::transport::Connector;
use ouro_sense_sdk::{ActionName, Capabilities, ClientConfig, HealthStatus, SenseClient};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use connector::BotApi;
pub use health::{
    HealthReport, HealthSources, Probes, SendHealth, SendHealthSnapshot,
    UNHEALTHY_CONSECUTIVE_FAILURES, WebhookRejection,
};
pub use hub::{Hub, StoredConversationRef};
pub use inbound::{Stager, StagerConfig};
pub use jwt::{HttpKeySource, JwtValidator, KeySource, StaticKeySet};
pub use markdown::{DEFAULT_TEAMS_MAX_BYTES, chunk_markdown_bounded, chunk_teams_markdown};
pub use outbound::{OutboundConfig, ShutdownSignal, TeamsHandler};
pub use server::WebhookServer;
pub use token::{ClientCredentials, StaticToken, TokenProvider};
pub use webhook::{InboundSink, Reply, Webhook, WebhookConfig};

/// The sense id the host knows this plugin by.
pub const SENSE_ID: &str = "teams";

/// What this sense can honestly do.
pub fn capabilities() -> Capabilities {
    Capabilities {
        threading: true,
        typing: true,
        reactions: false,
        streaming_edits: true,
        media_upload: true,
        voice_realtime: false,
        composed_ui: true,
        actions: [ActionName::PersonVouch, ActionName::PlacePeople]
            .map(|action| action.as_str().into())
            .to_vec(),
    }
}

/// The default conversations file under a state directory:
/// `<state>/senses/teams/conversations.json`.
pub fn conversations_file_in(state_dir: &Path) -> PathBuf {
    state_dir
        .join("senses")
        .join(SENSE_ID)
        .join("conversations.json")
}

/// The agent bundle's `state/` directory, recognised from the daemon's canonical layout: the
/// sense token at `<state>/sense-tokens/<sense>.token`, or the host socket at
/// `<state>/sense.sock`. `None` when neither path follows that layout.
pub fn bundle_state_dir(token_file: Option<&Path>, socket: Option<&Path>) -> Option<PathBuf> {
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let state = |p: &Path| named(p, "state").then(|| p.to_path_buf());
    let from_token = token_file
        .and_then(Path::parent)
        .filter(|dir| named(dir, "sense-tokens"))
        .and_then(Path::parent)
        .and_then(state);
    from_token.or_else(|| {
        socket
            .filter(|s| named(s, "sense.sock"))
            .and_then(Path::parent)
            .and_then(state)
    })
}

/// Where conversation references persist: `--conversations-file` when given, else the
/// default under `--state-dir`, else the default under [`bundle_state_dir`]. `None` only when
/// no state location is known; references then live in memory only.
pub fn resolve_conversations_file(
    explicit: Option<&Path>,
    state_dir: Option<&Path>,
    token_file: Option<&Path>,
    socket: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    let state = match state_dir {
        Some(dir) => dir.to_path_buf(),
        None => bundle_state_dir(token_file, socket)?,
    };
    Some(conversations_file_in(&state))
}

pub struct TeamsConfig {
    pub app_id: String,
    pub listen: String,
    pub allowed_tenants: Vec<String>,
    pub staging_dir: PathBuf,
    /// JSON map file of known conversations, loaded on startup and updated atomically when
    /// verified inbound activities arrive; see [`resolve_conversations_file`]. `None` keeps
    /// them in memory only.
    pub conversations_file: Option<PathBuf>,
    /// Lets tests (and local emulators) use `http://127.0.0.1` service and file URLs.
    pub allow_loopback_http: bool,
    pub outbound: OutboundConfig,
    pub max_attachment_bytes: u64,
    /// Additional secrets (such as the Bot Framework app secret) to scrub from `/health` errors.
    pub redact_secrets: Vec<String>,
}

impl TeamsConfig {
    pub fn new(app_id: &str, listen: &str, staging_dir: PathBuf) -> Self {
        Self {
            app_id: app_id.into(),
            listen: listen.into(),
            allowed_tenants: vec![],
            staging_dir,
            conversations_file: None,
            allow_loopback_http: false,
            outbound: OutboundConfig::default(),
            max_attachment_bytes: 10 * 1024 * 1024,
            redact_secrets: vec![],
        }
    }
}

/// A running Teams sense: the protocol client, the webhook listener and the upkeep thread.
pub struct TeamsSense {
    client: Arc<SenseClient>,
    server: Option<WebhookServer>,
    webhook: Arc<Webhook>,
    handler: Arc<TeamsHandler>,
    send_health: Arc<SendHealth>,
    shutdown: Arc<ShutdownSignal>,
    upkeep: Option<std::thread::JoinHandle<()>>,
}

impl TeamsSense {
    /// Connects to the host, then starts listening for Teams.
    pub fn start(
        cfg: TeamsConfig,
        sense_token: &str,
        host: Arc<dyn Connector>,
        keys: Arc<dyn KeySource>,
        tokens: Arc<dyn TokenProvider>,
        telemetry: Arc<dyn TelemetrySink>,
    ) -> std::io::Result<TeamsSense> {
        let send_health = Arc::new(SendHealth::new());
        send_health.register_secret(sense_token);
        for secret in &cfg.redact_secrets {
            send_health.register_secret(secret);
        }
        let hub = Arc::new(match cfg.conversations_file.clone() {
            Some(path) => {
                Hub::with_conversations_file(path, cfg.allow_loopback_http, Some(&cfg.app_id))?
            }
            None => Hub::new(),
        });
        if hub.conversations_file().is_some() {
            hub::emit(
                telemetry.as_ref(),
                "conversations_loaded",
                ouro_sense_sdk::telemetry::Level::Info,
                &[("count", hub.persisted_count().into())],
            );
        } else {
            hub::emit(
                telemetry.as_ref(),
                "conversations_not_persisted",
                ouro_sense_sdk::telemetry::Level::Warn,
                &[(
                    "detail",
                    "no conversations file or state dir: proactive messages need a fresh \
                     inbound after every restart"
                        .into(),
                )],
            );
        }
        let api = Arc::new(BotApi::with_send_health(
            Arc::clone(&tokens),
            cfg.allow_loopback_http,
            Arc::clone(&send_health),
        ));
        let shutdown = Arc::new(ShutdownSignal::default());
        // Beside the conversations: a sense that keeps those keeps what it sent in them.
        let deliveries_file =
            (cfg.conversations_file.as_deref()).map(|file| file.with_file_name("deliveries.json"));
        let handler = Arc::new(
            TeamsHandler::new(
                Arc::clone(&hub),
                api,
                cfg.outbound.clone(),
                Arc::clone(&telemetry),
                Arc::clone(&shutdown),
            )
            .with_allowed_tenants(cfg.allowed_tenants.clone())
            .with_deliveries_file(deliveries_file),
        );
        let client = Arc::new(SenseClient::start(
            ClientConfig::new(SENSE_ID, sense_token, capabilities()),
            host,
            Arc::clone(&handler) as Arc<dyn ouro_sense_sdk::SenseHandler>,
            Arc::clone(&telemetry),
        ));
        send_health.publish_to(&client);
        let mut stager_cfg = StagerConfig::new(cfg.staging_dir.clone());
        stager_cfg.max_bytes = cfg.max_attachment_bytes;
        stager_cfg.allow_loopback_http = cfg.allow_loopback_http;
        let health = Arc::new(HealthSources {
            send: Arc::clone(&send_health),
            connected: {
                let client = Arc::downgrade(&client);
                Box::new(move || {
                    client
                        .upgrade()
                        .is_some_and(|c| c.wait_connected(Duration::ZERO))
                })
            },
            model_login_rejected: {
                let client = Arc::downgrade(&client);
                Box::new(move || client.upgrade().is_some_and(|c| c.model_login_rejected()))
            },
            persisted_routes: {
                let hub = Arc::clone(&hub);
                Box::new(move || hub.persisted_count())
            },
            app_id: cfg.app_id.clone(),
            probes: Probes::default(),
        });
        // Before it reads what an earlier process left, which takes no more messages once its port
        // is free.
        let listener = std::net::TcpListener::bind(&cfg.listen)?;
        let webhook = Arc::new(Webhook::new(
            JwtValidator::new(keys, &cfg.app_id),
            WebhookConfig {
                allowed_tenants: cfg.allowed_tenants.clone(),
                allow_loopback_http: cfg.allow_loopback_http,
            },
            hub,
            Arc::new(Stager::new(stager_cfg, tokens)),
            Arc::clone(&client) as Arc<dyn InboundSink>,
            telemetry,
        ));
        let server = WebhookServer::start_on(listener, Arc::clone(&webhook), health)?;
        let upkeep = {
            let handler = Arc::clone(&handler);
            let shutdown = Arc::clone(&shutdown);
            let client_weak = Arc::downgrade(&client);
            std::thread::spawn(move || {
                let mut last_reconnects = 0u64;
                while !shutdown.wait(Duration::from_millis(500)) {
                    if let Some(c) = client_weak.upgrade() {
                        let reconnects = c.counters().get("reconnects").copied().unwrap_or(0);
                        if c.health().0 == HealthStatus::Error || reconnects > last_reconnects {
                            last_reconnects = reconnects;
                            handler.stop_all_typing();
                        }
                    }
                    handler.tick(ouro_sense_sdk::now_ms());
                }
            })
        };
        Ok(TeamsSense {
            client,
            server: Some(server),
            webhook,
            handler,
            send_health,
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

    pub fn handler(&self) -> &TeamsHandler {
        &self.handler
    }

    pub fn send_health(&self) -> &Arc<SendHealth> {
        &self.send_health
    }

    /// Blocks until the host asks the plugin to shut down.
    pub fn wait_for_shutdown(&self) {
        while !self.shutdown.wait(Duration::from_secs(1)) {}
    }

    /// Stops listening, clears typing, settles open streams and disconnects from the host.
    pub fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.stop();
        }
        self.webhook.stop();
        self.handler.stop_all_typing();
        self.handler.flush_all();
        self.shutdown.trigger();
        if let Some(t) = self.upkeep.take() {
            let _ = t.join();
        }
        // A worker may still hold it.
        self.client.shutdown();
    }
}
