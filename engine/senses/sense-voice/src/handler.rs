//! `VoiceHandler` (`SenseHandler`): manages live calls, routes outbound spoken replies through
//! `VoiceFloorController`, handles socket-drop reconnect + audio buffering via
//! `RealtimeSessionManager`, and executes typed host->plugin call-control frames (`voice_pass`,
//! `voice_send_dtmf`, `voice_end_call`, `response.cancel`).

use ouro_sense_sdk::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_sense_sdk::{
    ActionRequest, ActionResult, DeliveryReceipt, OutboundParams, RpcError, SenseHandler, code,
    now_ms,
};
use ouro_voice_sense::control::{VoiceControlCommand, decode_control_request};
use ouro_voice_sense::floor::{
    BargeInCancel, BargeInConfig, TranscriptionFailureOutcome, VoiceFloorController,
};
use ouro_voice_sense::reconnect::{AudioChunk, LinkState, RealtimeSessionManager, ReconnectConfig};
use ouro_voice_sense::summary::{CallSummary, SpeakerRole, TranscriptRecorder};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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

/// Transport-specific call leg actuator implemented by Twilio/OpenAI SIP or test fakes.
pub trait CallControlSink: Send + Sync {
    fn speak(&self, call_id: &str, response_id: &str, text: &str) -> Result<(), RpcError>;
    fn cancel_response(&self, call_id: &str, cancel_frame: &Value) -> Result<(), RpcError>;
    fn send_dtmf(&self, call_id: &str, digits: &str) -> Result<(), RpcError>;
    fn transfer_call(
        &self,
        call_id: &str,
        target: &str,
        warm_transfer: bool,
    ) -> Result<(), RpcError>;
    fn hangup(&self, call_id: &str, reason: &str) -> Result<(), RpcError>;
}

pub struct NullCallControl;

impl CallControlSink for NullCallControl {
    fn speak(&self, _call_id: &str, _response_id: &str, _text: &str) -> Result<(), RpcError> {
        Ok(())
    }
    fn cancel_response(&self, _call_id: &str, _cancel_frame: &Value) -> Result<(), RpcError> {
        Ok(())
    }
    fn send_dtmf(&self, _call_id: &str, _digits: &str) -> Result<(), RpcError> {
        Ok(())
    }
    fn transfer_call(
        &self,
        _call_id: &str,
        _target: &str,
        _warm_transfer: bool,
    ) -> Result<(), RpcError> {
        Ok(())
    }
    fn hangup(&self, _call_id: &str, _reason: &str) -> Result<(), RpcError> {
        Ok(())
    }
}

pub struct ActiveCallState {
    pub call_id: String,
    pub transport: String,
    pub caller_external_id: String,
    pub floor: VoiceFloorController,
    pub link: RealtimeSessionManager,
    pub transcript: TranscriptRecorder,
}

pub struct VoiceHandler {
    barge_in: BargeInConfig,
    reconnect: ReconnectConfig,
    control: Arc<dyn CallControlSink>,
    telemetry: Arc<dyn TelemetrySink>,
    shutdown: Arc<ShutdownSignal>,
    calls: Mutex<HashMap<String, ActiveCallState>>,
    summaries: Mutex<Vec<CallSummary>>,
}

impl VoiceHandler {
    pub fn new(
        barge_in: BargeInConfig,
        reconnect: ReconnectConfig,
        control: Arc<dyn CallControlSink>,
        telemetry: Arc<dyn TelemetrySink>,
        shutdown: Arc<ShutdownSignal>,
    ) -> Self {
        Self {
            barge_in,
            reconnect,
            control,
            telemetry,
            shutdown,
            calls: Mutex::new(HashMap::new()),
            summaries: Mutex::new(Vec::new()),
        }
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
            link: RealtimeSessionManager::new(self.reconnect, now),
            transcript: TranscriptRecorder::new(call_id, transport, caller_external_id, now),
        };
        lock(&self.calls).insert(call_id.into(), state);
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

    pub fn on_inbound_mulaw(
        &self,
        call_id: &str,
        samples: &[u8],
        frame_ms: u64,
        turn_id: &str,
        now: u64,
    ) -> Option<BargeInCancel> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        let _ = call.link.on_inbound_audio(samples.to_vec(), frame_ms, now);
        let cancel = call
            .floor
            .on_caller_mulaw_frame(samples, frame_ms, turn_id)?;
        let _ = self
            .control
            .cancel_response(call_id, &cancel.realtime_cancel_frame);
        Some(cancel)
    }

    pub fn on_calibrated_speech(
        &self,
        call_id: &str,
        turn_id: &str,
        energy: f64,
    ) -> Option<BargeInCancel> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        let cancel = call.floor.on_calibrated_caller_speech(turn_id, energy)?;
        let _ = self
            .control
            .cancel_response(call_id, &cancel.realtime_cancel_frame);
        Some(cancel)
    }

    pub fn on_caller_transcript(&self, call_id: &str, turn_id: &str, text: &str, now: u64) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.floor.on_caller_transcript_final(turn_id);
            call.transcript
                .record(SpeakerRole::Caller, text, now, false);
        }
    }

    pub fn on_transcription_failed(&self, call_id: &str) -> Option<TranscriptionFailureOutcome> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        let outcome = call.floor.on_transcription_failed();
        if let TranscriptionFailureOutcome::Recover {
            recovery_prompt, ..
        } = outcome
        {
            let _ = self
                .control
                .speak(call_id, &format!("recover-{}", now_ms()), recovery_prompt);
        }
        Some(outcome)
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

    pub fn on_upstream_activity(&self, call_id: &str, now: u64) {
        if let Some(call) = lock(&self.calls).get_mut(call_id) {
            call.link.on_upstream_frame(now);
        }
    }

    /// Handles a transient Realtime/SIP socket drop without killing the phone call.
    pub fn on_realtime_socket_drop(&self, call_id: &str, now: u64) -> Option<LinkState> {
        let mut calls = lock(&self.calls);
        let call = calls.get_mut(call_id)?;
        let _ = call.link.on_socket_drop(now);
        Some(call.link.state())
    }

    /// Marks the replacement Realtime/SIP socket connected and returns buffered caller audio.
    pub fn on_realtime_reconnected(&self, call_id: &str, now: u64) -> Vec<AudioChunk> {
        lock(&self.calls)
            .get_mut(call_id)
            .map(|c| c.link.on_reconnected(now))
            .unwrap_or_default()
    }

    pub fn end_call(&self, call_id: &str, reason: &str, now: u64) -> Option<CallSummary> {
        let mut call = lock(&self.calls).remove(call_id)?;
        let teardown = call.floor.request_hangup(reason);
        if let Some(frame) = &teardown.cancel_frame {
            let _ = self.control.cancel_response(call_id, frame);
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
}

impl SenseHandler for VoiceHandler {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut calls = lock(&self.calls);
        let call = calls
            .get_mut(&p.conversation_id)
            .ok_or_else(|| RpcError::new(code::TERMINAL, "unknown or ended voice call"))?;
        let resp_id = format!("resp:{}", p.idempotency_key);
        let decision = call.floor.gate_response_create(&resp_id);
        if !decision.allowed {
            return Err(RpcError::new(
                code::RETRYABLE,
                format!("voice floor blocked response: {}", decision.reason),
            ));
        }
        let _ = call.floor.on_assistant_speech_started(&resp_id);
        call.transcript
            .record(SpeakerRole::Assistant, &p.text, now_ms(), false);
        drop(calls);

        self.control.speak(&p.conversation_id, &resp_id, &p.text)?;
        Ok(DeliveryReceipt {
            external_message_id: resp_id,
            delivered_at: now_ms(),
        })
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let cmd = match decode_control_request(req) {
            Ok(c) => c,
            Err(e) => return ActionResult::error(&req.request_id, e),
        };
        match cmd {
            VoiceControlCommand::ResponseCancel {
                call_id,
                response_id,
            } => {
                let mut calls = lock(&self.calls);
                let Some(call) = calls.get_mut(&call_id) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "unknown voice call"),
                    );
                };
                let frame = call.floor.cancel_active_response(response_id.as_deref());
                drop(calls);
                match self.control.cancel_response(&call_id, &frame) {
                    Ok(()) => ActionResult::ok(
                        &req.request_id,
                        json!({"cancelled": true, "frame": frame}),
                    ),
                    Err(e) => ActionResult::error(&req.request_id, e),
                }
            }
            VoiceControlCommand::VoiceSendDtmf { call_id, digits } => {
                if !lock(&self.calls).contains_key(&call_id) {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "unknown voice call"),
                    );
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
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "unknown voice call"),
                    );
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
                let Some(summary) = self.end_call(&call_id, why, now_ms()) else {
                    return ActionResult::error(
                        &req.request_id,
                        RpcError::new(code::TERMINAL, "unknown voice call"),
                    );
                };
                if let Err(e) = self.control.hangup(&call_id, why) {
                    return ActionResult::error(&req.request_id, e);
                }
                self.telemetry.emit(
                    TelemetryEvent::new("sense_voice", "call_ended", Level::Info, now_ms())
                        .attr("call_id", call_id.as_str())
                        .attr("reason", why),
                );
                ActionResult::ok(
                    &req.request_id,
                    json!({"ended": true, "duration_ms": summary.duration_ms, "utterances": summary.utterance_count}),
                )
            }
        }
    }

    fn shutdown(&self, _reason: &str) {
        self.shutdown.trigger();
    }
}
