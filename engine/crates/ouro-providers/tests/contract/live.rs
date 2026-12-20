//! The live provider-contract check: sends every shape in [`super::shapes`] to each provider the
//! secrets file has credentials for, through the real executor (wire builder, auth, transport),
//! and reports which shapes a provider refuses with HTTP 400 or 422.
//!
//! The secrets file is the JSON in the repo secret `OURO_REAL_SMOKE_SECRETS_JSON`, shared with
//! `real-smoke.yml`. Its `providerCheck` entry is used, and a `providerContract` list of the
//! same `{provider, model, config}` entries replaces it when present, so one secret can cover
//! every provider an agent's `outward` and `inner` lanes use.

use super::shapes::{self, Shape};
use ouro_core::exec::{CancelToken, ModelError, ModelRequest, SystemClock, collect_response};
use ouro_core::telemetry::NullSink;
use ouro_providers::{
    AnthropicConfig, BuildContext, CopilotConfig, HttpRequest, HttpResponse, HttpTransport,
    OpenAiCompatConfig, ProviderSettings, ResponsesConfig, TransportError, build_executor,
};
use serde_json::Value;
use std::sync::{Arc, Mutex, PoisonError};

/// The providers the v2 engine has an adapter for, as `agent.json` names them (see
/// `ouro-daemon` `providers::provider_settings`, which this mirrors).
pub const ENGINE_PROVIDERS: &[&str] = &[
    "anthropic",
    "github-copilot",
    "minimax",
    "openai",
    "openai-codex",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub provider: String,
    pub model: String,
    pub credential: String,
}

/// Reads the provider entries out of the secrets JSON. Returns the targets and one line for
/// each entry that cannot be used.
pub fn targets(secrets: &Value) -> (Vec<Target>, Vec<String>) {
    let entries: Vec<&Value> = match secrets.get("providerContract") {
        Some(Value::Array(list)) => list.iter().collect(),
        _ => secrets.get("providerCheck").into_iter().collect(),
    };
    let mut targets = Vec::new();
    let mut notes = Vec::new();
    for (i, entry) in entries.into_iter().enumerate() {
        let provider = entry.get("provider").and_then(Value::as_str).unwrap_or("");
        let model = entry.get("model").and_then(Value::as_str).unwrap_or("");
        if provider.is_empty() || model.is_empty() {
            notes.push(format!("entry {i}: needs `provider` and `model`"));
            continue;
        }
        let provider = match provider {
            "copilot" => "github-copilot",
            "openai-compat" => "openai",
            p => p,
        };
        if !ENGINE_PROVIDERS.contains(&provider) {
            notes.push(format!(
                "skip {provider}: the v2 engine has no adapter for it"
            ));
            continue;
        }
        match credential(provider, entry.get("config")) {
            Some(credential) => targets.push(Target {
                provider: provider.into(),
                model: model.into(),
                credential,
            }),
            None => notes.push(format!("skip {provider}: its entry has no credential")),
        }
    }
    for provider in ENGINE_PROVIDERS {
        let named = |n: &String| n.starts_with(&format!("skip {provider}:"));
        if !targets.iter().any(|t| t.provider == *provider) && !notes.iter().any(named) {
            notes.push(format!(
                "skip {provider}: no credentials for it in the secret (add a `providerContract` entry)"
            ));
        }
    }
    (targets, notes)
}

fn credential(provider: &str, config: Option<&Value>) -> Option<String> {
    let config = config?;
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| config.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if provider == "github-copilot" {
        let token = field(&["githubToken", "token"])?;
        return Some(match field(&["baseUrl", "base_url"]) {
            Some(base_url) => {
                serde_json::json!({ "token": token, "baseUrl": base_url }).to_string()
            }
            None => token,
        });
    }
    field(&["apiKey", "setupToken", "token", "oauthAccessToken"])
}

pub fn settings(target: &Target) -> Result<ProviderSettings, String> {
    let c = target.credential.as_str();
    Ok(match target.provider.as_str() {
        "anthropic" => ProviderSettings::Anthropic(AnthropicConfig::new(c)),
        "openai" => ProviderSettings::OpenAiCompatible(OpenAiCompatConfig::openai(c)),
        "openai-codex" => ProviderSettings::OpenAiResponses(ResponsesConfig::openai(c)),
        "minimax" => ProviderSettings::OpenAiCompatible(OpenAiCompatConfig::minimax(c, None)),
        "github-copilot" => ProviderSettings::Copilot(
            CopilotConfig::from_credential_str(c).map_err(|e| e.to_string())?,
        ),
        other => return Err(format!("no adapter for {other}")),
    })
}

/// Passes requests through and keeps the status of each response.
pub struct Recording {
    inner: Arc<dyn HttpTransport>,
    statuses: Mutex<Vec<u16>>,
}

impl Recording {
    pub fn new(inner: Arc<dyn HttpTransport>) -> Self {
        Self {
            inner,
            statuses: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<u16> {
        std::mem::take(&mut *self.statuses.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl HttpTransport for Recording {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let resp = self.inner.send(req)?;
        self.statuses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(resp.status);
        Ok(resp)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Accepted,
    /// HTTP 400 or 422. `repaired` says whether `ModelRequest::repaired()`, what a turn sends
    /// once after a refusal, was accepted.
    Refused {
        status: u16,
        detail: String,
        repaired: bool,
    },
    /// Anything else (auth, rate limit, outage): the shape was not checked.
    Unchecked(String),
}

fn refused_status(statuses: &[u16]) -> Option<u16> {
    statuses.iter().copied().find(|s| matches!(s, 400 | 422))
}

fn send(exec: &dyn ouro_core::exec::ModelExecutor, req: &ModelRequest) -> Result<(), ModelError> {
    collect_response(exec.complete(req, &CancelToken::new())?).map(|_| ())
}

/// Sends one shape and says what the provider did with it.
pub fn check(target: &Target, transport: Arc<dyn HttpTransport>, shape: &Shape) -> Outcome {
    let recording = Arc::new(Recording::new(transport));
    let ctx = BuildContext {
        transport: recording.clone(),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NullSink),
    };
    let exec = match settings(target) {
        Ok(s) => build_executor(s, &ctx),
        Err(e) => return Outcome::Unchecked(e),
    };
    let req = shapes::request(&target.model, shape);
    let result = send(exec.as_ref(), &req);
    match (refused_status(&recording.take()), result) {
        (Some(status), result) => {
            let detail = result.err().map_or_else(String::new, |e| e.to_string());
            let repaired = send(exec.as_ref(), &req.repaired()).is_ok()
                && refused_status(&recording.take()).is_none();
            Outcome::Refused {
                status,
                detail: redact(&detail, &target.credential),
                repaired,
            }
        }
        (None, Ok(())) => Outcome::Accepted,
        (None, Err(e)) => Outcome::Unchecked(redact(&e.to_string(), &target.credential)),
    }
}

fn redact(text: &str, secret: &str) -> String {
    let mut out = text.to_string();
    if !secret.is_empty() {
        out = out.replace(secret, "[redacted]");
    }
    out
}

/// One provider's results, shape by shape.
pub struct Report {
    pub target: Target,
    pub outcomes: Vec<(&'static str, Outcome)>,
}

impl Report {
    pub fn refused(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, o)| matches!(o, Outcome::Refused { .. }))
            .count()
    }

    /// Nothing was checked: the credential or the model is wrong, or the provider is down.
    pub fn all_unchecked(&self) -> bool {
        self.outcomes
            .iter()
            .all(|(_, o)| matches!(o, Outcome::Unchecked(_)))
    }
}

pub fn run(target: &Target, transport: Arc<dyn HttpTransport>) -> Report {
    let outcomes = shapes::shapes()
        .iter()
        .map(|s| (s.name, check(target, transport.clone(), s)))
        .collect();
    Report {
        target: target.clone(),
        outcomes,
    }
}

/// The report as Markdown lines, for the log and the job summary.
pub fn render(reports: &[Report], notes: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    for r in reports {
        let (provider, model) = (&r.target.provider, &r.target.model);
        lines.push(if r.all_unchecked() {
            format!("### {provider} / {model}: not checked, every request failed before the provider judged it")
        } else {
            format!(
                "### {provider} / {model}: {} of {} shapes refused",
                r.refused(),
                r.outcomes.len()
            )
        });
        for (name, outcome) in &r.outcomes {
            lines.push(match outcome {
                Outcome::Accepted => format!("- PASS `{name}`"),
                Outcome::Refused {
                    status,
                    detail,
                    repaired,
                } => format!(
                    "- REFUSED `{name}`: HTTP {status}: {detail} (the turn's one repaired retry {})",
                    if *repaired { "is accepted" } else { "is refused too" }
                ),
                Outcome::Unchecked(why) => format!("- UNCHECKED `{name}`: {why}"),
            });
        }
    }
    lines.extend(notes.iter().map(|n| format!("- {n}")));
    lines
}

/// Whether the run failed: a shape was refused, or a provider could not be checked at all.
pub fn failed(reports: &[Report]) -> bool {
    reports.iter().any(|r| r.refused() > 0 || r.all_unchecked())
}
