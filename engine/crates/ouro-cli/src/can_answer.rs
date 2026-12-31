//! `can_answer` in `ouro-v2 status`, for what the daemon itself can't say.

use serde_json::{Value, json};
use std::path::Path;

/// Settles `can_answer` where no daemon gave it: a daemon that is starting or silent hasn't said,
/// ouro-v2 can't tell for an agent on v1, and without a daemon nothing answers.
pub(crate) fn settle(status: &mut Value) {
    let (can, cannot) = match status["status"].as_str() {
        Some("starting" | "not_answering" | "on_v1") => (Value::Null, Value::Null),
        Some("stopping") => (json!(false), json!({"reason": "stopping"})),
        _ if status["daemon_running"] == false => (json!(false), json!({"reason": "not_running"})),
        _ => return,
    };
    status["can_answer"] = can;
    status["cannot_answer"] = cannot;
}

/// Why the running agent can't answer a new message, when its sign-in is the reason, and the fix.
pub(crate) fn signed_out_line(root: &Path, status: &Value) -> Option<String> {
    let cannot = &status["cannot_answer"];
    let agent = ouro_core::ouro_cli::agent_word(root);
    let provider = cannot["provider"].as_str()?;
    let (wrong, fix) = match cannot["reason"].as_str()? {
        "sign_in" => (
            "sign-in doesn't work",
            ouro_daemon::providers::sign_in(&agent, provider),
        ),
        _ => (
            "sign-in can't be read yet",
            format!("`ouro vault unlock --agent {agent}` if this lasts"),
        ),
    };
    let why = cannot["why"].as_str().unwrap_or_default();
    Some(format!("  its {provider} {wrong}: {why}. Fix: {fix}"))
}
