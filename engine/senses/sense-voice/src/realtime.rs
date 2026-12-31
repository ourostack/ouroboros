//! OpenAI Realtime: the session the media plane opens for each call, the frames it sends, and
//! the handling of the events that concern the sense (transcripts, failed ones, caller
//! speech). The model is the call's ears, and its voice unless a speech model is; the
//! agent's mind writes the replies.

use crate::handler::VoiceHandler;
use crate::numbers::differ_only_in_number_style;
use icu_normalizer::ComposingNormalizerBorrowed;
use ouro_sense_sdk::telemetry::{Level, TelemetryEvent};
use ouro_sense_sdk::{ContentBlock, InboundParams, SenseClient, now_ms};
use ouro_voice_sense::trust::PSTN_CALLER_ID_MAX_TRUST;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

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

/// Puts what a call's own conversation needs into its [`session_update`], object by object.
pub(crate) fn add_to_session(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(into), Value::Object(from)) => {
            for (field, value) in from {
                add_to_session(into.entry(field).or_insert(Value::Null), value);
            }
        }
        (into, from) => *into = from,
    }
}

/// Asks the model to speak `text` verbatim as the sense's reply `response_id`, outside the
/// conversation. This is a request, not a guarantee. `response_id` comes back in the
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

/// One in-flight reply. The model's transcript describes generation, not what played on the line.
pub(crate) struct Readback {
    pub id: String,
    expected: String,
    // Realtime numbers output items and the content parts within each item separately.
    parts: BTreeMap<(u64, u64), String>,
}

impl Readback {
    pub fn new(id: String, expected: String) -> Self {
        Self {
            id,
            expected,
            parts: BTreeMap::new(),
        }
    }

    pub fn transcript_done(&mut self, event: &Value) {
        if let (Some(item), Some(part), Some(text)) = (
            event["output_index"].as_u64(),
            event["content_index"].as_u64(),
            event["transcript"].as_str(),
        ) {
            self.parts.insert((item, part), text.into());
        }
    }

    /// Prefer the final response snapshot, filling gaps from transcript.done. Both can carry
    /// the same part. A missing part isn't evidence that the voice dropped words.
    pub fn report(mut self, call_id: &str, response: &Value) -> TelemetryEvent {
        for (i, item) in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if item["role"] != "assistant" {
                continue;
            }
            for (j, part) in item["content"].as_array().into_iter().flatten().enumerate() {
                if !matches!(part["type"].as_str(), Some("audio" | "output_audio")) {
                    continue;
                }
                let text = self.parts.entry((i as u64, j as u64)).or_default();
                if let Some(final_text) =
                    part["transcript"].as_str().filter(|s| !s.trim().is_empty())
                {
                    final_text.clone_into(text);
                }
            }
        }
        let available = !self.parts.is_empty() && self.parts.values().all(|s| !s.trim().is_empty());
        let reported_text = self.parts.into_values().collect::<Vec<_>>().join(" ");
        let expected = folded_words(&self.expected);
        let reported = folded_words(&reported_text);
        let (result, level) = if !available {
            ("unavailable", Level::Warn)
        } else if expected == reported {
            ("match", Level::Info)
        } else if differ_only_in_number_style(&self.expected, &reported_text) {
            // Kept apart from both, so mismatches count only words added, dropped or changed.
            ("number_style", Level::Info)
        } else {
            ("mismatch", Level::Warn)
        };
        TelemetryEvent::new("sense_voice", "reply_transcript", level, now_ms())
            .attr("call_id", call_id)
            .attr("response_id", self.id)
            .attr("result", result)
            .attr("expected_words", expected.len())
            .attr("reported_words", available.then_some(reported.len()))
    }
}

/// The words of `text` in order, ignoring capitals, punctuation and how each accent is stored.
pub(crate) fn folded_words(text: &str) -> Vec<String> {
    // A combining accent can change a word, even when it follows the last letter.
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '\'' | '’' | '\u{0300}'..='\u{036f}'))
        .map(|s| s.trim_matches(['\'', '’']))
        .filter(|s| !s.is_empty())
        .map(|s| s.replace('’', "'").to_lowercase())
        .collect()
}

/// Carries one chunk of the caller's mu-law audio to the model.
pub fn append_audio_frame(mulaw_b64: &str) -> Value {
    json!({"type": "input_audio_buffer.append", "audio": mulaw_b64})
}

#[derive(Debug, Clone, PartialEq)]
pub enum RealtimeEventOutcome {
    TranscriptForwarded(String),
    BargeInSent(Value),
    Noop,
}

/// What the agent hears when the caller said something nobody could write down. What to say to them
/// is the agent's to choose.
const NOT_WRITTEN: &str =
    "[they said something, and it couldn't be written down; you haven't answered them]";

/// Processes one OpenAI Realtime WebSocket event for an active call: what the caller said, or that
/// it couldn't be written down, goes to the agent, and their talking stops a reply.
pub fn handle_realtime_event(
    call_id: &str,
    event: &Value,
    handler: &VoiceHandler,
    client: Option<&Arc<SenseClient>>,
    now_ms: u64,
) -> RealtimeEventOutcome {
    if handler.talk_hears(call_id, event) {
        return RealtimeEventOutcome::Noop;
    }
    let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
    let item_id = event
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or("item");
    match ty {
        "input_audio_buffer.speech_started" => {
            let audio_start_ms = event.get("audio_start_ms").and_then(Value::as_u64);
            if let Some(cancel) = handler.on_caller_speech(call_id, item_id, audio_start_ms) {
                if let Some(c) = client {
                    let _ = c.send_barge_in(&cancel.host_event);
                }
                return RealtimeEventOutcome::BargeInSent(cancel.realtime_cancel_frame);
            }
            RealtimeEventOutcome::Noop
        }
        "input_audio_buffer.speech_stopped" => {
            handler.on_caller_stopped(call_id);
            RealtimeEventOutcome::Noop
        }
        "conversation.item.input_audio_transcription.completed"
        | "conversation.item.input_audio_transcription.failed" => {
            let transcript = if ty.ends_with("failed") {
                let news = handler.on_transcription_failed(call_id, item_id);
                if news { NOT_WRITTEN } else { "" }.to_string()
            } else {
                let words = event["transcript"].as_str().unwrap_or("");
                words.trim().to_string()
            };
            if transcript.is_empty() {
                handler.on_caller_transcript(call_id, item_id);
                return RealtimeEventOutcome::Noop;
            }
            if let Some(c) = client
                && let Some((transport, caller)) = handler.call_identity(call_id)
            {
                handler.deliver(
                    c,
                    &InboundParams {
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
                    },
                );
            }
            // Freed only once the words are queued: a line may end as soon as nobody is talking.
            handler.on_caller_transcript(call_id, item_id);
            RealtimeEventOutcome::TranscriptForwarded(transcript)
        }
        _ => RealtimeEventOutcome::Noop,
    }
}
