//! Migration diagnostics for `agent.json` (RFC 0001 §3, "Adapter and vertical transition").

use crate::diagnostics::{Diagnostic, RepairActor, Severity, codes};
use ouro_core::redact::SecretRedactor;
use serde_json::{Map, Value};
use std::path::Path;

pub(crate) const EXTRACTED_VERTICALS: [&str; 4] = ["sanctuary", "rsvp", "trips", "commerce"];

/// A setting counts as on unless it is explicitly off; objects follow their `enabled` flag.
fn is_on(v: &Value, object_default: bool) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Object(m) => m
            .get("enabled")
            .map_or(object_default, |e| is_on(e, object_default)),
        Value::String(s) => !matches!(s.trim().to_lowercase().as_str(), "" | "false" | "off" | "0"),
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::Array(a) => !a.is_empty(),
    }
}

fn section<'a>(root: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    root.get(key).and_then(Value::as_object)
}

fn smtp_enabled(root: &Map<String, Value>) -> bool {
    const LISTENER_KEYS: [&str; 6] = [
        "embeddedListener",
        "embedded_listener",
        "listener",
        "smtpListener",
        "smtp_listener",
        "embeddedSmtp",
    ];
    let in_mail = section(root, "senses")
        .and_then(|s| s.get("mail"))
        .and_then(Value::as_object)
        .is_some_and(|mail| {
            mail.get("smtp").is_some_and(|v| is_on(v, true))
                || LISTENER_KEYS
                    .iter()
                    .any(|k| mail.get(*k).is_some_and(|v| is_on(v, true)))
        });
    let top_level = root.get("smtp").is_some_and(|v| is_on(v, true));
    let integration = section(root, "integrations")
        .and_then(|i| i.get("smtp"))
        .is_some_and(|v| is_on(v, true));
    in_mail || top_level || integration
}

fn vertical_enabled(root: &Map<String, Value>, vertical: &str) -> bool {
    let nested = ["senses", "integrations"].iter().any(|sec| {
        section(root, sec).is_some_and(|m| m.get(vertical).is_some_and(|v| is_on(v, false)))
    });
    let top = root.get(vertical).is_some_and(|v| is_on(v, false));
    let flag = root
        .get(&format!("{vertical}Enabled"))
        .is_some_and(|v| is_on(v, false));
    nested || top || flag
}

fn collect_secret_paths(
    redactor: &SecretRedactor,
    value: &Value,
    pointer: &str,
    out: &mut Vec<String>,
) {
    match value {
        Value::String(s) => {
            if redactor.redact(s) != *s {
                out.push(pointer.to_string());
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                collect_secret_paths(redactor, v, &format!("{pointer}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_secret_paths(redactor, v, &format!("{pointer}/{k}"), out);
            }
        }
        _ => {}
    }
}

pub(crate) fn agent_json_diagnostics(
    root: &Map<String, Value>,
    agent: &str,
    bundle_root: &Path,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let agent = ouro_core::ouro_cli::shell_word(agent);

    let redactor = SecretRedactor::new();
    let mut secret_paths = Vec::new();
    collect_secret_paths(
        &redactor,
        &Value::Object(root.clone()),
        "",
        &mut secret_paths,
    );
    for path in secret_paths {
        out.push(Diagnostic::new(
            Severity::Error,
            codes::SECRET_IN_AGENT_JSON,
            format!("agent.json holds what looks like a raw secret at `{path}`; the value is not shown here"),
            RepairActor::AgentRunnable,
            format!(
                "Move the value into the agent's vault (`ouro auth --agent {agent} --provider <provider>` or `ouro connect --agent {agent}`), remove it from agent.json, and rotate the credential because it sat in a git-synced file."
            ),
        ));
    }

    if smtp_enabled(root) {
        out.push(Diagnostic::new(
            Severity::Error,
            codes::SMTP_REJECTED,
            "agent.json enables the legacy embedded cleartext SMTP listener, which v2 does not implement. The setting is rejected, not ignored.",
            RepairActor::AgentRunnable,
            format!(
                "Use the hosted `ouro-work-substrate` mailbox through `sense-mail`: run `ouro connect mail --agent {agent}`, then remove the `smtp` settings from agent.json. DNS, production MX and autonomous sending stay human-confirmed steps."
            ),
        ));
    }

    for vertical in EXTRACTED_VERTICALS {
        if !vertical_enabled(root, vertical) {
            continue;
        }
        let kept: Vec<String> = [
            vertical.to_string(),
            format!("state{}{vertical}", std::path::MAIN_SEPARATOR),
            format!("desk{}{vertical}", std::path::MAIN_SEPARATOR),
        ]
        .into_iter()
        .filter(|rel| bundle_root.join(rel).is_dir())
        .collect();
        let data = if kept.is_empty() {
            "No data directories for it were found in the bundle.".to_string()
        } else {
            format!(
                "Its data directories in the bundle ({}) are left untouched.",
                kept.join(", ")
            )
        };
        out.push(Diagnostic::new(
            Severity::Error,
            codes::VERTICAL_PLUGIN_REQUIRED,
            format!(
                "agent.json enables `{vertical}`, which is no longer built into the engine: it now ships as the external Agent Plugin 1.0 `{vertical}`, pinned to a commit SHA and SHA-256. Without the plugin installed the vertical is refused. {data} Migration never deletes its data."
            ),
            RepairActor::AgentRunnable,
            format!(
                "Install the plugin with `ouro plugin install {vertical} --agent {agent} --commit <pinned-commit-sha> --sha256 <pinned-sha256>` using the pins from the plugin's release manifest, then re-run `ouro migrate check --agent {agent}`."
            ),
        ));
    }
    out
}
