//! GitHub Copilot: one provider, three wire families. The family for each model comes from the
//! live `/models` metadata (`supported_endpoints`), never from the model's name.

use crate::anthropic::{self, RetryTrace};
use crate::catalog::{DiscoveryConfig, EndpointFamily, FieldSource, ModelCatalog, ModelInfo};
use crate::chat::{self, ChatOptions, MaxTokensField};
use crate::media::has_media;
use crate::responses;
use crate::transport::HttpTransport;
use crate::wire::{effort_for, join_url};
use ouro_core::exec::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use std::fmt;
use std::sync::Arc;

#[derive(Clone)]
pub struct CopilotConfig {
    pub base_url: String,
    /// A Copilot API bearer token (token exchange is the caller's concern).
    pub token: String,
    pub integration_id: String,
    pub editor_version: String,
    pub user_agent: String,
    pub extra_headers: Vec<(String, String)>,
}

impl CopilotConfig {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            base_url: "https://api.githubcopilot.com".into(),
            token: token.into(),
            integration_id: "vscode-chat".into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

impl fmt::Debug for CopilotConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopilotConfig")
            .field("base_url", &self.base_url)
            .field("token", &"[redacted]")
            .finish()
    }
}

pub struct CopilotProvider {
    config: CopilotConfig,
    transport: Arc<dyn HttpTransport>,
    catalog: ModelCatalog,
    trace: Arc<RetryTrace>,
}

impl CopilotProvider {
    pub fn new(
        config: CopilotConfig,
        transport: Arc<dyn HttpTransport>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let catalog = ModelCatalog::new(
            "copilot",
            Some(DiscoveryConfig {
                url: join_url(&config.base_url, "/models", &[]),
                headers: base_headers(&config),
            }),
            EndpointFamily::ChatCompletions,
            transport.clone(),
            clock,
        );
        Self {
            config,
            transport,
            catalog,
            trace: Arc::new(RetryTrace::default()),
        }
    }

    pub fn with_trace(mut self, trace: Arc<RetryTrace>) -> Self {
        self.trace = trace;
        self
    }

    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// The discovered metadata that decides routing for `model`.
    pub fn route(&self, model: &str) -> ModelInfo {
        self.catalog.info(model)
    }
}

fn base_headers(c: &CopilotConfig) -> Vec<(String, String)> {
    let mut h = vec![
        ("authorization".into(), format!("Bearer {}", c.token)),
        ("copilot-integration-id".into(), c.integration_id.clone()),
        ("editor-version".into(), c.editor_version.clone()),
        ("user-agent".into(), c.user_agent.clone()),
    ];
    h.extend(c.extra_headers.iter().cloned());
    h
}

impl ModelExecutor for CopilotProvider {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let info = self.route(&request.model);
        let mut headers = base_headers(&self.config);
        if has_media(&request.messages) {
            // A discovered "no vision" is authoritative; an unknown (static) guess is not.
            if !info.vision.value && info.vision.source == FieldSource::Discovered {
                return Err(ModelError::Invalid(format!(
                    "model `{}` does not support image input",
                    request.model
                )));
            }
            headers.push(("copilot-vision-request".into(), "true".into()));
        }
        let t = self.transport.as_ref();
        let base = &self.config.base_url;
        let effort = request
            .thinking
            .as_ref()
            .filter(|_| info.reasoning_effort.value)
            .map(effort_for);
        match info.endpoint.value {
            EndpointFamily::ChatCompletions => chat::run(
                t,
                &join_url(base, "/chat/completions", &[]),
                &headers,
                request,
                ChatOptions {
                    max_tokens_field: MaxTokensField::MaxTokens,
                    reasoning_effort: effort,
                },
                cancel,
            ),
            EndpointFamily::Responses => responses::run(
                t,
                &join_url(base, "/responses", &[]),
                &headers,
                request,
                effort,
                cancel,
            ),
            EndpointFamily::Messages => {
                headers.push(("anthropic-version".into(), "2023-06-01".into()));
                anthropic::run(
                    t,
                    &join_url(base, "/v1/messages", &[]),
                    &headers,
                    request,
                    cancel,
                    &self.trace,
                )
            }
        }
    }
}
