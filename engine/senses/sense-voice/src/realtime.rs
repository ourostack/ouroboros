//! OpenAI Realtime: the session the media plane opens for each call, the frames it sends, and
//! the handling of the events that concern the sense (transcripts, caller speech, failed
//! transcriptions). The model is the call's ears and voice; the agent's mind writes the replies.

use crate::handler::{TranscriptionRecovery, VoiceHandler};
use ouro_sense_sdk::{ContentBlock, InboundParams, SenseClient};
use ouro_voice_sense::trust::PSTN_CALLER_ID_MAX_TRUST;
use serde_json::{Value, json};

/// The Realtime session for one call: G.711 mu-law both ways (what Twilio carries, so no
/// transcoding), the caller's speech transcribed, server VAD that marks speech but never answers
/// on its own, and `voice` for every reply.
pub fn session_update(voice: &str, transcription_model: &str) -> Value {
    json!({
        "type": "session.update",
        "session": {
            "type": "realtime",
            "output_modalities": ["audio"],
            "instructions": "You are the voice of an assistant on a phone call. Never reply on your own. When asked to say something, say exactly that text, word for word, in a warm, natural tone, and nothing else.",
            "audio": {
                "input": {
                    "format": {"type": "audio/pcmu"},
                    "transcription": {"model": transcription_model},
                    "turn_detection": {
                        "type": "server_vad",
                        "create_response": false,
                        "interrupt_response": false
                    }
                },
                "output": {
                    "format": {"type": "audio/pcmu"},
                    "voice": voice
                }
            }
        }
    })
}

/// Asks the model to speak `text` verbatim as the sense's reply `response_id`, outside the
/// conversation so the model adds nothing of its own. `response_id` comes back in the
/// response's metadata, and as the `event_id` of an error if the model refuses it.
pub fn speak_frame(response_id: &str, text: &str) -> Value {
    json!({
        "type": "response.create",
        "event_id": response_id,
        "response": {
            "conversation": "none",
            "input": [],
            "output_modalities": ["audio"],
            "instructions": format!("Say exactly the following text, word for word, and nothing else:\n\n{text}"),
            "metadata": {"ouro_response_id": response_id}
        }
    })
}

/// Carries one chunk of the caller's mu-law audio to the model.
pub fn append_audio_frame(mulaw_b64: &str) -> Value {
    json!({"type": "input_audio_buffer.append", "audio": mulaw_b64})
}

#[derive(Debug, Clone, PartialEq)]
pub enum RealtimeEventOutcome {
    TranscriptForwarded(String),
    BargeInSent(Value),
    /// A failed transcription and whether the prompt to repeat actually reached the caller.
    TranscriptionRecovery(TranscriptionRecovery),
    Noop,
}

/// Processes one OpenAI Realtime WebSocket event for an active call, wiring transcripts,
/// calibrated barge-in `response.cancel`, and `transcription.failed` recovery cleanly.
pub fn handle_realtime_event(
    call_id: &str,
    event: &Value,
    handler: &VoiceHandler,
    client: Option<&SenseClient>,
    now_ms: u64,
) -> RealtimeEventOutcome {
    let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
    handler.on_upstream_activity(call_id, now_ms);
    match ty {
        "input_audio_buffer.speech_started" => {
            let energy = event.get("energy").and_then(Value::as_f64).unwrap_or(0.2);
            let turn_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("speech");
            if let Some(cancel) = handler.on_calibrated_speech(call_id, turn_id, energy) {
                if let Some(c) = client {
                    let _ = c.send_barge_in(&cancel.host_event);
                }
                return RealtimeEventOutcome::BargeInSent(cancel.realtime_cancel_frame);
            }
            RealtimeEventOutcome::Noop
        }
        "conversation.item.input_audio_transcription.completed" => {
            let transcript = event
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let item_id = event
                .get("item_id")
                .and_then(Value::as_str)
                .unwrap_or("item");
            handler.on_caller_transcript(call_id, item_id, &transcript, now_ms);
            if transcript.is_empty() {
                return RealtimeEventOutcome::Noop;
            }
            if let Some(c) = client
                && let Some((transport, caller)) = handler.call_identity(call_id)
            {
                let _ = c.send_inbound(&InboundParams {
                    idempotency_key: format!("voice:tx:{call_id}:{item_id}"),
                    transport,
                    conversation_id: call_id.into(),
                    thread_id: None,
                    sender_external_id: caller,
                    sent_at: now_ms,
                    content_blocks: vec![ContentBlock::Text {
                        text: transcript.clone(),
                    }],
                    attachments: vec![],
                    transport_meta: json!({
                        "call_id": call_id,
                        "item_id": item_id,
                        "pstn_trust_ceiling": PSTN_CALLER_ID_MAX_TRUST,
                    }),
                });
            }
            RealtimeEventOutcome::TranscriptForwarded(transcript)
        }
        "conversation.item.input_audio_transcription.failed" => {
            handler.on_transcription_failed(call_id, now_ms).map_or(
                RealtimeEventOutcome::Noop,
                RealtimeEventOutcome::TranscriptionRecovery,
            )
        }
        _ => RealtimeEventOutcome::Noop,
    }
}
