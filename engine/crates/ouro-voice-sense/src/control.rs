//! Typed call-control action parsing and validation (`voice_place_call`, `voice_pass`,
//! `voice_send_dtmf`, `voice_end_call`, `response.cancel`) bridged from Sense Protocol
//! `ActionRequest` frames.

use ouro_sense_sdk::{ActionName, ActionRequest, RpcError, code};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_DTMF_LEN: usize = 32;

/// Which call to follow: by its id, or by the `key` it was asked for under, for somebody who asked
/// and never heard the id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Followed {
    Call(String),
    Key(String),
}

/// What the agent has the voice know or say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceAnswer {
    pub to: AnswerTo,
    /// Names this answer, so one sent again is given once.
    pub once: Option<String>,
    pub text: String,
}

/// What an answer is to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnswerTo {
    /// This question. Once that is answered, it is dropped.
    Question(String),
    /// The open question, whichever it is, from somebody who no longer knows. A note if none is.
    Open,
    /// No question: a note.
    Nothing,
}

/// Validated call-control commands that a voice sense plugin executes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceControlCommand {
    /// Dial `to` (E.164) and, once answered, hold the call on the same media path an incoming
    /// call takes. `purpose` is why the agent is calling, handed to the turn the answer starts;
    /// `opening` is said as soon as they've said hello, before any turn; `key` makes a retried
    /// request reuse the call it already placed; with `follow` the caller will send
    /// [`Self::VoiceFollow`], so the voice may hold the call by itself; `shared` when several people
    /// have the number.
    VoicePlaceCall {
        to: String,
        purpose: Option<String>,
        opening: Option<String>,
        key: Option<String>,
        follow: bool,
        shared: bool,
    },
    /// Give the voice the agent's `answer`, or wait for the next question or the end of the call.
    VoiceFollow {
        call: Followed,
        answer: Option<VoiceAnswer>,
    },
    /// Hand the live call off to a human destination (consequential: requires host authorization).
    VoicePass {
        call_id: String,
        target: String,
        reason: Option<String>,
        warm_transfer: bool,
    },
    /// Send validated DTMF tones (`0-9`, `*`, `#`, `A-D`, `w`/`W`) on the active call leg.
    VoiceSendDtmf { call_id: String, digits: String },
    /// Hang up once the caller has heard everything being said to them, `last_words` included.
    VoiceEndCall {
        call_id: String,
        last_words: Option<String>,
        reason: Option<String>,
    },
    /// Cancel the currently active spoken Realtime response (barge-in or operator interrupt).
    ResponseCancel {
        call_id: String,
        response_id: Option<String>,
    },
}

/// Validates a DTMF digit sequence (`0-9`, `*`, `#`, `A-D`, `w`, `W`), 1..=32 characters.
pub fn validate_dtmf_digits(digits: &str) -> Result<String, RpcError> {
    let trimmed = digits.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DTMF_LEN {
        return Err(RpcError::new(
            code::INVALID_PARAMS,
            format!("DTMF digits must be 1..={MAX_DTMF_LEN} characters"),
        ));
    }
    if !trimmed.bytes().all(|b| {
        b.is_ascii_digit() || matches!(b, b'*' | b'#' | b'A'..=b'D' | b'a'..=b'd' | b'w' | b'W')
    }) {
        return Err(RpcError::new(
            code::INVALID_PARAMS,
            "DTMF digits contain invalid characters",
        ));
    }
    Ok(trimmed.to_string())
}

/// Tone and pause lengths for in-band DTMF, in 8 kHz samples: 100 ms of tone, 60 ms between
/// digits, and 500 ms for a `w`/`W` wait.
const DTMF_TONE_SAMPLES: usize = 800;
const DTMF_GAP_SAMPLES: usize = 480;
const DTMF_WAIT_SAMPLES: usize = 4_000;
/// G.711 mu-law silence.
pub const MULAW_SILENCE: u8 = 0xff;

/// The (low, high) frequency pair, in Hz, of one DTMF key, or `None` for a wait or an unknown key.
pub fn dtmf_frequencies(key: char) -> Option<(f64, f64)> {
    let (row, col) = match key.to_ascii_uppercase() {
        '1' => (0, 0),
        '2' => (0, 1),
        '3' => (0, 2),
        'A' => (0, 3),
        '4' => (1, 0),
        '5' => (1, 1),
        '6' => (1, 2),
        'B' => (1, 3),
        '7' => (2, 0),
        '8' => (2, 1),
        '9' => (2, 2),
        'C' => (2, 3),
        '*' => (3, 0),
        '0' => (3, 1),
        '#' => (3, 2),
        'D' => (3, 3),
        _ => return None,
    };
    const ROWS: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
    const COLS: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];
    Some((ROWS[row], COLS[col]))
}

/// Renders validated DTMF `digits` as 8 kHz G.711 mu-law audio to play down the call, the way a
/// keypad does: each key is 100 ms of its two tones and a 60 ms pause, and `w`/`W` waits 500 ms.
pub fn dtmf_mulaw(digits: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for key in digits.chars() {
        match dtmf_frequencies(key) {
            Some((low, high)) => {
                out.extend((0..DTMF_TONE_SAMPLES).map(|i| {
                    let t = i as f64 / 8_000.0;
                    let wave = (std::f64::consts::TAU * low * t).sin()
                        + (std::f64::consts::TAU * high * t).sin();
                    crate::floor::pcm16_to_mulaw((wave * 8_000.0) as i16)
                }));
                out.extend(std::iter::repeat_n(MULAW_SILENCE, DTMF_GAP_SAMPLES));
            }
            None => out.extend(std::iter::repeat_n(MULAW_SILENCE, DTMF_WAIT_SAMPLES)),
        }
    }
    out
}

/// Validates a phone number in E.164 form: `+`, a non-zero digit, then 7 to 14 more digits.
pub fn validate_e164(number: &str) -> Result<String, RpcError> {
    let n = number.trim();
    let digits = n.strip_prefix('+').unwrap_or("");
    if (8..=15).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        Ok(n.to_string())
    } else {
        Err(RpcError::new(
            code::INVALID_PARAMS,
            format!("`to` must be a phone number in E.164 form, like +15551234567; got `{n}`"),
        ))
    }
}

fn optional_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::new(code::INVALID_PARAMS, format!("missing `{key}`")))
}

/// Decodes a Sense Protocol [`ActionRequest`] into a validated [`VoiceControlCommand`].
pub fn decode_control_request(req: &ActionRequest) -> Result<VoiceControlCommand, RpcError> {
    match req.action {
        ActionName::VoicePlaceCall => Ok(VoiceControlCommand::VoicePlaceCall {
            to: validate_e164(require_str(&req.args, "to")?)?,
            purpose: optional_str(&req.args, "purpose"),
            opening: optional_str(&req.args, "opening"),
            key: optional_str(&req.args, "key"),
            follow: req.args["follow"].as_bool().unwrap_or(false),
            shared: req.args["shared"].as_bool().unwrap_or(false),
        }),
        ActionName::VoiceFollow => Ok(VoiceControlCommand::VoiceFollow {
            call: match optional_str(&req.args, "key") {
                Some(key) => Followed::Key(key),
                None => Followed::Call(require_str(&req.args, "call_id")?.to_string()),
            },
            answer: match &req.args["answer"] {
                Value::Null => None,
                answer => Some(VoiceAnswer {
                    to: match optional_str(answer, "id") {
                        Some(id) => AnswerTo::Question(id),
                        None if answer["note"] == true => AnswerTo::Nothing,
                        None => AnswerTo::Open,
                    },
                    once: optional_str(answer, "once"),
                    text: require_str(answer, "text")?.to_string(),
                }),
            },
        }),
        ActionName::VoicePass => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            let target = require_str(&req.args, "target")?.to_string();
            let reason = optional_str(&req.args, "reason");
            let warm_transfer = req
                .args
                .get("warm_transfer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(VoiceControlCommand::VoicePass {
                call_id,
                target,
                reason,
                warm_transfer,
            })
        }
        ActionName::VoiceSendDtmf => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            let digits = validate_dtmf_digits(require_str(&req.args, "digits")?)?;
            Ok(VoiceControlCommand::VoiceSendDtmf { call_id, digits })
        }
        ActionName::VoiceEndCall => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            Ok(VoiceControlCommand::VoiceEndCall {
                call_id,
                last_words: optional_str(&req.args, "last_words"),
                reason: optional_str(&req.args, "reason"),
            })
        }
        ActionName::ResponseCancel => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            let response_id = optional_str(&req.args, "response_id");
            Ok(VoiceControlCommand::ResponseCancel {
                call_id,
                response_id,
            })
        }
        other => Err(RpcError::new(
            code::UNSUPPORTED,
            format!("action `{}` is not a voice control action", other.as_str()),
        )),
    }
}

/// Capabilities list every voice sense plugin declares for host-to-plugin call control. One whose
/// model may hold a call by itself adds [`ActionName::VoiceFollow`].
pub fn voice_action_capabilities() -> Vec<String> {
    vec![
        ActionName::VoicePlaceCall.as_str().into(),
        ActionName::VoicePass.as_str().into(),
        ActionName::VoiceSendDtmf.as_str().into(),
        ActionName::VoiceEndCall.as_str().into(),
        ActionName::ResponseCancel.as_str().into(),
    ]
}
