//! Builds a `Box<dyn ModelExecutor>` from one lane's provider settings.

use crate::anthropic::{AnthropicConfig, AnthropicProvider, RetryTrace};
use crate::catalog::ModelCatalog;
use crate::chat::{AzureConfig, OpenAiCompatConfig, OpenAiCompatibleProvider};
use crate::copilot::{CopilotConfig, CopilotProvider};
use crate::responses::{OpenAiResponsesProvider, ResponsesConfig};
use crate::transport::HttpTransport;
use ouro_core::exec::{Clock, ModelError, ModelExecutor};
use ouro_core::telemetry::TelemetrySink;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum ProviderSettings {
    Anthropic(AnthropicConfig),
    /// OpenAI chat, MiniMax and any compatible endpoint (`OpenAiCompatConfig::{openai,minimax,generic}`).
    OpenAiCompatible(OpenAiCompatConfig),
    Azure(AzureConfig),
    OpenAiResponses(ResponsesConfig),
    Copilot(CopilotConfig),
}

#[derive(Clone)]
pub struct BuildContext {
    pub transport: Arc<dyn HttpTransport>,
    pub clock: Arc<dyn Clock>,
    pub sink: Arc<dyn TelemetrySink>,
}

pub fn build_executor(settings: ProviderSettings, ctx: &BuildContext) -> Box<dyn ModelExecutor> {
    let trace = || Arc::new(RetryTrace::new(ctx.sink.clone(), ctx.clock.clone()));
    let transport = ctx.transport.clone();
    match settings {
        ProviderSettings::Anthropic(c) => {
            Box::new(AnthropicProvider::new(c, transport).with_trace(trace()))
        }
        ProviderSettings::OpenAiCompatible(c) => {
            Box::new(OpenAiCompatibleProvider::new(c, transport))
        }
        ProviderSettings::Azure(c) => Box::new(OpenAiCompatibleProvider::azure(&c, transport)),
        ProviderSettings::OpenAiResponses(c) => {
            Box::new(OpenAiResponsesProvider::new(c, transport))
        }
        ProviderSettings::Copilot(c) => {
            Box::new(CopilotProvider::new(c, transport, ctx.clock.clone()).with_trace(trace()))
        }
    }
}

/// The `/models` catalog `settings` points at. Copilot signs in first, which points its catalog
/// at the account's own API host.
pub fn model_catalog(
    settings: ProviderSettings,
    ctx: &BuildContext,
) -> Result<ModelCatalog, ModelError> {
    let (transport, clock) = (ctx.transport.clone(), ctx.clock.clone());
    Ok(match settings {
        ProviderSettings::Anthropic(c) => AnthropicProvider::new(c, transport).model_catalog(clock),
        ProviderSettings::OpenAiCompatible(c) => {
            OpenAiCompatibleProvider::new(c, transport).model_catalog(clock)
        }
        ProviderSettings::Azure(c) => {
            OpenAiCompatibleProvider::azure(&c, transport).model_catalog(clock)
        }
        ProviderSettings::OpenAiResponses(c) => {
            OpenAiResponsesProvider::new(c, transport).model_catalog(clock)
        }
        ProviderSettings::Copilot(c) => {
            let provider = CopilotProvider::new(c, transport, clock);
            provider.resolve_session(false)?;
            provider.into_catalog()
        }
    })
}
