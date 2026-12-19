//! Deterministic voice floor controller and calibrated barge-in `response.cancel` dispatch.
//!
//! Closes the turn-taking and interruption defects by construction:
//! - Weak background sounds below the calibrated RMS/duration threshold never cancel replies.
//! - Real caller speech during assistant playback emits an explicit OpenAI Realtime
//!   `response.cancel` frame, a Twilio media `clear` frame, and a Sense Protocol `sense.barge_in`
//!   notification.
//! - Every `response.create` flows through `gate_response_create`; post-hangup or caller-floor
//!   attempts are suppressed or delayed deterministically.
//! - `can_speak_tool_holding` and `can_speak_tool_result` are enforced on every tool speech path.
//! - `transcription.failed` events are handled cleanly without dead-airing or hanging the call.
//! - `request_hangup` triggers immediate deterministic teardown (no 7.5 s fallback wait).

use ouro_sense_sdk::BargeIn;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;

pub const MAX_TOOL_HOLDING_WORDS: usize = 6;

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
    ToolRunning,
    ToolResultReady,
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

    fn cancel(reason: &'static str) -> Self {
        Self {
            allowed: true,
            action: GateAction::Cancel,
            reason,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRunStatus {
    Running,
    Ready,
    Spoken,
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRun {
    pub tool_call_id: String,
    pub tool_name: String,
    pub turn_id: Option<String>,
    pub status: ToolRunStatus,
    pub started_at_ms: u64,
    pub completed_at_ms: Option<u64>,
}

/// Calibrated speech-energy threshold so weak clicks or room hiss cannot cancel a reply while
/// genuine caller speech interrupts promptly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BargeInConfig {
    /// Minimum normalized RMS energy in `[0.0, 1.0]` to count as caller speech (default `0.06`).
    pub rms_threshold: f64,
    /// Minimum consecutive milliseconds above threshold before interrupting (default `160 ms`).
    pub min_speech_ms: u64,
    /// Quiet period that resets an incomplete speech burst (default `120 ms`).
    pub reset_silence_ms: u64,
}

impl Default for BargeInConfig {
    fn default() -> Self {
        Self {
            rms_threshold: 0.06,
            min_speech_ms: 160,
            reset_silence_ms: 120,
        }
    }
}

/// Emitted when calibrated caller speech interrupts an active or pending assistant reply.
#[derive(Debug, Clone, PartialEq)]
pub struct BargeInCancel {
    pub call_id: String,
    pub response_id: Option<String>,
    pub energy: f64,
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
    pub call_id: String,
    pub reason: String,
    /// Any in-flight response that must be cancelled immediately upon hangup.
    pub cancel_frame: Option<Value>,
    pub twilio_clear_frame: Option<Value>,
}

/// Decodes one ITU-T G.711 mu-law byte into signed 16-bit linear PCM.
pub fn mulaw_to_pcm16(byte: u8) -> i16 {
    let u = !byte;
    let sign = u & 0x80;
    let exponent = ((u >> 4) & 0x07) as i32;
    let mantissa = (u & 0x0f) as i32;
    let magnitude = (((mantissa << 3) + 0x84) << exponent) - 0x84;
    let signed = if sign != 0 { -magnitude } else { magnitude };
    signed.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Encodes one signed 16-bit linear PCM sample as an ITU-T G.711 mu-law byte (the inverse of
/// [`mulaw_to_pcm16`]).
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

/// Computes normalized RMS energy in `[0.0, 1.0]` for an 8-bit mu-law audio frame.
pub fn mulaw_rms_energy(samples: &[u8]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&b| {
            let s = f64::from(mulaw_to_pcm16(b)) / 32768.0;
            s * s
        })
        .sum();
    (sum_sq / (samples.len() as f64)).sqrt()
}

/// Computes normalized RMS energy in `[0.0, 1.0]` for signed 16-bit PCM samples.
pub fn pcm16_rms_energy(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = f64::from(s) / 32768.0;
            v * v
        })
        .sum();
    (sum_sq / (samples.len() as f64)).sqrt()
}

/// Tracks caller speech bursts against calibrated RMS energy and duration thresholds.
#[derive(Debug, Clone)]
pub struct BargeInDetector {
    cfg: BargeInConfig,
    accumulated_ms: u64,
    silence_ms: u64,
    peak_energy: f64,
}

impl BargeInDetector {
    pub fn new(cfg: BargeInConfig) -> Self {
        Self {
            cfg,
            accumulated_ms: 0,
            silence_ms: 0,
            peak_energy: 0.0,
        }
    }

    pub fn config(&self) -> BargeInConfig {
        self.cfg
    }

    pub fn reset(&mut self) {
        self.accumulated_ms = 0;
        self.silence_ms = 0;
        self.peak_energy = 0.0;
    }

    /// Feeds one audio frame's RMS energy and duration (`frame_ms`). Returns `Some(peak_energy)`
    /// once sustained speech crosses the calibrated threshold.
    pub fn observe_energy(&mut self, rms_energy: f64, frame_ms: u64) -> Option<f64> {
        if !rms_energy.is_finite() || rms_energy < 0.0 {
            return None;
        }
        if rms_energy >= self.cfg.rms_threshold {
            self.silence_ms = 0;
            self.accumulated_ms = self.accumulated_ms.saturating_add(frame_ms);
            if rms_energy > self.peak_energy {
                self.peak_energy = rms_energy;
            }
            if self.accumulated_ms >= self.cfg.min_speech_ms {
                let peak = self.peak_energy;
                self.reset();
                return Some(peak);
            }
        } else {
            self.silence_ms = self.silence_ms.saturating_add(frame_ms);
            if self.silence_ms >= self.cfg.reset_silence_ms {
                self.reset();
            }
        }
        None
    }

    pub fn observe_mulaw(&mut self, samples: &[u8], frame_ms: u64) -> Option<f64> {
        self.observe_energy(mulaw_rms_energy(samples), frame_ms)
    }

    pub fn observe_pcm16(&mut self, samples: &[i16], frame_ms: u64) -> Option<f64> {
        self.observe_energy(pcm16_rms_energy(samples), frame_ms)
    }
}

/// Deterministic single-call floor controller governing turn-taking, barge-in cancellation,
/// tool speech gating, transcription failure recovery, and immediate hangup teardown.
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
    queued_response_id: Option<String>,
    latest_caller_turn: Option<String>,
    caller_turns: Vec<String>,
    tools: HashMap<String, ToolRun>,
    detector: BargeInDetector,
    consecutive_transcription_failures: u32,
    barge_in_count: u64,
}

impl VoiceFloorController {
    pub fn new(call_id: &str, transport: &str, barge_in: BargeInConfig) -> Self {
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
            queued_response_id: None,
            latest_caller_turn: None,
            caller_turns: Vec::new(),
            tools: HashMap::new(),
            detector: BargeInDetector::new(barge_in),
            consecutive_transcription_failures: 0,
            barge_in_count: 0,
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

    pub fn barge_in_count(&self) -> u64 {
        self.barge_in_count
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

    /// Single gate for every `response.create` request (post-transcript, tool holding,
    /// post-tool follow-up, conflict retry). Nothing may bypass this gate.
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
            self.queued_response_id = Some(response_id.into());
            return FloorDecision::delay("caller_has_floor");
        }
        if self.owner == VoiceFloorOwner::Assistant || self.active_response_id.is_some() {
            self.queued_response_id = Some(response_id.into());
            return FloorDecision::delay("assistant_has_floor");
        }
        if self.pending_response_id.is_some() {
            self.queued_response_id = Some(response_id.into());
            return FloorDecision::delay("response_pending");
        }
        self.pending_response_id = Some(response_id.into());
        self.phase = VoiceFloorPhase::Thinking;
        FloorDecision::allow("ready_for_response")
    }

    /// Flushes a previously delayed response request ONLY if the floor gate now allows it.
    /// Never bypasses `hangup_requested` or caller floor ownership.
    pub fn flush_queued_response(&mut self) -> Option<(String, FloorDecision)> {
        let candidate = self.queued_response_id.take()?;
        let decision = self.gate_response_create(&candidate);
        if decision.allowed {
            Some((candidate, decision))
        } else {
            if decision.action == GateAction::Suppress {
                self.queued_response_id = None;
            }
            Some((candidate, decision))
        }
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
        if !self.is_terminal() {
            self.owner = VoiceFloorOwner::None;
            self.phase = self.phase_after_speech();
        }
    }

    /// Evaluates an incoming caller audio energy sample for barge-in. Weak background noise
    /// below the calibrated threshold does not cancel anything; sustained speech above threshold
    /// emits a `response.cancel` frame + Twilio `clear` + `sense.barge_in` host notification.
    pub fn on_caller_audio_energy(
        &mut self,
        rms_energy: f64,
        frame_ms: u64,
        turn_id: &str,
    ) -> Option<BargeInCancel> {
        if self.is_terminal() {
            return None;
        }
        let peak = self.detector.observe_energy(rms_energy, frame_ms)?;
        self.on_calibrated_caller_speech(turn_id, peak)
    }

    pub fn on_caller_mulaw_frame(
        &mut self,
        samples: &[u8],
        frame_ms: u64,
        turn_id: &str,
    ) -> Option<BargeInCancel> {
        self.on_caller_audio_energy(mulaw_rms_energy(samples), frame_ms, turn_id)
    }

    /// Invoked once caller speech is confirmed above the calibrated barge-in threshold.
    pub fn on_calibrated_caller_speech(
        &mut self,
        turn_id: &str,
        energy: f64,
    ) -> Option<BargeInCancel> {
        if self.is_terminal() {
            return None;
        }
        self.remember_caller_turn(turn_id);
        self.mark_older_tools_stale(turn_id);
        let interrupted_response = self
            .active_response_id
            .take()
            .or_else(|| self.pending_response_id.take());
        self.queued_response_id = None;
        self.owner = VoiceFloorOwner::Caller;

        if interrupted_response.is_some() {
            self.phase = VoiceFloorPhase::Interrupted;
            self.barge_in_count += 1;
            Some(self.build_barge_in_cancel(interrupted_response, energy))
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
        self.queued_response_id = None;
        let reply_holds_floor =
            self.active_response_id.is_some() || self.pending_response_id.is_some();
        if !self.is_terminal() && self.owner != VoiceFloorOwner::Caller && !reply_holds_floor {
            self.owner = VoiceFloorOwner::None;
            self.phase = self.phase_after_speech();
        }
        realtime_response_cancel_frame(target.as_deref())
    }

    pub fn on_caller_transcript_final(&mut self, turn_id: &str) {
        if self.is_terminal() {
            return;
        }
        self.consecutive_transcription_failures = 0;
        self.remember_caller_turn(turn_id);
        self.detector.reset();
        self.owner = VoiceFloorOwner::None;
        self.phase = VoiceFloorPhase::Listening;
    }

    /// Handles OpenAI Realtime `conversation.item.input_audio_transcription.failed` events so
    /// the call recovers gracefully instead of hanging in silence.
    pub fn on_transcription_failed(&mut self) -> TranscriptionFailureOutcome {
        if self.is_terminal() {
            return TranscriptionFailureOutcome::IgnoredTerminal;
        }
        self.consecutive_transcription_failures =
            self.consecutive_transcription_failures.saturating_add(1);
        self.detector.reset();
        self.owner = VoiceFloorOwner::None;
        self.phase = VoiceFloorPhase::Listening;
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

    pub fn on_tool_started(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        turn_id: Option<&str>,
        now_ms: u64,
    ) {
        if let Some(tid) = turn_id {
            self.remember_caller_turn(tid);
        }
        self.tools.insert(
            tool_call_id.into(),
            ToolRun {
                tool_call_id: tool_call_id.into(),
                tool_name: tool_name.into(),
                turn_id: turn_id.map(str::to_string),
                status: ToolRunStatus::Running,
                started_at_ms: now_ms,
                completed_at_ms: None,
            },
        );
        if !self.is_terminal() && self.owner == VoiceFloorOwner::None {
            self.phase = VoiceFloorPhase::ToolRunning;
        }
    }

    pub fn on_tool_completed(&mut self, tool_call_id: &str, now_ms: u64) {
        let is_stale = self
            .tools
            .get(tool_call_id)
            .and_then(|t| t.turn_id.as_deref())
            .is_some_and(|tid| self.has_newer_caller_turn(tid));
        if let Some(tool) = self.tools.get_mut(tool_call_id) {
            tool.completed_at_ms = Some(now_ms);
            tool.status = if is_stale || tool.status == ToolRunStatus::Stale {
                ToolRunStatus::Stale
            } else {
                ToolRunStatus::Ready
            };
        }
        if !self.is_terminal() && self.owner == VoiceFloorOwner::None && !is_stale {
            self.phase = VoiceFloorPhase::ToolResultReady;
        }
    }

    pub fn can_speak_tool_holding(&self, tool_call_id: &str, text: &str) -> FloorDecision {
        if self.is_terminal() {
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
        let Some(tool) = self.tools.get(tool_call_id) else {
            return FloorDecision::suppress("missing_tool_call");
        };
        if tool.status == ToolRunStatus::Spoken {
            return FloorDecision::suppress("tool_already_spoken");
        }
        if tool.status == ToolRunStatus::Stale {
            return FloorDecision::suppress("stale_tool_result");
        }
        let words = text.split_whitespace().count();
        if words > MAX_TOOL_HOLDING_WORDS {
            return FloorDecision::suppress("tool_holding_too_long");
        }
        FloorDecision::allow("tool_presence_allowed")
    }

    pub fn can_speak_tool_result(&self, tool_call_id: &str) -> FloorDecision {
        if self.is_terminal() {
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
        let Some(tool) = self.tools.get(tool_call_id) else {
            return FloorDecision::suppress("missing_tool_result");
        };
        match tool.status {
            ToolRunStatus::Spoken => FloorDecision::suppress("tool_already_spoken"),
            ToolRunStatus::Stale => FloorDecision::suppress("stale_tool_result"),
            ToolRunStatus::Running => FloorDecision::delay("tool_still_running"),
            ToolRunStatus::Ready => FloorDecision::allow("tool_result_ready"),
        }
    }

    pub fn mark_tool_spoken(&mut self, tool_call_id: &str) {
        if let Some(tool) = self.tools.get_mut(tool_call_id) {
            tool.status = ToolRunStatus::Spoken;
        }
    }

    /// Deterministic immediate hangup teardown: cancels active/pending speech at once and
    /// transitions to terminal with zero 7.5 s fallback wait timer.
    pub fn request_hangup(&mut self, reason: &str) -> HangupTeardown {
        self.hangup_requested = true;
        self.terminal = true;
        self.owner = VoiceFloorOwner::Terminal;
        self.phase = VoiceFloorPhase::Hangup;
        self.queued_response_id = None;
        let interrupted = self
            .active_response_id
            .take()
            .or_else(|| self.pending_response_id.take());
        let cancel_frame = interrupted
            .as_deref()
            .map(|id| realtime_response_cancel_frame(Some(id)));
        let twilio_clear_frame = self.stream_sid.as_deref().map(twilio_clear_frame);
        HangupTeardown {
            call_id: self.call_id.clone(),
            reason: reason.into(),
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
        self.queued_response_id = None;
    }

    fn build_barge_in_cancel(&self, response_id: Option<String>, energy: f64) -> BargeInCancel {
        BargeInCancel {
            call_id: self.call_id.clone(),
            realtime_cancel_frame: realtime_response_cancel_frame(response_id.as_deref()),
            twilio_clear_frame: self.stream_sid.as_deref().map(twilio_clear_frame),
            host_event: BargeIn {
                transport: self.transport.clone(),
                call_id: self.call_id.clone(),
                energy,
            },
            response_id,
            energy,
        }
    }

    fn remember_caller_turn(&mut self, turn_id: &str) {
        self.latest_caller_turn = Some(turn_id.into());
        if !self.caller_turns.iter().any(|t| t == turn_id) {
            self.caller_turns.push(turn_id.into());
        }
    }

    fn has_newer_caller_turn(&self, turn_id: &str) -> bool {
        let Some(latest) = self.latest_caller_turn.as_deref() else {
            return false;
        };
        if latest == turn_id {
            return false;
        }
        let orig = self.caller_turns.iter().position(|t| t == turn_id);
        let cur = self.caller_turns.iter().position(|t| t == latest);
        matches!((orig, cur), (Some(o), Some(c)) if c > o)
    }

    fn mark_older_tools_stale(&mut self, new_turn_id: &str) {
        for tool in self.tools.values_mut() {
            if tool.status != ToolRunStatus::Spoken && tool.turn_id.as_deref() != Some(new_turn_id)
            {
                tool.status = ToolRunStatus::Stale;
            }
        }
    }

    fn phase_after_speech(&self) -> VoiceFloorPhase {
        if self
            .tools
            .values()
            .any(|t| t.status == ToolRunStatus::Ready)
        {
            VoiceFloorPhase::ToolResultReady
        } else if self
            .tools
            .values()
            .any(|t| t.status == ToolRunStatus::Running)
        {
            VoiceFloorPhase::ToolRunning
        } else {
            VoiceFloorPhase::Listening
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

/// Helper to construct a cancellation decision for tests/callers inspecting floor state.
pub fn cancel_decision(reason: &'static str) -> FloorDecision {
    FloorDecision::cancel(reason)
}
