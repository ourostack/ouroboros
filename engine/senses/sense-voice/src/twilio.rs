//! Twilio webhook signature verification, TwiML admission, and Media Streams frame handling.

use crate::dial::Answered;
use crate::echo::TRIP_MARK;
use crate::handler::VoiceHandler;
use crate::opening::Called;
use crate::{TRANSPORT_PSTN, VoiceConfig};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ouro_sense_sdk::{ContentBlock, InboundParams, SenseClient};
use ouro_voice_sense::auth::{
    CallDirection, CallTokenClaims, CallTokenPurpose, PendingCallRecord, PendingCallRegistry,
    ct_eq, is_safe_voice_id, mint_call_token, verify_call_token,
};
use ouro_voice_sense::trust::PSTN_CALLER_ID_MAX_TRUST;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;

pub(crate) const ROUTE_PROBE_FIELD: &str = "OuroRouteProbe";
use std::sync::Arc;

const CALL_TOKEN_TTL_MS: u64 = 120_000;
/// What Twilio tells someone whose call the sense can't hold, before the line ends.
pub(crate) const CANT_TALK_LINE: &str = "Sorry, I can't talk right now. Please call again later.";

/// Starts the name of a mark whose reply ended before all of it was said.
pub(crate) const CUT_SHORT: &str = "cut:";

/// Computes Twilio's `X-Twilio-Signature`: Base64(HMAC-SHA1(auth_token, url + sorted(k+v))).
pub fn compute_twilio_signature(
    auth_token: &str,
    full_url: &str,
    params: &BTreeMap<String, String>,
) -> String {
    let mut data = String::from(full_url);
    for (k, v) in params {
        data.push_str(k);
        data.push_str(v);
    }
    let mac = hmac_sha1(auth_token.as_bytes(), data.as_bytes());
    STANDARD.encode(mac)
}

/// Constant-time Twilio webhook signature check; fails closed when `auth_token` is empty.
pub fn verify_twilio_signature(
    auth_token: &str,
    full_url: &str,
    params: &BTreeMap<String, String>,
    presented: Option<&str>,
) -> bool {
    if auth_token.trim().is_empty() {
        return false;
    }
    let Some(got) = presented.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let expected = compute_twilio_signature(auth_token, full_url, params);
    ct_eq(got.as_bytes(), expected.as_bytes())
}

fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let d = Sha1::digest(key);
        k[..20].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha1::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha1::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Parses `application/x-www-form-urlencoded` Twilio webhook bodies into a sorted map.
pub fn parse_form_urlencoded(body: &[u8]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(body) {
        map.insert(k.into_owned(), v.into_owned());
    }
    map
}

pub(crate) fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn stream_failure_twiml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Say>{}</Say><Hangup/></Response>",
        escape_xml(CANT_TALK_LINE)
    )
}

/// Whether a verified `/incoming` webhook is for a call the sense placed: Twilio fetches the
/// same `/incoming` when the person called picks up, marked `Direction=outbound-api`.
pub fn is_outbound(params: &BTreeMap<String, String>) -> bool {
    params
        .get("Direction")
        .is_some_and(|d| d.starts_with("outbound"))
}

/// Admits a verified `/incoming` Twilio webhook: records identity server-side, mints a
/// single-use `OuroToken`, and returns TwiML connecting the call to `/media-stream`. On a call
/// the sense placed, the other party is the number it dialed (`To`), not its own (`From`).
pub fn admit_incoming_call(
    cfg: &VoiceConfig,
    pending: &PendingCallRegistry,
    params: &BTreeMap<String, String>,
    nonce: &str,
    now: u64,
) -> String {
    if cfg.twilio_auth_token.trim().is_empty() {
        return stream_failure_twiml();
    }
    let Some(call_sid) = params
        .get("CallSid")
        .map(|s| s.trim())
        .filter(|s| is_safe_voice_id(s))
    else {
        return stream_failure_twiml();
    };
    let (direction, them, us) = if is_outbound(params) {
        (CallDirection::Outbound, "To", "From")
    } else {
        (CallDirection::Inbound, "From", "To")
    };
    let caller = params
        .get(them)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let line = params
        .get(us)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let expires_at_ms = now.saturating_add(CALL_TOKEN_TTL_MS);
    let claims = CallTokenClaims {
        purpose: CallTokenPurpose::Stream,
        agent_id: cfg.agent_id.clone(),
        call_id: call_sid.into(),
        direction,
        expires_at_ms,
        nonce: nonce.into(),
    };
    let Ok(token) = mint_call_token(cfg.twilio_auth_token.as_bytes(), &claims) else {
        return stream_failure_twiml();
    };
    if pending
        .record(PendingCallRecord {
            call_id: call_sid.into(),
            agent_id: cfg.agent_id.clone(),
            caller_external_id: caller,
            dialed_line: line,
            direction,
            nonce: nonce.into(),
            expires_at_ms,
        })
        .is_err()
    {
        return stream_failure_twiml();
    }

    let base = cfg.public_base_url.trim_end_matches('/');
    let ws_url = base
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let stream_url = format!("{ws_url}/media-stream");
    let ended_url = format!("{base}/stream-ended");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Response><Connect action=\"{}\" method=\"POST\"><Stream url=\"{}\"><Parameter name=\"OuroToken\" value=\"{}\"/></Stream></Connect></Response>",
        escape_xml(&ended_url),
        escape_xml(&stream_url),
        escape_xml(&token)
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum MediaFrameOutcome {
    Admitted {
        call_id: String,
        stream_sid: String,
    },
    Rejected(&'static str),
    Dtmf {
        call_id: String,
        digit: String,
    },
    /// Twilio finished playing reply `response_id` to the caller.
    Played {
        call_id: String,
        response_id: String,
    },
    Ended {
        call_id: String,
    },
    Noop,
}

/// Processes one Twilio Media Streams JSON frame for an actuator ready to take replies.
/// Enforces single-use `OuroToken` admission on `start` (refused outright without a live media
/// actuator) and tells the host the call connected; on `media`, forwards the
/// caller's audio; on `mark`, that a reply finished playing.
pub fn handle_media_stream_frame(
    frame: &Value,
    cfg: &VoiceConfig,
    pending: &PendingCallRegistry,
    handler: &VoiceHandler,
    client: Option<&Arc<SenseClient>>,
    active_call_id: &mut Option<String>,
    now: u64,
) -> MediaFrameOutcome {
    process_media_stream_frame(
        frame,
        cfg,
        pending,
        handler,
        |message| {
            if let Some(client) = client {
                handler.deliver(client, &message);
            }
        },
        active_call_id,
        now,
    )
}

/// A socket can admit a call before it can play a reply. Give its owner the host message
/// so it can finish attaching the call first.
pub(crate) fn process_media_stream_frame(
    frame: &Value,
    cfg: &VoiceConfig,
    pending: &PendingCallRegistry,
    handler: &VoiceHandler,
    inbound: impl FnOnce(InboundParams),
    active_call_id: &mut Option<String>,
    now: u64,
) -> MediaFrameOutcome {
    let event = frame.get("event").and_then(Value::as_str).unwrap_or("");
    match event {
        "start" => {
            if !handler.is_media_live() {
                return MediaFrameOutcome::Rejected("no_live_media_actuator");
            }
            let start = frame.get("start").and_then(Value::as_object);
            let call_sid = start
                .and_then(|s| s.get("callSid"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let stream_sid = start
                .and_then(|s| s.get("streamSid"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let token = start
                .and_then(|s| s.get("customParameters"))
                .and_then(|p| p.get("OuroToken"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Ok(claims) = verify_call_token(
                cfg.twilio_auth_token.as_bytes(),
                token,
                CallTokenPurpose::Stream,
                &cfg.agent_id,
                call_sid,
                now,
            ) else {
                return MediaFrameOutcome::Rejected("invalid_stream_token");
            };
            let Ok(rec) = pending.consume(call_sid, &claims.nonce, now) else {
                return MediaFrameOutcome::Rejected("replayed_or_unknown_call");
            };
            handler.register_call(
                &rec.call_id,
                TRANSPORT_PSTN,
                &rec.caller_external_id,
                Some(stream_sid),
            );
            *active_call_id = Some(rec.call_id.clone());
            let placed = (rec.direction == CallDirection::Outbound)
                .then(|| handler.dialer().answered(&rec.call_id))
                .flatten();
            if placed.is_some() {
                handler.mark_placed(&rec.call_id);
            }
            let opening = match &placed {
                Some(call) => call.opening.clone(),
                None => cfg.greeting.clone(),
            };
            let mut connected = connected_text(placed.as_ref());
            if let Some(opening) = opening {
                let called = placed.as_ref().map(|call| Called {
                    to: call.to.clone(),
                    purpose: call.purpose.clone(),
                });
                if handler.open_with(&rec.call_id, opening.clone(), called) {
                    connected = voice_talks_text(&opening);
                }
            }
            inbound(caller_inbound(
                &rec.call_id,
                &rec.caller_external_id,
                format!("voice:connected:{}", rec.call_id),
                connected,
                now,
                json!({
                    "call_id": rec.call_id,
                    "dialed_line": rec.dialed_line,
                    "direction": if placed.is_some() { "outbound" } else { "inbound" },
                    "purpose": placed.and_then(|call| call.purpose),
                    "pstn_trust_ceiling": PSTN_CALLER_ID_MAX_TRUST,
                }),
            ));
            MediaFrameOutcome::Admitted {
                call_id: rec.call_id,
                stream_sid: stream_sid.into(),
            }
        }
        "media" => {
            let Some(call_id) = active_call_id.as_deref() else {
                return MediaFrameOutcome::Rejected("media_before_start");
            };
            let payload_b64 = frame
                .get("media")
                .and_then(|m| m.get("payload"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Ok(mulaw) = STANDARD.decode(payload_b64) else {
                return MediaFrameOutcome::Noop;
            };
            handler.on_inbound_mulaw(call_id, &mulaw, 20, now);
            MediaFrameOutcome::Noop
        }
        "dtmf" => {
            let Some(call_id) = active_call_id.as_deref() else {
                return MediaFrameOutcome::Rejected("dtmf_before_start");
            };
            let digit = frame
                .get("dtmf")
                .and_then(|d| d.get("digit"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if digit.is_empty() {
                return MediaFrameOutcome::Noop;
            }
            if let Some(caller) = handler.caller_external_id(call_id) {
                inbound(caller_inbound(
                    call_id,
                    &caller,
                    format!("voice:dtmf:{call_id}:{now}:{digit}"),
                    format!("[DTMF {digit}]"),
                    now,
                    json!({
                        "call_id": call_id,
                        "pstn_trust_ceiling": PSTN_CALLER_ID_MAX_TRUST,
                        "dtmf_digit": digit,
                    }),
                ));
            }
            MediaFrameOutcome::Dtmf {
                call_id: call_id.into(),
                digit,
            }
        }
        "mark" => {
            let (Some(call_id), Some(name)) = (
                active_call_id.as_deref(),
                frame
                    .get("mark")
                    .and_then(|m| m.get("name"))
                    .and_then(Value::as_str),
            ) else {
                return MediaFrameOutcome::Noop;
            };
            if name.starts_with(TRIP_MARK) {
                handler.on_trip_mark(call_id, name);
                return MediaFrameOutcome::Noop;
            }
            let name = match name.strip_prefix(CUT_SHORT) {
                Some(cut) => {
                    handler.on_assistant_speech_cut_short(call_id, cut);
                    cut
                }
                None => {
                    handler.on_assistant_speech_done(call_id, name);
                    name
                }
            };
            MediaFrameOutcome::Played {
                call_id: call_id.into(),
                response_id: name.into(),
            }
        }
        "stop" => {
            let Some(call_id) = active_call_id.take() else {
                return MediaFrameOutcome::Noop;
            };
            handler.end_call(&call_id);
            MediaFrameOutcome::Ended { call_id }
        }
        _ => MediaFrameOutcome::Noop,
    }
}

/// What the agent hears when a call connects and nothing was said for it. On a call it placed, the
/// person who picked up is waiting for it to talk, so it is told to speak first and say who it is:
/// whoever answers does not know who is calling, and the voice only says what the agent writes.
fn connected_text(placed: Option<&Answered>) -> String {
    match placed {
        None => "[call connected]".into(),
        Some(Answered { to, purpose, .. }) => {
            let why = purpose
                .as_deref()
                .map(|p| format!(" You called to: {p}"))
                .unwrap_or_default();
            format!(
                "[call connected: you called {to} and they picked up. Speak first: say who you are and why you're calling.{why}]"
            )
        }
    }
}

/// What the agent hears when somebody rings and the voice model talks to them by itself.
fn voice_talks_text(opening: &str) -> String {
    format!(
        "[call connected. Your voice is holding this call by itself, and has said: \"{opening}\" What you write here goes to your voice, not to them, and it may tell them any of it. In a sentence or two, tell it who this is and what they may want, or rest. It asks you here for whatever it needs, and once the call is over you get everything that was said.]"
    )
}

/// What the caller said as the model's item `item_id`.
pub(crate) fn their_words(
    call_id: &str,
    caller: &str,
    item_id: &str,
    words: String,
    now: u64,
) -> InboundParams {
    caller_inbound(
        call_id,
        caller,
        format!("voice:tx:{call_id}:{item_id}"),
        words,
        now,
        json!({
            "call_id": call_id,
            "item_id": item_id,
            "pstn_trust_ceiling": PSTN_CALLER_ID_MAX_TRUST,
        }),
    )
}

/// What the voice has for the agent on a call it holds: `text`, and what was `said`. Those are the
/// caller's own words too, so they come apart from it.
pub(crate) fn voice_says(
    call_id: &str,
    caller: &str,
    key: String,
    text: String,
    said: &[String],
    now: u64,
) -> InboundParams {
    let meta = json!({"call_id": call_id, "pstn_trust_ceiling": PSTN_CALLER_ID_MAX_TRUST});
    let mut message = caller_inbound(call_id, caller, key, text, now, meta);
    let text = said.join("\n");
    message.content_blocks.push(ContentBlock::Text { text });
    message
}

/// A `sense.inbound` from the caller on a phone call.
fn caller_inbound(
    call_id: &str,
    caller: &str,
    idempotency_key: String,
    text: String,
    now: u64,
    transport_meta: Value,
) -> InboundParams {
    InboundParams {
        idempotency_key,
        transport: TRANSPORT_PSTN.into(),
        conversation_id: call_id.into(),
        thread_id: None,
        sender_external_id: caller.into(),
        sent_at: now,
        content_blocks: vec![ContentBlock::Text { text }],
        attachments: vec![],
        transport_meta,
    }
}
