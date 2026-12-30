//! GitHub Copilot: one provider, three wire families. Live `/models` metadata (`supported_endpoints`)
//! takes priority. If discovery fails, use only a cached or explicit catalog route. Supports both
//! direct Copilot API bearer tokens and automatic GitHub OAuth -> Copilot API token exchange
//! with an in-memory TTL cache (never written to disk).

use crate::anthropic::{self, AnthropicOptions};
use crate::catalog::{
    DiscoveryConfig, EndpointFamily, FieldSource, ModelCatalog, ModelInfo, negotiate_effort,
};
use crate::chat::{self, ChatOptions, MaxTokensField};
use crate::media::has_media;
use crate::responses;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{
    anthropic_effort, checked, effort_for, exchange_error, join_url, map_transport_error,
    openai_effort, send_checked,
};
use ouro_core::exec::{CancelToken, Clock, ModelError, ModelExecutor, ModelRequest, ModelStream};
use serde_json::Value;
use std::fmt;
use std::sync::{Arc, Mutex};

pub const DEFAULT_COPILOT_BASE_URL: &str = "https://api.githubcopilot.com";
pub const DEFAULT_COPILOT_TOKEN_EXCHANGE_URL: &str =
    "https://api.github.com/copilot_internal/v2/token";
pub const DEFAULT_COPILOT_INTEGRATION_ID: &str = "copilot-developer-cli";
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
            integration_id: DEFAULT_COPILOT_INTEGRATION_ID.into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    /// Direct Copilot API bearer token against an explicit base URL (e.g. GHE or Copilot CLI
    /// API host). Never calls `api.github.com/copilot_internal/v2/token`.
    pub fn direct(token: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self::new(token).with_base_url(base_url)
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
            integration_id: DEFAULT_COPILOT_INTEGRATION_ID.into(),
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
            integration_id: DEFAULT_COPILOT_INTEGRATION_ID.into(),
            editor_version: "ouroboros/2".into(),
            user_agent: "ouroboros-v2".into(),
            extra_headers: Vec::new(),
        }
    }

    /// Parses either a plain token string (identical to [`Self::auto`]) or a JSON credential
    /// object `{ "token" | "githubToken": "...", "base_url" | "baseUrl"?: "https://...", "integration_id"?: "..." }`.
    /// When `base_url` is provided, uses direct bearer auth and rejects non-HTTPS non-loopback
    /// URLs fail-closed.
    pub fn from_credential_str(raw: &str) -> Result<Self, ModelError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ModelError::Invalid(
                "copilot credential must not be empty".into(),
            ));
        }
        if !trimmed.starts_with('{') {
            return Ok(Self::auto(trimmed));
        }
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|e| ModelError::Invalid(format!("invalid copilot JSON credential: {e}")))?;
        let obj = parsed.as_object().ok_or_else(|| {
            ModelError::Invalid("copilot JSON credential must be a JSON object".into())
        })?;
        let token = json_opt_str(obj, &["token", "githubToken"], "token")?.ok_or_else(|| {
            ModelError::Invalid("copilot JSON credential requires `token` or `githubToken`".into())
        })?;
        let base_url = json_opt_str(obj, &["base_url", "baseUrl"], "base_url")?;
        let integration_id =
            json_opt_str(obj, &["integration_id", "integrationId"], "integration_id")?;

        let mut cfg = match base_url {
            Some(url) => {
                let validated = validate_copilot_base_url(url)?;
                Self::direct(token, validated)
            }
            None => Self::auto(token),
        };
        if let Some(id) = integration_id {
            cfg = cfg.with_integration_id(id);
        }
        Ok(cfg)
    }

    /// Returns the underlying secret token (static bearer or GitHub OAuth token).
    pub fn credential_token(&self) -> &str {
        match &self.auth {
            CopilotAuth::Static(t) => t.as_str(),
            CopilotAuth::GitHubToken { github_token, .. } => github_token.as_str(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self.custom_base_url = true;
        self
    }

    pub fn with_integration_id(mut self, integration_id: impl Into<String>) -> Self {
        self.integration_id = integration_id.into();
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
            .field("integration_id", &self.integration_id)
            .field("token", &"[redacted]")
            .finish()
    }
}

fn json_opt_str<'a>(
    map: &'a serde_json::Map<String, Value>,
    keys: &[&str],
    field_name: &str,
) -> Result<Option<&'a str>, ModelError> {
    for key in keys {
        if let Some(val) = map.get(*key) {
            if val.is_null() {
                continue;
            }
            let s = val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ModelError::Invalid(format!(
                        "copilot JSON credential `{field_name}` must be a non-empty string"
                    ))
                })?;
            return Ok(Some(s));
        }
    }
    Ok(None)
}

fn parse_authority_host(authority: &str) -> Option<String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (ip_str, after) = rest.split_once(']')?;
        ip_str.parse::<std::net::Ipv6Addr>().ok()?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            port.parse::<u16>().ok().filter(|p| *p > 0)?;
        }
        return Some(ip_str.to_string());
    }
    let host = match authority.split_once(':') {
        Some((h, p)) => {
            p.parse::<u16>().ok().filter(|n| *n > 0)?;
            h
        }
        None => authority,
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.ends_with('-')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
    {
        return None;
    }
    Some(host.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        return v6.is_loopback();
    }
    false
}

fn validate_copilot_base_url(raw: &str) -> Result<String, ModelError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || b == b'\\')
    {
        return Err(ModelError::Invalid(
            "copilot base_url must be a valid HTTPS (or loopback HTTP) URL".into(),
        ));
    }
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return Err(ModelError::Invalid(
            "copilot base_url must include scheme (`https://` or loopback `http://`)".into(),
        ));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(ModelError::Invalid(format!(
            "copilot base_url scheme `{scheme}` is not allowed; use https (or loopback http)"
        )));
    }
    if rest.contains('?') || rest.contains('#') {
        return Err(ModelError::Invalid(
            "copilot base_url must not contain query parameters or fragments".into(),
        ));
    }
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    if authority.is_empty() || authority.contains('@') {
        return Err(ModelError::Invalid(
            "copilot base_url must have a valid host and no userinfo".into(),
        ));
    }
    let host = parse_authority_host(authority).ok_or_else(|| {
        ModelError::Invalid("copilot base_url has an invalid host or port".into())
    })?;
    if scheme == "http" && !is_loopback_host(&host) {
        return Err(ModelError::Invalid(
            "copilot base_url must use https:// for non-loopback hosts".into(),
        ));
    }
    let clean_path = path.trim_end_matches('/');
    Ok(format!("{scheme}://{authority}{clean_path}"))
}

#[derive(Clone)]
struct ExchangedToken {
    bearer: String,
    expires_at_ms: u64,
    reported_expiry_ms: Option<u64>,
    api_base_url: Option<String>,
}

#[derive(Clone)]
enum CachedSession {
    Exchanged(ExchangedToken),
    Direct { bearer: String, base_url: String },
}

enum ResolvedSession {
    Direct { bearer: String, base_url: String },
    Exchanged { bearer: String, base_url: String },
    DirectFallback { bearer: String, base_url: String },
}

pub struct CopilotProvider {
    config: CopilotConfig,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    catalog: ModelCatalog,
    session: Mutex<Option<CachedSession>>,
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
            catalog: catalog.for_routing(),
            session: Mutex::new(None),
        }
    }

    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog.for_routing();
        self
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    pub fn into_catalog(self) -> ModelCatalog {
        self.catalog
    }

    /// Resolves `(bearer_token, api_base_url)`, exchanging and caching the short-lived Copilot
    /// API token in memory when configured with a GitHub OAuth/PAT token. Falls back to direct
    /// bearer auth against `base_url` if `/copilot_internal/v2/token` won't exchange the token: 401,
    /// 403, or the 404 GitHub answers a fine-grained personal access token.
    pub fn resolve_session(&self, force_refresh: bool) -> Result<(String, String), ModelError> {
        match self.resolve_session_internal(force_refresh)? {
            ResolvedSession::Direct { bearer, base_url }
            | ResolvedSession::Exchanged { bearer, base_url }
            | ResolvedSession::DirectFallback { bearer, base_url } => Ok((bearer, base_url)),
        }
    }

    fn cache_direct(&self, bearer: &str, base_url: &str) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedSession::Direct {
            bearer: bearer.to_string(),
            base_url: base_url.to_string(),
        });
    }

    fn resolve_session_internal(&self, force_refresh: bool) -> Result<ResolvedSession, ModelError> {
        match &self.config.auth {
            CopilotAuth::Static(token) => Ok(ResolvedSession::Direct {
                bearer: token.clone(),
                base_url: self.config.base_url.clone(),
            }),
            CopilotAuth::GitHubToken {
                github_token,
                exchange_url,
                refresh_margin_ms,
            } => {
                let now = self.clock.now_ms();
                if !force_refresh {
                    let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.as_ref() {
                        Some(CachedSession::Direct { bearer, base_url }) => {
                            return Ok(ResolvedSession::Direct {
                                bearer: bearer.clone(),
                                base_url: base_url.clone(),
                            });
                        }
                        Some(CachedSession::Exchanged(cached))
                            if now.saturating_add(*refresh_margin_ms) < cached.expires_at_ms =>
                        {
                            let base = if self.config.custom_base_url {
                                self.config.base_url.clone()
                            } else {
                                cached
                                    .api_base_url
                                    .clone()
                                    .unwrap_or_else(|| self.config.base_url.clone())
                            };
                            return Ok(ResolvedSession::Exchanged {
                                bearer: cached.bearer.clone(),
                                base_url: base,
                            });
                        }
                        _ => {}
                    }
                }
                match self.exchange_github_token(github_token, exchange_url, now) {
                    Ok(Some(exchanged)) => {
                        let base = if self.config.custom_base_url {
                            self.config.base_url.clone()
                        } else {
                            exchanged
                                .api_base_url
                                .clone()
                                .unwrap_or_else(|| self.config.base_url.clone())
                        };
                        let bearer = exchanged.bearer.clone();
                        *self.session.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(CachedSession::Exchanged(exchanged));
                        self.catalog.update_discovery(DiscoveryConfig {
                            url: join_url(&base, "/models", &[]),
                            headers: base_headers(&self.config, &bearer),
                        });
                        Ok(ResolvedSession::Exchanged {
                            bearer,
                            base_url: base,
                        })
                    }
                    Ok(None) => {
                        let base = self.config.base_url.clone();
                        self.catalog.update_discovery(DiscoveryConfig {
                            url: join_url(&base, "/models", &[]),
                            headers: base_headers(&self.config, github_token),
                        });
                        Ok(ResolvedSession::DirectFallback {
                            bearer: github_token.clone(),
                            base_url: base,
                        })
                    }
                    Err(err) => Err(exchange_error(err)),
                }
            }
        }
    }

    /// `None` when GitHub won't exchange this token, which Copilot may still take as it is.
    fn exchange_github_token(
        &self,
        github_token: &str,
        exchange_url: &str,
        now_ms: u64,
    ) -> Result<Option<ExchangedToken>, ModelError> {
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
        let resp = (self.transport)
            .send(HttpRequest::get(exchange_url, headers))
            .map_err(map_transport_error)?;
        let status = resp.status;
        let resp = match checked(resp) {
            Err(_) if status == 404 => return Ok(None),
            // A 403 may also be a rate limit or a policy's refusal, which are neither of these.
            Err(ModelError::SignInRefused { .. }) => return Ok(None),
            Err(ModelError::Invalid(_)) if status == 403 => return Ok(None),
            answer => answer?,
        };
        let body_text = resp.read_body_capped(EXCHANGE_BODY_LIMIT);
        let parsed: Value = serde_json::from_str(&body_text)
            .map_err(|e| ModelError::Invalid(format!("the answer is not valid JSON: {e}")))?;
        let bearer = parsed
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ModelError::Invalid("the answer has no `token`".into()))?
            .to_string();
        let reported_expiry_ms = parsed
            .get("expires_at")
            .and_then(Value::as_u64)
            .map(|secs| secs.saturating_mul(1_000));
        let expires_at_ms = reported_expiry_ms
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
            .and_then(|s| validate_copilot_base_url(s).ok());
        Ok(Some(ExchangedToken {
            bearer,
            expires_at_ms,
            reported_expiry_ms,
            api_base_url,
        }))
    }

    /// Best-effort metadata for inspection, including defaults when discovery fails.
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
        info: &ModelInfo,
    ) -> Result<ModelStream, ModelError> {
        let mut headers = base_headers(&self.config, bearer);
        if has_media(&request.messages) {
            // A discovered "no vision" is authoritative; an unknown (static) guess is not.
            if !info.vision.value && info.vision.source == FieldSource::Discovered {
                return Err(ModelError::InvalidRequest(format!(
                    "model `{}` does not support image input",
                    request.model
                )));
            }
            headers.push(("copilot-vision-request".into(), "true".into()));
        }
        let t = self.transport.as_ref();
        let discovered_max_output = (info.max_output_tokens.source == FieldSource::Discovered)
            .then_some(info.max_output_tokens.value);
        let effort: Option<String> = if !info.reasoning_effort.value {
            None
        } else if let Some(desired) = request.effort {
            match info.supported_reasoning_efforts.as_deref() {
                Some(supported) => negotiate_effort(desired, supported),
                None => Some(match info.endpoint.value {
                    EndpointFamily::Messages => {
                        anthropic_effort(desired, &request.model).to_string()
                    }
                    EndpointFamily::ChatCompletions | EndpointFamily::Responses => {
                        openai_effort(desired, &request.model).to_string()
                    }
                }),
            }
        } else {
            request.thinking.as_ref().map(|t| effort_for(t).to_string())
        };
        match info.endpoint.value {
            EndpointFamily::ChatCompletions => chat::run(
                t,
                &join_url(base, "/chat/completions", &[]),
                &headers,
                request,
                ChatOptions {
                    max_tokens_field: MaxTokensField::MaxTokens,
                    reasoning_effort: effort,
                    max_output_tokens_limit: discovered_max_output,
                },
                cancel,
            ),
            EndpointFamily::Responses => responses::run(
                t,
                &join_url(base, "/responses", &[]),
                &headers,
                request,
                effort.as_deref(),
                discovered_max_output,
                cancel,
            ),
            EndpointFamily::Messages => {
                headers.push(("anthropic-version".into(), "2023-06-01".into()));
                anthropic::run_with_options(
                    t,
                    &join_url(base, "/v1/messages", &[]),
                    &headers,
                    request,
                    &AnthropicOptions {
                        max_output_tokens_limit: discovered_max_output,
                        allow_effort: Some(info.reasoning_effort.value),
                        supported_efforts: info.supported_reasoning_efforts.clone(),
                    },
                    cancel,
                )
            }
        }
    }
}

/// Models tried in order for hosted web search. Copilot's Claude models refuse the web search
/// tool, so search always runs on a GPT `/responses` model whatever the agent's lane uses.
pub const COPILOT_SEARCH_MODELS: [&str; 3] = ["gpt-5.4-nano", "gpt-6-luna", "gpt-5.6-luna"];
const SEARCH_BODY_LIMIT: u64 = 1024 * 1024;

/// One hit from Copilot's hosted web search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotSearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

impl CopilotProvider {
    /// Runs one hosted web search through Copilot's `/responses` `web_search` tool, trying
    /// [`COPILOT_SEARCH_MODELS`] in order and moving on when a model is retired or not offered.
    /// Reuses this provider's session (GitHub token exchange or direct bearer, enterprise
    /// `base_url`) and retries once with a fresh exchange when the bearer is refused.
    pub fn web_search(
        &self,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<CopilotSearchHit>, ModelError> {
        self.web_search_in_turn(query, max_results, &CancelToken::new(), "github-copilot")
    }

    pub fn web_search_in_turn(
        &self,
        query: &str,
        max_results: usize,
        cancel: &CancelToken,
        account: &str,
    ) -> Result<Vec<CopilotSearchHit>, ModelError> {
        let mut skipped: Vec<String> = Vec::new();
        for model in COPILOT_SEARCH_MODELS {
            match self.web_search_with_model(model, query, max_results, cancel, account) {
                Ok(hits) => return Ok(hits),
                Err(err) if is_model_unavailable(&err) => skipped.push(format!("{model}: {err}")),
                Err(err) => return Err(err),
            }
        }
        Err(ModelError::UnsupportedModel(format!(
            "no Copilot search model is offered ({})",
            skipped.join("; ")
        )))
    }

    fn web_search_with_model(
        &self,
        model: &str,
        query: &str,
        max_results: usize,
        cancel: &CancelToken,
        account: &str,
    ) -> Result<Vec<CopilotSearchHit>, ModelError> {
        let body = serde_json::json!({
            "model": model,
            "instructions": format!(
                "You are a search backend. Run one web search for the user's query, then reply with nothing but a JSON array of up to {max_results} objects {{title,url,snippet}} for the best results, snippet under 300 chars, taken from the pages found."
            ),
            "input": query,
            "tools": [{"type": "web_search"}],
            "include": ["web_search_call.action.sources"],
            "stream": false,
            "store": false,
        });
        let send = |bearer: &str, base: &str| {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let req = HttpRequest::post_json(
                &join_url(base, "/responses", &[]),
                base_headers(&self.config, bearer),
                &body,
            );
            let call = cancel.dispatch_model(model, Some(COPILOT_SEARCH_MODELS[0]), Some(account));
            send_checked(self.transport.as_ref(), req).map(|response| (response, call))
        };
        let ask = |refresh| {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            match self.resolve_session_internal(refresh)? {
                ResolvedSession::Direct { bearer, base_url }
                | ResolvedSession::Exchanged { bearer, base_url } => send(&bearer, &base_url),
                ResolvedSession::DirectFallback { bearer, base_url } => {
                    let resp = send(&bearer, &base_url)?;
                    self.cache_direct(&bearer, &base_url);
                    Ok(resp)
                }
            }
        };
        let (resp, call) = match ask(false) {
            Err(err)
                if is_auth_rejected(&err)
                    && matches!(self.config.auth, CopilotAuth::GitHubToken { .. }) =>
            {
                ask(true)?
            }
            other => other?,
        };
        let text = resp.read_body_capped(SEARCH_BODY_LIMIT);
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            ModelError::Invalid(format!("Copilot search returned invalid JSON: {e}"))
        })?;
        call.report().response(
            value["id"].as_str(),
            value["model"].as_str(),
            responses::ResponsesDecoder::usage(&value["usage"]),
        );
        Ok(parse_copilot_search(&value, max_results))
    }
}

fn is_model_unavailable(err: &ModelError) -> bool {
    match err {
        ModelError::UnsupportedModel(_) => true,
        ModelError::Invalid(msg) | ModelError::InvalidRequest(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("model_deprecated") || lower.contains("deprecated")
        }
        _ => false,
    }
}

/// Reads hits from a non-streamed `/responses` body: the JSON array the model wrote (code fences
/// tolerated), or else the `web_search_call` source URLs.
pub fn parse_copilot_search(response: &Value, max_results: usize) -> Vec<CopilotSearchHit> {
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text: String = output
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim();
    let start = trimmed.find('[');
    let end = trimmed.rfind(']');
    if let (Some(s), Some(e)) = (start, end)
        && s < e
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&trimmed[s..=e])
    {
        let hits: Vec<CopilotSearchHit> = items
            .iter()
            .filter_map(|item| {
                let url = item.get("url").and_then(Value::as_str)?.trim();
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return None;
                }
                let field = |k: &str| {
                    item.get(k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default()
                        .to_string()
                };
                let title = field("title");
                Some(CopilotSearchHit {
                    title: if title.is_empty() {
                        url.to_string()
                    } else {
                        title
                    },
                    url: url.to_string(),
                    snippet: field("snippet"),
                })
            })
            .take(max_results)
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }
    output
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("web_search_call"))
        .filter_map(|item| item.pointer("/action/sources").and_then(Value::as_array))
        .flatten()
        .filter_map(|s| s.get("url").and_then(Value::as_str))
        .map(str::trim)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .take(max_results)
        .map(|u| CopilotSearchHit {
            title: u.to_string(),
            url: u.to_string(),
            snippet: String::new(),
        })
        .collect()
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

/// The end date GitHub's API gives for a GitHub token, as it writes it, or `None` when it gives none.
/// Asks for the rate limits, which costs nothing
/// (<https://docs.github.com/en/rest/rate-limit/rate-limit>), at the API that swaps the token. The
/// header is documented for personal access tokens only
/// (<https://github.blog/changelog/2021-07-26-expiration-options-for-personal-access-tokens/>).
pub fn token_end(
    config: &CopilotConfig,
    transport: &dyn HttpTransport,
) -> Result<Option<String>, ModelError> {
    let CopilotAuth::GitHubToken {
        github_token,
        exchange_url,
        ..
    } = &config.auth
    else {
        return Ok(None);
    };
    let Some(api) = exchange_url.strip_suffix("/copilot_internal/v2/token") else {
        return Ok(None);
    };
    let headers = vec![
        ("authorization".into(), format!("token {github_token}")),
        ("accept".into(), "application/json".into()),
        ("user-agent".into(), config.user_agent.clone()),
    ];
    let answer = send_checked(
        transport,
        HttpRequest::get(&format!("{api}/rate_limit"), headers),
    )?;
    let end = answer.header("github-authentication-token-expiration");
    Ok(end.map(str::to_string))
}

/// Whether Copilot said that this sign-in may not use it, rather than anything about the request.
/// Those are a 401 and the two 403s GitHub Desktop tells apart by their text
/// (<https://github.com/desktop/desktop/blob/development/app/src/lib/api.ts>, read 2026-12-25). Any
/// other 403 may be a policy or content decision that a second sign-in must not get around.
pub fn is_sign_in_turned_away(err: &ModelError) -> bool {
    const NO_ACCESS: [&str; 2] = [
        "authorization rejected (HTTP 403): unauthorized: not licensed to use Copilot",
        "authorization rejected (HTTP 403): unauthorized: not authorized to use this Copilot feature",
    ];
    is_auth_rejected(err)
        || matches!(err, ModelError::Invalid(why) if NO_ACCESS.iter().any(|no| why.starts_with(no)))
}

fn is_auth_rejected(err: &ModelError) -> bool {
    matches!(err, ModelError::SignInRefused { .. })
}

impl ModelExecutor for CopilotProvider {
    fn cached_token_expiry_ms(&self) -> Option<u64> {
        match self.session.lock().ok()?.as_ref()? {
            CachedSession::Exchanged(token) => token.reported_expiry_ms,
            CachedSession::Direct { .. } => None,
        }
    }

    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        // Only the selected wire adapter can say that setup reached a model.
        cancel.skip_model_call();
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let session = self.resolve_session_internal(false)?;
        // A cached listing error is not a completion rejection that a fresh bearer can retry.
        let info = self.catalog.routing_info(&request.model)?;
        let dispatch =
            |bearer: &str, base: &str| self.dispatch(request, cancel, bearer, base, &info);
        match session {
            ResolvedSession::Direct { bearer, base_url } => dispatch(&bearer, &base_url),
            ResolvedSession::Exchanged { bearer, base_url } => match dispatch(&bearer, &base_url) {
                Ok(stream) => Ok(stream),
                Err(err) if is_auth_rejected(&err) => match self.resolve_session_internal(true)? {
                    ResolvedSession::Direct {
                        bearer: fb,
                        base_url: fu,
                    }
                    | ResolvedSession::Exchanged {
                        bearer: fb,
                        base_url: fu,
                    } => dispatch(&fb, &fu),
                    ResolvedSession::DirectFallback {
                        bearer: fb,
                        base_url: fu,
                    } => {
                        let stream = dispatch(&fb, &fu)?;
                        self.cache_direct(&fb, &fu);
                        Ok(stream)
                    }
                },
                Err(err) => Err(err),
            },
            ResolvedSession::DirectFallback { bearer, base_url } => {
                let stream = dispatch(&bearer, &base_url)?;
                self.cache_direct(&bearer, &base_url);
                Ok(stream)
            }
        }
    }
}
