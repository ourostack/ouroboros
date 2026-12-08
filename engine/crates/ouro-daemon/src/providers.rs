//! Lane provider resolution: maps `agent.json` lane selection + opt-in `providerFallback` into
//! a concrete [`ModelExecutor`] (with automatic Copilot GitHub OAuth token exchange and
//! single-lane mid-stream failover). Cross-lane fallback is strictly forbidden.

use crate::credentials::{CredentialLookup, CredentialManager};
use crate::synthetic::{SYNTHETIC_PROVIDER, SyntheticModel};
use crate::{DaemonError, Result};
use ouro_core::telemetry::TelemetrySink;
use ouro_core::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use ouro_mind::{AgentConfig, LaneName};
use ouro_providers::{
    AnthropicConfig, BuildContext, CopilotConfig, FailoverChain, FailoverEntry, FailoverTransition,
    HttpTransport, OpenAiCompatConfig, ProviderSettings, ResponsesConfig, build_executor,
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackTarget {
    pub provider: String,
    pub model: String,
}

/// Maps a lane's provider name and a credential to adapter settings.
/// GitHub Copilot accepts either a plain token string (auto token exchange with direct bearer
/// fallback on 401/403) or a JSON credential payload `{"token"|"githubToken", "base_url"|"baseUrl",
/// "integration_id"?}` for direct GHE/enterprise/CLI bearer auth.
pub fn provider_settings(provider: &str, credential: &str) -> Result<ProviderSettings> {
    match provider {
        "anthropic" => Ok(ProviderSettings::Anthropic(AnthropicConfig::new(
            credential,
        ))),
        "openai" | "openai-compat" => Ok(ProviderSettings::OpenAiCompatible(
            OpenAiCompatConfig::openai(credential),
        )),
        "openai-codex" => Ok(ProviderSettings::OpenAiResponses(ResponsesConfig::openai(
            credential,
        ))),
        "minimax" => Ok(ProviderSettings::OpenAiCompatible(
            OpenAiCompatConfig::minimax(credential, None),
        )),
        "github-copilot" | "copilot" => {
            let cfg = CopilotConfig::from_credential_str(credential).map_err(|e| {
                DaemonError::InvalidCredential {
                    provider: provider.into(),
                    detail: e.to_string(),
                }
            })?;
            Ok(ProviderSettings::Copilot(cfg))
        }
        other => Err(DaemonError::UnsupportedProvider(other.into())),
    }
}

/// Parses opt-in `providerFallback` entries for ONE lane from `agent.json`.
/// Never falls back between `outward` and `inner`.
pub fn parse_lane_fallbacks(agent: &AgentConfig, lane: LaneName) -> Vec<FallbackTarget> {
    let Some(cfg) = &agent.provider_fallback else {
        return Vec::new();
    };
    if cfg.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let key = lane.as_str();
    let list = cfg
        .get(key)
        .or_else(|| cfg.pointer(&format!("/chains/{key}")))
        .and_then(Value::as_array);
    let Some(items) = list else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let provider = item.get("provider").and_then(Value::as_str)?.trim();
            let model = item.get("model").and_then(Value::as_str)?.trim();
            if provider.is_empty() || model.is_empty() {
                return None;
            }
            Some(FallbackTarget {
                provider: provider.to_string(),
                model: model.to_string(),
            })
        })
        .collect()
}

/// An executor for one lane, optionally wrapped in a single-lane [`FailoverChain`].
pub struct LaneExecutor {
    inner: Arc<dyn ModelExecutor>,
    failover: Option<Arc<FailoverChain>>,
}

impl LaneExecutor {
    pub fn single(executor: Arc<dyn ModelExecutor>) -> Self {
        Self {
            inner: executor,
            failover: None,
        }
    }

    pub fn with_failover(chain: Arc<FailoverChain>) -> Self {
        Self {
            inner: chain.clone(),
            failover: Some(chain),
        }
    }

    pub fn take_transitions(&self) -> Vec<FailoverTransition> {
        self.failover
            .as_ref()
            .map(|c| c.take_transitions())
            .unwrap_or_default()
    }

    pub fn as_arc(&self) -> Arc<dyn ModelExecutor> {
        Arc::clone(&self.inner)
    }
}

impl ModelExecutor for LaneExecutor {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> std::result::Result<ModelStream, ModelError> {
        self.inner.complete(request, cancel)
    }
}

fn build_one(
    provider: &str,
    creds: &CredentialManager,
    lookup: &CredentialLookup,
    ctx: &BuildContext,
) -> Result<Arc<dyn ModelExecutor>> {
    if provider == SYNTHETIC_PROVIDER {
        return Ok(Arc::new(SyntheticModel));
    }
    let resolved =
        creds
            .resolve(provider, lookup)
            .map_err(|_| DaemonError::CredentialRequired {
                provider: provider.into(),
            })?;
    let settings = provider_settings(provider, resolved.secret.as_str())?;
    if let ProviderSettings::Copilot(ref cfg) = settings {
        creds.register_redaction(cfg.credential_token());
    }
    Ok(Arc::from(build_executor(settings, ctx)))
}

/// Builds the [`LaneExecutor`] for one lane from `agent.json` + resolved credentials,
/// wrapping in a single-lane [`FailoverChain`] only when opt-in `providerFallback` is configured.
pub fn build_lane_executor(
    agent: &AgentConfig,
    lane: LaneName,
    creds: &CredentialManager,
    lookup: &CredentialLookup,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn TelemetrySink>,
) -> Result<LaneExecutor> {
    let selected = agent.lane(lane);
    let (Some(primary_provider), Some(primary_model)) = (&selected.provider, &selected.model)
    else {
        return Err(DaemonError::LaneIncomplete(lane.as_str().into()));
    };
    let ctx = BuildContext {
        transport,
        clock: clock.clone(),
        sink: sink.clone(),
    };
    let primary_exec = build_one(primary_provider, creds, lookup, &ctx)?;
    let fallbacks = parse_lane_fallbacks(agent, lane);
    if fallbacks.is_empty() {
        return Ok(LaneExecutor::single(primary_exec));
    }

    // Fallback entries never use an inline primary credential meant only for the primary provider.
    let fallback_lookup = CredentialLookup {
        inline: None,
        allow_env_fallback: lookup.allow_env_fallback,
        env_override: lookup.env_override.clone(),
    };
    let mut entries = vec![FailoverEntry::new(
        lane.as_str(),
        primary_provider,
        primary_model,
        primary_exec,
    )];
    for target in fallbacks {
        if let Ok(exec) = build_one(&target.provider, creds, &fallback_lookup, &ctx) {
            entries.push(FailoverEntry::new(
                lane.as_str(),
                &target.provider,
                &target.model,
                exec,
            ));
        }
    }
    if entries.len() == 1 {
        return Ok(LaneExecutor::single(entries.remove(0).executor));
    }
    let chain = FailoverChain::new(lane.as_str(), entries, sink, clock)
        .map_err(|e| DaemonError::Turn(ouro_core::turn::TurnError::Model(e)))?;
    Ok(LaneExecutor::with_failover(Arc::new(chain)))
}
