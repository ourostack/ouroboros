//! Typed call-control action parsing and validation (`voice_pass`, `voice_send_dtmf`,
//! `voice_end_call`, `response.cancel`) bridged from Sense Protocol `ActionRequest` frames.

use ouro_sense_sdk::{ActionName, ActionRequest, RpcError, code};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_DTMF_LEN: usize = 32;

/// Validated call-control commands that a voice sense plugin executes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceControlCommand {
    /// Hand the live call off to a human destination (consequential: requires host authorization).
    VoicePass {
        call_id: String,
        target: String,
        reason: Option<String>,
        warm_transfer: bool,
    },
    /// Send validated DTMF tones (`0-9`, `*`, `#`, `A-D`, `w`/`W`) on the active call leg.
    VoiceSendDtmf { call_id: String, digits: String },
    /// Immediately end the call leg with zero fallback delay.
    VoiceEndCall {
        call_id: String,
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
        ActionName::VoicePass => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            let target = require_str(&req.args, "target")?.to_string();
            let reason = req
                .args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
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
            let reason = req
                .args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            Ok(VoiceControlCommand::VoiceEndCall { call_id, reason })
        }
        ActionName::ResponseCancel => {
            let call_id = require_str(&req.args, "call_id")?.to_string();
            let response_id = req
                .args
                .get("response_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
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

/// Capabilities list every voice sense plugin declares for host-to-plugin call control.
pub fn voice_action_capabilities() -> Vec<String> {
    vec![
        ActionName::VoicePass.as_str().into(),
        ActionName::VoiceSendDtmf.as_str().into(),
        ActionName::VoiceEndCall.as_str().into(),
        ActionName::ResponseCancel.as_str().into(),
    ]
}
