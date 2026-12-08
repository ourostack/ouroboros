//! GitHub Copilot: one provider, three wire families. The family for each model comes from the
//! live `/models` metadata (`supported_endpoints`), never from the model's name. Supports both
//! direct Copilot API bearer tokens and automatic GitHub OAuth -> Copilot API token exchange
//! with an in-memory TTL cache (never written to disk).

use crate::anthropic::{self, RetryTrace};
use crate::catalog::{DiscoveryConfig, EndpointFamily, FieldSource, ModelCatalog, ModelInfo};
use crate::chat::{self, ChatOptions, MaxTokensField};
use crate::media::has_media;
use crate::responses;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{effort_for, join_url, send_checked};
use ouro_core::exec::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use serde_json::Value;
use std::fmt;
use std::sync::{Arc, Mutex};

pub const DEFAULT_COPILOT_BASE_URL: &str = "https://api.githubcopilot.com";
pub const DEFAULT_COPILOT_TOKEN_EXCHANGE_URL: &str =
    "https://api.github.com/copilot_internal/v2/token";
const DEFAULT_REFRESH_MARGIN_MS: u64 = 60_000;
const EXCHANGE_BODY_LIMIT: u64 = 64 * 1024;

#[derive(Clone)]
pub enum CopilotAuth {
    /// Already-exchanged Copilot API bearer token.
    Static(String),
    /// GitHub OAuth / PAT token exchanged in-memory against `/copilot_internal/v2/token`.
    GitHubToken {
        github_token: String,
        exchange_url: String,
        refresh_margin_ms: u64,
    },
}

impl CopilotAuth {
    /// Detects GitHub OAuth/PAT tokens (`gho_`, `ghu_`, `ghp_`, `github_pat_`) for automatic
    /// exchange and treats everything else as a direct Copilot API bearer token.
    pub fn auto(credential: impl Into<String>) -> Self {
        let cred = credential.into();
        if cred.starts_with("gho_")
            || cred.starts_with("ghu_")
            || cred.starts_with("ghp_")
            || cred.starts_with("github_pat_")
        {
            Self::GitHubToken {
                github_token: cred,
                exchange_url: DEFAULT_COPILOT_TOKEN_EXCHANGE_URL.into(),
                refresh_margin_ms: DEFAULT_REFRESH_MARGIN_MS,
            }
        } else {
            Self::Static(cred)
        }
    }
}

#[derive(Clone)]
pub struct CopilotConfig {
    pub base_url: String,
    /// True when the caller explicitly overrode `base_url` (takes precedence over exchanged `endpoints.api`).
    custom_base_url: bool,
    /// Legacy direct bearer token field (kept in sync with `auth` for Static configs).
    pub token: String,
    pub auth: CopilotAuth,
    pub integration_id: String,
    pub editor_version: String,
    pub user_agent: String,
    pub extra_headers: Vec<(String, String)>,
}

impl CopilotConfig {
    pub fn new(token: impl Into<String>) -> Self {
        let token = token.into();
        Self {
            base_url: DEFAULT_COPILOT_BASE_URL.into(),
            custom_base_url: false,
            auth: CopilotAuth::Static(token.clone()),
            token,
            integration_id: "vscode-chat".into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    pub fn from_github_token(github_token: impl Into<String>) -> Self {
        let github_token = github_token.into();
        Self {
            base_url: DEFAULT_COPILOT_BASE_URL.into(),
            custom_base_url: false,
            token: String::new(),
            auth: CopilotAuth::GitHubToken {
                github_token,
                exchange_url: DEFAULT_COPILOT_TOKEN_EXCHANGE_URL.into(),
                refresh_margin_ms: DEFAULT_REFRESH_MARGIN_MS,
            },
            integration_id: "vscode-chat".into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    /// Auto-selects token exchange for GitHub OAuth/PAT credentials (`gho_`/`ghu_`/`ghp_`/`github_pat_`)
    /// or uses direct Copilot API bearer auth otherwise.
    pub fn auto(credential: impl Into<String>) -> Self {
        let auth = CopilotAuth::auto(credential);
        let token = match &auth {
            CopilotAuth::Static(t) => t.clone(),
            CopilotAuth::GitHubToken { .. } => String::new(),
        };
        Self {
            base_url: DEFAULT_COPILOT_BASE_URL.into(),
            custom_base_url: false,
            token,
            auth,
            integration_id: "vscode-chat".into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self.custom_base_url = true;
        self
    }

    pub fn with_exchange_url(mut self, exchange_url: impl Into<String>) -> Self {
        if let CopilotAuth::GitHubToken {
            exchange_url: ref mut u,
            ..
        } = self.auth
        {
            *u = exchange_url.into();
        }
        self
    }

    pub fn with_refresh_margin_ms(mut self, margin_ms: u64) -> Self {
        if let CopilotAuth::GitHubToken {
            refresh_margin_ms: ref mut m,
            ..
        } = self.auth
        {
            *m = margin_ms;
        }
        self
    }
}

impl fmt::Debug for CopilotConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match &self.auth {
            CopilotAuth::Static(_) => "static",
            CopilotAuth::GitHubToken { .. } => "github_token_exchange",
        };
        f.debug_struct("CopilotConfig")
            .field("base_url", &self.base_url)
            .field("auth_mode", &mode)
            .field("token", &"[redacted]")
            .finish()
    }
}

#[derive(Clone)]
struct ExchangedToken {
    bearer: String,
    expires_at_ms: u64,
    api_base_url: Option<String>,
}

pub struct CopilotProvider {
    config: CopilotConfig,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    catalog: ModelCatalog,
    trace: Arc<RetryTrace>,
    exchanged: Mutex<Option<ExchangedToken>>,
}

impl CopilotProvider {
    pub fn new(
        config: CopilotConfig,
        transport: Arc<dyn HttpTransport>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let initial_discovery = match &config.auth {
            CopilotAuth::Static(tok) => Some(DiscoveryConfig {
                url: join_url(&config.base_url, "/models", &[]),
                headers: base_headers(&config, tok),
            }),
            CopilotAuth::GitHubToken { .. } => None,
        };
        let catalog = ModelCatalog::new(
            "copilot",
            initial_discovery,
            EndpointFamily::ChatCompletions,
            transport.clone(),
            clock.clone(),
        );
        Self {
            config,
            transport,
            clock,
            catalog,
            trace: Arc::new(RetryTrace::default()),
            exchanged: Mutex::new(None),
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

    /// Resolves `(bearer_token, api_base_url)`, exchanging and caching the short-lived Copilot
    /// API token in memory when configured with a GitHub OAuth/PAT token.
    pub fn resolve_session(&self, force_refresh: bool) -> Result<(String, String), ModelError> {
        match &self.config.auth {
            CopilotAuth::Static(token) => Ok((token.clone(), self.config.base_url.clone())),
            CopilotAuth::GitHubToken {
                github_token,
                exchange_url,
                refresh_margin_ms,
            } => {
                let now = self.clock.now_ms();
                if !force_refresh {
                    let guard = self.exchanged.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(cached) = guard.as_ref()
                        && now.saturating_add(*refresh_margin_ms) < cached.expires_at_ms
                    {
                        let base = if self.config.custom_base_url {
                            self.config.base_url.clone()
                        } else {
                            cached
                                .api_base_url
                                .clone()
                                .unwrap_or_else(|| self.config.base_url.clone())
                        };
                        return Ok((cached.bearer.clone(), base));
                    }
                }
                let exchanged = self.exchange_github_token(github_token, exchange_url, now)?;
                let base = if self.config.custom_base_url {
                    self.config.base_url.clone()
                } else {
                    exchanged
                        .api_base_url
                        .clone()
                        .unwrap_or_else(|| self.config.base_url.clone())
                };
                let bearer = exchanged.bearer.clone();
                *self.exchanged.lock().unwrap_or_else(|e| e.into_inner()) = Some(exchanged);
                self.catalog.update_discovery(DiscoveryConfig {
                    url: join_url(&base, "/models", &[]),
                    headers: base_headers(&self.config, &bearer),
                });
                Ok((bearer, base))
            }
        }
    }

    fn exchange_github_token(
        &self,
        github_token: &str,
        exchange_url: &str,
        now_ms: u64,
    ) -> Result<ExchangedToken, ModelError> {
        let headers = vec![
            ("authorization".into(), format!("token {github_token}")),
            ("accept".into(), "application/json".into()),
            ("editor-version".into(), self.config.editor_version.clone()),
            (
                "editor-plugin-version".into(),
                self.config.editor_version.clone(),
            ),
            ("user-agent".into(), self.config.user_agent.clone()),
        ];
        let resp = send_checked(
            self.transport.as_ref(),
            HttpRequest::get(exchange_url, headers),
        )?;
        let body_text = resp.read_body_capped(EXCHANGE_BODY_LIMIT);
        let parsed: Value = serde_json::from_str(&body_text).map_err(|e| {
            ModelError::Invalid(format!("copilot token exchange returned invalid JSON: {e}"))
        })?;
        let bearer = parsed
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ModelError::Invalid("copilot token exchange response missing `token`".into())
            })?
            .to_string();
        let expires_at_ms = parsed
            .get("expires_at")
            .and_then(Value::as_u64)
            .map(|secs| secs.saturating_mul(1_000))
            .or_else(|| {
                parsed
                    .get("refresh_in")
                    .and_then(Value::as_u64)
                    .map(|secs| now_ms.saturating_add(secs.saturating_mul(1_000)))
            })
            .unwrap_or_else(|| now_ms.saturating_add(15 * 60 * 1_000));
        let api_base_url = parsed
            .pointer("/endpoints/api")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(str::to_string);
        Ok(ExchangedToken {
            bearer,
            expires_at_ms,
            api_base_url,
        })
    }

    /// The discovered metadata that decides routing for `model`.
    pub fn route(&self, model: &str) -> ModelInfo {
        if matches!(self.config.auth, CopilotAuth::GitHubToken { .. }) {
            let _ = self.resolve_session(false);
        }
        self.catalog.info(model)
    }

    fn dispatch(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
        bearer: &str,
        base: &str,
    ) -> Result<ModelStream, ModelError> {
        let info = self.catalog.info(&request.model);
        let mut headers = base_headers(&self.config, bearer);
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

fn base_headers(c: &CopilotConfig, bearer: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("authorization".into(), format!("Bearer {bearer}")),
        ("copilot-integration-id".into(), c.integration_id.clone()),
        ("editor-version".into(), c.editor_version.clone()),
        ("user-agent".into(), c.user_agent.clone()),
    ];
    h.extend(c.extra_headers.iter().cloned());
    h
}

fn is_auth_rejected(err: &ModelError) -> bool {
    matches!(err, ModelError::Invalid(msg) if msg.contains("HTTP 401"))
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
        let (bearer, base) = self.resolve_session(false)?;
        match self.dispatch(request, cancel, &bearer, &base) {
            Ok(stream) => Ok(stream),
            Err(err)
                if matches!(self.config.auth, CopilotAuth::GitHubToken { .. })
                    && is_auth_rejected(&err) =>
            {
                let (fresh_bearer, fresh_base) = self.resolve_session(true)?;
                self.dispatch(request, cancel, &fresh_bearer, &fresh_base)
            }
            Err(err) => Err(err),
        }
    }
}
