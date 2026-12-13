//! OpenAI Realtime SIP webhook verification, call admission, and Realtime event handling.

use crate::handler::{TranscriptionRecovery, VoiceHandler};
use crate::{TRANSPORT_SIP, VoiceConfig};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::{ContentBlock, InboundParams, SenseClient};
use ouro_voice_sense::auth::{
    CallTokenPurpose, PendingCallRegistry, ct_eq, hmac_sha256, verify_call_token,
};
use ouro_voice_sense::trust::PSTN_CALLER_ID_MAX_TRUST;
use serde_json::{Value, json};

const WEBHOOK_REPLAY_WINDOW_SECS: u64 = 300;

/// Computes Standard Webhooks / OpenAI HMAC-SHA256 signature (`v1,<base64>`).
pub fn compute_openai_webhook_sig(
    secret: &[u8],
    webhook_id: &str,
    timestamp_secs: &str,
    body: &[u8],
) -> String {
    let mut signed = Vec::with_capacity(webhook_id.len() + timestamp_secs.len() + body.len() + 2);
    signed.extend_from_slice(webhook_id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(timestamp_secs.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    let mac = hmac_sha256(secret, &signed);
    format!("v1,{}", STANDARD.encode(mac))
}

/// Verifies OpenAI SIP webhook HMAC signature and replay timestamp window in constant time.
pub fn verify_openai_webhook(
    secret: &str,
    webhook_id: Option<&str>,
    timestamp_secs: Option<&str>,
    signature_header: Option<&str>,
    body: &[u8],
    now_secs: u64,
) -> bool {
    if secret.trim().is_empty() {
        return false;
    }
    let (Some(wid), Some(ts_str), Some(sig_hdr)) = (webhook_id, timestamp_secs, signature_header)
    else {
        return false;
    };
    let Ok(ts) = ts_str.trim().parse::<u64>() else {
        return false;
    };
    if now_secs.abs_diff(ts) > WEBHOOK_REPLAY_WINDOW_SECS {
        return false;
    }
    let expected = compute_openai_webhook_sig(secret.as_bytes(), wid.trim(), ts_str.trim(), body);
    sig_hdr
        .split_whitespace()
        .any(|candidate| ct_eq(candidate.as_bytes(), expected.as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SipWebhookOutcome {
    Accepted {
        call_id: String,
        caller: String,
    },
    Rejected(&'static str),
    /// No live media actuator is attached, so the call cannot be taken.
    Unavailable(&'static str),
    Ignored,
}

/// Validates `realtime.call.incoming` and requires both `X-Ouro-Agent` and a single-use
/// `X-Ouro-Call-Token` SIP header (fails closed if headers are missing or replayed).
pub fn handle_sip_incoming(
    body: &Value,
    cfg: &VoiceConfig,
    pending: &PendingCallRegistry,
    handler: &VoiceHandler,
    now_ms: u64,
) -> SipWebhookOutcome {
    let event_type = body.get("type").and_then(Value::as_str).unwrap_or("");
    if event_type != "realtime.call.incoming" {
        return SipWebhookOutcome::Ignored;
    }
    if !handler.is_media_live() {
        return SipWebhookOutcome::Unavailable("no_live_media_actuator");
    }
    let data = body.get("data").and_then(Value::as_object);
    let sip_call_id = data
        .and_then(|d| d.get("call_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if sip_call_id.is_empty() {
        return SipWebhookOutcome::Rejected("missing_call_id");
    }
    let headers = data
        .and_then(|d| d.get("sip_headers"))
        .and_then(Value::as_array);
    let header = |name: &str| -> Option<&str> {
        headers?.iter().find_map(|h| {
            let n = h.get("name").and_then(Value::as_str)?;
            if n.eq_ignore_ascii_case(name) {
                h.get("value").and_then(Value::as_str)
            } else {
                None
            }
        })
    };
    let Some(agent) = header("X-Ouro-Agent") else {
        return SipWebhookOutcome::Rejected("missing_x_ouro_agent");
    };
    if agent != cfg.agent_id {
        return SipWebhookOutcome::Rejected("agent_mismatch");
    }
    let Some(token) = header("X-Ouro-Call-Token") else {
        return SipWebhookOutcome::Rejected("missing_x_ouro_call_token");
    };
    // The pending CallSid may be carried in X-Twilio-CallSid or fall back to sip_call_id.
    let token_call_id = header("X-Twilio-CallSid").unwrap_or(sip_call_id);
    let Ok(claims) = verify_call_token(
        cfg.twilio_auth_token.as_bytes(),
        token,
        CallTokenPurpose::Sip,
        &cfg.agent_id,
        token_call_id,
        now_ms,
    ) else {
        return SipWebhookOutcome::Rejected("invalid_sip_call_token");
    };
    let Ok(rec) = pending.consume(token_call_id, &claims.nonce, now_ms) else {
        return SipWebhookOutcome::Rejected("replayed_or_unknown_sip_call");
    };
    handler.register_call(
        sip_call_id,
        TRANSPORT_SIP,
        &rec.caller_external_id,
        None,
        now_ms,
    );
    SipWebhookOutcome::Accepted {
        call_id: sip_call_id.into(),
        caller: rec.caller_external_id,
    }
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
        "response.created" => {
            if let Some(rid) = event
                .get("response")
                .and_then(|r| r.get("id"))
                .and_then(Value::as_str)
            {
                handler.on_assistant_speech_started(call_id, rid);
            }
            RealtimeEventOutcome::Noop
        }
        "response.done" | "response.cancelled" => {
            if let Some(rid) = event
                .get("response")
                .and_then(|r| r.get("id"))
                .and_then(Value::as_str)
            {
                handler.on_assistant_speech_done(call_id, rid);
            }
            RealtimeEventOutcome::Noop
        }
        _ => RealtimeEventOutcome::Noop,
    }
}
