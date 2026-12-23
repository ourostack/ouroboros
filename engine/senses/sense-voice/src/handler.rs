//! `VoiceHandler` (`SenseHandler`): manages live calls, routes outbound spoken replies through
//! `VoiceFloorController`, handles socket-drop reconnect + audio buffering via
//! `RealtimeSessionManager`, and executes typed host->plugin call-control frames
//! (`voice_place_call`, `voice_pass`, `voice_send_dtmf`, `voice_end_call`, `response.cancel`).
//!
//! Every effect on a call goes through its media actuator, a [`CallControlSink`]. Without a
//! live one ([`UnconfiguredCallControl`]) speech, caller audio and call control fail with an
//! explicit `unavailable` error: the handler reports a reply as delivered, or an action as done,
//! only when the actuator did it.

use crate::dial::{Dialer, OUTCOME_WAIT, PlacedCall};
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionRequest, ActionResult, DeliveryReceipt, InboundParams, OutboundParams, RpcError,
    SenseClient, SenseHandler, code, now_ms,
};
use ouro_voice_sense::control::{VoiceControlCommand, decode_control_request};
use ouro_voice_sense::floor::{
    BargeInCancel, BargeInConfig, FloorDecision, GateAction, TranscriptionFailureOutcome,
    VoiceFloorController,
};
use ouro_voice_sense::reconnect::{AudioChunk, LinkState, RealtimeSessionManager, ReconnectConfig};
use ouro_voice_sense::summary::{CallSummary, SpeakerRole, TranscriptRecorder};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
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
    /// Why there is no live actuator, for health and errors.
    fn unconfigured_reason(&self) -> String {
        NO_MEDIA_ACTUATOR.into()
    }
    /// Takes over an admitted call's media stream. An error means the call cannot be held.
    fn attach(&self, _leg: CallLeg) -> Result<(), RpcError> {
        Ok(())
    }
    /// The call's media stream closed.
    fn detach(&self, _call_id: &str) {}
    /// Starts playing `text` to the caller as reply `response_id`.
    fn speak(&self, call_id: &str, response_id: &str, text: &str) -> Result<(), RpcError>;
    /// Carries one chunk of caller audio to the model. Chunks for a call arrive in `seq` order.
    fn forward_caller_audio(&self, call_id: &str, chunk: &AudioChunk) -> Result<(), RpcError>;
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
/// (a missing or rejected credential). Every effect fails with `unavailable`, so nothing claims
/// a caller heard a reply or a call moved.
#[derive(Default)]
pub struct UnconfiguredCallControl {
    reason: Option<String>,
}

impl UnconfiguredCallControl {
    pub fn because(reason: impl Into<String>) -> Self {
        Self {
            reason: Some(reason.into()),
        }
    }
}

impl CallControlSink for UnconfiguredCallControl {
    fn media_actuator(&self) -> Option<&str> {
        None
    }
    fn unconfigured_reason(&self) -> String {
        self.reason
            .clone()
            .unwrap_or_else(|| NO_MEDIA_ACTUATOR.into())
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
    pub transcript: TranscriptRecorder,
    /// Held while this call's caller audio is taken from the link and handed to the actuator,
    /// so live frames and a reconnect replay reach the model in order.
    audio_turn: Arc<Mutex<()>>,
    /// Order speech dispatch and hangup without blocking audio or other calls.
    speech_turn: Arc<Mutex<()>>,
    /// Whether the actuator is currently refusing this call's caller audio.
    caller_audio_failing: bool,
    /// The agent placed this call.
    placed: bool,
}

/// How the prompt asking the caller to repeat themselves fared.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptDelivery {
    /// The prompt is playing to the caller as reply `response_id`.
    Spoken { response_id: String },
    /// The floor held it back (`reason`), so nothing played.
    Held { reason: &'static str },
    /// The media actuator refused or failed it, so nothing played.
    Failed(RpcError),
}

/// A failed transcription, and the prompt that asks the caller to say it again.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptionRecovery {
    pub consecutive_failures: u32,
    pub prompt: &'static str,
    pub delivery: PromptDelivery,
}

/// Whether a reply went to the actuator, or the floor held it.
enum Speech {
    Spoken,
    Held(FloorDecision),
}

pub struct VoiceHandler {
    public_base_url: String,
    dialer: Dialer,
    barge_in: BargeInConfig,
    reconnect: ReconnectConfig,
    control: Arc<dyn CallControlSink>,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    calls: Mutex<HashMap<String, ActiveCallState>>,
    // Late turns can outlive their summaries. Keep only recent call IDs, never the audio.
    ended: Mutex<VecDeque<String>>,
    /// Recent receipts. A repeated reply gets its own back instead of playing twice, so
    /// `call_ended` means no attempt at that reply was ever spoken.
    receipts: Mutex<VecDeque<DeliveryReceipt>>,
    summaries: Mutex<Vec<CallSummary>>,
}

impl VoiceHandler {
    /// A handler for a sense Twilio reaches at `public_base_url`.
    pub fn new(
        public_base_url: &str,
        barge_in: BargeInConfig,
        reconnect: ReconnectConfig,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        Self {
            public_base_url: public_base_url.trim_end_matches('/').into(),
            dialer: Dialer::default(),
            barge_in,
            reconnect,
            control,
            telemetry,
            shutdown,
            calls: Mutex::new(HashMap::new()),
            ended: Mutex::new(VecDeque::new()),
            receipts: Mutex::new(VecDeque::new()),
            summaries: Mutex::new(Vec::new()),
        }
    }

    /// The attached media actuator's name, or `None` when there is no live one.
    pub fn media_actuator(&self) -> Option<&str> {
        self.control.media_actuator()
    }

    pub fn is_media_live(&self) -> bool {
        self.media_actuator().is_some()
    }

    /// Why there is no live media actuator.
    pub fn unconfigured_reason(&self) -> String {
        self.control.unconfigured_reason()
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
        key: Option<String>,
    ) -> Result<Value, RpcError> {
        let deadline = Instant::now() + OUTCOME_WAIT;
        let base = &self.public_base_url;
        let (call_sid, dialed) = self.dialer.place(to, purpose, key, now_ms(), || {
            self.control.place_call(
                to,
                &format!("{base}/incoming"),
                &format!("{base}/call-status"),
            )
        })?;
        if dialed {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "call_placed", Level::Info, now_ms())
                    .attr("call_id", call_sid.as_str()),
            );
        }
        self.dialer
            .wait_outcome(&call_sid, deadline)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "the placed call was forgotten"))
    }

    /// Sends a caller's words (or the call's connection) to the host as an inbound turn. A
    /// refusal is logged, never dropped: a call the mind never hears is a broken call.
    pub fn deliver(&self, client: &SenseClient, params: &InboundParams) {
        let mut params = params.clone();
        // Whoever the agent called is no stranger on that call.
        if lock(&self.calls)
            .get(&params.conversation_id)
            .is_some_and(|c| c.placed)
        {
            params.transport_meta["admitted"] = json!(true);
        }
        if let Err(error) = client.send_inbound(&params) {
            self.telemetry.emit(
                TelemetryEvent::new("sense_voice", "inbound_refused", Level::Error, now_ms())
                    .attr("call_id", params.conversation_id.as_str())
                    .attr("transport", params.transport.as_str())
                    .attr("error", error.to_string()),
            );
        }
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
        now: u64,
    ) {
        let mut floor = VoiceFloorController::new(call_id, transport, self.barge_in);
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
            transcript: TranscriptRecorder::new(call_id, transport, caller_external_id, now),
            audio_turn: Arc::new(Mutex::new(())),
            speech_turn: Arc::new(Mutex::new(())),
            caller_audio_failing: false,
            placed: false,
        };
        lock(&self.calls).insert(call_id.into(), state);
    }

    /// Marks a call as one the agent placed.
    pub fn mark_placed(&self, call_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.placed = true;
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

    /// Takes one frame of caller audio from the media stream: listens for barge-in and carries
    /// the audio on to the model. When the caller talks over a reply, the reply is stopped
    /// before their audio goes on.
    pub fn on_inbound_mulaw(
        &self,
        call_id: &str,
        samples: &[u8],
        frame_ms: u64,
        now: u64,
    ) -> Option<BargeInCancel> {
        let turn = self.audio_turn(call_id)?;
        let _in_order = lock(&turn);
        let (chunk, cancel) = {
            let mut calls = lock(&self.calls);
            let call = calls.get_mut(call_id)?;
            let chunk = call.link.on_inbound_audio(samples.to_vec(), frame_ms, now);
            let cancel = call.floor.on_caller_mulaw_frame(samples, frame_ms);
            (chunk, cancel)
        };
        if let Some(cancel) = &cancel {
            let _ = self.stop_speech(
                call_id,
                &cancel.realtime_cancel_frame,
                cancel.twilio_clear_frame.as_ref(),
            );
        }
        if let Some(chunk) = chunk {
            self.deliver_caller_audio(call_id, &chunk);
        }
        cancel
    }

    /// Caller speech the Realtime server already detected (`speech_started`): a reply in
    /// progress stops at once.
    pub fn on_calibrated_speech(&self, call_id: &str, energy: f64) -> Option<BargeInCancel> {
        let cancel = lock(&self.calls)
            .get_mut(call_id)?
            .floor
            .on_calibrated_caller_speech(energy)?;
        let _ = self.stop_speech(
            call_id,
            &cancel.realtime_cancel_frame,
            cancel.twilio_clear_frame.as_ref(),
        );
        Some(cancel)
    }

    pub fn on_caller_transcript(&self, call_id: &str, text: &str, now: u64) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.floor.on_caller_transcript_final();
            call.transcript
                .record(SpeakerRole::Caller, text, now, false);
        }
    }

    /// A failed transcription: asks the caller to say it again, through the floor like any
    /// reply, and says whether the prompt actually played. `None` for an unknown or ended call.
    pub fn on_transcription_failed(
        &self,
        call_id: &str,
        now: u64,
    ) -> Option<TranscriptionRecovery> {
        let outcome = lock(&self.calls)
            .get_mut(call_id)?
            .floor
            .on_transcription_failed();
        let TranscriptionFailureOutcome::Recover {
            consecutive_failures,
            recovery_prompt,
        } = outcome
        else {
            return None;
        };
        let response_id = format!("recover:{call_id}:{now}");
        let delivery = match self.speak_through_floor(
            call_id,
            &response_id,
            recovery_prompt,
            SpeakerRole::System,
        ) {
            Ok(Speech::Spoken) => PromptDelivery::Spoken { response_id },
            Ok(Speech::Held(decision)) => PromptDelivery::Held {
                reason: decision.reason,
            },
            Err(e) => PromptDelivery::Failed(e),
        };
        Some(TranscriptionRecovery {
            consecutive_failures,
            prompt: recovery_prompt,
            delivery,
        })
    }

    pub fn on_assistant_speech_started(&self, call_id: &str, response_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            let _ = call.floor.on_assistant_speech_started(response_id);
        }
    }

    pub fn on_assistant_speech_done(&self, call_id: &str, response_id: &str) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.floor.on_assistant_speech_done(response_id);
        }
    }

    /// Handles a transient Realtime/SIP socket drop without killing the phone call.
    pub fn on_realtime_socket_drop(&self, call_id: &str, now: u64) -> Option<LinkState> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        let _ = call.link.on_socket_drop(now);
        Some(call.link.state())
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

    pub fn end_call(&self, call_id: &str, reason: &str, now: u64) -> Option<CallSummary> {
        let turn = self.speech_turn(call_id).ok()?;
        let _dispatch = lock(&turn);
        self.finish_call(call_id, reason, now)
    }

    fn finish_call(&self, call_id: &str, reason: &str, now: u64) -> Option<CallSummary> {
        let mut call = {
            // Publish the hangup before a waiting reply can see the call disappear.
            let mut calls = lock(&self.calls);
            let call = calls.remove(call_id)?;
            let mut ended = lock(&self.ended);
            ended.push_front(call_id.into());
            ended.truncate(512);
            call
        };
        let teardown = call.floor.request_hangup(reason);
        if let Some(frame) = &teardown.cancel_frame {
            let _ = self.stop_speech(call_id, frame, teardown.twilio_clear_frame.as_ref());
        }
        call.floor.on_call_ended();
        call.link.close();
        let summary = call.transcript.finalize(now, reason);
        lock(&self.summaries).push(summary.clone());
        Some(summary)
    }

    pub fn take_summaries(&self) -> Vec<CallSummary> {
        std::mem::take(&mut *lock(&self.summaries))
    }

    fn audio_turn(&self, call_id: &str) -> Option<Arc<Mutex<()>>> {
        lock(&self.calls)
            .get(call_id)
            .map(|c| Arc::clone(&c.audio_turn))
    }

    fn speech_turn(&self, call_id: &str) -> Result<Arc<Mutex<()>>, RpcError> {
        let calls = lock(&self.calls);
        match calls.get(call_id) {
            Some(call) => Ok(Arc::clone(&call.speech_turn)),
            None if lock(&self.ended).iter().any(|id| id == call_id) => Err(RpcError::call_ended()),
            None => Err(RpcError::new(code::TERMINAL, "unknown voice call")),
        }
    }

    /// Plays `text` on the call through the floor gate that every reply passes. The transcript
    /// records it only once the actuator has started playing it. If the actuator fails, the
    /// floor is handed back so a reply that never played does not hold up the next one.
    fn speak_through_floor(
        &self,
        call_id: &str,
        response_id: &str,
        text: &str,
        role: SpeakerRole,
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
                return Ok(Speech::Held(gate));
            }
            let started = call.floor.on_assistant_speech_started(response_id);
            if !started.allowed {
                return Ok(Speech::Held(started));
            }
        }
        if let Err(e) = self.control.speak(call_id, response_id, text) {
            if let Some(call) = lock(&self.calls).get_mut(call_id)
                && call.floor.active_response_id() == Some(response_id)
            {
                call.floor.on_assistant_speech_done(response_id);
            }
            return Err(e);
        }
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.transcript.record(role, text, now_ms(), false);
        }
        Ok(Speech::Spoken)
    }

    /// Stops a reply on the caller's line. A failure is reported, never hidden.
    fn stop_speech(
        &self,
        call_id: &str,
        cancel_frame: &Value,
        clear_frame: Option<&Value>,
    ) -> Result<(), RpcError> {
        let result = self
            .control
            .cancel_response(call_id, cancel_frame, clear_frame);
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

impl SenseHandler for VoiceHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let response_id = format!("resp:{}", p.idempotency_key);
        let mut receipts = lock(&self.receipts);
        if let Some(r) = receipts
            .iter()
            .find(|r| r.external_message_id == response_id)
        {
            return Ok(r.clone());
        }
        match self.speak_through_floor(
            &p.conversation_id,
            &response_id,
            &without_code(&p.text),
            SpeakerRole::Assistant,
        )? {
            Speech::Spoken => {
                let receipt = DeliveryReceipt {
                    external_message_id: response_id,
                    delivered_at: now_ms(),
                };
                receipts.push_front(receipt.clone());
                receipts.truncate(512);
                Ok(receipt)
            }
            Speech::Held(decision) => Err(floor_refusal(&decision)),
        }
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let cmd = match decode_control_request(req) {
            Ok(c) => c,
            Err(e) => return ActionResult::error(&req.request_id, e),
        };
        if !self.is_media_live() {
            return ActionResult::error(&req.request_id, media_unavailable(req.action.as_str()));
        }
        let unknown_call = || {
            ActionResult::error(
                &req.request_id,
                RpcError::new(code::TERMINAL, "unknown voice call"),
            )
        };
        match cmd {
            VoiceControlCommand::VoicePlaceCall { to, purpose, key } => {
                match self.place_call(&to, purpose, key) {
                    Ok(placed) => ActionResult::ok(&req.request_id, placed),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            VoiceControlCommand::ResponseCancel {
                call_id,
                response_id,
            } => {
                let (frame, clear) = {
                    let mut calls = lock(&self.calls);
                    let Some(call) = calls.get_mut(&call_id) else {
                        return unknown_call();
                    };
                    let was_playing = call.floor.active_response_id().is_some();
                    let frame = call.floor.cancel_active_response(response_id.as_deref());
                    // Flush the caller's queued audio only if this cancel stopped the reply
                    // that was playing, not when it cancels some other response.
                    let stopped_playback = was_playing && call.floor.active_response_id().is_none();
                    let clear = call.floor.clear_frame().filter(|_| stopped_playback);
                    (frame, clear)
                };
                match self.stop_speech(&call_id, &frame, clear.as_ref()) {
                    Ok(()) => ActionResult::ok(
                        &req.request_id,
                        json!({"cancelled": true, "frame": frame}),
                    ),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            VoiceControlCommand::VoiceSendDtmf { call_id, digits } => {
                if !lock(&self.calls).contains_key(&call_id) {
                    return unknown_call();
                }
                match self.control.send_dtmf(&call_id, &digits) {
                    Ok(()) => ActionResult::ok(&req.request_id, json!({"sent_digits": digits})),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            VoiceControlCommand::VoicePass {
                call_id,
                target,
                warm_transfer,
                ..
            } => {
                if !lock(&self.calls).contains_key(&call_id) {
                    return unknown_call();
                }
                match self.control.transfer_call(&call_id, &target, warm_transfer) {
                    Ok(()) => ActionResult::ok(
                        &req.request_id,
                        json!({"transferred": true, "target": target, "warm_transfer": warm_transfer}),
                    ),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            VoiceControlCommand::VoiceEndCall { call_id, reason } => {
                let why = reason.as_deref().unwrap_or("voice_end_call");
                let Ok(turn) = self.speech_turn(&call_id) else {
                    return unknown_call();
                };
                let _dispatch = lock(&turn);
                if !lock(&self.calls).contains_key(&call_id) {
                    return unknown_call();
                }
                // Hang up first: if the line does not drop, the call, its floor and its
                // transcript stay as they were.
                if let Err(e) = self.control.hangup(&call_id, why) {
                    return ActionResult::error(&req.request_id, e);
                }
                let summary = self.finish_call(&call_id, why, now_ms());
                self.telemetry.emit(
                    TelemetryEvent::new("sense_voice", "call_ended", Level::Info, now_ms())
                        .attr("call_id", call_id.as_str())
                        .attr("reason", why),
                );
                ActionResult::ok(
                    &req.request_id,
                    json!({
                        "ended": true,
                        "duration_ms": summary.as_ref().map(|s| s.duration_ms),
                        "utterances": summary.as_ref().map(|s| s.utterance_count),
                    }),
                )
            }
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
