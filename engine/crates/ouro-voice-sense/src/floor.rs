//! Deterministic voice floor controller and barge-in `response.cancel` dispatch.
//!
//! Closes the turn-taking and interruption defects by construction:
//! - Only speech the model detects takes the floor, so noise never stops or holds a reply.
//! - Caller speech during assistant playback emits an explicit OpenAI Realtime
//!   `response.cancel` frame, a Twilio media `clear` frame, and a Sense Protocol `sense.barge_in`
//!   notification.
//! - Every `response.create` flows through `gate_response_create`; post-hangup or caller-floor
//!   attempts are suppressed or delayed deterministically.
//! - `transcription.failed` events are handled cleanly without dead-airing or hanging the call.
//! - `request_hangup` triggers immediate deterministic teardown (no 7.5 s fallback wait).

use ouro_sense_sdk::BargeIn;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceFloorOwner {
    None,
    Caller,
    Assistant,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceFloorPhase {
    Idle,
    Listening,
    Thinking,
    Speaking,
    CallerSpeaking,
    Interrupted,
    Hangup,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateAction {
    Allow,
    Delay,
    Cancel,
    Suppress,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FloorDecision {
    pub allowed: bool,
    pub action: GateAction,
    pub reason: &'static str,
}

impl FloorDecision {
    fn allow(reason: &'static str) -> Self {
        Self {
            allowed: true,
            action: GateAction::Allow,
            reason,
        }
    }

    fn delay(reason: &'static str) -> Self {
        Self {
            allowed: false,
            action: GateAction::Delay,
            reason,
        }
    }

    fn suppress(reason: &'static str) -> Self {
        Self {
            allowed: false,
            action: GateAction::Suppress,
            reason,
        }
    }
}

/// Emitted when caller speech interrupts an active or pending assistant reply.
#[derive(Debug, Clone, PartialEq)]
pub struct BargeInCancel {
    pub call_id: String,
    pub response_id: Option<String>,
    /// Concrete OpenAI Realtime `response.cancel` frame to dispatch on the upstream WS.
    pub realtime_cancel_frame: Value,
    /// Concrete Twilio Media Streams `clear` frame to flush queued outbound audio.
    pub twilio_clear_frame: Option<Value>,
    /// Sense Protocol `sense.barge_in` event to notify the host.
    pub host_event: BargeIn,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TranscriptionFailureOutcome {
    /// Recoverable miss: keep the call alive and prompt the caller politely to repeat.
    Recover {
        consecutive_failures: u32,
        recovery_prompt: &'static str,
    },
    /// Call already in terminal/hangup state: ignore silently.
    IgnoredTerminal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HangupTeardown {
    /// Any in-flight response that must be cancelled immediately upon hangup.
    pub cancel_frame: Option<Value>,
    pub twilio_clear_frame: Option<Value>,
}

/// Encodes one signed 16-bit linear PCM sample as an ITU-T G.711 mu-law byte.
pub fn pcm16_to_mulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;
    let linear = i32::from(sample);
    let sign = if linear < 0 { 0x80 } else { 0x00 };
    let magnitude = linear.abs().min(CLIP) + BIAS;
    let mut exponent = 7;
    while exponent > 0 && magnitude & (1 << (exponent + 7)) == 0 {
        exponent -= 1;
    }
    let mantissa = (magnitude >> (exponent + 3)) & 0x0f;
    !((sign | (exponent << 4) | mantissa) as u8)
}

/// Decodes an ITU-T G.711 mu-law byte, the inverse of [`pcm16_to_mulaw`].
pub fn mulaw_to_pcm16(byte: u8) -> i16 {
    let byte = !byte;
    let magnitude = ((i16::from(byte & 0x0f) << 3) + 0x84) << ((byte >> 4) & 7);
    if byte & 0x80 == 0 {
        magnitude - 0x84
    } else {
        0x84 - magnitude
    }
}

/// Deterministic single-call floor controller governing turn-taking, barge-in cancellation,
/// transcription failure recovery, and immediate hangup teardown.
#[derive(Debug, Clone)]
pub struct VoiceFloorController {
    call_id: String,
    transport: String,
    stream_sid: Option<String>,
    phase: VoiceFloorPhase,
    owner: VoiceFloorOwner,
    terminal: bool,
    hangup_requested: bool,
    active_response_id: Option<String>,
    pending_response_id: Option<String>,
    /// What the caller is saying, from when they start until it is transcribed.
    caller_item: Option<String>,
    consecutive_transcription_failures: u32,
    speech_starts: u64,
}

impl VoiceFloorController {
    pub fn new(call_id: &str, transport: &str) -> Self {
        Self {
            call_id: call_id.into(),
            transport: transport.into(),
            stream_sid: None,
            phase: VoiceFloorPhase::Idle,
            owner: VoiceFloorOwner::None,
            terminal: false,
            hangup_requested: false,
            active_response_id: None,
            pending_response_id: None,
            caller_item: None,
            consecutive_transcription_failures: 0,
            speech_starts: 0,
        }
    }

    pub fn set_stream_sid(&mut self, stream_sid: impl Into<String>) {
        self.stream_sid = Some(stream_sid.into());
    }

    pub fn phase(&self) -> VoiceFloorPhase {
        self.phase
    }

    pub fn owner(&self) -> VoiceFloorOwner {
        self.owner
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal || self.hangup_requested
    }

    pub fn active_response_id(&self) -> Option<&str> {
        self.active_response_id.as_deref()
    }

    /// How many times the caller has started talking, over a reply or into silence.
    pub fn speech_starts(&self) -> u64 {
        self.speech_starts
    }

    /// The Twilio Media Streams `clear` frame that flushes audio already queued for the caller,
    /// or `None` when the call has no media stream (OpenAI SIP plays its own audio).
    pub fn clear_frame(&self) -> Option<Value> {
        self.stream_sid.as_deref().map(twilio_clear_frame)
    }

    pub fn on_call_connected(&mut self) {
        if !self.is_terminal() {
            self.phase = VoiceFloorPhase::Listening;
            self.owner = VoiceFloorOwner::None;
        }
    }

    /// Single gate for every `response.create` request (post-transcript reply or conflict
    /// retry). Nothing may bypass this gate.
    pub fn gate_response_create(&mut self, response_id: &str) -> FloorDecision {
        if self.terminal || self.hangup_requested || self.owner == VoiceFloorOwner::Terminal {
            return FloorDecision::suppress("hangup_terminal");
        }
        if self.owner == VoiceFloorOwner::Caller
            || matches!(
                self.phase,
                VoiceFloorPhase::CallerSpeaking | VoiceFloorPhase::Interrupted
            )
        {
            return FloorDecision::delay("caller_has_floor");
        }
        if self.owner == VoiceFloorOwner::Assistant || self.active_response_id.is_some() {
            return FloorDecision::delay("assistant_has_floor");
        }
        if self.pending_response_id.is_some() {
            return FloorDecision::delay("response_pending");
        }
        self.pending_response_id = Some(response_id.into());
        self.phase = VoiceFloorPhase::Thinking;
        FloorDecision::allow("ready_for_response")
    }

    pub fn on_assistant_speech_started(&mut self, response_id: &str) -> FloorDecision {
        if self.is_terminal() {
            return FloorDecision::suppress("hangup_terminal");
        }
        self.pending_response_id = None;
        self.active_response_id = Some(response_id.into());
        self.phase = VoiceFloorPhase::Speaking;
        self.owner = VoiceFloorOwner::Assistant;
        FloorDecision::allow("assistant_speaking")
    }

    pub fn on_assistant_speech_done(&mut self, response_id: &str) {
        if self.active_response_id.as_deref() == Some(response_id) {
            self.active_response_id = None;
        }
        if self.pending_response_id.as_deref() == Some(response_id) {
            self.pending_response_id = None;
        }
        self.reply_over();
    }

    /// Frees the floor when no reply holds it. A caller keeps theirs: stopping a reply makes
    /// Twilio return its mark at once, while they are still talking.
    fn reply_over(&mut self) {
        let reply_holds_floor =
            self.active_response_id.is_some() || self.pending_response_id.is_some();
        if !self.is_terminal() && self.owner != VoiceFloorOwner::Caller && !reply_holds_floor {
            self.owner = VoiceFloorOwner::None;
            self.phase = VoiceFloorPhase::Listening;
        }
    }

    /// The model heard the caller start talking, as conversation item `item_id`. They have the
    /// floor, and a playing or pending reply stops, until that item is transcribed. The model
    /// tells speech from noise; loudness never decides, because a noise that took the floor would
    /// keep it: no transcript of it ever comes.
    pub fn on_caller_speech_started(&mut self, item_id: &str) -> Option<BargeInCancel> {
        if self.is_terminal() {
            return None;
        }
        self.caller_item = Some(item_id.into());
        self.owner = VoiceFloorOwner::Caller;
        self.speech_starts += 1;
        let interrupted_response = self
            .active_response_id
            .take()
            .or_else(|| self.pending_response_id.take());
        if interrupted_response.is_some() {
            self.phase = VoiceFloorPhase::Interrupted;
            Some(self.build_barge_in_cancel(interrupted_response))
        } else {
            self.phase = VoiceFloorPhase::CallerSpeaking;
            None
        }
    }

    /// Handles a host-directed `response.cancel` (by id, or the reply holding the floor when
    /// `None`) regardless of VAD state. Cancelling the playing or pending reply releases the
    /// floor; cancelling some other response leaves that reply playing; and a caller who barged
    /// in keeps the floor until their turn is transcribed, because the host answers every
    /// `sense.barge_in` with exactly this cancel.
    pub fn cancel_active_response(&mut self, response_id: Option<&str>) -> Value {
        let target = response_id
            .map(str::to_string)
            .or_else(|| self.active_response_id.clone())
            .or_else(|| self.pending_response_id.clone());
        if let Some(target) = target.as_deref() {
            if self.active_response_id.as_deref() == Some(target) {
                self.active_response_id = None;
            }
            if self.pending_response_id.as_deref() == Some(target) {
                self.pending_response_id = None;
            }
        }
        self.reply_over();
        realtime_response_cancel_frame(target.as_deref())
    }

    pub fn on_caller_transcript_final(&mut self, item_id: &str) {
        self.consecutive_transcription_failures = 0;
        self.caller_item_over(item_id);
    }

    /// Frees the floor once what the caller said last is dealt with. An earlier item can be
    /// transcribed while they are already on their next sentence.
    fn caller_item_over(&mut self, item_id: &str) {
        if self.caller_item.as_deref() == Some(item_id) {
            self.on_caller_unheard();
        }
    }

    /// The model link dropped, so whatever the caller was saying will not be transcribed.
    pub fn on_caller_unheard(&mut self) {
        if self.caller_item.take().is_some() && !self.is_terminal() {
            self.owner = VoiceFloorOwner::None;
            self.phase = VoiceFloorPhase::Listening;
        }
    }

    /// Handles OpenAI Realtime `conversation.item.input_audio_transcription.failed` events so
    /// the call recovers gracefully instead of hanging in silence.
    pub fn on_transcription_failed(&mut self, item_id: &str) -> TranscriptionFailureOutcome {
        if self.is_terminal() {
            return TranscriptionFailureOutcome::IgnoredTerminal;
        }
        self.consecutive_transcription_failures =
            self.consecutive_transcription_failures.saturating_add(1);
        self.caller_item_over(item_id);
        let recovery_prompt = if self.consecutive_transcription_failures >= 3 {
            "I'm still having trouble hearing you clearly on this line. Could you repeat that slowly, or would you like me to transfer you?"
        } else {
            "Sorry, I didn't quite catch that — could you say it again?"
        };
        TranscriptionFailureOutcome::Recover {
            consecutive_failures: self.consecutive_transcription_failures,
            recovery_prompt,
        }
    }

    /// Deterministic immediate hangup teardown: cancels active/pending speech at once and
    /// transitions to terminal with zero 7.5 s fallback wait timer.
    pub fn request_hangup(&mut self) -> HangupTeardown {
        self.hangup_requested = true;
        self.terminal = true;
        self.owner = VoiceFloorOwner::Terminal;
        self.phase = VoiceFloorPhase::Hangup;
        let interrupted = self
            .active_response_id
            .take()
            .or_else(|| self.pending_response_id.take());
        let cancel_frame = interrupted
            .as_deref()
            .map(|id| realtime_response_cancel_frame(Some(id)));
        let twilio_clear_frame = self.stream_sid.as_deref().map(twilio_clear_frame);
        HangupTeardown {
            cancel_frame,
            twilio_clear_frame,
        }
    }

    pub fn on_call_ended(&mut self) {
        self.terminal = true;
        self.owner = VoiceFloorOwner::Terminal;
        self.phase = VoiceFloorPhase::Ended;
        self.active_response_id = None;
        self.pending_response_id = None;
    }

    fn build_barge_in_cancel(&self, response_id: Option<String>) -> BargeInCancel {
        BargeInCancel {
            call_id: self.call_id.clone(),
            realtime_cancel_frame: realtime_response_cancel_frame(response_id.as_deref()),
            twilio_clear_frame: self.stream_sid.as_deref().map(twilio_clear_frame),
            host_event: BargeIn {
                transport: self.transport.clone(),
                call_id: self.call_id.clone(),
                message: None,
            },
            response_id,
        }
    }
}

/// Builds the concrete OpenAI Realtime `response.cancel` wire frame.
pub fn realtime_response_cancel_frame(response_id: Option<&str>) -> Value {
    match response_id {
        Some(id) => json!({ "type": "response.cancel", "response_id": id }),
        None => json!({ "type": "response.cancel" }),
    }
}

/// Builds the concrete Twilio Media Streams `clear` wire frame.
pub fn twilio_clear_frame(stream_sid: &str) -> Value {
    json!({ "event": "clear", "streamSid": stream_sid })
}
