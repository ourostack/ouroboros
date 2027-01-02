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
use crate::opening::{Called, Due, LIMIT, Opening};
use crate::outbox::{HOST_WAIT, Outbox};
use crate::talk::{
    Act, THEM, Talk, WHO_ANSWERED, WRITTEN, is_own, is_recording, own_id, strings, who_answered,
};
use crate::twilio::{ROUTE_PROBE_FIELD, compute_twilio_signature, their_words, voice_says};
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
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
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
    /// Whether the model may say nothing by itself on this call for now. What it hasn't begun to say
    /// is called off, and so is anything it begins until it may again.
    fn hush(&self, _call_id: &str, _hushed: bool) {}
    /// The model doesn't hold this call any more, and only listens and reads out from here. All it
    /// was saying by itself is called off; `clear_frame` drops what Twilio has of it.
    fn take_from_model(&self, _call_id: &str, _clear_frame: Option<&Value>) {}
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
    /// `before_dial` must succeed with the actual account and caller ID before placing the call.
    fn place_call(
        &self,
        _to: &str,
        _answer_url: &str,
        _status_url: &str,
        _before_dial: &mut dyn FnMut(&str, &str) -> Result<(), RpcError>,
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
    /// Held while this call's caller audio is taken from the link and handed to the actuator,
    /// so live frames and a reconnect replay reach the model in order.
    audio_turn: Arc<Mutex<()>>,
    /// Order speech dispatch, stopping it and hangup without blocking audio or other calls.
    speech_turn: Arc<Mutex<()>>,
    /// Whether the actuator is currently refusing this call's caller audio.
    caller_audio_failing: bool,
    /// The agent placed this call.
    placed: bool,
    /// Its first words, until they've been said and answered.
    opening: Option<Opening>,
    /// On a call the model waits to talk on: whether the host lets them in, once it says.
    let_in: Option<Receiver<bool>>,
    /// What they have begun to say that isn't on its way to the agent yet, by the model's item. The
    /// floor is theirs for less: not during the opening, nor once it is written down.
    unsent: HashSet<String>,
    /// How often the agent has been put on the line. 0 at the end means they heard nothing.
    replies: u32,
}

/// Whether a reply went to the actuator, or the floor held it.
enum Speech {
    Spoken,
    Held(FloorDecision),
}

/// Gives the call back to the model if the agent doesn't get to hang up.
struct Stays<'a>(&'a VoiceHandler, &'a str);

impl Drop for Stays<'_> {
    fn drop(&mut self) {
        let Self(handler, call_id) = self;
        // Unless the host has turned them away meanwhile: the model has lost the call then.
        let talks = handler.talk(call_id, |talk| talk.agent_stays(Instant::now()));
        if talks.is_some() {
            handler.control.hush(call_id, false);
        }
    }
}

/// Why the agent did not hang up: something it said was not heard to its end.
fn still_open(why: &str) -> RpcError {
    let message = format!("The line is still open: {why}, so they may not have heard all you said");
    RpcError::new(code::TERMINAL, message)
}

/// Forgets the lines Twilio hasn't asked about in time, because they hung up just then.
fn forget_silent(lines: &mut HashMap<String, Option<Instant>>) {
    lines.retain(|_, asks| asks.is_none_or(|since| since.elapsed() < TOLD));
}

/// Who wants to hang up.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Agent,
    /// The model, which has been asked already whether they've heard all that they are owed. What
    /// they say meanwhile keeps the line open, and so does what the agent says to them.
    Voice,
}

/// How long the agent's hang-up waits in silence for the voice to say what it was just told. The
/// agent then hears what may be unheard, and can go without it, so a voice that never says it can't
/// hold the line. Chosen by the agent on pull request 5990 on 2026-12-31; a guess: twice what the
/// model gets to begin a response, which took under two seconds on every trial call.
const TOLD_FIRST: Duration = Duration::from_secs(10);

/// How long the sense's own public address gets to answer a probe: what Twilio and OpenAI get in
/// `bridge.rs`. Chosen by the session that wrote the probe, 2026-12-25; moderately sure.
const OWN_ADDRESS_WAIT: Duration = Duration::from_secs(10);

/// How long a sense that is stopping gives the host to take the end of each call. Chosen by the
/// agent on issue 5606 on 2026-12-31; a guess: a host that is there answers in milliseconds, and one
/// that isn't must not keep the sense from stopping.
const LAST_MESSAGE: Duration = Duration::from_secs(3);

/// Why a call ended that nobody here hung up.
const STREAM_CLOSED: &str = "stream_closed";
/// What ended a call that the host left waiting too long.
const UNREACHED: &str = "unreached";
/// What ended a call that was going on when the sense stopped.
const STOPPING: &str = "a stopping voice sense";

/// How long a stopping sense lets whoever is talking finish. The agent that fixed
/// ourostack/ouroboros#5939 chose it on 31 December 2026, as a guess: most sentences fit, and with
/// [`TOLD`] and [`LAST_MESSAGE`] it stays inside the 20 seconds launchd gives a job to stop.
const LAST_WORDS: Duration = Duration::from_secs(3);

/// How long it then waits for Twilio to ask what to say on the calls it ended. Chosen with
/// [`LAST_WORDS`]; fairly sure, because Twilio asks as soon as the stream closes.
const TOLD: Duration = Duration::from_secs(3);

/// How long `voice_follow` waits for news before the daemon asks again: inside the 60 seconds an
/// action has. Chosen by the agent on issue 5606 on 2026-12-31; fairly sure.
const FOLLOW_WAIT: Duration = Duration::from_secs(45);

pub struct VoiceHandler {
    public_base_url: String,
    /// Tells this process from another agent's or another Mac's, which may hold the same Twilio
    /// token: asked through a public address, it says where that address leads.
    instance: String,
    /// Where the HTTP server listens and for which agent, once it does.
    served: OnceLock<(SocketAddr, String)>,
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
    outbox: Arc<Outbox>,
    /// Whose phone it is, once the sense has said.
    agent_id: OnceLock<String>,
    /// The calls the model talks on by itself. They outlive the call's own record, so the agent
    /// can still take the words of one that has ended.
    talks: Mutex<HashMap<String, Talk>>,
    /// Woken when one of them has something for the agent.
    talk_news: Condvar,
    /// Since when the sense is stopping, if it is: no call can go on.
    stopping: OnceLock<Instant>,
    /// The calls whose stream is open, and since when Twilio has been about to ask for something on
    /// any other.
    lines: Mutex<HashMap<String, Option<Instant>>>,
    line_over: Condvar,
    paused: AtomicBool,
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
            outbox: Arc::new(outbox),
            agent_id: OnceLock::new(),
            talks: Mutex::new(HashMap::new()),
            talk_news: Condvar::new(),
            stopping: OnceLock::new(),
            lines: Mutex::new(HashMap::new()),
            line_over: Condvar::new(),
            paused: AtomicBool::new(false),
        }
    }

    pub(crate) fn belongs_to(&self, agent_id: &str) {
        let _ = self.agent_id.set(agent_id.into());
    }

    fn agent(&self) -> &str {
        self.agent_id.get().map_or("", String::as_str)
    }

    /// The model is to hold the call `call_id` by itself.
    fn model_holds(&self, call_id: &str, talk: Talk) {
        let mut talks = lock(&self.talks);
        talks.retain(|_, talk| !talk.is_forgotten(Instant::now()));
        talks.insert(call_id.into(), talk);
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
        let now = Instant::now();
        let item = event["item_id"].as_str().unwrap_or("item");
        match event["type"].as_str().unwrap_or("") {
            "input_audio_buffer.speech_started" => {
                let audio_start_ms = event["audio_start_ms"].as_u64();
                self.they_talk(call_id, item, audio_start_ms);
            }
            "input_audio_buffer.speech_stopped" => {
                if self.stopped(call_id, true) {
                    let _ = self.control.tell_model(call_id, who_answered(item));
                }
                self.talk(call_id, |talk| talk.they_stop(now));
            }
            "conversation.item.input_audio_transcription.completed" => {
                self.on_caller_transcript(call_id, item);
                let words = event["transcript"].as_str();
                self.talk(call_id, |talk| talk.written(item, words));
                self.words_queued(call_id, item);
            }
            "conversation.item.input_audio_transcription.failed" => {
                self.on_caller_transcript(call_id, item);
                self.talk(call_id, |talk| talk.written(item, None));
                self.words_queued(call_id, item);
            }
            "response.done" if event["response"]["metadata"][WHO_ANSWERED].is_string() => {
                self.looked(call_id, &event["response"], now);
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

    /// The model has looked at who answered. Nobody hears an opening said to a recording, so it
    /// isn't said, and the model goes on from there by itself.
    fn looked(&self, call_id: &str, response: &Value, now: Instant) {
        let item = response["metadata"][WHO_ANSWERED].as_str();
        let recording = is_recording(response);
        let unsaid = lock(&self.calls).get_mut(call_id).is_some_and(|call| {
            call.opening
                .take_if(|o| o.looked(item.unwrap_or_default(), recording))
                .is_some()
        });
        if unsaid {
            self.talk(call_id, |talk| talk.meets_recording(now));
        }
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", "who_answered", Level::Info, now_ms())
                .attr("call_id", call_id)
                .attr("recording", recording)
                .attr("opening_unsaid", unsaid),
        );
    }

    /// The model's own reply `id` makes a sound, `waited` after they last said anything.
    fn own_reply_starts(&self, call_id: &str, id: &str, waited: Duration) {
        if let Some(call) = lock(&self.calls).get_mut(call_id)
            && call.floor.active_response_id() != Some(id)
        {
            let _ = call.floor.on_assistant_speech_started(id);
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
            call.unsent.insert(item.into());
            // The opening is heard out.
            let opening = call.opening.as_mut().is_some_and(|o| o.talks(item));
            (!opening).then(|| call.floor.on_caller_speech_started(item))
        });
        let unplayed = interrupts.map_or(0, |cancel| {
            let clear = cancel.as_ref().and_then(|c| c.twilio_clear_frame.as_ref());
            self.control.talked_over(call_id, clear)
        });
        self.talk(call_id, |talk| {
            talk.they_start(item, unplayed, Instant::now())
        });
        self.speech_over.notify_all();
    }

    /// Does what the call's own conversation has to do now, on a call the model talks on.
    pub(crate) fn talk_when_due(self: &Arc<Self>, call_id: &str) {
        // Asked every few milliseconds, so it wakes nobody.
        let due = || {
            let mut talks = lock(&self.talks);
            talks.get_mut(call_id)?.due(Instant::now())
        };
        while let Some(act) = due() {
            match act {
                Act::Tell(frame) => {
                    let _ = self.control.tell_model(call_id, frame);
                }
                Act::Press { call, keys } => {
                    let sent = self.control.send_dtmf(call_id, &keys);
                    let why = sent.as_ref().err().map(|e| e.message.as_str());
                    // Not which ones: they can be a PIN.
                    self.telemetry.emit(
                        TelemetryEvent::new("sense_voice", "own_keys", Level::Info, now_ms())
                            .attr("call_id", call_id)
                            .attr("count", keys.len() as u64)
                            .attr("sent", why.is_none()),
                    );
                    self.talk(call_id, |talk| {
                        talk.keys_sent(call.as_deref(), &keys, why, Instant::now())
                    });
                }
                // It waits until they've heard the goodbye, and the line's audio can't.
                Act::HangUp => {
                    let (handler, call_id) = (Arc::clone(self), call_id.to_string());
                    std::thread::spawn(move || {
                        let done = handler.hang_up(&call_id, None, "voice_done", By::Voice);
                        if let Err(e) = done {
                            handler.talk(&call_id, |talk| talk.hang_up_failed(&e.message));
                        }
                    });
                }
            }
        }
    }

    /// Asks the caller's own session what the model wants to know, on a call to the agent.
    pub(crate) fn ask_when_due(&self, client: &Arc<SenseClient>, call_id: &str) {
        let now = Instant::now();
        // Asked every few milliseconds, so it wakes nobody.
        let asked = lock(&self.talks).get_mut(call_id).and_then(|talk| {
            let (id, question, said) = talk.question(now)?;
            let key = format!("voice:ask:{call_id}:{id}");
            let text = format!(
                "[your voice asks: \"{question}\" It is telling them that you're checking, so look first if you need to. What you write at the end of your turn goes to it as the answer: write it here, not with send_message. Said on the call since you last heard:]"
            );
            let mut asks = voice_says(call_id, talk.caller()?, key, text, &said, now_ms());
            // In a turn of its own, so that the reply's key names it: see [`asked_in`].
            asks.transport_meta["mode"] = json!("queue");
            Some(asks)
        });
        if let Some(message) = asked {
            // The host can stop knowing them while they talk.
            let accepted = self.outbox.send_and_hear(client, message);
            if let Some(call) = lock(&self.calls).get_mut(call_id) {
                call.let_in = Some(accepted);
            }
        }
    }

    /// The sense is stopping: every call to the agent is over, and its session gets what was said,
    /// which is kept nowhere else.
    pub(crate) fn tell_every_end(&self, client: &Arc<SenseClient>) {
        let held: Vec<String> = {
            let talks = lock(&self.talks);
            let theirs = talks.iter().filter(|(_, talk)| talk.caller().is_some());
            theirs.map(|(id, _)| id.clone()).collect()
        };
        for call_id in &held {
            self.hear_the_rest(call_id);
            self.talk_lost(call_id);
        }
        for call_id in &held {
            self.wait_written(call_id);
            self.tell_the_end(client, call_id);
        }
        // What is still held for the agent on any other call.
        let calls: Vec<String> = lock(&self.calls).keys().cloned().collect();
        for call_id in &calls {
            self.tell_held(client, call_id, false);
        }
        // What came of a call that ended while the host was away can still be there too.
        self.outbox.wait_settled_for(LAST_MESSAGE);
    }

    /// The call is over: on a call to the agent, the caller's session gets all that was said.
    pub(crate) fn tell_the_end(&self, client: &Arc<SenseClient>, call_id: &str) {
        // The words of a call the agent made wait for whoever follows it.
        let theirs = |talk: &Talk| talk.caller().is_some();
        if !lock(&self.talks).get(call_id).is_some_and(theirs) {
            return;
        }
        // The line can still be open while the sense stops, and nothing may say after this that
        // the call has just begun.
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            (call.opening, call.let_in) = (None, None);
        }
        let mut over = lock(&self.talks).remove(call_id);
        let news = over.as_mut().and_then(|talk| talk.news(Instant::now()));
        let (Some(news), Some(caller)) = (news, over.as_ref().and_then(Talk::caller)) else {
            return;
        };
        let how = match news["ended_by"].as_str() {
            Some(THEM) => "they hung up",
            Some("you") => "you hung up",
            Some(UNREACHED) => "you couldn't be reached, so the line was ended",
            Some(STOPPING) => "your voice sense was stopping, so the line was ended",
            _ => "the connection was lost",
        };
        let unheard = match news["unheard"].as_str().unwrap_or_default() {
            "" => String::new(),
            what => format!(" They may not have heard {what}."),
        };
        let open: Vec<String> = strings(&news["open"])
            .iter()
            .map(|asked| format!("\"{asked}\""))
            .collect();
        let open = match open.is_empty() {
            true => String::new(),
            false => format!(
                " No reply of yours answered {}: if you didn't tell them another way, they don't know.",
                open.join(" and ")
            ),
        };
        let text = format!(
            "[the call is over after {} seconds: {how}.{unheard}{open} Nobody hears a reply here. If something was agreed, or somebody has to know, see to it now. All that was said:]",
            news["seconds"]
        );
        let key = format!("voice:over:{call_id}");
        let said = strings(&news["said"]);
        let message = voice_says(call_id, caller, key, text, &said, now_ms());
        // Kept first, so that this is kept after it: it is what says how the call went.
        self.outbox.over(call_id);
        self.outbox.send(client, message);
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
            talk.answer(&answer, Instant::now());
        }
        loop {
            let now = Instant::now();
            let Some(talk) = talks.get_mut(&call_id) else {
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

    /// The call ends while they may be in the middle of saying something. The model's own ear waits
    /// for a pause that no longer comes.
    fn hear_the_rest(&self, call_id: &str) {
        if self.talk(call_id, |talk| talk.broke_off()) == Some(true) {
            let heard = json!({"type": "input_audio_buffer.commit"});
            let _ = self.control.tell_model(call_id, heard);
        }
    }

    /// Waits for what they said last to be written down, if the call ended before it was. It can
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
        self.talk(call_id, |talk| {
            talk.ended("a lost connection", Instant::now())
        });
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    /// The HTTP server answers at `listen`.
    pub(crate) fn serves(&self, listen: SocketAddr, auth_token: String) {
        let _ = self.served.set((listen, auth_token));
    }

    /// Asks the public address who answers there. This holds up whatever else the daemon asks,
    /// so it waits [`OWN_ADDRESS_WAIT`] at most, slow name lookups included.
    fn who_answers(&self, route: RouteCheck) -> Result<(), String> {
        let (tell, told) = std::sync::mpsc::channel();
        let endpoint = route.endpoint();
        let url = format!("{}{endpoint}", self.public_base_url);
        std::thread::spawn(move || {
            let _ = tell.send(instance_at(&url, route));
        });
        let slow = |_| Err("this Mac gets no answer there in time".to_string());
        let (status, who) = told.recv_timeout(OWN_ADDRESS_WAIT).unwrap_or_else(slow)?;
        match who {
            Some(who) if who == self.instance => Ok(()),
            Some(_) => Err("the phone line of another agent or another Mac answers there".into()),
            None => Err(format!(
                "`{endpoint}` there answers HTTP {status}, and not as this phone line does"
            )),
        }
    }

    fn public_route_problem(&self, why: &str) -> String {
        let public = &self.public_base_url;
        let mut problem = format!("calls don't seem to get in at {public}: {why}");
        if let Some((listen, _)) = self.served.get() {
            problem.push_str(&format!(
                ". Fix: start the tunnel or proxy that brings every path of {public} to {listen}; if the address changed, run `ouro connect voice --agent <agent> --public-url <the new one>`"
            ));
        }
        problem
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

    fn check_dial_allowed(&self, to: &str, expires: u64) -> Result<(), RpcError> {
        if self.is_stopping() {
            return Err(RpcError::new(
                code::TERMINAL,
                "the phone line is stopping, and nobody was called: try again once it is back",
            ));
        }
        if self.paused.load(Ordering::SeqCst) {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "call_paused", Level::Info, now_ms())
                    .attr("to", to),
            );
            return Err(RpcError::new(
                code::TERMINAL,
                "voice_place_call refused: the agent or voice is paused; resume before placing a new call",
            ));
        }
        if now_ms() >= expires {
            return Err(RpcError::new(
                code::TERMINAL,
                "nobody was called: the request expired before dialing; try again",
            ));
        }
        Ok(())
    }

    /// Dials `to`, or reuses the call request `key` already placed (or one to `to` still
    /// ringing), and waits for it to be answered or to fail. Dialing counts against the wait.
    /// With `follow` the voice may hold it by itself; `shared` is whether several people have `to`.
    fn place_call(
        &self,
        to: &str,
        purpose: Option<String>,
        opening: Option<String>,
        key: Option<String>,
        (follow, shared): (bool, bool),
        expires: u64,
    ) -> Result<Value, RpcError> {
        let deadline = Instant::now() + OUTCOME_WAIT;
        let base = &self.public_base_url;
        let words = opening.clone();
        let (why, asked_as) = (purpose.clone(), key.clone());
        // For a turn that leads the call. The voice has its own, and leaks when it's told this too.
        let purpose = purpose.map(|why| match shared {
            true => format!("{why} A voicemail says only who you are, who it's for and to ring back, not what it's about."),
            false => why,
        });
        let mut route_wait = Duration::ZERO;
        let dial = || {
            // Only here: asked again about a call already placed, it answers for that one.
            self.check_dial_allowed(to, expires)?;
            let placed = self.control.place_call(
                to,
                &format!("{base}/incoming"),
                &format!("{base}/call-status"),
                &mut |account, from| {
                    self.check_dial_allowed(to, expires)?;
                    let began = Instant::now();
                    let route = self.served.get().map_or_else(
                        || Err("the phone line is not serving yet".into()),
                        |(_, token)| {
                            self.who_answers(RouteCheck::Callback {
                                token: token.clone(),
                                account: account.into(),
                                from: from.into(),
                                to: to.into(),
                            })
                        },
                    );
                    route_wait = began.elapsed().min(OWN_ADDRESS_WAIT);
                    self.check_dial_allowed(to, expires)?;
                    route.map_err(|why| {
                        // This attempt cannot have rung; the host can release its idempotency key.
                        RpcError::new(
                            code::TERMINAL,
                            format!("nobody was called: {}", self.public_route_problem(&why)),
                        )
                    })?;
                    if let Some(words) = &words {
                        self.control.get_ready(words);
                    }
                    self.check_dial_allowed(to, expires)
                },
            )?;
            // Before they can pick up, which is what looks for it.
            if let Some(words) = words.filter(|_| follow && self.control.talks()) {
                let (agent, now) = (self.agent(), Instant::now());
                let talk = Talk::new(agent, to, &words, why, shared, asked_as, now);
                self.model_holds(&placed.call_sid, talk);
            }
            Ok(placed)
        };
        let (call_sid, dialed) = self.dialer.place(to, purpose, opening, key, now_ms, dial)?;
        if dialed {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "call_placed", Level::Info, now_ms())
                    .attr("call_id", call_sid.as_str()),
            );
        } else {
            // A retry can have been waiting behind the original request's route check.
            route_wait = OWN_ADDRESS_WAIT;
        }
        let mut call = self
            .dialer
            .wait_outcome(&call_sid, deadline + route_wait)
            .ok_or_else(|| RpcError::new(code::UNCONFIRMED, "the placed call was forgotten"))?;
        // Nobody follows a call that wasn't answered in time: if they still pick up, it is a
        // session of its own.
        if dialed && call["outcome"] != "answered" {
            lock(&self.talks).remove(&call_sid);
        } else if call["outcome"] == "answered" && lock(&self.talks).contains_key(&call_sid) {
            call["talks"] = json!(true);
        }
        Ok(call)
    }

    /// Sends a caller's words (or the call's connection) to the host as an inbound turn, without
    /// waiting for it. Until the opening is over they are held, and then go together. A lost
    /// connection or a restart of the sense only delays them, in
    /// order. Words the host turns down for good are logged: a call the mind never hears is a broken
    /// call.
    pub fn deliver(&self, client: &Arc<SenseClient>, params: &InboundParams) {
        let mut params = params.clone();
        let call_id = &params.conversation_id;
        // The first message says that the call connected, and starts the opening's clock. The
        // agent gets the rest of a call the model holds when it asks for it.
        let talks = self.talk(call_id, |talk| {
            match params.transport_meta["dtmf_digit"].as_str() {
                Some(digit) => talk.pressed(digit),
                None => talk.connected(Instant::now()),
            }
            talk.caller().is_some()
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
                // The host's answer says whether the model may talk to them, so it isn't held.
                if talks == Some(true) {
                    let accepted = self.outbox.send_and_hear(client, params.clone());
                    call.let_in = Some(accepted);
                    let again = format!("voice:greeted:{}", params.conversation_id);
                    opening.hold(params);
                    opening.told_already(again);
                    return;
                }
                opening.hold(params);
                return;
            }
        }
        self.outbox.send(client, params);
    }

    /// Gives up on a call the host has left alone too long, or that can't go on because the sense is
    /// stopping, and says whether it did: the line is to end then. They hear the greeting out first,
    /// and while somebody is talking nobody hears a silence yet.
    pub(crate) fn give_up(&self, client: &Arc<SenseClient>, call_id: &str) -> bool {
        let (busy, greeted) = {
            let calls = lock(&self.calls);
            let call = calls.get(call_id);
            let busy = call
                .is_some_and(|c| c.floor.active_response_id().is_some() || !c.unsent.is_empty());
            let opening = call.and_then(|c| c.opening.as_ref());
            (busy, opening.is_none_or(|o| o.is_over().is_some()))
        };
        let held = lock(&self.talks).contains_key(call_id);
        let out_of_time = |since: &Instant| since.elapsed() >= LAST_WORDS;
        if self.stopping.get().is_some_and(|s| !busy || out_of_time(s)) {
            if held {
                self.talk(call_id, |talk| talk.ended(STOPPING, Instant::now()));
            } else {
                self.tell_held(client, call_id, false);
                self.outbox.give_up(client, call_id, true);
            }
            return true;
        }
        let patience = if busy && !held { LIMIT } else { HOST_WAIT };
        let alone = self.outbox.alone_for(client, call_id, held);
        if !greeted || alone.is_none_or(|alone| alone < patience) {
            return false;
        }
        self.outbox.give_up(client, call_id, false);
        self.talk(call_id, |talk| talk.ended(UNREACHED, Instant::now()));
        true
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.get().is_some()
    }

    pub(crate) fn line_open(&self, call_id: &str) {
        lock(&self.lines).insert(call_id.into(), None);
    }

    /// Twilio is about to ask for something on this line: its stream, or what to say now we ended it.
    pub(crate) fn line_asks(&self, call_id: &str) {
        let mut lines = lock(&self.lines);
        forget_silent(&mut lines);
        lines.insert(call_id.into(), Some(Instant::now()));
    }

    /// The caller is gone, or Twilio is being told what to say to them.
    pub(crate) fn line_over(&self, call_id: &str) {
        lock(&self.lines).remove(call_id);
        self.line_over.notify_all();
    }

    /// Takes no more calls and ends those going on, each once nobody is talking. Waits until each
    /// caller is told why.
    pub(crate) fn end_lines(&self) {
        let _ = self.stopping.set(Instant::now());
        let mut lines = lock(&self.lines);
        forget_silent(&mut lines);
        let _told = self
            .line_over
            .wait_timeout_while(lines, LAST_WORDS + TOLD, |lines| !lines.is_empty());
    }

    /// Keeps what the host hasn't answered for in `folder` from now on, and brings what an earlier
    /// run of the sense left there, for [`Self::resume`].
    pub(crate) fn keep_in(&self, folder: std::path::PathBuf) -> Vec<InboundParams> {
        self.outbox.keep_in(folder)
    }

    /// Sends what an earlier run of the sense couldn't.
    pub(crate) fn resume(&self, client: &Arc<SenseClient>, left: Vec<InboundParams>) {
        self.outbox.resume(client, left);
    }

    /// Lets the model talk to a caller once the host has let them in. One it doesn't is a call
    /// without the model from then on: the host hears all they say, and ends it. So is one it failed
    /// on before it let them in. Failing on a later question says nothing about who they are.
    fn hear_from_host(&self, client: &Arc<SenseClient>, call_id: &str) {
        let answer = {
            let mut calls = lock(&self.calls);
            let call = calls.get_mut(call_id);
            let Some(answer) = call.and_then(|c| c.let_in.as_ref().map(Receiver::try_recv)) else {
                return;
            };
            answer
        };
        let known = || lock(&self.talks).get(call_id).is_some_and(Talk::is_let_in);
        match answer {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) if known() => {
                self.talk(call_id, |talk| talk.never_asked(Instant::now()));
            }
            Ok(true) => {
                self.talk(call_id, |talk| talk.let_in(Instant::now()));
            }
            Ok(false) | Err(TryRecvError::Disconnected) => {
                let talk = lock(&self.talks).remove(call_id);
                self.take_from_model(call_id);
                for (item, words) in talk.iter().flat_map(Talk::theirs) {
                    let caller = talk.as_ref().and_then(Talk::caller).unwrap_or_default();
                    self.deliver(
                        client,
                        &their_words(call_id, caller, &item, words, now_ms()),
                    );
                }
            }
        }
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.let_in = None;
        }
    }

    /// The model holds this call no more, and hasn't the floor either.
    fn take_from_model(&self, call_id: &str) {
        let Ok(turn) = self.speech_turn(call_id) else {
            return;
        };
        let _dispatch = lock(&turn);
        let playing = lock(&self.calls).get(call_id).and_then(|call| {
            let id = call.floor.active_response_id().filter(|id| is_own(id))?;
            Some((id.to_string(), call.floor.clear_frame()))
        });
        let clear = playing.as_ref().and_then(|(_, clear)| clear.as_ref());
        self.control.take_from_model(call_id, clear);
        if let Some((id, _)) = &playing {
            self.on_assistant_speech_cut_short(call_id, id);
        }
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
            audio_turn: Arc::new(Mutex::new(())),
            speech_turn: Arc::new(Mutex::new(())),
            caller_audio_failing: false,
            placed: false,
            opening: None,
            unsent: HashSet::new(),
            let_in: None,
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
    /// Says whether the model is to talk to a caller after them.
    pub(crate) fn open_with(&self, call_id: &str, text: String, called: Option<Called>) -> bool {
        let caller = self.caller_external_id(call_id);
        let caller = caller.filter(|_| called.is_none() && self.control.talks());
        if let Some(caller) = &caller {
            let talk = Talk::from_caller(self.agent(), caller, &text, Instant::now());
            self.model_holds(call_id, talk);
        }
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.opening = Some(Opening::new(text, called));
        }
        caller.is_some()
    }

    pub(crate) fn get_ready(&self, text: &str) {
        self.control.get_ready(text);
    }

    /// Says the opening once it is due, and hands the agent the call once they've answered it.
    pub(crate) fn open_when_due(&self, client: &Arc<SenseClient>, call_id: &str) {
        self.hear_from_host(client, call_id);
        let talks = lock(&self.talks).contains_key(call_id);
        let (text, waited) = {
            let mut calls = lock(&self.calls);
            let Some(call) = calls.get_mut(call_id) else {
                return;
            };
            let Some(opening) = &mut call.opening else {
                return;
            };
            // Kept until the host has said whether they are let in: if the model loses the call, it
            // is how the agent hears of it.
            if talks && call.let_in.is_some() && opening.is_over().is_some() {
                return;
            }
            let due = opening.due();
            if talks && let Some(said) = opening.is_over() {
                call.opening = None;
                drop(calls);
                self.talk(call_id, |talk| talk.opened(said, Instant::now()));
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
        // A call the voice holds is told of by [`Self::tell_the_end`].
        if lock(&self.talks).contains_key(call_id) {
            self.outbox.over(call_id);
            return;
        }
        self.tell_held(client, call_id, true);
        self.outbox.over(call_id);
    }

    fn tell_held(&self, client: &Arc<SenseClient>, call_id: &str, hung_up: bool) {
        if lock(&self.talks).contains_key(call_id) {
            return;
        }
        let mut calls = lock(&self.calls);
        let opening = calls.get_mut(call_id).and_then(|c| c.opening.take());
        if let Some(message) = opening.and_then(|mut o| o.ended(hung_up)) {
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
        self.stopped(call_id, false);
    }

    /// The same. Returns whether the model, if it `can`, is to say who answered.
    fn stopped(&self, call_id: &str, can: bool) -> bool {
        let mut calls = lock(&self.calls);
        let opening = calls.get_mut(call_id).and_then(|c| c.opening.as_mut());
        opening.is_some_and(|opening| opening.stops(can))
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
            call.unsent.insert(item_id.into());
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

    /// What they said as `item_id` is on its way to the agent, or there was nothing in it.
    pub(crate) fn words_queued(&self, call_id: &str, item_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.unsent.remove(item_id);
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
        self.talk(call_id, |talk| {
            talk.heard(response_id, whole, Instant::now())
        });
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
        let _ = call.link.on_socket_drop(now);
        call.floor.on_caller_unheard();
        call.unsent.clear();
        // The next session never says that they stopped.
        if let Some(opening) = &mut call.opening {
            opening.stops(false);
        }
        let link = call.link.state();
        drop(calls);
        self.talk(call_id, Talk::model_away);
        Some(link)
    }

    /// Everything a new model session has to know of a call it talks on, to send before it hears
    /// any of their words: it answers those by itself.
    pub(crate) fn catch_up(&self, call_id: &str) -> Vec<Value> {
        self.talk(call_id, |talk| talk.restored(Instant::now()))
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

    /// Waits, however long it takes, until nothing the agent said is still playing to the caller.
    /// An error, which says the line is open, if they talked over it.
    fn until_heard(&self, call_id: &str) -> Result<(), RpcError> {
        let mut talked_over = None;
        let calls = self
            .speech_over
            .wait_while(lock(&self.calls), |calls| {
                calls.get(call_id).is_some_and(|c| {
                    let count = c.floor.speech_starts();
                    *talked_over.get_or_insert(count) == count
                        && c.floor.active_response_id().is_some()
                })
            })
            .unwrap_or_else(PoisonError::into_inner);
        let call = calls.get(call_id).ok_or_else(|| self.gone(call_id))?;
        if talked_over == Some(call.floor.speech_starts()) {
            Ok(())
        } else {
            Err(still_open("they were talking"))
        }
    }

    /// Waits until they have heard what the agent told the voice for them, and then has the voice
    /// make way for the agent's last words, if there are any to be said (`closing`): nothing it is
    /// told can come between. `None` if no voice holds the call. An error, which says the line is
    /// open, if they talked meanwhile or it wasn't said in time.
    fn until_told(
        &self,
        call_id: &str,
        before: Option<u64>,
        closing: bool,
    ) -> Result<Option<()>, RpcError> {
        let mut silent = Duration::ZERO;
        loop {
            self.until_heard(call_id)?;
            if self.speech_starts(call_id) != before {
                return Err(still_open("they were talking"));
            }
            let mut talks = lock(&self.talks);
            let Some(talk) = talks.get_mut(call_id) else {
                return Ok(None);
            };
            let Some(owed) = talk.owes() else {
                if closing {
                    talk.agent_leaves();
                }
                return Ok(Some(()));
            };
            if silent >= TOLD_FIRST {
                talk.agent_knows();
                return Err(RpcError::new(
                    code::TERMINAL,
                    format!(
                        "The line is still open: they may not have heard {owed}. Put it in your last words, or hang up again to go without it"
                    ),
                ));
            }
            let from = Instant::now();
            // In short waits, so that what starts to play meanwhile hardly counts as silence.
            drop(
                self.talk_news
                    .wait_timeout(talks, Duration::from_millis(100)),
            );
            silent += from.elapsed();
        }
    }

    fn speech_starts(&self, call_id: &str) -> Option<u64> {
        let calls = lock(&self.calls);
        calls.get(call_id).map(|c| c.floor.speech_starts())
    }

    /// Hangs up once the caller has heard everything being said to them, `last_words` included, and
    /// what the agent told the voice for them. If they start talking meanwhile, over it or in the
    /// silence after it, the line stays open: they may not be done. Whether it may go is asked again
    /// right before, when nothing they say and nothing the agent says can come between.
    fn hang_up(
        &self,
        call_id: &str,
        last_words: Option<&str>,
        why: &str,
        by: By,
    ) -> Result<Value, RpcError> {
        let before = self.speech_starts(call_id);
        self.until_heard(call_id)?;
        let told = match by {
            By::Agent => self.until_told(call_id, before, last_words.is_some())?,
            By::Voice => None,
        };
        // What the model was about to say isn't said over them, and what it had begun is heard out.
        let hushed = told.filter(|()| last_words.is_some());
        let back = hushed.map(|()| {
            self.control.hush(call_id, true);
            Stays(self, call_id)
        });
        if let Some(words) = last_words {
            self.until_heard(call_id)?;
            let id = format!("last:{call_id}:{}", now_ms());
            let words = without_code(words);
            let said = self.speak_through_floor(call_id, &id, &words)?;
            if matches!(said, Speech::Held(_)) {
                return Err(still_open("they were talking"));
            }
            self.talk(call_id, |talk| talk.last_words(&id, &words));
            let heard = self.until_heard(call_id).and_then(|()| {
                let calls = lock(&self.calls);
                match calls.get(call_id).and_then(|c| c.cut_short.as_ref()) == Some(&id) {
                    true => Err(still_open("the voice model broke off")),
                    false => Ok(()),
                }
            });
            if heard.is_err() {
                self.talk(call_id, |talk| talk.last_words_cut(&id));
            }
            heard?;
        }
        let turn = self.speech_turn(call_id)?;
        // A reply that got in first is heard out too, so nothing the caller might talk over is
        // playing while Twilio hangs up.
        let _dispatch = loop {
            let dispatch = lock(&turn);
            let now = self.speech_starts(call_id);
            let spoke = before.is_some() && now.is_some() && now != before;
            let (leaving, owes) = {
                let talks = lock(&self.talks);
                let talk = talks.get(call_id);
                let owes = talk.is_some_and(|talk| talk.owes().is_some());
                (talk.is_some_and(Talk::is_leaving), owes)
            };
            if spoke || (by == By::Voice && !leaving) {
                return Err(still_open("they were talking"));
            }
            // Nothing was handed to the voice since its last words began.
            let owes = owes && by == By::Agent && last_words.is_none();
            let quiet = |c: &ActiveCallState| c.floor.active_response_id().is_none();
            if !owes && lock(&self.calls).get(call_id).is_none_or(quiet) {
                break dispatch;
            }
            drop(dispatch);
            self.until_heard(call_id)?;
            if owes {
                self.until_told(call_id, before, false)?;
            }
        };
        // Hang up first: if the line does not drop, the call and its floor stay as they were.
        self.control.hangup(call_id, why).map_err(|mut e| {
            e.message = format!("The line may still be open: {}", e.message);
            if last_words.is_some() {
                e.message += ". They did hear your last words";
            }
            e
        })?;
        std::mem::forget(back);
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
        if who == THEM {
            self.hear_the_rest(call_id);
        }
        self.talk(call_id, |talk| talk.ended(who, Instant::now()));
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
                shared,
            } => {
                let how = (follow, shared);
                self.place_call(&to, purpose, opening, key, how, req.deadline)
            }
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
                By::Agent,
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
        }
        if let Err(e) = self.control.speak(call_id, response_id, text) {
            if let Some(call) = lock(&self.calls).get_mut(call_id)
                && call.floor.active_response_id() == Some(response_id)
            {
                call.floor.on_assistant_speech_done(response_id);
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

/// The question the host's reply `key` answers, on the call `call_id`: a turn's reply is named
/// `out:<the message it had>:<which reply>`, and one picked up again later has more in front. What
/// the agent sends with a tool, and a notice of the host's, answer nothing.
fn asked_in<'a>(key: &'a str, call_id: &str) -> Option<&'a str> {
    let (had, _) = key.strip_prefix("out:")?.rsplit_once(':')?;
    let (before, id) = had.rsplit_once(':')?;
    let ours = before.strip_suffix(call_id)?.ends_with(":voice:ask:");
    ours.then_some(id)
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

enum RouteCheck {
    Health,
    Callback {
        token: String,
        account: String,
        from: String,
        to: String,
    },
}

impl RouteCheck {
    fn endpoint(&self) -> &'static str {
        match self {
            Self::Health => "/health",
            Self::Callback { .. } => "/incoming",
        }
    }
}

/// The HTTP status at `url`, and which running sense its answer names. A redirect isn't followed:
/// Twilio signs for the address it was given, so a call sent on to another one is refused.
fn instance_at(url: &str, route: RouteCheck) -> Result<(u16, Option<String>), String> {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let (response, probe) = match &route {
        RouteCheck::Health => (agent.get(url).timeout(OWN_ADDRESS_WAIT).call(), None),
        RouteCheck::Callback {
            token,
            account,
            from,
            to,
        } => {
            let sid = format!("CA{}", ouro_sense_sdk::random_token_hex(16));
            let form = BTreeMap::from([
                ("CallSid".into(), sid.clone()),
                ("CallStatus".into(), "in-progress".into()),
                ("Direction".into(), "outbound-api".into()),
                ("AccountSid".into(), account.clone()),
                ("From".into(), from.clone()),
                ("To".into(), to.clone()),
                (ROUTE_PROBE_FIELD.into(), sid.clone()),
            ]);
            let signature = compute_twilio_signature(token, url, &form);
            let body = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&form)
                .finish();
            (
                agent
                    .post(url)
                    .timeout(OWN_ADDRESS_WAIT)
                    .set("Content-Type", "application/x-www-form-urlencoded")
                    .set("X-Twilio-Signature", &signature)
                    .send_string(&body),
                Some(sid),
            )
        }
    };
    let answer = match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) if matches!(route, RouteCheck::Health) && e.kind() == ureq::ErrorKind::Dns => {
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
    // Health is 503 while the daemon is away; a callback probe must have been authenticated.
    if matches!(route, RouteCheck::Callback { .. }) && status != 200 {
        return Ok((status, None));
    }
    let says = answer.into_string().unwrap_or_default();
    let says: Value = serde_json::from_str(&says).unwrap_or_default();
    if let Some(probe) = probe.as_deref()
        && says["probe"].as_str() != Some(probe)
    {
        return Ok((status, None));
    }
    Ok((status, says["instance"].as_str().map(str::to_string)))
}

impl SenseHandler for VoiceHandler {
    fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.telemetry.emit(
            TelemetryEvent::new("sense_voice", "pause_changed", Level::Info, now_ms())
                .attr("paused", paused),
        );
    }

    /// Asks this sense's public address, where Twilio brings calls, and checks this process is
    /// what answers. It calls nobody.
    fn probe(&self) -> Result<String, RpcError> {
        if self.served.get().is_none() {
            return Err(RpcError::new(code::UNSUPPORTED, "not serving yet"));
        }
        // A caller got through, and asking would hold up what they hear.
        if self.active_calls() > 0 {
            return Ok("calls get in: one is going on now".into());
        }
        let public = &self.public_base_url;
        self.who_answers(RouteCheck::Health)
            .map_err(|why| RpcError::new(code::RETRYABLE, self.public_route_problem(&why)))?;
        Ok(format!("calls get in: {public} reaches this phone line"))
    }

    fn live(&self) -> usize {
        // Ringing first: one answered between the two looks is in both, never in neither.
        self.dialer().ringing(now_ms()) + self.active_calls()
    }

    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let response_id = format!("resp:{}", p.idempotency_key);
        let mut receipts = lock(&self.receipts);
        if let Some(r) = receipts
            .iter()
            .find(|r| r.external_message_id == response_id)
        {
            return Ok(r.clone());
        }
        let text = without_code(&p.text);
        let asked = asked_in(&p.idempotency_key, &p.conversation_id);
        // On a call the model holds, it is told: they hear what it makes of it.
        // In turn with a hang-up, so it either waits for what comes here or is over by then.
        let turn = self.speech_turn(&p.conversation_id).ok();
        let dispatch = turn.as_deref().map(lock);
        let told = dispatch.as_ref().and_then(|_| {
            self.talk(&p.conversation_id, |talk| {
                let now = Instant::now();
                // If they talk over those, the voice goes on and can be given this.
                if talk.is_closing() {
                    return Err(RpcError::new(
                        code::RETRYABLE,
                        "the call is ending, and nobody would hear this now",
                    ));
                }
                if p.composed_ui.is_some() && talk.turns_down_card(asked, now) {
                    return Err(RpcError::new(
                        code::TERMINAL,
                        "Nobody saw this card: the voice is holding the call by itself, and whoever is on it can't approve anything there",
                    ));
                }
                Ok(talk.reply(asked, &p.idempotency_key, &text, now))
            })
        });
        drop(dispatch);
        let told = told.transpose()?;
        let done = match told.flatten() {
            Some(true) => Speech::Spoken,
            Some(false) => return Err(RpcError::call_ended()),
            None => self.speak_through_floor(&p.conversation_id, &response_id, &text)?,
        };
        match done {
            Speech::Spoken => {
                let receipt = DeliveryReceipt {
                    external_message_id: response_id,
                    delivered_at: now_ms(),
                    other_message_ids: vec![],
                };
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
    use std::sync::mpsc::{Sender, channel};

    /// Says when somebody talks over a reply, and stops it only when told to.
    struct SlowToStop {
        stopping: Sender<()>,
        stop: Mutex<Receiver<()>>,
        hangups: Mutex<u32>,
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
        fn speak(&self, _: &str, _: &str, _: &str) -> Result<(), RpcError> {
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
            Ok(())
        }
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
        let mut talk = Talk::new("desk", "+15550142", "Hi!", None, false, None, now);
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
