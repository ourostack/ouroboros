//! `VoiceHandler` (`SenseHandler`): manages live calls, routes outbound spoken replies through
//! `VoiceFloorController`, handles socket-drop reconnect + audio buffering via
//! `RealtimeSessionManager`, and executes typed host->plugin call-control frames
//! (`voice_place_call`, `voice_pass`, `voice_send_dtmf`, `voice_end_call`, `response.cancel`).
//!
//! Every effect on a call goes through its media actuator, a [`CallControlSink`]. Without a
//! live one ([`UnconfiguredCallControl`]) speech, caller audio and call control fail with an
//! explicit `unavailable` error: the handler reports a reply as delivered, or an action as done,
//! only when the actuator did it.

use crate::capabilities_of;
use crate::dial::{Dialer, OUTCOME_WAIT, PlacedCall};
use crate::opening::{Called, Due, Opening};
use crate::outbox::Outbox;
use crate::talk::{Act, ONE_BREATH, THEM, Talk, WRITTEN, own_id};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionRequest, ActionResult, Capabilities, DeliveryReceipt, HealthStatus, InboundParams,
    OutboundParams, RpcError, SenseClient, SenseHandler, code, now_ms, random_token_hex,
};
use ouro_voice_sense::control::{
    Followed, VoiceAnswer, VoiceControlCommand, decode_control_request,
};
use ouro_voice_sense::floor::{BargeInCancel, FloorDecision, GateAction, VoiceFloorController};
use ouro_voice_sense::reconnect::{AudioChunk, LinkState, RealtimeSessionManager, ReconnectConfig};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the sense says, in its health and its errors, when no live media actuator is attached.
pub const NO_MEDIA_ACTUATOR: &str = "no live voice media actuator configured";

/// The explicit refusal of a voice effect (`what`: `voice speech`, `voice_end_call`, ...) that
/// needs a live media actuator. It is never turned into a receipt or a success.
pub fn media_unavailable(what: &str) -> RpcError {
    RpcError {
        code: code::UNSUPPORTED,
        message: format!("{what} unavailable: {NO_MEDIA_ACTUATOR}"),
        data: Some(json!({"unavailable": true, "reason": "no_live_media_actuator"})),
    }
}

#[derive(Default)]
pub struct ShutdownSignal {
    done: Mutex<bool>,
    cv: Condvar,
}

impl ShutdownSignal {
    pub fn trigger(&self) {
        *lock(&self.done) = true;
        self.cv.notify_all();
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let g = lock(&self.done);
        match self.cv.wait_timeout_while(g, timeout, |d| !*d) {
            Ok((guard, _)) => *guard,
            Err(e) => *e.into_inner().0,
        }
    }
}

/// What the model leg tells the sense about a call: its events (transcripts, caller speech) and
/// the state of its link.
pub trait ModelEvents: Send + Sync {
    /// One OpenAI Realtime server event the media actuator did not consume itself.
    fn on_model_event(&self, call_id: &str, event: &Value);
    /// The model link dropped; caller audio is buffered until it is back.
    fn on_link_dropped(&self, call_id: &str);
    /// The model link is back; buffered caller audio goes out ahead of newer audio.
    fn on_link_restored(&self, call_id: &str);
    /// The model can't be reached again, so the call is being hung up.
    fn on_link_lost(&self, _call_id: &str) {}
    /// What a new session of a call the model talks on has to know, before anything else.
    fn catch_up(&self, _call_id: &str) -> Vec<Value> {
        vec![]
    }
    /// What the call's session holds beyond the usual, when the model talks on it by itself.
    fn talk_session(&self, _call_id: &str) -> Option<Value> {
        None
    }
}

/// A call's media stream as the sense hands it to the actuator: frames for the caller go out on
/// `to_caller` (Twilio Media Streams JSON), and `events` hears from the model leg.
pub struct CallLeg {
    pub call_id: String,
    pub stream_sid: String,
    pub to_caller: std::sync::mpsc::Sender<Value>,
    pub events: Arc<dyn ModelEvents>,
}

/// A call's live media actuator: it plays assistant speech to the caller, carries caller audio
/// to the model, and acts on the call. [`crate::bridge::TwilioRealtimeBridge`] implements it;
/// [`UnconfiguredCallControl`] stands in when there is none.
pub trait CallControlSink: Send + Sync {
    /// Names the attached media actuator, or `None` when there is no live one. With `None` the
    /// sense admits no calls, declares no realtime voice or call-control actions, and reports
    /// every voice effect unavailable.
    fn media_actuator(&self) -> Option<&str>;
    /// What health says while there is no live actuator, and why there is none.
    fn down(&self) -> (HealthStatus, String) {
        (HealthStatus::NeedsConfig, NO_MEDIA_ACTUATOR.into())
    }
    /// Takes over an admitted call's media stream. An error means the call cannot be held.
    fn attach(&self, _leg: CallLeg) -> Result<(), RpcError> {
        Ok(())
    }
    /// The call's media stream closed.
    fn detach(&self, _call_id: &str) {}
    /// Whether the model behind this actuator may hold a conversation by itself.
    fn talks(&self) -> bool {
        false
    }
    /// Sends one frame to a call's model.
    fn tell_model(&self, _call_id: &str, _frame: Value) -> Result<(), RpcError> {
        Err(media_unavailable("the voice's own conversation"))
    }
    /// They talk over a reply the model made by itself: no more of it is played, and `clear_frame`
    /// drops what Twilio has. Returns how much of it they hadn't heard, in bytes of mu-law.
    fn talked_over(&self, _call_id: &str, _clear_frame: Option<&Value>) -> usize {
        0
    }
    /// `text` will be said soon: gets its sound ready, so it starts at once.
    fn get_ready(&self, _text: &str) {}
    /// Starts playing `text` to the caller as reply `response_id`.
    fn speak(&self, call_id: &str, response_id: &str, text: &str) -> Result<(), RpcError>;
    /// Carries one chunk of caller audio to the model. Chunks for a call arrive in `seq` order.
    fn forward_caller_audio(&self, call_id: &str, chunk: &AudioChunk) -> Result<(), RpcError>;
    /// A mark the actuator sent to time its audio's trip to the caller's line came back.
    fn trip_mark_returned(&self, _call_id: &str, _name: &str) {}
    /// Stops a reply now. `cancel_frame` is the Realtime `response.cancel` for the model;
    /// `clear_frame`, when present, is the Twilio `clear` that flushes audio already queued for
    /// the caller.
    fn cancel_response(
        &self,
        call_id: &str,
        cancel_frame: &Value,
        clear_frame: Option<&Value>,
    ) -> Result<(), RpcError>;
    fn send_dtmf(&self, call_id: &str, digits: &str) -> Result<(), RpcError>;
    /// Dials `to`. Once answered, Twilio fetches `answer_url` (the sense's `/incoming`), so the
    /// call takes the incoming path; its final status goes to `status_url`.
    fn place_call(
        &self,
        _to: &str,
        _answer_url: &str,
        _status_url: &str,
    ) -> Result<PlacedCall, RpcError> {
        Err(media_unavailable("voice_place_call"))
    }
    fn transfer_call(
        &self,
        call_id: &str,
        target: &str,
        warm_transfer: bool,
    ) -> Result<(), RpcError>;
    fn hangup(&self, call_id: &str, reason: &str) -> Result<(), RpcError>;
}

/// The actuator `sense-voice` runs with when its media plane cannot run, carrying the reason
/// (a missing or rejected credential, or a service out of reach). Every effect fails with
/// `unavailable`, so nothing claims a caller heard a reply or a call moved.
pub struct UnconfiguredCallControl(HealthStatus, String);

impl Default for UnconfiguredCallControl {
    fn default() -> Self {
        Self::because(NO_MEDIA_ACTUATOR)
    }
}

impl UnconfiguredCallControl {
    pub fn because(reason: impl Into<String>) -> Self {
        Self(HealthStatus::NeedsConfig, reason.into())
    }

    /// Nothing to set up: a service the sense needs is out of reach.
    pub fn unreachable(reason: impl Into<String>) -> Self {
        Self(HealthStatus::Error, reason.into())
    }
}

impl CallControlSink for UnconfiguredCallControl {
    fn media_actuator(&self) -> Option<&str> {
        None
    }
    fn down(&self) -> (HealthStatus, String) {
        (self.0, self.1.clone())
    }
    fn speak(&self, _call_id: &str, _response_id: &str, _text: &str) -> Result<(), RpcError> {
        Err(media_unavailable("voice speech"))
    }
    fn forward_caller_audio(&self, _call_id: &str, _chunk: &AudioChunk) -> Result<(), RpcError> {
        Err(media_unavailable("caller audio"))
    }
    fn cancel_response(
        &self,
        _call_id: &str,
        _cancel_frame: &Value,
        _clear_frame: Option<&Value>,
    ) -> Result<(), RpcError> {
        Err(media_unavailable("response.cancel"))
    }
    fn send_dtmf(&self, _call_id: &str, _digits: &str) -> Result<(), RpcError> {
        Err(media_unavailable("voice_send_dtmf"))
    }
    fn transfer_call(
        &self,
        _call_id: &str,
        _target: &str,
        _warm_transfer: bool,
    ) -> Result<(), RpcError> {
        Err(media_unavailable("voice_pass"))
    }
    fn hangup(&self, _call_id: &str, _reason: &str) -> Result<(), RpcError> {
        Err(media_unavailable("voice_end_call"))
    }
}

pub struct ActiveCallState {
    pub call_id: String,
    pub transport: String,
    pub caller_external_id: String,
    pub floor: VoiceFloorController,
    pub link: RealtimeSessionManager,
    /// The last reply whose audio stopped before its end.
    cut_short: Option<String>,
    /// A retry must not replay last words already dispatched and subsequently heard.
    closing: Option<(String, String)>,
    /// Held while this call's caller audio is taken from the link and handed to the actuator,
    /// so live frames and a reconnect replay reach the model in order.
    audio_turn: Arc<Mutex<()>>,
    /// Order speech dispatch, stopping it and hangup without blocking audio or other calls.
    speech_turn: Arc<Mutex<()>>,
    caller_since: Option<Instant>,
    /// Whether the actuator is currently refusing this call's caller audio.
    caller_audio_failing: bool,
    /// The agent placed this call.
    placed: bool,
    /// Its first words, until they've been said and answered.
    opening: Option<Opening>,
    /// How often the agent has been put on the line. 0 at the end means they heard nothing.
    replies: u32,
}

/// Whether a reply went to the actuator, or the floor held it.
enum Speech {
    Spoken,
    Held(FloorDecision),
}

/// Why the agent did not hang up: something it said was not heard to its end.
fn still_open(why: &str) -> RpcError {
    let message = format!("The line is still open: {why}, so they may not have heard all you said");
    RpcError::new(code::TERMINAL, message)
}

/// How long the sense's own public address gets to answer a probe: what Twilio and OpenAI get in
/// `bridge.rs`. Chosen by the session that wrote the probe, 2026-12-25; moderately sure.
const OWN_ADDRESS_WAIT: Duration = Duration::from_secs(10);

/// Why a call ended that nobody here hung up.
const STREAM_CLOSED: &str = "stream_closed";

/// How long `voice_follow` waits for news before the daemon asks again: inside the 60 seconds an
/// action has. Chosen by the agent on issue 5606 on 2026-12-31; fairly sure.
const FOLLOW_WAIT: Duration = Duration::from_secs(45);

/// One hang-up's total wait for speech, including its last words. Chosen for #6076 by its
/// implementation worker on 2027-01-01; a conservative guess matching #5990's ten-second wait.
const HEARD_WAIT: Duration = Duration::from_secs(10);

pub struct VoiceHandler {
    public_base_url: String,
    /// Tells this process from another agent's or another Mac's, which may hold the same Twilio
    /// token: asked through a public address, it says where that address leads.
    instance: String,
    /// Where the HTTP server listens and for which agent, once it does.
    served: OnceLock<SocketAddr>,
    dialer: Dialer,
    reconnect: ReconnectConfig,
    control: Arc<dyn CallControlSink>,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    calls: Mutex<HashMap<String, ActiveCallState>>,
    /// Woken when a reply stops playing: heard to its end, cut off, or its call over.
    speech_over: Condvar,
    // A turn can outlive its call. Keep only recent call IDs, never the audio.
    ended: Mutex<VecDeque<String>>,
    /// Recent receipts. A repeated reply gets its own back instead of playing twice, so
    /// `call_ended` means no attempt at that reply was ever spoken.
    receipts: Mutex<VecDeque<DeliveryReceipt>>,
    receipt_turns: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    outbox: Arc<Outbox>,
    /// Whose phone it is, once the sense has said.
    agent_id: OnceLock<String>,
    /// The calls the model talks on by itself. They outlive the call's own record, so the agent
    /// can still take the words of one that has ended.
    talks: Mutex<HashMap<String, Talk>>,
    /// Woken when one of them has something for the agent.
    talk_news: Condvar,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl VoiceHandler {
    /// A handler for a sense Twilio reaches at `public_base_url`.
    pub fn new(
        public_base_url: &str,
        reconnect: ReconnectConfig,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        let outbox = Outbox::new(Arc::clone(&telemetry), Arc::clone(&shutdown));
        Self {
            public_base_url: public_base_url.trim_end_matches('/').into(),
            instance: random_token_hex(16),
            served: OnceLock::new(),
            dialer: Dialer::default(),
            reconnect,
            control,
            telemetry,
            shutdown,
            calls: Mutex::new(HashMap::new()),
            speech_over: Condvar::new(),
            ended: Mutex::new(VecDeque::new()),
            receipts: Mutex::new(VecDeque::new()),
            receipt_turns: Mutex::new(HashMap::new()),
            outbox: Arc::new(outbox),
            agent_id: OnceLock::new(),
            talks: Mutex::new(HashMap::new()),
            talk_news: Condvar::new(),
            now: Arc::new(Instant::now),
        }
    }

    fn now(&self) -> Instant {
        (self.now)()
    }

    pub(crate) fn belongs_to(&self, agent_id: &str) {
        let _ = self.agent_id.set(agent_id.into());
    }

    /// What the sense can do now.
    pub(crate) fn capabilities(&self) -> Capabilities {
        capabilities_of(&*self.control)
    }

    /// Does `with` to the call's own conversation, if the model holds one there.
    fn talk<T>(&self, call_id: &str, with: impl FnOnce(&mut Talk) -> T) -> Option<T> {
        let done = lock(&self.talks).get_mut(call_id).map(with);
        self.talk_news.notify_all();
        done
    }

    /// What the model's session needs, when it talks on this call by itself.
    pub(crate) fn talk_session(&self, call_id: &str) -> Option<Value> {
        self.talk(call_id, |talk| talk.session())
    }

    /// One event of the model on a call it talks on. `false` on any other call. The host hears
    /// nothing of it: the agent gets the words when it asks for them ([`Self::follow`]).
    pub(crate) fn talk_hears(&self, call_id: &str, event: &Value) -> bool {
        if !lock(&self.talks).contains_key(call_id) {
            return false;
        }
        let now = self.now();
        let item = event["item_id"].as_str().unwrap_or("item");
        match event["type"].as_str().unwrap_or("") {
            "input_audio_buffer.speech_started" => {
                let audio_start_ms = event["audio_start_ms"].as_u64();
                self.they_talk(call_id, item, audio_start_ms);
            }
            "input_audio_buffer.speech_stopped" => {
                self.on_caller_stopped(call_id);
                self.talk(call_id, |talk| talk.they_stop(now));
            }
            "conversation.item.input_audio_transcription.completed" => {
                self.on_caller_transcript(call_id, item);
                let words = event["transcript"].as_str();
                self.talk(call_id, |talk| talk.written(item, words));
            }
            "conversation.item.input_audio_transcription.failed" => {
                self.on_caller_transcript(call_id, item);
                self.talk(call_id, |talk| talk.written(item, None));
            }
            kind => {
                // Before its mark can come back.
                if kind == "response.output_audio.delta" {
                    let reply = own_id(event["response_id"].as_str().unwrap_or(""));
                    let waited = self.talk(call_id, |talk| talk.waited(now));
                    self.own_reply_starts(call_id, &reply, waited.unwrap_or_default());
                }
                self.talk(call_id, |talk| talk.model(event, now));
            }
        }
        true
    }

    /// The model's own reply `id` makes a sound, `waited` after they last said anything.
    fn own_reply_starts(&self, call_id: &str, id: &str, waited: Duration) {
        if let Some(call) = lock(&self.calls).get_mut(call_id)
            && call.floor.active_response_id() != Some(id)
        {
            let _ = call.floor.on_assistant_speech_started(id);
            call.closing = None;
            call.replies += 1;
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "own_reply", Level::Info, now_ms())
                    .attr("call_id", call_id)
                    .attr("response_id", id)
                    .attr("waited_ms", waited.as_millis() as u64),
            );
        }
    }

    /// They started talking on a call the model holds: what they hadn't heard yet of its reply is
    /// not played.
    fn they_talk(&self, call_id: &str, item: &str, audio_start_ms: Option<u64>) {
        self.log_caller_speech(call_id, item, audio_start_ms);
        // In turn with a hang-up, which looks for this right before it goes ahead: the floor and the
        // conversation learn of it together.
        let turn = self.speech_turn(call_id).ok();
        let _dispatch = turn.as_deref().map(lock);
        let interrupts = lock(&self.calls).get_mut(call_id).and_then(|call| {
            call.caller_since = Some(self.now());
            call.closing = None;
            // The opening is heard out.
            let opening = call.opening.as_mut().is_some_and(|o| o.talks(item));
            (!opening).then(|| call.floor.on_caller_speech_started(item))
        });
        let unplayed = interrupts.map_or(0, |cancel| {
            let clear = cancel.as_ref().and_then(|c| c.twilio_clear_frame.as_ref());
            self.control.talked_over(call_id, clear)
        });
        self.talk(call_id, |talk| talk.they_start(item, unplayed, self.now()));
        self.speech_over.notify_all();
    }

    /// Does what the call's own conversation has to do now, on a call the model talks on.
    pub(crate) fn talk_when_due(self: &Arc<Self>, call_id: &str) {
        // Asked every few milliseconds, so it wakes nobody.
        let due = || {
            let mut talks = lock(&self.talks);
            talks.get_mut(call_id)?.due(self.now())
        };
        while let Some(act) = due() {
            match act {
                Act::Tell(frame) => {
                    let _ = self.control.tell_model(call_id, frame);
                }
                Act::Press(keys) => {
                    let _ = self.control.send_dtmf(call_id, &keys);
                }
                // It waits until they've heard the goodbye, and the line's audio can't.
                Act::HangUp => {
                    let (handler, call_id) = (Arc::clone(self), call_id.to_string());
                    std::thread::spawn(move || {
                        // What they say meanwhile keeps the line open.
                        let agreed = || {
                            let talks = lock(&handler.talks);
                            talks.get(&call_id).is_some_and(Talk::is_leaving)
                        };
                        if let Err(e) = handler.hang_up(&call_id, None, "voice_done", agreed) {
                            handler.talk(&call_id, |talk| talk.hang_up_failed(&e.message));
                        }
                    });
                }
            }
        }
    }

    /// Gives the model the agent's answer, if there is one. Without one, waits until the call has
    /// something for the agent: a question, or its end.
    fn follow(&self, call: &Followed, answer: Option<VoiceAnswer>) -> Result<Value, RpcError> {
        // Somebody who gave an answer, or doesn't know the call's id yet, first hears that it got
        // here, and asks again.
        let wait = match (call, &answer) {
            (Followed::Call(_), None) => FOLLOW_WAIT,
            _ => Duration::ZERO,
        };
        let deadline = Instant::now() + wait;
        if let Followed::Key(key) = call
            && !lock(&self.talks).values().any(|talk| talk.is_for(key))
        {
            // It may be being dialed this moment.
            self.dialer.wait_dialed();
        }
        let mut talks = lock(&self.talks);
        // Nobody holds a call that wasn't answered.
        let gone = || {
            let news = self.dialer.unanswered(|sid, asked_as| match call {
                Followed::Call(id) => id == sid,
                Followed::Key(key) => asked_as == Some(key),
            });
            let mut news = news.ok_or_else(|| {
                RpcError::new(code::TERMINAL, "nothing is known of that call any more")
            })?;
            news["news"] = json!("unanswered");
            Ok(news)
        };
        let call_id = match call {
            Followed::Call(id) => id.clone(),
            Followed::Key(key) => match talks.iter().find(|(_, talk)| talk.is_for(key)) {
                Some((id, _)) => id.clone(),
                None => return gone(),
            },
        };
        if let Some(answer) = answer {
            let Some(talk) = talks.get_mut(&call_id) else {
                return gone();
            };
            talk.answer(&answer, self.now());
        }
        loop {
            let now = Instant::now();
            let Some(talk) = talks.get(&call_id) else {
                return gone();
            };
            let left = deadline.saturating_duration_since(now);
            let nothing = || left.is_zero().then(|| json!({"news": "none"}));
            if let Some(mut news) = talk.news(now).or_else(nothing) {
                news["call_id"] = json!(call_id);
                return Ok(news);
            }
            // A question can also become ready by waiting.
            talks = self
                .talk_news
                .wait_timeout(talks, left.min(Duration::from_millis(500)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits for what they said last to be written down, if they hung up before it was. It can
    /// only be while the model is still there.
    pub(crate) fn wait_written(&self, call_id: &str) {
        let unwritten = |talks: &mut HashMap<String, Talk>| {
            let talk = talks.get(call_id);
            talk.is_some_and(|talk| talk.is_unwritten(Instant::now()))
        };
        let talks = lock(&self.talks);
        let _ = self.talk_news.wait_timeout_while(talks, WRITTEN, unwritten);
    }

    pub(crate) fn talk_lost(&self, call_id: &str) {
        self.talk(call_id, |talk| talk.ended("a lost connection", self.now()));
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    /// The HTTP server answers at `listen`.
    pub(crate) fn serves(&self, listen: SocketAddr) {
        let _ = self.served.set(listen);
    }

    /// Asks the public address who answers there. This holds up whatever else the daemon asks,
    /// so it waits [`OWN_ADDRESS_WAIT`] at most, slow name lookups included.
    fn who_answers(&self) -> Result<(), String> {
        let (tell, told) = std::sync::mpsc::channel();
        let url = format!("{}/health", self.public_base_url);
        std::thread::spawn(move || {
            let _ = tell.send(health_at(&url));
        });
        let slow = |_| Err("this Mac gets no answer there in time".to_string());
        let (status, who) = told.recv_timeout(OWN_ADDRESS_WAIT).unwrap_or_else(slow)?;
        match who {
            Some(who) if who == self.instance => Ok(()),
            Some(_) => Err("the phone line of another agent or another Mac answers there".into()),
            None => Err(format!(
                "`/health` there answers HTTP {status}, and not as this phone line does"
            )),
        }
    }

    /// The attached media actuator's name, or `None` when there is no live one.
    pub fn media_actuator(&self) -> Option<&str> {
        self.control.media_actuator()
    }

    pub fn is_media_live(&self) -> bool {
        self.media_actuator().is_some()
    }

    /// The status and detail of health while no live media actuator is attached: why, and what
    /// that means for callers and for the agent.
    pub fn down_health(&self) -> (HealthStatus, String) {
        let (status, reason) = self.control.down();
        let means = "calls are refused, and speech and call control return unavailable";
        (status, format!("{reason}: {means}"))
    }

    /// The calls this sense placed.
    pub fn dialer(&self) -> &Dialer {
        &self.dialer
    }

    /// Dials `to`, or reuses the call request `key` already placed (or one to `to` still
    /// ringing), and waits for it to be answered or to fail. Dialing counts against the wait.
    fn place_call(
        &self,
        to: &str,
        purpose: Option<String>,
        opening: Option<String>,
        key: Option<String>,
        follow: bool,
    ) -> Result<Value, RpcError> {
        let deadline = Instant::now() + OUTCOME_WAIT;
        let base = &self.public_base_url;
        let words = opening.clone();
        let (why, asked_as) = (purpose.clone(), key.clone());
        let dial = || {
            if let Some(words) = &words {
                self.control.get_ready(words);
            }
            let placed = self.control.place_call(
                to,
                &format!("{base}/incoming"),
                &format!("{base}/call-status"),
            )?;
            // Before they can pick up, which is what looks for it.
            if let Some(words) = words.filter(|_| follow && self.control.talks()) {
                let now = self.now();
                let agent_id = self.agent_id.get().map_or("", String::as_str);
                let talk = Talk::new(agent_id, to, &words, why, asked_as, now);
                let mut talks = lock(&self.talks);
                talks.retain(|_, talk| !talk.is_forgotten(now));
                talks.insert(placed.call_sid.clone(), talk);
            }
            Ok(placed)
        };
        let (call_sid, dialed) = self
            .dialer
            .place(to, purpose, opening, key, now_ms(), dial)?;
        if dialed {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "call_placed", Level::Info, now_ms())
                    .attr("call_id", call_sid.as_str()),
            );
        }
        let mut call = self
            .dialer
            .wait_outcome(&call_sid, deadline)
            .ok_or_else(|| RpcError::new(code::UNCONFIRMED, "the placed call was forgotten"))?;
        // Nobody follows a call that wasn't answered in time: if they still pick up, it is a
        // session of its own.
        if call["outcome"] != "answered" {
            lock(&self.talks).remove(&call_sid);
        } else if lock(&self.talks).contains_key(&call_sid) {
            call["talks"] = json!(true);
        }
        Ok(call)
    }

    /// Sends a caller's words (or the call's connection) to the host as an inbound turn, without
    /// waiting for it. Until the opening is over they are held, and then go together. A lost
    /// connection only delays them, in order. Words the host never takes
    /// are logged, never dropped: a call the mind never hears is a broken call.
    pub fn deliver(&self, client: &Arc<SenseClient>, params: &InboundParams) {
        let mut params = params.clone();
        let call_id = &params.conversation_id;
        // The first message says that the call connected, and starts the opening's clock. The
        // agent gets the rest of a call the model holds when it asks for it.
        let talks = self.talk(call_id, |talk| {
            match params.transport_meta["dtmf_digit"].as_str() {
                Some(digit) => talk.pressed(digit),
                None => talk.connected(self.now()),
            }
        });
        if talks.is_some() && params.transport_meta["dtmf_digit"].is_string() {
            return;
        }
        // Whoever the agent called is no stranger on that call.
        if let Some(call) = lock(&self.calls).get_mut(&params.conversation_id) {
            if call.placed {
                params.transport_meta["admitted"] = json!(true);
            }
            if let Some(opening) = &mut call.opening {
                opening.hold(params);
                return;
            }
        }
        self.outbox.send(client, params);
    }

    /// Waits until everything given to [`Self::deliver`] was taken by the host or logged.
    pub(crate) fn wait_delivered(&self) {
        self.outbox.wait_settled();
    }

    /// Hands an admitted call's media stream to the actuator.
    pub fn attach_media(&self, leg: CallLeg) -> Result<(), RpcError> {
        self.control.attach(leg)
    }

    /// Tells the actuator the call's media stream closed.
    pub fn detach_media(&self, call_id: &str) {
        self.control.detach(call_id);
    }

    /// Calls in progress.
    pub fn active_calls(&self) -> usize {
        lock(&self.calls).len()
    }

    pub fn register_call(
        &self,
        call_id: &str,
        transport: &str,
        caller_external_id: &str,
        stream_sid: Option<&str>,
    ) {
        let mut floor = VoiceFloorController::new(call_id, transport);
        if let Some(sid) = stream_sid {
            floor.set_stream_sid(sid);
        }
        floor.on_call_connected();
        let state = ActiveCallState {
            call_id: call_id.into(),
            transport: transport.into(),
            caller_external_id: caller_external_id.into(),
            floor,
            link: RealtimeSessionManager::new(self.reconnect),
            cut_short: None,
            closing: None,
            audio_turn: Arc::new(Mutex::new(())),
            speech_turn: Arc::new(Mutex::new(())),
            caller_since: None,
            caller_audio_failing: false,
            placed: false,
            opening: None,
            replies: 0,
        };
        lock(&self.calls).insert(call_id.into(), state);
    }

    /// Marks a call as one the agent placed.
    pub fn mark_placed(&self, call_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.placed = true;
        }
    }

    /// Gives a call its first words, to be said without a turn. `called` is who the agent phoned.
    pub(crate) fn open_with(&self, call_id: &str, text: String, called: Option<Called>) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.opening = Some(Opening::new(text, called));
        }
    }

    pub(crate) fn get_ready(&self, text: &str) {
        self.control.get_ready(text);
    }

    /// Says the opening once it is due, and hands the agent the call once they've answered it.
    pub(crate) fn open_when_due(&self, client: &Arc<SenseClient>, call_id: &str) {
        let talks = lock(&self.talks).contains_key(call_id);
        let (text, waited) = {
            let mut calls = lock(&self.calls);
            let Some(call) = calls.get_mut(call_id) else {
                return;
            };
            let Some(opening) = &mut call.opening else {
                return;
            };
            let due = opening.due();
            if talks && let Some(said) = opening.is_over() {
                call.opening = None;
                drop(calls);
                self.talk(call_id, |talk| talk.opened(said, self.now()));
                return;
            }
            match due {
                None => return,
                Some(Due::Say(text)) => {
                    let waited = opening.waited();
                    // They've stopped, whether or not their words are written down yet.
                    call.floor.on_caller_unheard();
                    (text, waited)
                }
                Some(Due::Tell(message)) => {
                    call.opening = None;
                    // Queued before anyone can see the opening gone, so it stays first.
                    self.outbox.send(client, *message);
                    return;
                }
            }
        };
        self.talk(call_id, Talk::opens);
        let said = self.speak_through_floor(call_id, &opening_id(call_id), &text);
        let said = matches!(said, Ok(Speech::Spoken));
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", "opening", Level::Info, now_ms())
                .attr("call_id", call_id)
                .attr("said", said)
                .attr("waited_ms", waited.as_millis() as u64),
        );
        if !said {
            self.opening_over(call_id, false);
        }
    }

    /// The line is closing: what was held for the agent goes to it, so no words are lost.
    pub(crate) fn hand_over(&self, client: &Arc<SenseClient>, call_id: &str) {
        if lock(&self.talks).contains_key(call_id) {
            return;
        }
        let mut calls = lock(&self.calls);
        let opening = calls.get_mut(call_id).and_then(|c| c.opening.take());
        if let Some(message) = opening.and_then(|mut o| o.hung_up()) {
            self.outbox.send(client, message);
        }
    }

    fn opening_over(&self, call_id: &str, said: bool) {
        if let Some(call) = lock(&self.calls).get_mut(call_id)
            && let Some(opening) = &mut call.opening
            && let Some(item) = opening.over(said)
        {
            let _ = call.floor.on_caller_speech_started(item);
        }
    }

    /// The model heard the caller stop talking.
    pub(crate) fn on_caller_stopped(&self, call_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.caller_since = None;
            if let Some(opening) = &mut call.opening {
                opening.stops();
            }
        }
    }

    pub fn caller_external_id(&self, call_id: &str) -> Option<String> {
        lock(&self.calls)
            .get(call_id)
            .map(|c| c.caller_external_id.clone())
    }

    pub fn call_identity(&self, call_id: &str) -> Option<(String, String)> {
        lock(&self.calls)
            .get(call_id)
            .map(|c| (c.transport.clone(), c.caller_external_id.clone()))
    }

    /// Carries one frame of caller audio from the media stream on to the model.
    pub fn on_inbound_mulaw(&self, call_id: &str, samples: &[u8], frame_ms: u64, now: u64) {
        let Some(turn) = self.audio_turn(call_id) else {
            return;
        };
        let _in_order = lock(&turn);
        let chunk = lock(&self.calls)
            .get_mut(call_id)
            .and_then(|c| c.link.on_inbound_audio(samples.to_vec(), frame_ms, now));
        if let Some(chunk) = chunk {
            self.deliver_caller_audio(call_id, &chunk);
        }
    }

    /// Hands back a mark the actuator timed its audio with.
    pub fn on_trip_mark(&self, call_id: &str, name: &str) {
        self.control.trip_mark_returned(call_id, name);
    }

    /// The model heard the caller start talking (`speech_started`) as conversation item
    /// `item_id`: a reply in progress stops at once. `audio_start_ms` is where in the call's
    /// audio the model heard it start; the log keeps it, so a recording shows which sound it was.
    pub fn on_caller_speech(
        &self,
        call_id: &str,
        item_id: &str,
        audio_start_ms: Option<u64>,
    ) -> Option<BargeInCancel> {
        self.log_caller_speech(call_id, item_id, audio_start_ms);
        let (cancel, turn) = {
            let mut calls = lock(&self.calls);
            let call = calls.get_mut(call_id)?;
            call.caller_since = Some(self.now());
            call.closing = None;
            if call.opening.as_mut().is_some_and(|o| o.talks(item_id)) {
                return None;
            }
            let cancel = call.floor.on_caller_speech_started(item_id)?;
            (cancel, Arc::clone(&call.speech_turn))
        };
        // The floor is theirs already, so no new reply starts. One may still be on its way to
        // the model: stop it after it gets there, or it plays over them.
        let _dispatch = lock(&turn);
        let _ = self.stop_speech(
            call_id,
            "caller_speech",
            &cancel.realtime_cancel_frame,
            cancel.twilio_clear_frame.as_ref(),
        );
        Some(cancel)
    }

    fn log_caller_speech(&self, call_id: &str, item_id: &str, audio_start_ms: Option<u64>) {
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", "caller_speech", Level::Info, now_ms())
                .attr("call_id", call_id)
                .attr("item_id", item_id)
                .attr("audio_start_ms", audio_start_ms),
        );
    }

    pub fn on_caller_transcript(&self, call_id: &str, item_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.floor.on_caller_transcript_final(item_id);
        }
    }

    /// What the caller said as `item_id` can't be written down. Says whether that is news for the
    /// agent now: while a call opens, the opening passes it on.
    pub fn on_transcription_failed(&self, call_id: &str, item_id: &str) -> bool {
        let mut calls = lock(&self.calls);
        let Some(call) = calls.get_mut(call_id) else {
            return false;
        };
        call.floor.on_caller_transcript_final(item_id);
        if let Some(opening) = &mut call.opening {
            opening.unclear(item_id);
            return false;
        }
        !call.floor.is_terminal()
    }

    pub fn on_assistant_speech_started(&self, call_id: &str, response_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            let _ = call.floor.on_assistant_speech_started(response_id);
            call.closing.take_if(|(id, _)| id != response_id);
        }
    }

    pub fn on_assistant_speech_done(&self, call_id: &str, response_id: &str) {
        let mut whole = true;
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.floor.on_assistant_speech_done(response_id);
            whole = call.cut_short.as_deref() != Some(response_id);
        }
        if is_opening(response_id, call_id) {
            self.opening_over(call_id, whole);
        }
        self.talk(call_id, |talk| talk.heard(response_id, whole, self.now()));
        self.speech_over.notify_all();
    }

    /// As [`Self::on_assistant_speech_done`], for a reply the model did not finish.
    pub fn on_assistant_speech_cut_short(&self, call_id: &str, response_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.cut_short = Some(response_id.into());
        }
        self.on_assistant_speech_done(call_id, response_id);
    }

    /// Handles a transient Realtime/SIP socket drop without killing the phone call.
    pub fn on_realtime_socket_drop(&self, call_id: &str, now: u64) -> Option<LinkState> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        call.closing = None;
        let _ = call.link.on_socket_drop(now);
        call.floor.on_caller_unheard();
        // The next session never says that they stopped.
        if let Some(opening) = &mut call.opening {
            opening.stops();
        }
        Some(call.link.state())
    }

    /// Everything a new model session has to know of a call it talks on, to send before it hears
    /// any of their words: it answers those by itself.
    pub(crate) fn catch_up(&self, call_id: &str) -> Vec<Value> {
        self.talk(call_id, |talk| talk.restored(self.now()))
            .unwrap_or_default()
    }

    /// Marks the replacement Realtime/SIP socket connected and replays the caller audio buffered
    /// during the drop to the model, in order, ahead of any newer audio. Returns how many
    /// buffered chunks reached the model.
    pub fn on_realtime_reconnected(&self, call_id: &str) -> usize {
        let Some(turn) = self.audio_turn(call_id) else {
            return 0;
        };
        let _in_order = lock(&turn);
        let buffered = lock(&self.calls)
            .get_mut(call_id)
            .map(|c| c.link.on_reconnected())
            .unwrap_or_default();
        buffered
            .iter()
            .take_while(|chunk| self.deliver_caller_audio(call_id, chunk))
            .count()
    }

    /// Waits within the hang-up's deadline for playback, without claiming an unconfirmed answer
    /// was heard or clearing it. A caller who cuts in keeps the line open.
    fn until_heard(&self, call_id: &str, deadline: Instant) -> Result<(), RpcError> {
        let mut calls = lock(&self.calls);
        let mut talked_over = None;
        loop {
            let call = calls.get(call_id).ok_or_else(|| self.gone(call_id))?;
            let count = call.floor.speech_starts();
            if *talked_over.get_or_insert(count) != count {
                return Err(still_open("they were talking"));
            }
            if call.floor.active_response_id().is_none() {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(self.now());
            if left.is_zero() {
                let mut error = still_open("playback completion is not confirmed");
                error
                    .message
                    .push_str(". Wait for speech to finish, then retry voice_end_call");
                return Err(error);
            }
            calls = self
                .speech_over
                .wait_timeout(calls, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Hangs up once the caller has heard everything being said to them, `last_words` included.
    /// If they start talking meanwhile, over it or in the silence after it, the line stays open:
    /// they may not be done. `agreed` is asked right before, when nothing they say can come between.
    fn hang_up(
        &self,
        call_id: &str,
        last_words: Option<&str>,
        why: &str,
        agreed: impl Fn() -> bool,
    ) -> Result<Value, RpcError> {
        let deadline = self.now() + HEARD_WAIT;
        let speech_starts = || {
            let mut calls = lock(&self.calls);
            let call = calls.get_mut(call_id).ok_or_else(|| self.gone(call_id))?;
            if let Some(since) = call.caller_since {
                if self.now().saturating_duration_since(since) <= ONE_BREATH {
                    return Err(still_open("they were talking"));
                }
                call.floor.on_caller_unheard();
            }
            Ok(call.floor.speech_starts())
        };
        let before = speech_starts()?;
        self.until_heard(call_id, deadline)?;
        if let Some(words) = last_words {
            let words = without_code(words);
            let previous = lock(&self.calls).get(call_id).and_then(|call| {
                call.closing
                    .as_ref()
                    .filter(|(id, text)| text == &words && call.cut_short.as_ref() != Some(id))
                    .map(|(id, _)| id.clone())
            });
            let id = match previous {
                Some(id) => id,
                None => {
                    let id = format!("last:{call_id}:{}", now_ms());
                    let said = self.speak_through_floor(call_id, &id, &words)?;
                    if matches!(said, Speech::Held(_)) {
                        return Err(still_open("they were talking"));
                    }
                    id
                }
            };
            self.until_heard(call_id, deadline)?;
            let calls = lock(&self.calls);
            if calls.get(call_id).and_then(|c| c.cut_short.as_ref()) == Some(&id) {
                return Err(still_open("the voice model broke off"));
            }
        }
        let turn = self.speech_turn(call_id)?;
        // A reply that got in first is heard out too, so nothing the caller might talk over is
        // playing while Twilio hangs up.
        let _dispatch = loop {
            let dispatch = lock(&turn);
            let spoke = speech_starts()? != before;
            if spoke || !agreed() {
                return Err(still_open("they were talking"));
            }
            let quiet = |c: &ActiveCallState| c.floor.active_response_id().is_none();
            if lock(&self.calls).get(call_id).is_none_or(quiet) {
                break dispatch;
            }
            drop(dispatch);
            self.until_heard(call_id, deadline)?;
        };
        // Hang up first: if the line does not drop, the call and its floor stay as they were.
        self.control.hangup(call_id, why).map_err(|mut e| {
            e.message = format!("The line may still be open: {}", e.message);
            if last_words.is_some() {
                e.message += ". They did hear your last words";
            }
            e
        })?;
        self.finish_call(call_id, why);
        Ok(json!({"ended": true}))
    }

    pub fn end_call(&self, call_id: &str) {
        if let Ok(turn) = self.speech_turn(call_id) {
            let _dispatch = lock(&turn);
            self.finish_call(call_id, STREAM_CLOSED);
        }
    }

    fn finish_call(&self, call_id: &str, why: &str) {
        let mut call = {
            // Publish the hangup before a waiting reply can see the call disappear.
            let mut calls = lock(&self.calls);
            let Some(call) = calls.remove(call_id) else {
                return;
            };
            let mut ended = lock(&self.ended);
            ended.push_front(call_id.into());
            ended.truncate(512);
            call
        };
        let who = match why {
            STREAM_CLOSED => THEM,
            _ => "you",
        };
        // Its own ear waits for a pause that no longer comes.
        let broke_off = self.talk(call_id, |talk| talk.broke_off());
        if who == THEM && broke_off == Some(true) {
            let heard = json!({"type": "input_audio_buffer.commit"});
            let _ = self.control.tell_model(call_id, heard);
        }
        self.talk(call_id, |talk| talk.ended(who, self.now()));
        let teardown = call.floor.request_hangup();
        if let Some(frame) = &teardown.cancel_frame {
            let _ = self.stop_speech(
                call_id,
                "call_over",
                frame,
                teardown.twilio_clear_frame.as_ref(),
            );
        }
        call.floor.on_call_ended();
        call.link.close();
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", "call_ended", Level::Info, now_ms())
                .attr("call_id", call_id)
                .attr("reason", why)
                .attr("replies", call.replies),
        );
    }

    fn act(&self, req: &ActionRequest) -> Result<Value, RpcError> {
        let cmd = decode_control_request(req)?;
        if !self.is_media_live() {
            return Err(media_unavailable(req.action.as_str()));
        }
        match cmd {
            VoiceControlCommand::VoicePlaceCall {
                to,
                purpose,
                opening,
                key,
                follow,
            } => self.place_call(&to, purpose, opening, key, follow),
            VoiceControlCommand::VoiceFollow { call, answer } => self.follow(&call, answer),
            VoiceControlCommand::ResponseCancel {
                call_id,
                response_id,
            } => {
                // In turn with replies, so this also stops one still on its way to the model.
                let turn = self.speech_turn(&call_id)?;
                let _dispatch = lock(&turn);
                let (frame, clear) = {
                    let mut calls = lock(&self.calls);
                    let call = calls.get_mut(&call_id).ok_or_else(|| self.gone(&call_id))?;
                    let was_playing = call.floor.active_response_id().is_some();
                    let frame = call.floor.cancel_active_response(response_id.as_deref());
                    // Flush the caller's queued audio only if this cancel stopped the reply
                    // that was playing, not when it cancels some other response.
                    let stopped_playback = was_playing && call.floor.active_response_id().is_none();
                    if stopped_playback {
                        call.closing = None;
                    }
                    let clear = call.floor.clear_frame().filter(|_| stopped_playback);
                    (frame, clear)
                };
                self.stop_speech(&call_id, "agent", &frame, clear.as_ref())?;
                Ok(json!({"cancelled": true, "frame": frame}))
            }
            VoiceControlCommand::VoiceSendDtmf { call_id, digits } => {
                self.speech_turn(&call_id)?;
                self.control.send_dtmf(&call_id, &digits)?;
                Ok(json!({"sent_digits": digits}))
            }
            VoiceControlCommand::VoicePass {
                call_id,
                target,
                warm_transfer,
                ..
            } => {
                self.speech_turn(&call_id)?;
                self.control
                    .transfer_call(&call_id, &target, warm_transfer)?;
                Ok(json!({"transferred": true, "target": target, "warm_transfer": warm_transfer}))
            }
            VoiceControlCommand::VoiceEndCall {
                call_id,
                last_words,
                reason,
            } => self.hang_up(
                &call_id,
                last_words.as_deref(),
                reason.as_deref().unwrap_or("voice_end_call"),
                || true,
            ),
        }
    }

    fn audio_turn(&self, call_id: &str) -> Option<Arc<Mutex<()>>> {
        lock(&self.calls)
            .get(call_id)
            .map(|c| Arc::clone(&c.audio_turn))
    }

    fn speech_turn(&self, call_id: &str) -> Result<Arc<Mutex<()>>, RpcError> {
        let calls = lock(&self.calls);
        let turn = calls.get(call_id).map(|c| Arc::clone(&c.speech_turn));
        turn.ok_or_else(|| self.gone(call_id))
    }

    /// Why there is no such call: it ended, or it never was.
    fn gone(&self, call_id: &str) -> RpcError {
        if lock(&self.ended).iter().any(|id| id == call_id) {
            RpcError::call_ended()
        } else {
            RpcError::new(code::TERMINAL, "unknown voice call")
        }
    }

    /// Plays `text` on the call through the floor gate that every reply passes. If the actuator
    /// fails, the floor is handed back so a reply that never played does not hold up the next one.
    fn speak_through_floor(
        &self,
        call_id: &str,
        response_id: &str,
        text: &str,
    ) -> Result<Speech, RpcError> {
        if !self.is_media_live() {
            return Err(media_unavailable("voice speech"));
        }
        let turn = self.speech_turn(call_id)?;
        let _dispatch = lock(&turn);
        {
            let mut calls = lock(&self.calls);
            let call = calls.get_mut(call_id).ok_or_else(RpcError::call_ended)?;
            let gate = call.floor.gate_response_create(response_id);
            if !gate.allowed {
                self.telemetry.emit(
                    TelemetryEvent::new("sense_voice", "reply_held", Level::Info, now_ms())
                        .attr("call_id", call_id)
                        .attr("response_id", response_id)
                        .attr("reason", gate.reason),
                );
                return Ok(Speech::Held(gate));
            }
            call.floor.on_assistant_speech_started(response_id);
            call.closing = response_id
                .starts_with("last:")
                .then(|| (response_id.into(), text.into()));
        }
        if let Err(e) = self.control.speak(call_id, response_id, text) {
            if let Some(call) = lock(&self.calls).get_mut(call_id)
                && call.floor.active_response_id() == Some(response_id)
            {
                call.floor.on_assistant_speech_done(response_id);
                call.closing = None;
            }
            self.speech_over.notify_all();
            return Err(e);
        }
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.replies += 1;
        }
        Ok(Speech::Spoken)
    }

    /// Stops a reply on the caller's line, and logs what stopped it (`by`). A failure is
    /// reported, never hidden.
    fn stop_speech(
        &self,
        call_id: &str,
        by: &str,
        cancel_frame: &Value,
        clear_frame: Option<&Value>,
    ) -> Result<(), RpcError> {
        let result = self
            .control
            .cancel_response(call_id, cancel_frame, clear_frame);
        self.speech_over.notify_all();
        if let Some(id) = cancel_frame["response_id"].as_str() {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "reply_stopped", Level::Info, now_ms())
                    .attr("call_id", call_id)
                    .attr("response_id", id)
                    .attr("by", by),
            );
        }
        if let Err(e) = &result {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "speech_stop_failed", Level::Warn, now_ms())
                    .attr("call_id", call_id)
                    .attr("code", e.code)
                    .attr("error", e.message.as_str()),
            );
        }
        result
    }

    /// Hands one chunk of caller audio to the actuator. A leg that stops taking audio is
    /// reported when it stops and again when it recovers, not on every 20 ms frame.
    fn deliver_caller_audio(&self, call_id: &str, chunk: &AudioChunk) -> bool {
        let result = self.control.forward_caller_audio(call_id, chunk);
        let failing = result.is_err();
        let changed = lock(&self.calls)
            .get_mut(call_id)
            .is_some_and(|c| std::mem::replace(&mut c.caller_audio_failing, failing) != failing);
        if changed {
            let event = match &result {
                Err(e) => TelemetryEvent::new(
                    "sense_voice",
                    "caller_audio_not_forwarded",
                    Level::Warn,
                    now_ms(),
                )
                .attr("code", e.code)
                .attr("error", e.message.as_str()),
                Ok(()) => TelemetryEvent::new(
                    "sense_voice",
                    "caller_audio_forwarding_resumed",
                    Level::Info,
                    now_ms(),
                ),
            };
            self.telemetry
                .emit(event.attr("call_id", call_id).attr("seq", chunk.seq));
        }
        !failing
    }
}

/// The reply id of a call's opening.
fn opening_id(call_id: &str) -> String {
    format!("open:{call_id}")
}

pub(crate) fn is_opening(response_id: &str, call_id: &str) -> bool {
    response_id.strip_prefix("open:") == Some(call_id)
}

/// The error for a reply the floor did not let through. A held reply can be retried once the
/// floor frees up; a suppressed one (the call is hanging up) never will play.
fn floor_refusal(decision: &FloorDecision) -> RpcError {
    if decision.action == GateAction::Suppress {
        RpcError::new(
            code::TERMINAL,
            format!("voice floor refused the reply: {}", decision.reason),
        )
    } else {
        RpcError::new(
            code::RETRYABLE,
            format!("voice floor held the reply: {}", decision.reason),
        )
    }
}

/// `text` with each code block replaced by a sentence, since code read aloud helps nobody.
fn without_code(text: &str) -> String {
    let mut said = Vec::new();
    let mut in_code = false;
    for line in text.lines() {
        let fence = line.strip_prefix("```");
        if fence.is_some_and(|rest| !rest.contains('`')) {
            in_code = !in_code;
            if in_code {
                said.push(
                    "There's code here that I won't read aloud. Read it before you act on it.",
                );
            }
        } else if !in_code {
            said.push(line);
        }
    }
    said.join("\n")
}

/// The HTTP status at `url`, and which running sense its answer names. A redirect isn't followed:
/// Twilio signs for the address it was given, so a call sent on to another one is refused.
fn health_at(url: &str) -> Result<(u16, Option<String>), String> {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    // `/health` is 503 while the daemon is away; it still says who answers.
    let answer = match agent.get(url).timeout(OWN_ADDRESS_WAIT).call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) if e.kind() == ureq::ErrorKind::Dns => {
            // Every call needs OpenAI too.
            let online = ("api.openai.com", 443).to_socket_addrs().is_ok();
            return Err(match online {
                true => "no such address exists any more".into(),
                false => "this Mac can't look up any address, so it may be offline".into(),
            });
        }
        Err(e) => return Err(format!("this Mac gets no answer there ({e})")),
    };
    let status = answer.status();
    let says = answer.into_string().unwrap_or_default();
    let says: Value = serde_json::from_str(&says).unwrap_or_default();
    Ok((status, says["instance"].as_str().map(str::to_string)))
}

impl SenseHandler for VoiceHandler {
    /// Asks this sense's public address, where Twilio brings calls, and checks this process is
    /// what answers. It calls nobody.
    fn probe(&self) -> Result<String, RpcError> {
        let Some(listen) = self.served.get() else {
            return Err(RpcError::new(code::UNSUPPORTED, "not serving yet"));
        };
        // A caller got through, and asking would hold up what they hear.
        if self.active_calls() > 0 {
            return Ok("calls get in: one is going on now".into());
        }
        let public = &self.public_base_url;
        self.who_answers().map_err(|why| {
            RpcError::new(
                code::RETRYABLE,
                format!(
                    "calls don't seem to get in at {public}: {why}. Fix: start the tunnel or proxy that brings every path of {public} to {listen}; if the address changed, run `ouro connect voice --agent <agent> --public-url <the new one>`"
                ),
            )
        })?;
        Ok(format!("calls get in: {public} reaches this phone line"))
    }

    fn live(&self) -> usize {
        self.active_calls() + self.dialer().ringing(now_ms())
    }

    fn outbound_beside(&self) -> bool {
        true
    }

    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let response_id = format!("resp:{}", p.idempotency_key);
        let cached = || {
            lock(&self.receipts)
                .iter()
                .find(|r| r.external_message_id == response_id)
                .cloned()
        };
        if let Some(receipt) = cached() {
            return Ok(receipt);
        }
        // Serialize only retries of this key, including retries naming another call. No global
        // receipt lock is kept while a call's dispatch or its actuator waits.
        let turn = {
            let mut turns = lock(&self.receipt_turns);
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            Arc::clone(turns.entry(response_id.clone()).or_default())
        };
        let _reply = lock(&turn);
        if let Some(receipt) = cached() {
            return Ok(receipt);
        }
        match self.speak_through_floor(&p.conversation_id, &response_id, &without_code(&p.text))? {
            Speech::Spoken => {
                let receipt = DeliveryReceipt {
                    external_message_id: response_id,
                    delivered_at: now_ms(),
                    other_message_ids: vec![],
                };
                let mut receipts = lock(&self.receipts);
                receipts.push_front(receipt.clone());
                receipts.truncate(512);
                Ok(receipt)
            }
            Speech::Held(decision) => Err(floor_refusal(&decision)),
        }
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        match self.act(req) {
            Ok(done) => ActionResult::ok(&req.request_id, done),
            Err(e) => ActionResult::error(&req.request_id, e),
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_sense_sdk::NullSink;
    use std::sync::mpsc::{Receiver, Sender, channel};

    /// Says when somebody talks over a reply, and stops it only when told to.
    struct SlowToStop {
        stopping: Sender<()>,
        stop: Mutex<Receiver<()>>,
        hangups: Mutex<u32>,
        hangup_wait: Option<(Sender<()>, Mutex<Receiver<()>>)>,
        spoken: Mutex<Vec<String>>,
        on_speak: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl CallControlSink for SlowToStop {
        fn media_actuator(&self) -> Option<&str> {
            Some("test")
        }
        fn talked_over(&self, _: &str, _: Option<&Value>) -> usize {
            self.stopping.send(()).unwrap();
            lock(&self.stop)
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            0
        }
        fn tell_model(&self, _: &str, _: Value) -> Result<(), RpcError> {
            Ok(())
        }
        fn speak(&self, call: &str, _: &str, _: &str) -> Result<(), RpcError> {
            lock(&self.spoken).push(call.into());
            if let Some(on_speak) = &self.on_speak {
                on_speak();
            }
            Ok(())
        }
        fn forward_caller_audio(&self, _: &str, _: &AudioChunk) -> Result<(), RpcError> {
            Ok(())
        }
        fn cancel_response(&self, _: &str, _: &Value, _: Option<&Value>) -> Result<(), RpcError> {
            Ok(())
        }
        fn send_dtmf(&self, _: &str, _: &str) -> Result<(), RpcError> {
            Ok(())
        }
        fn transfer_call(&self, _: &str, _: &str, _: bool) -> Result<(), RpcError> {
            Ok(())
        }
        fn hangup(&self, _: &str, _: &str) -> Result<(), RpcError> {
            *lock(&self.hangups) += 1;
            if let Some((started, gate)) = &self.hangup_wait {
                started.send(()).unwrap();
                lock(gate).recv_timeout(Duration::from_secs(60)).unwrap();
            }
            Ok(())
        }
    }

    fn synthetic_handler() -> (VoiceHandler, Arc<SlowToStop>) {
        let (stopping, _) = channel();
        let (_, stop) = channel();
        let line = Arc::new(SlowToStop {
            stopping,
            stop: Mutex::new(stop),
            hangups: Mutex::new(0),
            hangup_wait: None,
            spoken: Mutex::default(),
            on_speak: None,
        });
        let handler = VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        );
        (handler, line)
    }

    fn synthetic_outbound(call: &str, key: &str) -> OutboundParams {
        use ouro_sense_sdk::{Limits, OutboundKind, testing::MockHost};
        let (host, _) = MockHost::new("synthetic", Limits::default(), false);
        OutboundParams {
            meta: host.meta(),
            idempotency_key: key.into(),
            transport: "voice_pstn".into(),
            conversation_id: call.into(),
            thread_id: None,
            in_reply_to: None,
            kind: OutboundKind::Message,
            stream_id: None,
            text: "Synthetic answer".into(),
            composed_ui: None,
            attachments: vec![],
        }
    }

    fn synthetic_end(call: &str) -> ActionRequest {
        ActionRequest {
            meta: synthetic_outbound(call, "metadata").meta,
            request_id: "synthetic-hangup".into(),
            action: ouro_sense_sdk::ActionName::VoiceEndCall,
            args: json!({"call_id": call}),
            deadline: now_ms() + 60_000,
        }
    }

    #[test]
    fn speech_already_in_progress_keeps_the_line_open_but_noise_expires() {
        let start = Instant::now();
        for elapsed in [
            Duration::ZERO,
            Duration::from_secs(29),
            Duration::from_secs(31),
        ] {
            let (mut handler, line) = synthetic_handler();
            let time = Arc::new(Mutex::new(start));
            let clock = Arc::clone(&time);
            handler.now = Arc::new(move || *lock(&clock));
            handler.register_call("CA1", "voice_pstn", "synthetic", None);
            handler.on_caller_speech("CA1", "still-talking", None);
            // A transcript alone does not mean they have stopped making sound.
            handler.on_caller_transcript("CA1", "still-talking");
            *lock(&time) = start + elapsed;
            let result = handler.execute_action(&synthetic_end("CA1"));
            eprintln!(
                "synthetic speech at {elapsed:?}: {}",
                serde_json::to_string(&result).unwrap()
            );
            if elapsed < Duration::from_secs(30) {
                assert!(
                    result.error.is_some(),
                    "hung up during current speech at {elapsed:?}"
                );
                assert_eq!(*lock(&line.hangups), 0);
                assert_eq!(handler.active_calls(), 1);
                handler.on_caller_stopped("CA1");
                assert!(
                    handler
                        .execute_action(&synthetic_end("CA1"))
                        .error
                        .is_none()
                );
            } else {
                assert!(
                    result.error.is_none(),
                    "an unbroken noisy line must not hold forever"
                );
            }
        }
    }

    #[test]
    fn a_missing_response_done_returns_with_the_line_and_answer_intact() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (mut handler, line) = synthetic_handler();
        let start = Instant::now();
        let reads = AtomicUsize::new(0);
        handler.now = Arc::new(move || {
            start
                + Duration::from_secs(if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    0
                } else {
                    11
                })
        });
        handler.register_call("CA1", "voice_pstn", "synthetic", None);
        handler.on_assistant_speech_started("CA1", "owed-answer");
        let handler = Arc::new(handler);
        let (sent, received) = channel();
        std::thread::scope(|scope| {
            let worker = Arc::clone(&handler);
            scope.spawn(move || {
                sent.send(worker.execute_action(&synthetic_end("CA1")))
                    .unwrap();
            });
            // A watchdog only: the product's ten seconds elapse on the injected clock.
            let bounded = received.recv_timeout(Duration::from_secs(60));
            let intact =
                lock(&handler.calls)["CA1"].floor.active_response_id() == Some("owed-answer");
            let hangups = *lock(&line.hangups);
            // Always release the old implementation too, so a red reproduction leaves no worker.
            handler.on_assistant_speech_done("CA1", "owed-answer");
            let result = bounded.unwrap_or_else(|_| {
                let _ = received.recv_timeout(Duration::from_secs(60));
                panic!("hang-up ignored its elapsed deadline without response.done")
            });
            eprintln!(
                "synthetic missing response.done: {}",
                serde_json::to_string(&result).unwrap()
            );
            let error = result.error.unwrap();
            assert!(error.message.contains("still open"), "{error:?}");
            assert!(error.message.contains("not confirmed"), "{error:?}");
            assert!(intact);
            assert_eq!(hangups, 0);
        });
        assert!(
            handler
                .execute_action(&synthetic_end("CA1"))
                .error
                .is_none()
        );
    }

    #[test]
    fn another_call_progresses_while_hangup_and_a_reply_wait() {
        use ouro_sense_sdk::{ClientConfig, Limits, method, testing::MockHost};
        let (mut handler, mut line) = synthetic_handler();
        let (started, entered) = channel();
        let (release, gate) = channel();
        // The handler owns the other reference; rebuild with the gated actuator.
        drop(handler);
        Arc::get_mut(&mut line).unwrap().hangup_wait = Some((started, Mutex::new(gate)));
        handler = VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        );
        handler.register_call("CA1", "voice_pstn", "synthetic-one", None);
        handler.register_call("CA2", "voice_pstn", "synthetic-two", None);
        let handler = Arc::new(handler);
        let (host, connector) = MockHost::new("synthetic", Limits::default(), true);
        let client = SenseClient::start(
            ClientConfig::new("voice", "synthetic", crate::capabilities(true)),
            Arc::new(connector),
            Arc::clone(&handler) as _,
            Arc::new(NullSink),
        );
        assert!(client.wait_connected(Duration::from_secs(60)));
        let turn = handler.speech_turn("CA1").unwrap();
        let (independent, waiting) = std::thread::scope(|scope| {
            scope.spawn(|| handler.hang_up("CA1", None, "test", || true));
            entered.recv_timeout(Duration::from_secs(60)).unwrap();
            assert!(host.push(
                method::OUTBOUND,
                &synthetic_outbound("CA1", "blocked"),
                Some(1)
            ));
            let watchdog = Instant::now() + Duration::from_secs(60);
            while Arc::strong_count(&turn) < 4 && Instant::now() < watchdog {
                std::thread::yield_now();
            }
            assert!(host.push(
                method::OUTBOUND,
                &synthetic_outbound("CA2", "independent"),
                Some(2)
            ));
            let waiting = Arc::strong_count(&turn) >= 4;
            let independent = host.recv_response(2, Duration::from_secs(60));
            release.send(()).unwrap();
            let _ = host.recv_response(1, Duration::from_secs(60));
            (independent, waiting)
        });
        client.stop();
        assert!(
            waiting,
            "the first call's reply never reached its dispatch wait"
        );
        let receipt = independent
            .expect("another call waited behind this call's hang-up")
            .unwrap();
        eprintln!("synthetic SDK independent call: {receipt}");
        assert_eq!(receipt["external_message_id"], "resp:independent");
        assert_eq!(&*lock(&line.spoken), &["CA2"]);
    }

    #[test]
    fn a_model_disconnect_does_not_mean_the_caller_stopped_speaking() {
        let (mut handler, line) = synthetic_handler();
        let start = Instant::now();
        let time = Arc::new(Mutex::new(start));
        let clock = Arc::clone(&time);
        handler.now = Arc::new(move || *lock(&clock));
        handler.register_call("CA1", "voice_pstn", "synthetic", None);
        handler.on_caller_speech("CA1", "still-talking", None);
        *lock(&time) = start + Duration::from_secs(1);
        handler.on_realtime_socket_drop("CA1", 1_000);
        *lock(&time) = start + Duration::from_secs(2);
        assert!(
            handler
                .execute_action(&synthetic_end("CA1"))
                .error
                .is_some()
        );
        assert_eq!(*lock(&line.hangups), 0);
        *lock(&time) = start + Duration::from_secs(31);
        assert!(
            handler
                .execute_action(&synthetic_end("CA1"))
                .error
                .is_none()
        );
    }

    #[test]
    fn cancelled_last_words_are_not_treated_as_confirmed_playback_on_retry() {
        let (handler, mut line) = synthetic_handler();
        drop(handler);
        let time = Arc::new(Mutex::new(Instant::now()));
        let clock = Arc::clone(&time);
        Arc::get_mut(&mut line).unwrap().on_speak = Some(Box::new(move || {
            *lock(&clock) += Duration::from_secs(11);
        }));
        let mut handler = VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        );
        handler.now = Arc::new(move || *lock(&time));
        handler.register_call("CA1", "voice_pstn", "synthetic", None);
        assert!(
            handler
                .hang_up("CA1", Some("Goodbye."), "test", || true)
                .is_err()
        );
        let mut cancel = synthetic_end("CA1");
        cancel.action = ouro_sense_sdk::ActionName::ResponseCancel;
        assert!(handler.execute_action(&cancel).error.is_none());
        assert!(
            handler
                .hang_up("CA1", Some("Goodbye."), "test", || true)
                .is_err()
        );
        assert_eq!(lock(&line.spoken).len(), 2);
        assert_eq!(*lock(&line.hangups), 0);
        assert_eq!(handler.active_calls(), 1);
    }

    #[test]
    fn last_words_share_the_first_replies_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (handler, mut line) = synthetic_handler();
        drop(handler);
        let start = Instant::now();
        let time = Arc::new(Mutex::new(start + Duration::from_secs(6)));
        let clock = Arc::clone(&time);
        Arc::get_mut(&mut line).unwrap().on_speak = Some(Box::new(move || {
            *lock(&clock) = start + Duration::from_secs(11);
        }));
        let mut handler = VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        );
        let (waiting, reached_wait) = channel();
        let reads = AtomicUsize::new(0);
        handler.now = Arc::new(move || match reads.fetch_add(1, Ordering::SeqCst) {
            0 => start,
            n => {
                if n == 1 {
                    waiting.send(()).unwrap();
                }
                *lock(&time)
            }
        });
        handler.register_call("CA1", "voice_pstn", "synthetic", None);
        handler.on_assistant_speech_started("CA1", "answer");
        let (sent, received) = channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                sent.send(handler.hang_up("CA1", Some("Goodbye."), "test", || true))
                    .unwrap();
            });
            reached_wait.recv_timeout(Duration::from_secs(60)).unwrap();
            handler.on_assistant_speech_done("CA1", "answer");
            let result = received.recv_timeout(Duration::from_secs(60));
            let intact = lock(&handler.calls)["CA1"]
                .floor
                .active_response_id()
                .is_some_and(|id| id.starts_with("last:"));
            if result.is_err() {
                let id = lock(&handler.calls)["CA1"]
                    .floor
                    .active_response_id()
                    .unwrap()
                    .to_string();
                handler.on_assistant_speech_done("CA1", &id);
            }
            let error = result.unwrap().unwrap_err();
            assert!(error.message.contains("not confirmed"), "{error:?}");
            assert!(intact);
            assert_eq!(*lock(&line.hangups), 0);
            let id = lock(&handler.calls)["CA1"]
                .floor
                .active_response_id()
                .unwrap()
                .to_string();
            handler.on_assistant_speech_done("CA1", &id);
            assert!(
                handler
                    .hang_up("CA1", Some("Goodbye."), "test", || true)
                    .is_ok()
            );
            assert_eq!(lock(&line.spoken).len(), 1, "retry replayed the last words");
        });
    }

    #[test]
    fn concurrent_retries_keep_one_receipt_even_across_calls_and_after_end() {
        let (handler, mut line) = synthetic_handler();
        drop(handler);
        let (started, playing) = channel();
        let (release, gate) = channel();
        let gate = Mutex::new(gate);
        Arc::get_mut(&mut line).unwrap().on_speak = Some(Box::new(move || {
            started.send(()).unwrap();
            lock(&gate).recv_timeout(Duration::from_secs(60)).unwrap();
        }));
        let handler = VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        );
        handler.register_call("CA1", "voice_pstn", "synthetic-one", None);
        handler.register_call("CA2", "voice_pstn", "synthetic-two", None);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| handler.outbound(synthetic_outbound("CA1", "same")));
            playing.recv_timeout(Duration::from_secs(60)).unwrap();
            let retry = scope.spawn(|| handler.outbound(synthetic_outbound("CA2", "same")));
            let turn = Arc::clone(&lock(&handler.receipt_turns)["resp:same"]);
            let watchdog = Instant::now() + Duration::from_secs(60);
            while Arc::strong_count(&turn) < 4 && Instant::now() < watchdog {
                std::thread::yield_now();
            }
            let waiting = Arc::strong_count(&turn) >= 4;
            release.send(()).unwrap();
            let first = first.join().unwrap().unwrap();
            let retry = retry.join().unwrap().unwrap();
            assert!(waiting, "the concurrent retry never reached its key's wait");
            assert_eq!(first, retry);
            handler.end_call("CA1");
            assert_eq!(
                handler.outbound(synthetic_outbound("CA1", "same")).unwrap(),
                first
            );
        });
        assert_eq!(&*lock(&line.spoken), &["CA1"]);
    }

    /// The hang-up starts between the two things that say they've begun to talk.
    #[test]
    fn nobody_is_hung_up_on_who_has_just_started_to_talk() {
        let (stopping, stops) = channel();
        let (stop, told_to) = channel();
        let line = Arc::new(SlowToStop {
            stopping,
            stop: Mutex::new(told_to),
            hangups: Mutex::new(0),
            hangup_wait: None,
            spoken: Mutex::default(),
            on_speak: None,
        });
        let handler = Arc::new(VoiceHandler::new(
            "https://voice.example.test",
            ReconnectConfig::default(),
            Arc::clone(&line) as _,
            Arc::new(NullSink),
            Arc::default(),
        ));
        handler.register_call("CA1", "voice_pstn", "+15550142", Some("MZ1"));
        let now = Instant::now();
        let mut talk = Talk::new("desk", "+15550142", "Hi!", None, None, now);
        talk.opened(true, now);
        let hang_up = json!({"type": "response.function_call_arguments.done",
            "name": "hang_up", "call_id": "call", "arguments": "{}"});
        talk.model(&hang_up, now);
        lock(&handler.talks).insert("CA1".into(), talk);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let began = json!({"type": "input_audio_buffer.speech_started", "item_id": "oh"});
                handler.talk_hears("CA1", &began);
            });
            stops.recv_timeout(Duration::from_secs(5)).unwrap();
            handler.talk_when_due("CA1");
            std::thread::sleep(Duration::from_millis(300));
            stop.send(()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(*lock(&line.hangups), 0);
        assert_eq!(handler.active_calls(), 1);
    }

    #[test]
    fn code_is_not_read_aloud() {
        assert_eq!(
            without_code("Run `shell`\n\n```\n{\"command\":\"ls\"}\n```\nReply 1 to Approve"),
            "Run `shell`\n\nThere's code here that I won't read aloud. Read it before you act on it.\nReply 1 to Approve"
        );
        let inline = "```npm test``` passes now\nShip it";
        assert_eq!(without_code(inline), inline);
    }
}
