//! The live media plane: Twilio Media Streams on the caller's side, OpenAI Realtime on the
//! model's. The model is the call's ears (transcripts, speech detection); the agent's mind writes
//! every reply. A speech model reads the replies aloud when there is one. Otherwise the Realtime
//! model does, and it can answer a question it was given to say.
//!
//! Each admitted call gets its own Realtime session and a thread that pumps it: caller audio
//! goes in as `input_audio_buffer.append`, reply audio comes back as G.711 mu-law and goes to the
//! caller as Twilio `media` frames, and a Twilio `mark` named for the reply follows it, so the
//! floor is released when the caller has heard the reply, not when the model finished it.
//! Placing calls, hanging up and transfers go through Twilio's REST API; DTMF is played as
//! keypad tones.

use crate::dial::{PlacedCall, RING_SECONDS};
use crate::echo::EchoGuard;
use crate::handler::{CallControlSink, CallLeg, ModelEvents, lock};
use crate::media_stream::{POLL, would_block};
use crate::realtime::{
    Readback, add_to_session, append_audio_frame, read_out_only, session_update, speak_frame,
};
use crate::speech::{ToPhone, has_voice, sentences};
use crate::talk::{WHO_ANSWERED, own_id, trial_session};
use crate::twilio::{CUT_SHORT, escape_xml};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::polled::PolledStream;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{RpcError, code, now_ms};
use ouro_voice_sense::control::dtmf_mulaw;
use ouro_voice_sense::reconnect::{AudioChunk, ReconnectConfig};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

/// What `/health` and the host see as the attached actuator.
pub const MEDIA_ACTUATOR: &str = "twilio-media-streams+openai-realtime";
pub const DEFAULT_VOICE: &str = "cedar";
pub const DEFAULT_REALTIME_MODEL: &str = "gpt-realtime";
pub const DEFAULT_TRANSCRIPTION_MODEL: &str = "gpt-4o-transcribe";
pub const TWILIO_API_BASE: &str = "https://api.twilio.com";
pub const OPENAI_API_BASE: &str = "https://api.openai.com";

/// A page of Twilio's own, which has it tell the caller that the agent can't talk, and hang up.
/// `ouro-v2 senses --connect voice` gives it to the numbers it connects.
pub const FALLBACK_URL: &str = include_str!("../fallback-url.txt");

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REST_TIMEOUT: Duration = Duration::from_secs(10);
/// How often one sentence is asked for before the caller hears any of it. `gpt-4o-mini-tts` answers
/// a word like "No." with silence about 1 time in 20, so three in a row is about 1 in 8,000. Chosen
/// by the agent on issue 3862 on 2026-12-28; fairly sure, from 80 answers to two such words.
const GOES: usize = 3;
/// How long the speech model may send nothing before it is asked again, or the reply is cut short.
/// About 1 request in 11 from the phone's Mac took over 1 s to answer and one took 27 s. Requests
/// the model never saw were as slow, so it is the network, and asking again can get through. Chosen
/// by the agent on issue 3862 on 2026-12-28; fairly sure, from 456 requests timed that day.
const SPEECH_WAIT: Duration = Duration::from_secs(4);
const MAX_MODEL_FRAME: usize = 16 * 1024 * 1024;
/// 20 ms of 8 kHz mu-law: the frame size Twilio plays.
const TWILIO_FRAME_BYTES: usize = 160;
/// How many texts' sound is kept ready: the agent's greeting and the openings of the latest calls.
const READY: usize = 16;

/// Everything the media plane needs to reach Twilio and the model, on OpenAI or Azure OpenAI.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub twilio_account_sid: String,
    pub twilio_auth_token: String,
    pub openai_api_key: String,
    pub voice: String,
    pub realtime_model: String,
    pub transcription_model: String,
    /// Reads the replies aloud. Given text to say rather than a request, it can't answer it.
    pub speech_model: Option<String>,
    /// `https://api.twilio.com`; a test points it at a local fake.
    pub twilio_api_base: String,
    /// `https://api.openai.com`; `http://` here means a plain `ws://` Realtime socket.
    pub openai_api_base: String,
    /// Azure OpenAI: the models are the names of its deployments, and the key goes in `api-key`.
    pub azure: bool,
    /// Azure's Voice Live: it runs the Realtime models itself, at an address of its own, so they
    /// and the transcription model aren't deployments.
    pub voice_live: bool,
    /// The Realtime model may hold a conversation by itself, from what the agent gave it.
    pub talks: bool,
    pub reconnect: ReconnectConfig,
}

impl BridgeConfig {
    pub fn new(twilio_account_sid: &str, twilio_auth_token: &str, openai_api_key: &str) -> Self {
        Self {
            twilio_account_sid: twilio_account_sid.trim().into(),
            twilio_auth_token: twilio_auth_token.trim().into(),
            openai_api_key: openai_api_key.trim().into(),
            voice: DEFAULT_VOICE.into(),
            realtime_model: DEFAULT_REALTIME_MODEL.into(),
            transcription_model: DEFAULT_TRANSCRIPTION_MODEL.into(),
            speech_model: None,
            twilio_api_base: TWILIO_API_BASE.into(),
            openai_api_base: OPENAI_API_BASE.into(),
            azure: false,
            voice_live: false,
            talks: false,
            reconnect: ReconnectConfig::default(),
        }
    }

    /// Talks to the Azure OpenAI resource at `endpoint` instead of OpenAI.
    pub fn on_azure(&mut self, endpoint: &str) {
        self.azure = true;
        let host = url::Url::parse(endpoint.trim()).ok();
        self.voice_live = (host.as_ref().and_then(|url| url.host_str()))
            .is_some_and(|host| host.ends_with(".services.ai.azure.com"));
        self.openai_api_base = format!("{}/openai", endpoint.trim().trim_end_matches('/'));
    }

    /// Whether the Realtime model thinks before it speaks, as the `gpt-realtime-2` family does. The
    /// dated names of the first one, such as `gpt-realtime-2025-08-28`, only look like it.
    fn thinks(&self) -> bool {
        let family = self.realtime_model.split_once("realtime-2");
        family.is_some_and(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()))
    }

    fn api(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.openai_api_base.trim_end_matches('/'))
    }

    /// The header the key goes in. Azure answers a Bearer key with a redirect that has the key in
    /// its address, so it never gets one.
    fn auth(&self) -> (&'static str, String) {
        match self.azure {
            true => ("api-key", self.openai_api_key.clone()),
            false => ("Authorization", format!("Bearer {}", self.openai_api_key)),
        }
    }

    /// The service refusing, or failing, to use `model` with this key.
    fn turned_down(&self, model: &str, status: u16) -> CredentialProblem {
        let (service, what) = match (self.azure, status) {
            (false, _) => (
                "OpenAI",
                format!("the OpenAI API key's access to model {model}"),
            ),
            (true, 401 | 403) => ("Azure OpenAI", "the API key".into()),
            (true, 400 | 404) => (
                "Azure OpenAI",
                format!("`{model}`, which is not a deployment there that can do this"),
            ),
            (true, _) => ("Azure OpenAI", format!("the deployment `{model}`")),
        };
        turned_down(service, &what, status)
    }

    /// The Realtime websocket URL for this model.
    pub fn realtime_url(&self) -> String {
        let base = self.openai_api_base.trim_end_matches("/openai");
        let (url, version) = match self.voice_live {
            true => (format!("{base}/voice-live/realtime"), "api-version=v1&"),
            false => (self.api("realtime"), ""),
        };
        let ws = url
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1);
        format!("{ws}?{version}model={}", self.realtime_model)
    }
}

/// Why the media plane's credentials did not check out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialProblem {
    /// A service refused a credential or the model; the sense cannot take calls until it is fixed.
    Rejected(String),
    /// A service could not be reached; trying again later may work.
    Unreachable(String),
}

impl From<String> for CredentialProblem {
    fn from(why: String) -> Self {
        Self::Unreachable(why)
    }
}

impl std::fmt::Display for CredentialProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Rejected(why) | Self::Unreachable(why)) = self;
        f.write_str(why)
    }
}

/// Checks the Twilio account and auth token, and that the key can use the models, before the
/// sense says it can take calls. Azure's list of models doesn't say what is deployed, so there it
/// opens a call's session, and asks for a transcript without giving any audio and for speech
/// without giving any words. A model that may talk by itself has to take the session for that too,
/// wherever it runs: its tools and settings are ones another model turns down.
pub fn verify_credentials(cfg: &BridgeConfig) -> Result<(), CredentialProblem> {
    let twilio = ureq::get(&twilio_url(cfg, ".json"))
        .set("Authorization", &twilio_basic_auth(cfg))
        .timeout(REST_TIMEOUT);
    check(twilio.call(), "Twilio", |status| {
        turned_down("Twilio", "the Twilio account SID and auth token", status)
    })?;
    let (header, key) = cfg.auth();
    if !cfg.azure {
        for model in std::iter::once(&cfg.realtime_model).chain(&cfg.speech_model) {
            let known = ureq::get(&cfg.api(&format!("models/{model}")))
                .set(header, &key)
                .timeout(REST_TIMEOUT);
            check(known.call(), "OpenAI", |status| {
                cfg.turned_down(model, status)
            })?;
        }
        if cfg.talks {
            taken(&mut open_session(cfg, Some(trial_session()))?, cfg)?;
        }
        return Ok(());
    }
    let mut session = open_session(cfg, cfg.talks.then(trial_session))?;
    if cfg.voice_live || cfg.talks {
        taken(&mut session, cfg)?;
    }
    if !cfg.voice_live {
        check_ears(cfg)?;
    }
    let Some(model) = &cfg.speech_model else {
        return Ok(());
    };
    let speech = speech_agent()
        .post(&cfg.api("audio/speech"))
        .set(header, &key)
        .set("Content-Type", "application/json")
        .timeout(REST_TIMEOUT)
        .send_string(&json!({"model": model, "voice": cfg.voice, "input": ""}).to_string());
    match speech {
        Err(ureq::Error::Status(400, answer)) => match at_fault(answer).as_deref() {
            // Only the words are missing.
            Some("input") => Ok(()),
            Some("voice") => Err(turned_down(
                "Azure OpenAI",
                &format!("`{}`, which is not a voice `{model}` has", cfg.voice),
                400,
            )),
            _ => Err(cfg.turned_down(model, 400)),
        },
        Ok(answer) if answer.status() >= 300 => Err(cfg.turned_down(model, answer.status())),
        other => check(other, "Azure OpenAI", |status| {
            cfg.turned_down(model, status)
        }),
    }
}

/// Whether the transcription model is a deployment there.
fn check_ears(cfg: &BridgeConfig) -> Result<(), CredentialProblem> {
    let (header, key) = cfg.auth();
    let transcript = ureq::post(&cfg.api("audio/transcriptions"))
        .set(header, &key)
        .set("Content-Type", "application/json")
        .timeout(REST_TIMEOUT)
        .send_string(&json!({"model": cfg.transcription_model}).to_string());
    match transcript {
        // Only the audio is missing.
        Err(ureq::Error::Status(400, _)) => Ok(()),
        other => check(other, "Azure OpenAI", |status| {
            cfg.turned_down(&cfg.transcription_model, status)
        }),
    }
}

/// Waits for the model to take the session, which is where one it can't have shows: a setting it
/// lacks, or on Voice Live, which runs the transcription model inside it, a wrong name.
fn taken(ws: &mut ModelSocket, cfg: &BridgeConfig) -> Result<(), CredentialProblem> {
    let service = match (cfg.voice_live, cfg.azure) {
        (true, _) => "Voice Live",
        (_, true) => "Azure OpenAI",
        _ => "OpenAI",
    };
    let deadline = Instant::now() + REST_TIMEOUT;
    while Instant::now() < deadline {
        let event = match ws.read() {
            Ok(Message::Text(text)) => serde_json::from_str::<Value>(&text).unwrap_or_default(),
            Ok(_) => continue,
            Err(e) if would_block(&e) => continue,
            Err(e) => return Err(format!("{service} broke off: {e}").into()),
        };
        if event["type"] == "session.updated" {
            return Ok(());
        }
        if event["type"] == "error" {
            let why = event["error"]["message"].as_str().unwrap_or("no reason");
            return Err(CredentialProblem::Rejected(format!(
                "{service} turned down a session with `{}`, `{}` and the voice `{}`: {why}",
                cfg.realtime_model, cfg.transcription_model, cfg.voice
            )));
        }
    }
    Err(format!("{service} didn't answer in time").into())
}

/// Keeps its connection between replies, so the next one starts sooner. It follows no redirect: one
/// would take Azure's key, which is not in the header `ureq` strips, along to another host.
fn speech_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(SPEECH_WAIT)
        .timeout_read(SPEECH_WAIT)
        .redirects(0)
        .build()
}

/// The field a refused request got wrong, when the answer names one.
fn at_fault(answer: ureq::Response) -> Option<String> {
    let body: Value = serde_json::from_str(&answer.into_string().ok()?).ok()?;
    body["error"]["param"].as_str().map(str::to_string)
}

fn check(
    answer: Result<ureq::Response, ureq::Error>,
    service: &str,
    turned_down: impl Fn(u16) -> CredentialProblem,
) -> Result<(), CredentialProblem> {
    match answer {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(status, _)) => Err(turned_down(status)),
        Err(e) => Err(format!("could not reach {service}: {e}").into()),
    }
}

/// `service` answered `status` when asked to take `what`. Too many requests is over by
/// itself, as an outage is.
fn turned_down(service: &str, what: &str, status: u16) -> CredentialProblem {
    if status < 500 && status != 429 {
        CredentialProblem::Rejected(format!("{service} rejected {what} (HTTP {status})"))
    } else {
        format!("{service} answered HTTP {status} when asked for {what}").into()
    }
}

fn twilio_basic_auth(cfg: &BridgeConfig) -> String {
    let pair = format!("{}:{}", cfg.twilio_account_sid, cfg.twilio_auth_token);
    format!("Basic {}", STANDARD.encode(pair))
}

/// Replies in flight on one call, keyed both ways between the sense's reply ids and the
/// model's response ids.
#[derive(Default)]
struct Replies {
    /// Model response id -> the sense's reply.
    by_model_id: HashMap<String, Readback>,
    /// Sense reply id -> speech requested but not yet created by the model.
    requested: HashMap<String, String>,
    /// Replies stopped before they finished; their audio no longer goes to the caller.
    cancelled: HashSet<String>,
    /// The responses the model is making by itself, by its own ids, and whether any of each has
    /// been played.
    own: HashMap<String, bool>,
    /// Those of them that were called off, which nobody hears.
    called_off: HashSet<String>,
}

impl Replies {
    fn ids(&self) -> impl Iterator<Item = &String> {
        self.by_model_id
            .values()
            .map(|reply| &reply.id)
            .chain(self.requested.keys())
    }

    /// Whether `frame` asks for a reply that the drop of an earlier socket already ended.
    fn has_ended(&self, frame: &Value) -> bool {
        let ours = frame["response"]["metadata"]["ouro_response_id"].as_str();
        frame["type"] == "response.create"
            && ours.is_some_and(|id| !self.requested.contains_key(id))
    }
}

/// One reply the speech model reads. A reply sent again under the same id is a new one, so it
/// never revives the reading a cancel ended.
struct Reading {
    id: String,
    text: String,
}

struct Leg {
    call_id: String,
    stream_sid: String,
    to_caller: Sender<Value>,
    /// Taken when the call ends, which tells the leg's thread to close the model socket.
    to_model: Mutex<Option<Sender<Value>>>,
    replies: Mutex<Replies>,
    /// The replies the speech model is reading, by the sense's reply id.
    aloud: Mutex<HashMap<String, Arc<Reading>>>,
    echo: Mutex<EchoGuard>,
    closed: AtomicBool,
    /// The model holds this call by itself.
    talks: bool,
    /// It may not say anything by itself now.
    hushed: AtomicBool,
}

impl Leg {
    fn send_model(&self, frame: Value) -> Result<(), RpcError> {
        let sent = lock(&self.to_model)
            .as_ref()
            .is_some_and(|tx| tx.send(frame).is_ok());
        if sent {
            Ok(())
        } else {
            Err(RpcError::new(
                code::TERMINAL,
                "the call's model leg is closed",
            ))
        }
    }

    fn send_caller(&self, frame: Value) -> Result<(), RpcError> {
        self.to_caller
            .send(frame)
            .map_err(|_| RpcError::new(code::TERMINAL, "the call's media stream is closed"))
    }

    /// Plays mu-law audio to the caller, and notes it so its echo isn't taken for them. The first
    /// 20 ms go on their own, so the mark that times the trip is back before any echo.
    fn play(&self, mulaw: &[u8]) -> Result<(), RpcError> {
        let (first, rest) = mulaw.split_at(mulaw.len().min(TWILIO_FRAME_BYTES));
        for part in [first, rest].into_iter().filter(|p| !p.is_empty()) {
            let trip = lock(&self.echo).said(part);
            self.send_caller(json!({
                "event": "media",
                "streamSid": self.stream_sid,
                "media": {"payload": STANDARD.encode(part)},
            }))?;
            if let Some(mark) = trip {
                self.mark(&mark);
            }
        }
        Ok(())
    }

    /// Ends every reply in flight where its audio does: the model will send no more of them.
    fn cut_replies_short(&self) {
        let lost = std::mem::take(&mut *lock(&self.replies));
        for (id, _) in lost.own.iter().filter(|(_, played)| **played) {
            self.mark(&format!("{CUT_SHORT}{}", own_id(id)));
        }
        for ours in lost.ids() {
            if !lost.cancelled.contains(ours) {
                self.mark(&format!("{CUT_SHORT}{ours}"));
            }
        }
    }

    /// The replies being read aloud, if `reading` is still one of them.
    fn while_reading(
        &self,
        reading: &Arc<Reading>,
    ) -> Option<MutexGuard<'_, HashMap<String, Arc<Reading>>>> {
        let aloud = lock(&self.aloud);
        let current = aloud
            .get(&reading.id)
            .is_some_and(|now| Arc::ptr_eq(now, reading));
        current.then_some(aloud)
    }

    /// Calls off what the model is making by itself: `all` of it, or only what nobody has heard any
    /// of yet. No more of its sound goes out.
    fn call_off(&self, all: bool) {
        let mut off = vec![];
        {
            let mut replies = lock(&self.replies);
            replies.own.retain(|id, played| {
                let stays = *played && !all;
                if !stays {
                    off.push(id.clone());
                }
                stays
            });
            replies.called_off.extend(off.iter().cloned());
        }
        for id in off {
            let _ = self.send_model(json!({"type": "response.cancel", "response_id": id}));
        }
    }

    fn mark(&self, name: &str) {
        let _ = self.send_caller(json!({
            "event": "mark",
            "streamSid": self.stream_sid,
            "mark": {"name": name},
        }));
    }
}

struct Inner {
    cfg: BridgeConfig,
    legs: Mutex<HashMap<String, Arc<Leg>>>,
    telemetry: Arc<dyn TelemetrySink>,
    /// Keeps the speech model's connection open between replies, so they start sooner.
    speech: ureq::Agent,
    /// What was asked for ahead of time, latest last, and its sound once that has all arrived.
    ready: Mutex<VecDeque<(String, Option<Vec<u8>>)>>,
}

impl Inner {
    /// The sound of `text`, if it is ready. Marks it as the latest used.
    fn ready(&self, text: &str) -> Option<Vec<u8>> {
        let mut ready = lock(&self.ready);
        let at = ready.iter().position(|(t, _)| t == text)?;
        let entry = ready.remove(at)?;
        let sound = entry.1.clone();
        ready.push_back(entry);
        sound
    }
}

/// The production [`CallControlSink`]: a Twilio Media Streams call bridged to OpenAI Realtime.
pub struct TwilioRealtimeBridge {
    inner: Arc<Inner>,
}

impl TwilioRealtimeBridge {
    /// A bridge for credentials [`verify_credentials`] accepted.
    pub fn new(cfg: BridgeConfig, telemetry: Arc<dyn TelemetrySink>) -> Self {
        Self {
            inner: Arc::new(Inner {
                cfg,
                legs: Mutex::new(HashMap::new()),
                telemetry,
                speech: speech_agent(),
                ready: Mutex::default(),
            }),
        }
    }

    fn leg(&self, call_id: &str) -> Result<Arc<Leg>, RpcError> {
        lock(&self.inner.legs)
            .get(call_id)
            .cloned()
            .ok_or_else(|| RpcError::new(code::TERMINAL, "no media stream for this call"))
    }
}

impl CallControlSink for TwilioRealtimeBridge {
    fn media_actuator(&self) -> Option<&str> {
        Some(MEDIA_ACTUATOR)
    }

    fn attach(&self, call: CallLeg) -> Result<(), RpcError> {
        let talk = call.events.talk_session(&call.call_id);
        let talks = talk.is_some();
        let ws = open_session(&self.inner.cfg, talk).map_err(|e| {
            RpcError::new(
                code::RETRYABLE,
                format!("could not open the Realtime session: {e}"),
            )
        })?;
        let (to_model, from_sense) = mpsc::channel();
        let leg = Arc::new(Leg {
            call_id: call.call_id.clone(),
            stream_sid: call.stream_sid,
            to_caller: call.to_caller,
            to_model: Mutex::new(Some(to_model)),
            replies: Mutex::new(Replies::default()),
            aloud: Mutex::new(HashMap::new()),
            echo: Mutex::new(EchoGuard::default()),
            closed: AtomicBool::new(false),
            talks,
            hushed: AtomicBool::new(false),
        });
        lock(&self.inner.legs).insert(call.call_id, Arc::clone(&leg));
        let inner = Arc::clone(&self.inner);
        std::thread::spawn(move || run_leg(&inner, &leg, &from_sense, ws, &*call.events));
        Ok(())
    }

    fn talks(&self) -> bool {
        self.inner.cfg.talks
    }

    fn tell_model(&self, call_id: &str, frame: Value) -> Result<(), RpcError> {
        self.leg(call_id)?.send_model(frame)
    }

    fn talked_over(&self, call_id: &str, clear_frame: Option<&Value>) -> usize {
        let Ok(leg) = self.leg(call_id) else { return 0 };
        // Held as it plays: none of it goes out after the `clear`.
        let mut replies = lock(&leg.replies);
        replies.own.clear();
        let mut echo = lock(&leg.echo);
        let unplayed = echo.unplayed();
        if let Some(clear) = clear_frame {
            echo.cleared();
            let _ = leg.send_caller(clear.clone());
        }
        unplayed
    }

    fn hush(&self, call_id: &str, hushed: bool) {
        if let Ok(leg) = self.leg(call_id) {
            // First: one that begins meanwhile is called off as it does.
            leg.hushed.store(hushed, Ordering::SeqCst);
            if hushed {
                leg.call_off(false);
            }
        }
    }

    fn take_from_model(&self, call_id: &str, clear_frame: Option<&Value>) {
        let Ok(leg) = self.leg(call_id) else { return };
        leg.hushed.store(true, Ordering::SeqCst);
        leg.call_off(true);
        if clear_frame.is_some() {
            self.talked_over(call_id, clear_frame);
        }
        let _ = leg.send_model(read_out_only());
    }

    fn detach(&self, call_id: &str) {
        if let Some(leg) = lock(&self.inner.legs).remove(call_id) {
            leg.closed.store(true, Ordering::SeqCst);
            lock(&leg.to_model).take();
            lock(&leg.aloud).clear();
        }
    }

    /// Has the speech model read `text` now, to be played later. Without a speech model there is
    /// nothing to get ready.
    fn get_ready(&self, text: &str) {
        let Some(model) = self.inner.cfg.speech_model.clone() else {
            return;
        };
        {
            let mut ready = lock(&self.inner.ready);
            if ready.iter().any(|(t, _)| t == text) {
                return;
            }
            ready.push_back((text.into(), None));
            while ready.len() > READY {
                ready.pop_front();
            }
        }
        let (inner, text) = (Arc::clone(&self.inner), text.to_string());
        std::thread::spawn(move || {
            let sound = read_ahead(&inner, &model, &text);
            let mut ready = lock(&inner.ready);
            ready.retain(|(t, _)| *t != text);
            match sound {
                Ok(sound) => ready.push_back((text, Some(sound))),
                Err(why) => inner.telemetry.emit(
                    TelemetryEvent::new("sense_voice", "not_ready", Level::Warn, now_ms())
                        .attr("detail", why),
                ),
            }
        });
    }

    fn speak(&self, call_id: &str, response_id: &str, text: &str) -> Result<(), RpcError> {
        let leg = self.leg(call_id)?;
        if let Some(sound) = self.inner.ready(text) {
            // Half a second at a time.
            for piece in sound.chunks(25 * TWILIO_FRAME_BYTES) {
                leg.play(piece)?;
            }
            leg.mark(response_id);
            return Ok(());
        }
        if let Some(model) = self.inner.cfg.speech_model.clone() {
            let reading = Arc::new(Reading {
                id: response_id.into(),
                text: text.into(),
            });
            lock(&leg.aloud).insert(response_id.into(), Arc::clone(&reading));
            let inner = Arc::clone(&self.inner);
            std::thread::spawn(move || read_aloud(&inner, &leg, &model, &reading));
            return Ok(());
        }
        {
            let mut replies = lock(&leg.replies);
            replies.cancelled.remove(response_id);
            replies.requested.insert(response_id.into(), text.into());
        }
        leg.send_model(speak_frame(response_id, text))
            .inspect_err(|_| {
                lock(&leg.replies).requested.remove(response_id);
            })
    }

    fn forward_caller_audio(&self, call_id: &str, chunk: &AudioChunk) -> Result<(), RpcError> {
        let leg = self.leg(call_id)?;
        let heard = lock(&leg.echo).hear(&chunk.bytes);
        leg.send_model(append_audio_frame(&STANDARD.encode(heard)))
    }

    fn trip_mark_returned(&self, call_id: &str, name: &str) {
        let Ok(leg) = self.leg(call_id) else { return };
        let trip = lock(&leg.echo).played(name);
        if let Some(ms) = trip {
            self.inner.telemetry.emit(
                TelemetryEvent::new("sense_voice", "audio_trip", Level::Info, now_ms())
                    .attr("call_id", call_id)
                    .attr("ms", ms as u64),
            );
        }
    }

    fn cancel_response(
        &self,
        call_id: &str,
        cancel_frame: &Value,
        clear_frame: Option<&Value>,
    ) -> Result<(), RpcError> {
        // A call that is already gone has nothing playing.
        let Ok(leg) = self.leg(call_id) else {
            return Ok(());
        };
        let target = cancel_frame.get("response_id").and_then(Value::as_str);
        lock(&leg.aloud).retain(|id, _| target.is_some_and(|t| t != id));
        let model_ids: Vec<String> = {
            let mut replies = lock(&leg.replies);
            let ours: Vec<String> = match target {
                Some(t) => vec![t.to_string()],
                None => replies.ids().cloned().collect(),
            };
            replies.cancelled.extend(ours.iter().cloned());
            replies
                .by_model_id
                .iter()
                .filter(|(_, reply)| ours.contains(&reply.id))
                .map(|(m, _)| m.clone())
                .collect()
        };
        for model_id in model_ids {
            leg.send_model(json!({"type": "response.cancel", "response_id": model_id}))?;
        }
        if let Some(clear) = clear_frame {
            lock(&leg.echo).cleared();
            leg.send_caller(clear.clone())?;
        }
        Ok(())
    }

    fn send_dtmf(&self, call_id: &str, digits: &str) -> Result<(), RpcError> {
        let leg = self.leg(call_id)?;
        for frame in dtmf_mulaw(digits).chunks(TWILIO_FRAME_BYTES) {
            leg.play(frame)?;
        }
        Ok(())
    }

    fn place_call(
        &self,
        to: &str,
        answer_url: &str,
        status_url: &str,
        before_dial: &mut dyn FnMut(&str, &str) -> Result<(), RpcError>,
    ) -> Result<PlacedCall, RpcError> {
        let cfg = &self.inner.cfg;
        // Nothing was dialed yet, whatever went wrong.
        let from =
            caller_id(cfg, answer_url).map_err(|e| RpcError::new(code::TERMINAL, e.message))?;
        before_dial(&cfg.twilio_account_sid, &from)?;
        let ring = RING_SECONDS.to_string();
        let form = [
            ("To", to),
            ("From", from.as_str()),
            ("Url", answer_url),
            ("Method", "POST"),
            ("StatusCallback", status_url),
            ("StatusCallbackMethod", "POST"),
            ("Timeout", ring.as_str()),
        ];
        let req = ureq::post(&twilio_url(cfg, "/Calls.json"));
        // Without its word, Twilio may have dialed all the same.
        let call = twilio(cfg, req, Some(&form), "the call").map_err(|e| match e.code {
            code::RETRYABLE => RpcError::new(code::UNCONFIRMED, e.message),
            _ => e,
        })?;
        let call_sid = call["sid"].as_str().ok_or_else(|| {
            RpcError::new(
                code::UNCONFIRMED,
                "Twilio placed the call but named no call SID",
            )
        })?;
        Ok(PlacedCall {
            call_sid: call_sid.into(),
            from,
        })
    }

    fn transfer_call(
        &self,
        call_id: &str,
        target: &str,
        warm_transfer: bool,
    ) -> Result<(), RpcError> {
        if warm_transfer {
            return Err(RpcError::new(
                code::UNSUPPORTED,
                "warm transfer is not supported on the Twilio media plane; pass warm_transfer=false to hand the caller straight to the target",
            ));
        }
        let twiml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Dial>{}</Dial></Response>",
            escape_xml(target.trim())
        );
        update_call(
            &self.inner.cfg,
            call_id,
            &[("Twiml", &twiml)],
            "the transfer",
        )
    }

    fn hangup(&self, call_id: &str, _reason: &str) -> Result<(), RpcError> {
        update_call(
            &self.inner.cfg,
            call_id,
            &[("Status", "completed")],
            "the hang-up",
        )
    }
}

/// Has the speech model read a reply to the caller, unless it is cancelled first, and marks where
/// it ends. It is asked for a sentence at a time (see [`sentences`]), each once the last has all
/// arrived, which is well before the caller has heard it. If the model fails before any of a
/// sentence is heard, it gets up to [`GOES`]. If it still fails, the reply is cut short there,
/// which frees the floor.
fn read_aloud(inner: &Inner, leg: &Leg, model: &str, reading: &Arc<Reading>) {
    let asked = Instant::now();
    let mut first_sound = None;
    let mut outcome = Ok(());
    for sentence in sentences(&reading.text) {
        let mut heard = None;
        let started = Instant::now();
        let mut hold_off = Duration::ZERO;
        for _ in 0..GOES {
            std::thread::sleep(std::mem::take(&mut hold_off));
            outcome = read_once(
                inner,
                leg,
                model,
                reading,
                sentence,
                &mut heard,
                &mut hold_off,
            );
            if outcome.is_ok() || heard.is_some() || started.elapsed() > REST_TIMEOUT {
                break;
            }
        }
        first_sound = first_sound.or(heard);
        if outcome.is_err() {
            break;
        }
    }
    let Some(mut aloud) = leg.while_reading(reading) else {
        return;
    };
    aloud.remove(&reading.id);
    let (event, level, mark) = match outcome {
        Ok(()) => ("reply_read", Level::Info, reading.id.clone()),
        Err(_) => (
            "reply_not_completed",
            Level::Warn,
            format!("{CUT_SHORT}{}", reading.id),
        ),
    };
    leg.mark(&mark);
    let waited = first_sound.map(|at: Instant| (at - asked).as_millis() as u64);
    inner.telemetry.emit(
        TelemetryEvent::new("sense_voice", event, level, now_ms())
            .attr("call_id", leg.call_id.as_str())
            .attr("response_id", reading.id.as_str())
            .attr("first_sound_ms", waited)
            .attr("detail", outcome.err()),
    );
}

/// The speech model's answer to one sentence. If it is busy or out of reach, `hold_off` is how
/// long to leave it.
fn ask_for_speech(
    inner: &Inner,
    model: &str,
    sentence: &str,
    hold_off: &mut Duration,
) -> Result<ureq::Response, String> {
    let cfg = &inner.cfg;
    let (header, key) = cfg.auth();
    let ask = json!({
        "model": model,
        "voice": cfg.voice,
        "input": sentence,
        "response_format": "pcm",
    });
    let answer = inner
        .speech
        .post(&cfg.api("audio/speech"))
        .set(header, &key)
        .set("Content-Type", "application/json")
        .send_string(&ask.to_string())
        .map_err(|e| match e {
            ureq::Error::Status(status, refused) => {
                if status == 429 || status >= 500 {
                    let asked_for = refused.header("Retry-After").and_then(|s| s.parse().ok());
                    *hold_off = Duration::from_secs(asked_for.unwrap_or(1)).min(SPEECH_WAIT);
                }
                format!("the speech model answered HTTP {status}")
            }
            e => {
                *hold_off = Duration::from_secs(1);
                format!("could not reach the speech model: {e}")
            }
        })?;
    if answer.status() >= 300 {
        return Err(format!(
            "the speech model answered HTTP {}",
            answer.status()
        ));
    }
    Ok(answer)
}

/// Reads `text` for later: all of its sound, without the silence before the first word.
fn read_ahead(inner: &Inner, model: &str, text: &str) -> Result<Vec<u8>, String> {
    let mut sound = Vec::new();
    for sentence in sentences(text) {
        let mut hold_off = Duration::ZERO;
        let mut read = Err(String::new());
        for _ in 0..GOES {
            std::thread::sleep(std::mem::take(&mut hold_off));
            read = ask_for_speech(inner, model, sentence, &mut hold_off).and_then(|answer| {
                let mut pcm = Vec::new();
                let whole = answer.into_reader().read_to_end(&mut pcm);
                whole.map_err(|e| format!("the speech model broke off: {e}"))?;
                let mut to_phone = ToPhone::default();
                let mut mulaw = to_phone.feed(&pcm);
                mulaw.extend(to_phone.finish());
                let voice = mulaw.chunks(TWILIO_FRAME_BYTES).position(has_voice);
                let from = voice.ok_or("the speech model sent no voice")?;
                // The first sentence starts at once; the others keep the breath before them.
                // Two frames before it keep a soft first letter.
                let from = if sound.is_empty() {
                    from.saturating_sub(2)
                } else {
                    0
                };
                Ok(mulaw.split_off(from * TWILIO_FRAME_BYTES))
            });
            if read.is_ok() {
                break;
            }
        }
        sound.extend(read?);
    }
    Ok(sound)
}

/// One request to the speech model, played as it arrives. `Ok` too when the reply was cancelled,
/// and then nothing is asked if it wasn't yet. If the model is busy or out of reach, `hold_off`
/// is how long to leave it.
fn read_once(
    inner: &Inner,
    leg: &Leg,
    model: &str,
    reading: &Arc<Reading>,
    sentence: &str,
    heard: &mut Option<Instant>,
    hold_off: &mut Duration,
) -> Result<(), String> {
    if leg.while_reading(reading).is_none() {
        return Ok(());
    }
    let asked = Instant::now();
    let mut pcm = ask_for_speech(inner, model, sentence, hold_off)?.into_reader();
    let mut said = Duration::ZERO;
    let mut to_phone = ToPhone::default();
    // Kept back until there is a voice in it: now and then the model answers with silence.
    let mut unheard = Vec::new();
    // 100 ms at a time.
    let mut piece = [0; 4_800];
    loop {
        let n = pcm
            .read(&mut piece)
            .map_err(|e| format!("the speech model broke off: {e}"))?;
        // 24,000 samples a second, two bytes each.
        said += Duration::from_secs(n as u64) / 48_000;
        // A trickle never trips the read timeout, but the caller hears as little as from a stall.
        if n > 0 && asked.elapsed() > said + REST_TIMEOUT {
            return Err("the speech model fell too far behind".into());
        }
        let mulaw = match n {
            0 => to_phone.finish(),
            n => to_phone.feed(&piece[..n]),
        };
        // Held while it plays, so a cancel's `clear` always follows the audio it flushes.
        let Some(_aloud) = leg.while_reading(reading) else {
            return Ok(());
        };
        let voiced = has_voice(&mulaw);
        unheard.extend(mulaw);
        if voiced || heard.is_some() {
            leg.play(&unheard).map_err(|e| e.message)?;
            unheard.clear();
            heard.get_or_insert_with(Instant::now);
        }
        if n == 0 {
            return match heard {
                Some(_) => Ok(()),
                None => Err("the speech model sent no voice".into()),
            };
        }
    }
}

/// Changes a live call through Twilio's REST API.
fn update_call(
    cfg: &BridgeConfig,
    call_sid: &str,
    form: &[(&str, &str)],
    what: &str,
) -> Result<(), RpcError> {
    let req = ureq::post(&twilio_url(cfg, &format!("/Calls/{call_sid}.json")));
    twilio(cfg, req, Some(form), what).map(|_| ())
}

/// The account's REST resource at `path` (`/Calls.json`, ...).
fn twilio_url(cfg: &BridgeConfig, path: &str) -> String {
    format!(
        "{}/2010-04-01/Accounts/{}{path}",
        cfg.twilio_api_base.trim_end_matches('/'),
        cfg.twilio_account_sid
    )
}

/// One Twilio REST request (a form POST when `form` is given) and its JSON answer. A refusal
/// carries Twilio's own message; 5xx and unreachable are retryable.
fn twilio(
    cfg: &BridgeConfig,
    req: ureq::Request,
    form: Option<&[(&str, &str)]>,
    what: &str,
) -> Result<Value, RpcError> {
    let req = req
        .set("Authorization", &twilio_basic_auth(cfg))
        .timeout(REST_TIMEOUT);
    let sent = match form {
        Some(form) => req.send_form(form),
        None => req.call(),
    };
    match sent {
        Ok(resp) => Ok(resp
            .into_string()
            .ok()
            .and_then(|body| serde_json::from_str(&body).ok())
            .unwrap_or(Value::Null)),
        Err(ureq::Error::Status(status, resp)) => {
            let detail = resp
                .into_string()
                .ok()
                .and_then(|body| serde_json::from_str::<Value>(&body).ok())
                .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            let retry = if status >= 500 {
                code::RETRYABLE
            } else {
                code::TERMINAL
            };
            Err(RpcError::new(
                retry,
                format!("Twilio refused {what} (HTTP {status}): {detail}"),
            ))
        }
        Err(e) => Err(RpcError::new(
            code::RETRYABLE,
            format!("could not reach Twilio for {what}: {e}"),
        )),
    }
}

/// The account's number whose incoming calls come to `answer_url`: the number people already
/// call the agent on, so a call it places rings from there and a call back reaches it.
fn caller_id(cfg: &BridgeConfig, answer_url: &str) -> Result<String, RpcError> {
    let req = ureq::get(&twilio_url(cfg, "/IncomingPhoneNumbers.json?PageSize=1000"));
    let numbers = twilio(cfg, req, None, "the list of the account's numbers")?;
    numbers["incoming_phone_numbers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|n| n["voice_url"].as_str() == Some(answer_url))
        .and_then(|n| n["phone_number"].as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            RpcError::new(
                code::TERMINAL,
                format!("no number on the Twilio account sends its calls to {answer_url}; set one number's voice webhook there and calls go out from it"),
            )
        })
}

/// Gives the account's numbers whose calls come to `answer_url` a fallback, [`FALLBACK_URL`], and
/// says how many it gave one. Twilio asks that when this sense can't be reached. One that is set
/// already may be the owner's, so it stays.
pub fn set_fallbacks(cfg: &BridgeConfig, answer_url: &str) -> Result<usize, RpcError> {
    let req = ureq::get(&twilio_url(cfg, "/IncomingPhoneNumbers.json?PageSize=1000"));
    let numbers = twilio(cfg, req, None, "the list of the account's numbers")?;
    // Twilio sends null for some settings that are empty.
    let none = |n: &Value, key: &str| n[key].as_str().unwrap_or_default().is_empty();
    let lacking = numbers["incoming_phone_numbers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n["voice_url"].as_str() == Some(answer_url))
        // With either, Twilio looks at neither address of the number.
        .filter(|n| none(n, "voice_application_sid") && none(n, "trunk_sid"))
        .filter(|n| none(n, "voice_fallback_url"))
        .filter_map(|n| n["sid"].as_str());
    let mut set = 0;
    for sid in lacking {
        let req = ureq::post(&twilio_url(
            cfg,
            &format!("/IncomingPhoneNumbers/{sid}.json"),
        ));
        let form = [("VoiceFallbackUrl", FALLBACK_URL.trim())];
        twilio(cfg, req, Some(&form), "a fallback for the agent's number")?;
        set += 1;
    }
    Ok(set)
}

/// The model socket: plain for a local `ws://` peer, TLS for the real ones.
pub(crate) enum ModelStream {
    Plain(PolledStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, PolledStream>>),
}

impl ModelStream {
    fn tcp(&self) -> &TcpStream {
        match self {
            ModelStream::Plain(s) => s.get_ref(),
            ModelStream::Tls(s) => s.get_ref().get_ref(),
        }
    }
}

impl Read for ModelStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            ModelStream::Plain(s) => s.read(buf),
            ModelStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ModelStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            ModelStream::Plain(s) => s.write(buf),
            ModelStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            ModelStream::Plain(s) => s.flush(),
            ModelStream::Tls(s) => s.flush(),
        }
    }
}

type ModelSocket = WebSocket<ModelStream>;

/// Connects to the Realtime model and configures the call's session.
/// `talk` is what a call the model holds by itself needs beyond any other's.
fn open_session(cfg: &BridgeConfig, talk: Option<Value>) -> Result<ModelSocket, CredentialProblem> {
    let url_text = cfg.realtime_url();
    let url = url::Url::parse(&url_text).map_err(|e| {
        CredentialProblem::Rejected(format!("{url_text} is not an address for the model: {e}"))
    })?;
    let host = url
        .host_str()
        .ok_or_else(|| format!("{url_text} has no host"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| format!("{url_text} has no port"))?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host} has no address"))?;
    let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("cannot connect to {host}: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(CONNECT_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(CONNECT_TIMEOUT));
    let stream = if url.scheme() == "wss" {
        ModelStream::Tls(Box::new(tls(&host, tcp)?))
    } else {
        ModelStream::Plain(PolledStream::new(tcp))
    };
    let mut request = url_text
        .into_client_request()
        .map_err(|e| format!("bad Realtime request: {e}"))?;
    let (header, key) = cfg.auth();
    let key = HeaderValue::from_str(&key)
        .map_err(|_| CredentialProblem::Rejected("the API key has characters no key has".into()))?;
    request.headers_mut().insert(header, key);
    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_MODEL_FRAME))
        .max_frame_size(Some(MAX_MODEL_FRAME));
    let (mut ws, _) = tungstenite::client::client_with_config(request, stream, Some(ws_cfg))
        .map_err(|e| match e {
            HandshakeError::Failure(tungstenite::Error::Http(answer)) => {
                cfg.turned_down(&cfg.realtime_model, answer.status().as_u16())
            }
            e => format!("the Realtime handshake with {host} failed: {e}").into(),
        })?;
    let mut session = session_update(&cfg.voice, &cfg.transcription_model);
    if let Some(talk) = talk {
        add_to_session(&mut session["session"], talk);
        // People on a phone won't wait for it to think. Chosen by the agent on 2027-01-02; fairly sure:
        // at "minimal" it talked over half-finished answers, and "low" took 0.1 s longer on trials.
        if cfg.thinks() {
            session["session"]["reasoning"] = json!({"effort": "low"});
        }
    }
    ws.send(Message::text(session.to_string()))
        .map_err(|e| format!("could not configure the Realtime session: {e}"))?;
    let _ = ws.get_ref().tcp().set_read_timeout(Some(POLL));
    Ok(ws)
}

fn tls(
    host: &str,
    tcp: TcpStream,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, PolledStream>, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    // `ring`, as ureq uses: the engine already builds it, and OpenAI does not need
    // post-quantum key exchange.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("bad TLS server name {host}: {e}"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    Ok(rustls::StreamOwned::new(conn, PolledStream::new(tcp)))
}

/// How one stretch of pumping the model socket ended.
enum Pump {
    /// The call ended; the socket can close.
    CallEnded,
    /// The socket dropped while the call goes on.
    Dropped,
}

/// Pumps the call's model socket until the call ends, reconnecting when the socket drops. If
/// the model cannot be reached again, the call is hung up rather than left in dead air.
fn run_leg(
    inner: &Inner,
    leg: &Leg,
    from_sense: &Receiver<Value>,
    mut ws: ModelSocket,
    events: &dyn ModelEvents,
) {
    loop {
        match pump(inner, leg, from_sense, &mut ws, events) {
            Pump::CallEnded => {
                let _ = ws.close(None);
                let _ = ws.flush();
                return;
            }
            Pump::Dropped => {
                events.on_link_dropped(&leg.call_id);
                emit(inner, leg, "model_link_dropped", Level::Warn, None);
                leg.cut_replies_short();
                let Some(fresh) = reconnect(inner, leg, events) else {
                    leg.cut_replies_short();
                    if !leg.closed.load(Ordering::SeqCst) {
                        events.on_link_lost(&leg.call_id);
                        emit(inner, leg, "model_link_lost", Level::Error, None);
                        let _ = update_call(
                            &inner.cfg,
                            &leg.call_id,
                            &[("Status", "completed")],
                            "the hang-up",
                        );
                    }
                    return;
                };
                ws = fresh;
                emit(inner, leg, "model_link_restored", Level::Info, None);
                if leg.talks {
                    // What was meant for the last session means nothing to this one, which is
                    // told all of it anew. The caller's words still count, after that, and so do
                    // the agent's, which it was given to say.
                    let counts = |frame: &Value| {
                        let gives = &frame["response"]["metadata"]["ouro_response_id"];
                        frame["type"] == "input_audio_buffer.append" || gives.is_string()
                    };
                    let still: Vec<Value> = from_sense
                        .try_iter()
                        .filter(|frame| counts(frame) && !lock(&leg.replies).has_ended(frame))
                        .collect();
                    for frame in events.catch_up(&leg.call_id).iter().chain(&still) {
                        let _ = ws.write(Message::text(frame.to_string()));
                    }
                    let _ = ws.flush();
                }
                events.on_link_restored(&leg.call_id);
            }
        }
    }
}

fn reconnect(inner: &Inner, leg: &Leg, events: &dyn ModelEvents) -> Option<ModelSocket> {
    for attempt in 1..=inner.cfg.reconnect.max_attempts {
        let wait = Duration::from_millis(inner.cfg.reconnect.backoff_ms(attempt));
        let deadline = std::time::Instant::now() + wait;
        while std::time::Instant::now() < deadline {
            if leg.closed.load(Ordering::SeqCst) {
                return None;
            }
            std::thread::sleep(POLL);
        }
        if let Ok(ws) = open_session(&inner.cfg, events.talk_session(&leg.call_id)) {
            return Some(ws);
        }
    }
    None
}

fn pump(
    inner: &Inner,
    leg: &Leg,
    from_sense: &Receiver<Value>,
    ws: &mut ModelSocket,
    events: &dyn ModelEvents,
) -> Pump {
    loop {
        loop {
            match from_sense.try_recv() {
                Ok(frame) => {
                    if lock(&leg.replies).has_ended(&frame) {
                        continue;
                    }
                    if ws.write(Message::text(frame.to_string())).is_err() {
                        return Pump::Dropped;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Pump::CallEnded,
            }
        }
        if ws.flush().is_err() {
            return Pump::Dropped;
        }
        match ws.read() {
            Ok(Message::Text(text)) => {
                if let Ok(event) = serde_json::from_str::<Value>(text.as_str()) {
                    on_model_event(inner, leg, &event, events);
                }
            }
            Ok(Message::Close(_)) => return Pump::Dropped,
            Ok(_) => {}
            Err(e) if would_block(&e) => {}
            Err(_) => return Pump::Dropped,
        }
    }
}

/// Handles one Realtime server event: reply bookkeeping and audio here, everything else to the
/// sense.
fn on_model_event(inner: &Inner, leg: &Leg, event: &Value, events: &dyn ModelEvents) {
    let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
    // Neither its words nor the tools it called count.
    let part_of = event["response_id"].as_str();
    if part_of.is_some_and(|id| lock(&leg.replies).called_off.contains(id)) {
        // The model still remembers the call, and would wait for what comes of it.
        if ty == "response.function_call_arguments.done" {
            let _ = leg.send_model(json!({"type": "conversation.item.create", "item": {
                "type": "function_call_output", "call_id": event["call_id"],
                "output": "This was called off, so nobody got it and nothing was done.",
            }}));
        }
        return;
    }
    // It looks at who answered, and is no part of what is said.
    if event["response"]["metadata"][WHO_ANSWERED].is_string() {
        if ty == "response.done" {
            events.on_model_event(&leg.call_id, event);
        }
        return;
    }
    match ty {
        "response.created" => {
            let response = event.get("response");
            if leg.talks && event["response"]["metadata"]["ouro_response_id"].is_null() {
                let id = event["response"]["id"].as_str().unwrap_or_default();
                lock(&leg.replies).own.insert(id.into(), false);
                // Looked at after it is known, so a hush now finds it, or it finds the hush.
                if leg.hushed.load(Ordering::SeqCst) {
                    leg.call_off(false);
                    return;
                }
                events.on_model_event(&leg.call_id, event);
                return;
            }
            let (Some(model_id), Some(ours)) = (
                response.and_then(|r| r.get("id")).and_then(Value::as_str),
                response
                    .and_then(|r| r.get("metadata"))
                    .and_then(|m| m.get("ouro_response_id"))
                    .and_then(Value::as_str),
            ) else {
                return;
            };
            let cancelled = {
                let mut replies = lock(&leg.replies);
                if replies.by_model_id.contains_key(model_id) {
                    return;
                }
                let Some((id, text)) = replies.requested.remove_entry(ours) else {
                    return;
                };
                replies
                    .by_model_id
                    .insert(model_id.into(), Readback::new(id, text));
                replies.cancelled.contains(ours)
            };
            if cancelled {
                let _ = leg.send_model(json!({"type": "response.cancel", "response_id": model_id}));
            }
        }
        "response.output_audio.delta" | "response.audio.delta" => {
            let (Some(model_id), Some(delta)) = (
                event.get("response_id").and_then(Value::as_str),
                event
                    .get("delta")
                    .and_then(Value::as_str)
                    .and_then(|d| STANDARD.decode(d).ok()),
            ) else {
                return;
            };
            // From here it has begun: whoever waits for it to be heard waits for its mark.
            let own = lock(&leg.replies).own.get_mut(model_id).map(|played| {
                *played = true;
            });
            if leg.talks && own.is_some() {
                // First: once it plays, its mark can come back.
                let mut heard = event.clone();
                heard["type"] = json!("response.output_audio.delta");
                heard["bytes"] = json!(delta.len());
                events.on_model_event(&leg.call_id, &heard);
                let replies = lock(&leg.replies);
                if replies.own.contains_key(model_id) {
                    let _ = leg.play(&delta);
                }
                return;
            }
            // Held while it plays, so a cancel's `clear` always follows the audio it flushes.
            let replies = lock(&leg.replies);
            if replies
                .by_model_id
                .get(model_id)
                .is_some_and(|reply| !replies.cancelled.contains(&reply.id))
            {
                let _ = leg.play(&delta);
            }
        }
        "response.output_audio_transcript.delta"
        | "response.output_audio_transcript.done"
        | "response.audio_transcript.delta"
        | "response.audio_transcript.done" => {
            let id = event["response_id"].as_str().unwrap_or("");
            // Words it was given to read out are known already.
            if let Some(reply) = lock(&leg.replies).by_model_id.get_mut(id) {
                if ty.ends_with("done") {
                    reply.transcript_done(event);
                }
                return;
            }
            let mut own = event.clone();
            own["type"] = json!(ty.replace("response.audio_", "response.output_audio_"));
            events.on_model_event(&leg.call_id, &own);
        }
        "response.done" => {
            let response = &event["response"];
            let Some(model_id) = response["id"].as_str() else {
                return;
            };
            let finished = {
                let mut replies = lock(&leg.replies);
                replies
                    .by_model_id
                    .remove(model_id)
                    .filter(|reply| !replies.cancelled.remove(&reply.id))
            };
            let status = response["status"].as_str().unwrap_or("");
            let own = {
                let mut replies = lock(&leg.replies);
                replies.called_off.remove(model_id);
                replies.own.remove(model_id)
            };
            if own == Some(true) {
                let cut = if status == "completed" { "" } else { CUT_SHORT };
                leg.mark(&format!("{cut}{}", own_id(model_id)));
            }
            if leg.talks {
                events.on_model_event(&leg.call_id, event);
            }
            if status == "failed" || status == "incomplete" {
                emit(inner, leg, "reply_not_completed", Level::Warn, Some(status));
            }
            // The mark comes back from Twilio once the caller has heard everything before it,
            // and that releases the floor for the next reply.
            if let Some(reply) = finished {
                if status == "completed" {
                    leg.mark(&reply.id);
                    inner.telemetry.emit(reply.report(&leg.call_id, response));
                } else {
                    leg.mark(&format!("{CUT_SHORT}{}", reply.id));
                }
            }
        }
        "error" => {
            let message = event
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            emit(inner, leg, "model_error", Level::Warn, Some(message));
            if leg.talks {
                events.on_model_event(&leg.call_id, event);
            }
            // A reply the model refused to start would hold the floor forever; a mark frees it.
            let refused = event
                .get("error")
                .and_then(|e| e.get("event_id"))
                .and_then(Value::as_str)
                .filter(|id| lock(&leg.replies).requested.remove(*id).is_some());
            if let Some(ours) = refused {
                leg.mark(&format!("{CUT_SHORT}{ours}"));
            }
        }
        _ => events.on_model_event(&leg.call_id, event),
    }
}

fn emit(inner: &Inner, leg: &Leg, event: &str, level: Level, detail: Option<&str>) {
    let mut e = TelemetryEvent::new("sense_voice", event, level, now_ms())
        .attr("call_id", leg.call_id.as_str());
    if let Some(d) = detail {
        e = e.attr("detail", d);
    }
    inner.telemetry.emit(e);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_model_that_thinks_is_told_how_hard() {
        let mut cfg = BridgeConfig::new("AC1", "token", "key");
        for (model, thinks) in [
            ("gpt-realtime-2", true),
            ("gpt-realtime-2.1", true),
            ("gpt-realtime-2-mini", true),
            ("gpt-realtime-2025-08-28", false),
            ("gpt-realtime", false),
            ("gpt-realtime-mini-2025-10-06", false),
        ] {
            cfg.realtime_model = model.into();
            assert_eq!(cfg.thinks(), thinks, "{model}");
        }
    }
}
