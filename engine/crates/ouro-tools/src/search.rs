//! SSRF-hardened `web_search` tool for open-ended web discovery.
//!
//! Security & operational properties:
//! - Requires `Trust::Friend` or `Trust::Family` (refuses `Stranger` and `Acquaintance`).
//! - Reuses `crate::web`'s DNS-pinned SSRF guards on every request and redirect hop,
//!   enforcing a 20s timeout and a 1 MiB response cap.
//! - Zero-config default backend: DuckDuckGo HTML/Lite (`https://html.duckduckgo.com/html/`),
//!   parsing `{title, url, snippet}` and cleanly unwrapping `/l/?uddg=` redirect URLs.
//! - Automatically upgrades to Brave Search (`BRAVE_SEARCH_API_KEY`) or Tavily
//!   (`TAVILY_API_KEY`) when an API key is provided via vault or environment.

use crate::web::{
    BROWSER_USER_AGENT, PinnedResolver, decode_html_entities, parse_and_check_url_syntax,
    read_response_body, remaining_timeout, strip_all_tags, validate_and_resolve,
};
use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

pub const DEFAULT_MAX_RESULTS: usize = 5;
pub const MAX_RESULTS_CAP: usize = 10;
pub const MAX_SEARCH_RESPONSE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_SEARCH_REDIRECTS: usize = 5;

const MAX_TITLE_CHARS: usize = 200;
const MAX_SNIPPET_CHARS: usize = 400;

const DDG_HTML_ENDPOINT: &str = "https://html.duckduckgo.com/html/";
const DDG_LITE_ENDPOINT: &str = "https://lite.duckduckgo.com/lite/";
const BRAVE_SEARCH_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const TAVILY_SEARCH_ENDPOINT: &str = "https://api.tavily.com/search";

pub const ENV_BRAVE_SEARCH_API_KEY: &str = "BRAVE_SEARCH_API_KEY";
pub const ENV_TAVILY_API_KEY: &str = "TAVILY_API_KEY";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchBackend {
    Duckduckgo,
    Brave,
    Tavily,
}

impl SearchBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Duckduckgo => "duckduckgo",
            Self::Brave => "brave",
            Self::Tavily => "tavily",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchResponse {
    pub query: String,
    pub effective_query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    pub backend: SearchBackend,
    pub result_count: usize,
    pub results: Vec<SearchHit>,
}

/// Resolves optional search API keys (`BRAVE_SEARCH_API_KEY`, `TAVILY_API_KEY`) from vault
/// or environment without coupling `ouro-tools` to `ouro-daemon`.
pub trait SearchKeyProvider: Send + Sync {
    fn get_key(&self, name: &str) -> Option<String>;
}

/// Default key lookup reading trimmed non-empty environment variables.
#[derive(Debug, Default, Clone, Copy)]
pub struct EnvSearchKeyProvider;

impl SearchKeyProvider for EnvSearchKeyProvider {
    fn get_key(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct SearchHttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub truncated: bool,
}

/// Injectable HTTP transport so unit tests exercise every backend offline without network I/O.
pub trait SearchHttpClient: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String>;

    fn post_json(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        payload: &Value,
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String>;

    fn post_form(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        form_body: &str,
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String>;
}

/// Production HTTP client backed by `ureq` + DNS-pinned SSRF checks from `crate::web`.
pub struct SsrfSafeHttpClient {
    max_bytes: usize,
    max_redirects: usize,
    #[cfg(test)]
    allow_loopback: bool,
}

impl Default for SsrfSafeHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SsrfSafeHttpClient {
    pub fn new() -> Self {
        Self {
            max_bytes: MAX_SEARCH_RESPONSE_BYTES,
            max_redirects: MAX_SEARCH_REDIRECTS,
            #[cfg(test)]
            allow_loopback: false,
        }
    }

    fn allow_loopback(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_loopback
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

impl SearchHttpClient for SsrfSafeHttpClient {
    fn get(
        &self,
        start_url: &str,
        headers: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String> {
        let mut current = start_url.to_string();
        for hop in 0..=self.max_redirects {
            let remaining = remaining_timeout(deadline)?;
            let (parsed, pinned_addrs) = validate_and_resolve(&current, self.allow_loopback())?;
            let agent = ureq::AgentBuilder::new()
                .resolver(PinnedResolver {
                    addrs: pinned_addrs,
                })
                .timeout_connect(remaining)
                .timeout_read(remaining)
                .timeout(remaining)
                .redirects(0)
                .build();
            let mut req = agent.get(parsed.as_str());
            for (k, v) in headers {
                req = req.set(k, v);
            }
            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(code, _)) => {
                    return Err(format!("HTTP {code} querying search endpoint"));
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(format!("search request failed: {t}"));
                }
            };
            let status = resp.status();
            if (300..400).contains(&status) {
                let Some(location) = resp.header("location") else {
                    return Err(format!("HTTP {status} redirect without Location header"));
                };
                if hop >= self.max_redirects {
                    return Err(format!(
                        "too many redirects (exceeded limit of {})",
                        self.max_redirects
                    ));
                }
                let next = parsed
                    .join(location.trim())
                    .map_err(|e| format!("invalid redirect Location `{location}`: {e}"))?;
                current = next.into();
                continue;
            }
            let body = read_response_body(resp, parsed, self.max_bytes)?;
            return Ok(SearchHttpResponse {
                status: body.status,
                content_type: body.content_type,
                body: body.bytes,
                truncated: body.truncated,
            });
        }
        Err(format!(
            "too many redirects (exceeded limit of {})",
            self.max_redirects
        ))
    }

    fn post_json(
        &self,
        raw_url: &str,
        headers: &[(&str, &str)],
        payload: &Value,
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String> {
        let remaining = remaining_timeout(deadline)?;
        let (parsed, pinned_addrs) = validate_and_resolve(raw_url, self.allow_loopback())?;
        let agent = ureq::AgentBuilder::new()
            .resolver(PinnedResolver {
                addrs: pinned_addrs,
            })
            .timeout_connect(remaining)
            .timeout_read(remaining)
            .timeout(remaining)
            .redirects(0)
            .build();
        let mut req = agent
            .post(parsed.as_str())
            .set("Content-Type", "application/json")
            .set("Accept-Encoding", "identity");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let body_text = payload.to_string();
        let resp = match req.send_string(&body_text) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("HTTP {code} posting to search endpoint"));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(format!("search POST request failed: {t}"));
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(format!("HTTP {} posting to search endpoint", resp.status()));
        }
        let body = read_response_body(resp, parsed, self.max_bytes)?;
        Ok(SearchHttpResponse {
            status: body.status,
            content_type: body.content_type,
            body: body.bytes,
            truncated: body.truncated,
        })
    }

    fn post_form(
        &self,
        raw_url: &str,
        headers: &[(&str, &str)],
        form_body: &str,
        deadline: Instant,
    ) -> Result<SearchHttpResponse, String> {
        let remaining = remaining_timeout(deadline)?;
        let (parsed, pinned_addrs) = validate_and_resolve(raw_url, self.allow_loopback())?;
        let agent = ureq::AgentBuilder::new()
            .resolver(PinnedResolver {
                addrs: pinned_addrs,
            })
            .timeout_connect(remaining)
            .timeout_read(remaining)
            .timeout(remaining)
            .redirects(0)
            .build();
        let mut req = agent
            .post(parsed.as_str())
            .set("Content-Type", "application/x-www-form-urlencoded")
            .set("Accept-Encoding", "identity");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let resp = match req.send_string(form_body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("HTTP {code} posting form to search endpoint"));
            }
            Err(ureq::Error::Transport(t)) => {
                return Err(format!("search form POST request failed: {t}"));
            }
        };
        if !(200..300).contains(&resp.status()) {
            return Err(format!(
                "HTTP {} posting form to search endpoint",
                resp.status()
            ));
        }
        let body = read_response_body(resp, parsed, self.max_bytes)?;
        Ok(SearchHttpResponse {
            status: body.status,
            content_type: body.content_type,
            body: body.bytes,
            truncated: body.truncated,
        })
    }
}

pub struct WebSearchTools {
    http: Arc<dyn SearchHttpClient>,
    keys: Arc<dyn SearchKeyProvider>,
    timeout: Duration,
    ddg_endpoint: String,
    ddg_lite_endpoint: String,
    brave_endpoint: String,
    tavily_endpoint: String,
}

impl Default for WebSearchTools {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSearchTools {
    pub fn new() -> Self {
        Self {
            http: Arc::new(SsrfSafeHttpClient::new()),
            keys: Arc::new(EnvSearchKeyProvider),
            timeout: DEFAULT_SEARCH_TIMEOUT,
            ddg_endpoint: DDG_HTML_ENDPOINT.to_string(),
            ddg_lite_endpoint: DDG_LITE_ENDPOINT.to_string(),
            brave_endpoint: BRAVE_SEARCH_ENDPOINT.to_string(),
            tavily_endpoint: TAVILY_SEARCH_ENDPOINT.to_string(),
        }
    }

    pub fn with_key_provider(mut self, keys: Arc<dyn SearchKeyProvider>) -> Self {
        self.keys = keys;
        self
    }

    pub fn with_http_client(mut self, http: Arc<dyn SearchHttpClient>) -> Self {
        self.http = http;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn search(
        &self,
        query: &str,
        max_results: usize,
        site: Option<&str>,
    ) -> Result<WebSearchResponse, String> {
        let trimmed_query = query.trim();
        if trimmed_query.is_empty() {
            return Err("`query` (non-empty string) is required".into());
        }
        let max_results = max_results.clamp(1, MAX_RESULTS_CAP);
        let clean_site = match site {
            Some(raw) if !raw.trim().is_empty() => Some(normalize_site_filter(raw)?),
            _ => None,
        };
        let effective_query = match clean_site.as_deref() {
            Some(s)
                if !trimmed_query
                    .to_ascii_lowercase()
                    .contains(&format!("site:{}", s.to_ascii_lowercase())) =>
            {
                format!("{trimmed_query} site:{s}")
            }
            _ => trimmed_query.to_string(),
        };

        let deadline = Instant::now() + self.timeout;
        let (backend, results) = if let Some(key) = self.keys.get_key(ENV_BRAVE_SEARCH_API_KEY) {
            let hits = self.search_brave(&effective_query, max_results, &key, deadline)?;
            (SearchBackend::Brave, hits)
        } else if let Some(key) = self.keys.get_key(ENV_TAVILY_API_KEY) {
            let hits = self.search_tavily(
                trimmed_query,
                clean_site.as_deref(),
                max_results,
                &key,
                deadline,
            )?;
            (SearchBackend::Tavily, hits)
        } else {
            let hits = self.search_ddg(&effective_query, max_results, deadline)?;
            (SearchBackend::Duckduckgo, hits)
        };

        Ok(WebSearchResponse {
            query: trimmed_query.to_string(),
            effective_query,
            site: clean_site,
            backend,
            result_count: results.len(),
            results,
        })
    }

    fn search_ddg(
        &self,
        effective_query: &str,
        max_results: usize,
        deadline: Instant,
    ) -> Result<Vec<SearchHit>, String> {
        let html_body = encode_ddg_html_form(effective_query);
        let html_headers = [
            ("User-Agent", BROWSER_USER_AGENT),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Referer", "https://html.duckduckgo.com/"),
            ("Origin", "https://html.duckduckgo.com"),
        ];
        // DuckDuckGo answers bots with HTTP 403/429 as well as 202. A non-2xx
        // HTML response arrives as Err from post_form; it must still fall
        // through to Lite instead of short-circuiting the whole search.
        let html_failure =
            match self
                .http
                .post_form(&self.ddg_endpoint, &html_headers, &html_body, deadline)
            {
                Ok(resp) => {
                    let html = String::from_utf8_lossy(&resp.body);
                    let hits = parse_ddg_html(&html, max_results);
                    if !is_ddg_challenge(resp.status, &html, &hits) {
                        return Ok(hits);
                    }
                    format!("returned a bot challenge (HTTP {})", resp.status)
                }
                Err(e) => format!("failed ({e})"),
            };

        let lite_body = encode_ddg_lite_form(effective_query);
        let lite_headers = [
            ("User-Agent", BROWSER_USER_AGENT),
            (
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Referer", "https://lite.duckduckgo.com/"),
            ("Origin", "https://lite.duckduckgo.com"),
        ];
        match self
            .http
            .post_form(&self.ddg_lite_endpoint, &lite_headers, &lite_body, deadline)
        {
            Ok(lite_resp) => {
                let lite_html = String::from_utf8_lossy(&lite_resp.body);
                let lite_hits = parse_ddg_html(&lite_html, max_results);
                if is_ddg_challenge(lite_resp.status, &lite_html, &lite_hits) {
                    return Err(format!(
                        "DuckDuckGo HTML {html_failure} and Lite returned a bot challenge (HTTP {}); configure `{ENV_BRAVE_SEARCH_API_KEY}` or `{ENV_TAVILY_API_KEY}` for reliable web_search",
                        lite_resp.status
                    ));
                }
                Ok(lite_hits)
            }
            Err(lite_err) => Err(format!(
                "DuckDuckGo HTML {html_failure} and Lite fallback failed ({lite_err}); configure `{ENV_BRAVE_SEARCH_API_KEY}` or `{ENV_TAVILY_API_KEY}` for reliable web_search"
            )),
        }
    }

    fn search_brave(
        &self,
        effective_query: &str,
        max_results: usize,
        api_key: &str,
        deadline: Instant,
    ) -> Result<Vec<SearchHit>, String> {
        let mut url = Url::parse(&self.brave_endpoint)
            .map_err(|e| format!("invalid Brave Search endpoint: {e}"))?;
        let count_str = max_results.to_string();
        url.query_pairs_mut()
            .append_pair("q", effective_query)
            .append_pair("count", &count_str);
        let headers = [
            ("User-Agent", "ouro-agent/2.0"),
            ("Accept", "application/json"),
            ("Accept-Encoding", "identity"),
            ("X-Subscription-Token", api_key),
        ];
        let resp = self.http.get(url.as_str(), &headers, deadline)?;
        parse_brave_json(&resp.body, max_results)
    }

    fn search_tavily(
        &self,
        query: &str,
        site: Option<&str>,
        max_results: usize,
        api_key: &str,
        deadline: Instant,
    ) -> Result<Vec<SearchHit>, String> {
        let mut payload = json!({
            "api_key": api_key,
            "query": query,
            "max_results": max_results,
            "search_depth": "basic",
        });
        if let Some(s) = site {
            let host = s.split('/').next().unwrap_or(s);
            payload["include_domains"] = json!([host]);
            if s.contains('/') {
                payload["query"] = json!(format!("{query} site:{s}"));
            }
        }
        let headers = [
            ("User-Agent", "ouro-agent/2.0"),
            ("Accept", "application/json"),
        ];
        let resp = self
            .http
            .post_json(&self.tavily_endpoint, &headers, &payload, deadline)?;
        parse_tavily_json(&resp.body, max_results)
    }

    fn run_search(&self, input: &Value) -> Result<String, String> {
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`query` (non-empty string) is required".to_string())?;
        let max_results = match input.get("max_results") {
            None | Some(Value::Null) => DEFAULT_MAX_RESULTS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`max_results` must be a positive integer".to_string())?;
                if raw == 0 {
                    return Err("`max_results` must be at least 1".into());
                }
                usize::try_from(raw)
                    .unwrap_or(MAX_RESULTS_CAP)
                    .min(MAX_RESULTS_CAP)
            }
        };
        let site = match input.get("site") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| "`site` must be a string".to_string())?
                    .trim();
                if s.is_empty() { None } else { Some(s) }
            }
        };
        let response = self.search(query, max_results, site)?;
        serde_json::to_string(&response).map_err(|e| format!("failed serializing search hits: {e}"))
    }
}

impl ToolExecutor for WebSearchTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "web_search",
                "Search the public web for up-to-date pages, documentation, and news matching an open-ended query. Accepts a required query string plus optional max_results (default 5, capped at 10) and optional site domain filter, returning structured JSON hits with title, url, and snippet. Uses Brave Search or Tavily when an API key is configured and otherwise queries DuckDuckGo HTML with DNS-pinned SSRF guards, a 1 MiB response cap, and a 20s timeout, requiring Friend or Family trust. Use this when you need to discover relevant web pages without knowing a URL upfront, then call fetch_url to read a specific page in full.",
                json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query string."
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_RESULTS_CAP,
                            "description": "Maximum number of results to return (default 5, capped at 10)."
                        },
                        "site": {
                            "type": "string",
                            "description": "Optional domain or path prefix filter (for example `docs.rs` or `rust-lang.org`)."
                        }
                    }
                }),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "web_search" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        if ctx.trust < Trust::Friend {
            return ToolOutcome::error(format!(
                "`web_search` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        match self.run_search(&call.input) {
            Ok(text) => ToolOutcome::ok(text),
            Err(err) => ToolOutcome::error(err),
        }
    }
}

fn encode_ddg_html_form(query: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer
        .append_pair("q", query)
        .append_pair("b", "")
        .append_pair("kl", "us-en");
    serializer.finish()
}

fn encode_ddg_lite_form(query: &str) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer
        .append_pair("q", query)
        .append_pair("kl", "us-en");
    serializer.finish()
}

fn is_ddg_challenge(status: u16, html: &str, hits: &[SearchHit]) -> bool {
    if status == 202 {
        return true;
    }
    if !hits.is_empty() {
        return false;
    }
    let lower = html.to_ascii_lowercase();
    [
        "anomaly-modal",
        "anomaly.js",
        "unfortunately, bots use duckduckgo",
        "select all squares",
        "challenge-form",
        "cc=botnet",
        "captcha",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Normalizes an optional `site` filter such as `https://docs.rs/rusqlite/` -> `docs.rs/rusqlite`.
pub fn normalize_site_filter(raw: &str) -> Result<String, String> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("site:").or_else(|| s.strip_prefix("SITE:")) {
        s = rest.trim();
    }
    let cleaned = if s.contains("://") {
        let parsed = Url::parse(s).map_err(|e| format!("invalid `site` filter `{raw}`: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("`site` filter `{raw}` is missing a domain host"))?;
        let path = parsed.path().trim_matches('/');
        if path.is_empty() {
            host.to_ascii_lowercase()
        } else {
            format!("{}/{path}", host.to_ascii_lowercase())
        }
    } else {
        s.trim_matches('/').to_string()
    };
    if cleaned.is_empty()
        || cleaned.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '\\')
        })
    {
        return Err(format!(
            "invalid `site` filter `{raw}`: provide a domain such as `docs.rs`"
        ));
    }
    Ok(cleaned)
}

/// Unwraps a DuckDuckGo `/l/?uddg=...` redirect URL into the underlying public HTTP/HTTPS URL.
/// Rejects ad redirects (`/y.js`), non-HTTP schemes, and URLs carrying embedded userinfo.
pub fn unwrap_ddg_url(raw: &str) -> Option<String> {
    let decoded = decode_html_entities(raw.trim());
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with("/l?") || trimmed.starts_with("/l/") {
        format!("https://duckduckgo.com{trimmed}")
    } else if trimmed.starts_with("/y.js") {
        return None;
    } else {
        trimmed.to_string()
    };

    let parsed = Url::parse(&normalized).ok()?;
    let host = parsed
        .host_str()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let is_ddg_host = host == "duckduckgo.com" || host.ends_with(".duckduckgo.com");
    if is_ddg_host {
        let path = parsed.path();
        if path == "/y.js" || path.starts_with("/y.js") {
            return None;
        }
        if path == "/l" || path == "/l/" || path.starts_with("/l/") {
            let target = parsed
                .query_pairs()
                .find(|(k, _)| k == "uddg")
                .map(|(_, v)| v.into_owned())?;
            let clean_target = parse_and_check_url_syntax(&target).ok()?;
            let target_host = clean_target
                .host_str()
                .unwrap_or_default()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if (target_host == "duckduckgo.com" || target_host.ends_with(".duckduckgo.com"))
                && clean_target.path().starts_with("/y.js")
            {
                return None;
            }
            return Some(clean_target.into());
        }
    }

    let checked = parse_and_check_url_syntax(parsed.as_str()).ok()?;
    Some(checked.into())
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    let stripped = strip_all_tags(raw);
    let decoded = decode_html_entities(&stripped);
    let collapsed: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn has_class_token(class_attr: &str, target: &str) -> bool {
    class_attr
        .split_whitespace()
        .any(|tok| tok.eq_ignore_ascii_case(target))
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let alen = attr_name.len();
    let mut i = 0;
    while i + alen < bytes.len() {
        let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if prev_ok
            && tag
                .get(i..i + alen)
                .is_some_and(|s| s.eq_ignore_ascii_case(attr_name))
        {
            let after_name = &tag[i + alen..];
            let trimmed = after_name.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let val_start = after_eq.trim_start();
                if let Some(rest) = val_start.strip_prefix('"') {
                    let end = rest.find('"')?;
                    return Some(rest[..end].to_string());
                }
                if let Some(rest) = val_start.strip_prefix('\'') {
                    let end = rest.find('\'')?;
                    return Some(rest[..end].to_string());
                }
                let end = val_start
                    .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                    .unwrap_or(val_start.len());
                if end > 0 {
                    return Some(val_start[..end].to_string());
                }
            }
        }
        i += 1;
    }
    None
}

fn find_closing_tag(haystack: &str, tag_lower: &str) -> Option<(usize, usize)> {
    let bytes = haystack.as_bytes();
    let nlen = tag_lower.len();
    let mut i = 0;
    while i + 2 + nlen < bytes.len() + 1 {
        if bytes[i] == b'<'
            && bytes.get(i + 1) == Some(&b'/')
            && haystack
                .get(i + 2..i + 2 + nlen)
                .is_some_and(|s| s.eq_ignore_ascii_case(tag_lower))
        {
            let after_name = i + 2 + nlen;
            let boundary_ok = match bytes.get(after_name) {
                Some(&b) => b.is_ascii_whitespace() || b == b'>',
                None => false,
            };
            if boundary_ok && let Some(rel_end) = haystack[after_name..].find('>') {
                return Some((i, after_name + rel_end + 1));
            }
        }
        i += 1;
    }
    None
}

/// Parses DuckDuckGo HTML (`html.duckduckgo.com/html/`) and Lite (`lite.duckduckgo.com/lite/`)
/// search result pages into clean `{title, url, snippet}` records.
///
/// Tolerates malformed, empty, or truncated HTML without panicking, skips sponsored ad blocks,
/// unwraps `/l/?uddg=` redirect URLs, and deduplicates by canonical URL.
pub fn parse_ddg_html(html: &str, max_results: usize) -> Vec<SearchHit> {
    if html.is_empty() || max_results == 0 {
        return Vec::new();
    }

    let mut hits: Vec<SearchHit> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut ad_div_depth: usize = 0;
    let mut cursor = html;

    while let Some(lt) = cursor.find('<') {
        let rest = &cursor[lt..];

        // Skip HTML comments cleanly.
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            if let Some(end) = after_comment.find("-->") {
                cursor = &after_comment[end + 3..];
                continue;
            }
            break;
        }

        let Some(gt) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=gt];
        let after_tag = &rest[gt + 1..];
        let inside = tag[1..gt].trim();
        if inside.is_empty() || inside.starts_with('!') || inside.starts_with('?') {
            cursor = after_tag;
            continue;
        }

        let is_closing = inside.starts_with('/');
        let is_self_closing = !is_closing && inside.ends_with('/');
        let name_slice = inside.trim_start_matches('/').trim_start();
        let name_end = name_slice
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(name_slice.len());
        let tag_name = name_slice[..name_end].to_ascii_lowercase();

        // Skip script/style blocks wholesale.
        if !is_closing && !is_self_closing && (tag_name == "script" || tag_name == "style") {
            if let Some((_, close_end)) = find_closing_tag(after_tag, &tag_name) {
                cursor = &after_tag[close_end..];
            } else {
                break;
            }
            continue;
        }

        // Track sponsored ad `<div>` blocks so their links and snippets are excluded.
        if tag_name == "div" {
            if is_closing {
                ad_div_depth = ad_div_depth.saturating_sub(1);
                cursor = after_tag;
                continue;
            }
            if !is_self_closing {
                if ad_div_depth > 0 {
                    ad_div_depth += 1;
                    cursor = after_tag;
                    continue;
                }
                if let Some(cls) = extract_html_attr(tag, "class")
                    && (has_class_token(&cls, "result--ad")
                        || has_class_token(&cls, "results_links_ad"))
                {
                    ad_div_depth = 1;
                    cursor = after_tag;
                    continue;
                }
            }
        }

        if ad_div_depth > 0 || is_closing || is_self_closing {
            cursor = after_tag;
            continue;
        }

        let class_attr = extract_html_attr(tag, "class");

        // Title + URL link (`<a class="result__a" ...>` or Lite `<a class="result-link" ...>`).
        if tag_name == "a"
            && let Some(ref cls) = class_attr
            && (has_class_token(cls, "result__a") || has_class_token(cls, "result-link"))
        {
            if hits.len() >= max_results {
                break;
            }
            if let Some((close_start, close_end)) = find_closing_tag(after_tag, "a") {
                let inner = &after_tag[..close_start];
                cursor = &after_tag[close_end..];
                if let Some(raw_href) = extract_html_attr(tag, "href")
                    && let Some(url) = unwrap_ddg_url(&raw_href)
                    && seen_urls.insert(url.clone())
                {
                    let title = clean_text(inner, MAX_TITLE_CHARS);
                    if !title.is_empty() {
                        hits.push(SearchHit {
                            title,
                            url,
                            snippet: String::new(),
                        });
                    }
                }
                continue;
            }
            break;
        }

        // Snippet (`result__snippet` in DDG HTML, `result-snippet` in DDG Lite).
        if matches!(tag_name.as_str(), "a" | "div" | "span" | "td" | "p")
            && let Some(ref cls) = class_attr
            && (has_class_token(cls, "result__snippet") || has_class_token(cls, "result-snippet"))
        {
            if let Some((close_start, close_end)) = find_closing_tag(after_tag, &tag_name) {
                let inner = &after_tag[..close_start];
                cursor = &after_tag[close_end..];
                if let Some(last) = hits.last_mut()
                    && last.snippet.is_empty()
                {
                    last.snippet = clean_text(inner, MAX_SNIPPET_CHARS);
                }
                if hits.len() >= max_results && hits.last().is_some_and(|h| !h.snippet.is_empty()) {
                    break;
                }
                continue;
            }
            break;
        }

        cursor = after_tag;
    }

    hits
}

/// Parses Brave Search API JSON (`web.results[]`).
pub fn parse_brave_json(bytes: &[u8], max_results: usize) -> Result<Vec<SearchHit>, String> {
    let val: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid Brave Search JSON: {e}"))?;
    let Some(items) = val
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if hits.len() >= max_results {
            break;
        }
        let Some(raw_url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let Ok(parsed_url) = parse_and_check_url_syntax(raw_url) else {
            continue;
        };
        let url_str: String = parsed_url.into();
        if !seen.insert(url_str.clone()) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, MAX_TITLE_CHARS))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let snippet_raw = item
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                item.get("extra_snippets")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
            })
            .unwrap_or_default();
        hits.push(SearchHit {
            title,
            url: url_str,
            snippet: clean_text(snippet_raw, MAX_SNIPPET_CHARS),
        });
    }
    Ok(hits)
}

/// Parses Tavily Search API JSON (`results[]`).
pub fn parse_tavily_json(bytes: &[u8], max_results: usize) -> Result<Vec<SearchHit>, String> {
    let val: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid Tavily Search JSON: {e}"))?;
    let Some(items) = val.get("results").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if hits.len() >= max_results {
            break;
        }
        let Some(raw_url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let Ok(parsed_url) = parse_and_check_url_syntax(raw_url) else {
            continue;
        };
        let url_str: String = parsed_url.into();
        if !seen.insert(url_str.clone()) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, MAX_TITLE_CHARS))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let snippet_raw = item
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        hits.push(SearchHit {
            title,
            url: url_str,
            snippet: clean_text(snippet_raw, MAX_SNIPPET_CHARS),
        });
    }
    Ok(hits)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    struct StaticKeys(HashMap<String, String>);

    impl StaticKeys {
        fn empty() -> Arc<Self> {
            Arc::new(Self(HashMap::new()))
        }

        fn with(pairs: &[(&str, &str)]) -> Arc<Self> {
            Arc::new(Self(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
            ))
        }
    }

    impl SearchKeyProvider for StaticKeys {
        fn get_key(&self, name: &str) -> Option<String> {
            self.0
                .get(name)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedReq {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        payload: Option<Value>,
        form_body: Option<String>,
    }

    struct FakeHttp {
        recorded: Mutex<Vec<RecordedReq>>,
        responses: Mutex<std::collections::VecDeque<Result<SearchHttpResponse, String>>>,
        fallback_response: SearchHttpResponse,
    }

    impl FakeHttp {
        fn ok(content_type: &str, body: impl Into<Vec<u8>>) -> Arc<Self> {
            Arc::new(Self {
                recorded: Mutex::new(Vec::new()),
                responses: Mutex::new(std::collections::VecDeque::new()),
                fallback_response: SearchHttpResponse {
                    status: 200,
                    content_type: content_type.into(),
                    body: body.into(),
                    truncated: false,
                },
            })
        }

        fn sequence(items: Vec<Result<SearchHttpResponse, String>>) -> Arc<Self> {
            Arc::new(Self {
                recorded: Mutex::new(Vec::new()),
                responses: Mutex::new(items.into()),
                fallback_response: SearchHttpResponse {
                    status: 200,
                    content_type: "text/html".into(),
                    body: Vec::new(),
                    truncated: false,
                },
            })
        }

        fn next_response(&self) -> Result<SearchHttpResponse, String> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(self.fallback_response.clone()))
        }
    }

    impl SearchHttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            _deadline: Instant,
        ) -> Result<SearchHttpResponse, String> {
            self.recorded.lock().unwrap().push(RecordedReq {
                method: "GET".into(),
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                payload: None,
                form_body: None,
            });
            self.next_response()
        }

        fn post_json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            payload: &Value,
            _deadline: Instant,
        ) -> Result<SearchHttpResponse, String> {
            self.recorded.lock().unwrap().push(RecordedReq {
                method: "POST".into(),
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                payload: Some(payload.clone()),
                form_body: None,
            });
            self.next_response()
        }

        fn post_form(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            form_body: &str,
            _deadline: Instant,
        ) -> Result<SearchHttpResponse, String> {
            self.recorded.lock().unwrap().push(RecordedReq {
                method: "POST_FORM".into(),
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).into(), (*v).into()))
                    .collect(),
                payload: None,
                form_body: Some(form_body.to_string()),
            });
            self.next_response()
        }
    }

    fn ctx(trust: Trust) -> ToolContext {
        ToolContext {
            bundle_id: "b".into(),
            session_id: "s".into(),
            trust,
            approved: false,
            subagent_depth: 0,
        }
    }

    fn call(tools: &WebSearchTools, trust: Trust, input: Value) -> ToolOutcome {
        tools.execute(
            &ToolCall {
                id: "ws-1".into(),
                name: "web_search".into(),
                input,
            },
            &ctx(trust),
        )
    }

    #[test]
    fn trust_gate_allows_friend_and_family_and_denies_stranger_and_acquaintance() {
        let fake = FakeHttp::ok(
            "text/html",
            r#"<div class="result"><a class="result__a" href="https://rust-lang.org/">Rust</a><a class="result__snippet">Systems language</a></div>"#,
        );
        let tools = WebSearchTools::new()
            .with_http_client(fake)
            .with_key_provider(StaticKeys::empty());

        for low in [Trust::Stranger, Trust::Acquaintance] {
            let out = call(&tools, low, json!({"query": "rust"}));
            assert!(out.is_error, "expected denial for {low:?}");
            assert!(
                out.content.contains("requires Friend or Family trust"),
                "{}",
                out.content
            );
        }

        for high in [Trust::Friend, Trust::Family] {
            let out = call(&tools, high, json!({"query": "rust"}));
            assert!(
                !out.is_error,
                "expected success for {high:?}: {}",
                out.content
            );
            let parsed: WebSearchResponse = serde_json::from_str(&out.content).unwrap();
            assert_eq!(parsed.backend, SearchBackend::Duckduckgo);
            assert_eq!(parsed.result_count, 1);
            assert_eq!(parsed.results[0].url, "https://rust-lang.org/");
        }
    }

    #[test]
    fn ddg_redirect_url_unwrapping_handles_all_forms_and_rejects_ads_and_bad_schemes() {
        assert_eq!(
            unwrap_ddg_url(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2Fch01.html&amp;rut=abc123"
            ),
            Some("https://doc.rust-lang.org/book/ch01.html".into())
        );
        assert_eq!(
            unwrap_ddg_url("/l/?uddg=https%3A%2F%2Fsqlite.org%2Ffts5.html&rut=xyz"),
            Some("https://sqlite.org/fts5.html".into())
        );
        assert_eq!(
            unwrap_ddg_url(
                "https://duckduckgo.com/l/?kh=-1&uddg=http%3A%2F%2Fexample.com%2Fa%3Fb%3D1%26c%3D2"
            ),
            Some("http://example.com/a?b=1&c=2".into())
        );
        assert_eq!(
            unwrap_ddg_url("https://crates.io/crates/rusqlite"),
            Some("https://crates.io/crates/rusqlite".into())
        );

        // Sponsored ad links and unsafe schemes are rejected.
        assert_eq!(
            unwrap_ddg_url("https://duckduckgo.com/y.js?ad_domain=spam.example"),
            None
        );
        assert_eq!(unwrap_ddg_url("/y.js?foo=bar"), None);
        assert_eq!(unwrap_ddg_url("javascript:alert(1)"), None);
        assert_eq!(unwrap_ddg_url("file:///etc/passwd"), None);
        assert_eq!(unwrap_ddg_url("/l/?uddg=javascript%3Aalert(1)"), None);
        assert_eq!(
            unwrap_ddg_url("/l/?uddg=https%3A%2F%2Fuser%3Apass%40example.com%2F"),
            None
        );
        assert_eq!(unwrap_ddg_url(""), None);
    }

    #[test]
    fn ddg_html_parser_extracts_results_skips_ads_deduplicates_and_handles_lite_markup() {
        let html = r#"
        <!doctype html>
        <html>
        <head><title>DuckDuckGo</title><script>var x = '<a class="result__a" href="https://fake.invalid">Ignored</a>';</script></head>
        <body>
            <!-- <a class="result__a" href="https://comment.invalid">Commented</a> -->
            <div class="result result--ad results_links_ad">
                <a class="result__a" href="https://duckduckgo.com/y.js?ad_provider=test">Sponsored Ad</a>
                <a class="result__snippet">Buy widgets today!</a>
            </div>
            <div class="result results_links web-result">
                <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fsqlite.org%2Ffts5.html&amp;rut=1">SQLite <b>FTS5</b> Extension &amp; BM25</a>
                <a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fsqlite.org%2Ffts5.html">Full-text search with <b>BM25</b> ranking &amp; porter stemming.</a>
            </div>
            <div class="result results_links web-result">
                <a href="/l/?uddg=https%3A%2F%2Fsqlite.org%2Ffts5.html" class="result__a">Duplicate URL ignored</a>
                <a class="result__snippet">Should not appear</a>
            </div>
            <div class="result results_links web-result">
                <a href='/l/?uddg=https%3A%2F%2Fdocs.rs%2Frusqlite%2Flatest' class='result-link'>rusqlite — Rust Docs</a>
                <td class='result-snippet'>Ergonomic wrapper for SQLite with bundled FTS5 support&#39;s API.</td>
            </div>
            <div class="result results_links web-result">
                <a class="result__a" href="https://example.org/third">Third Result</a>
                <div class="result__snippet">Capped when max_results=2.</div>
            </div>
        </body>
        </html>
        "#;

        let hits = parse_ddg_html(html, 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "SQLite FTS5 Extension & BM25");
        assert_eq!(hits[0].url, "https://sqlite.org/fts5.html");
        assert_eq!(
            hits[0].snippet,
            "Full-text search with BM25 ranking & porter stemming."
        );
        assert_eq!(hits[1].title, "rusqlite — Rust Docs");
        assert_eq!(hits[1].url, "https://docs.rs/rusqlite/latest");
        assert_eq!(
            hits[1].snippet,
            "Ergonomic wrapper for SQLite with bundled FTS5 support's API."
        );
    }

    #[test]
    fn ddg_html_parser_tolerates_empty_and_malformed_truncated_html() {
        assert!(parse_ddg_html("", 5).is_empty());
        assert!(parse_ddg_html("   \n\t  ", 5).is_empty());
        assert!(parse_ddg_html("<div>no results here</div>", 5).is_empty());
        assert!(parse_ddg_html("<a class=\"result__a\" href=\"https://ex.com\"", 5).is_empty());
        assert!(parse_ddg_html("<!-- unterminated comment <a class='result__a'>", 5).is_empty());
        assert!(
            parse_ddg_html("<a class=\"result__a\" href=\"https://ex.com\">Unclosed", 5).is_empty()
        );

        // Partial valid first result followed by truncated second result still returns first hit.
        let partial = r#"
            <a class="result__a" href="https://example.com/ok">Good Hit</a>
            <a class="result__snippet">Clean snippet</a>
            <a class="result__a" href="https://example.com/broken">Truncated"#;
        let hits = parse_ddg_html(partial, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Good Hit");
        assert_eq!(hits[0].snippet, "Clean snippet");
    }

    #[test]
    fn brave_and_tavily_key_upgrades_and_site_filter_work_offline() {
        // Brave takes precedence when BRAVE_SEARCH_API_KEY is present.
        let brave_body = json!({
            "web": {
                "results": [
                    {
                        "title": "<b>Rust</b> 2024 Edition",
                        "url": "https://doc.rust-lang.org/edition-guide/",
                        "description": "Guide to &amp; features of Rust 2024."
                    }
                ]
            }
        })
        .to_string();
        let fake_brave = FakeHttp::ok("application/json", brave_body);
        let brave_tools = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake_brave) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::with(&[
                (ENV_BRAVE_SEARCH_API_KEY, "brave-test-key"),
                (ENV_TAVILY_API_KEY, "tavily-test-key"),
            ]));

        let out = call(
            &brave_tools,
            Trust::Friend,
            json!({"query": "rust 2024", "max_results": 3, "site": "https://doc.rust-lang.org/"}),
        );
        assert!(!out.is_error, "{}", out.content);
        let parsed: WebSearchResponse = serde_json::from_str(&out.content).unwrap();
        assert_eq!(parsed.backend, SearchBackend::Brave);
        assert_eq!(parsed.site.as_deref(), Some("doc.rust-lang.org"));
        assert_eq!(parsed.effective_query, "rust 2024 site:doc.rust-lang.org");
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.results[0].title, "Rust 2024 Edition");
        assert_eq!(
            parsed.results[0].snippet,
            "Guide to & features of Rust 2024."
        );
        let reqs = fake_brave.recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].url.contains("count=3"), "{}", reqs[0].url);
        assert!(
            reqs[0]
                .headers
                .iter()
                .any(|(k, v)| k == "X-Subscription-Token" && v == "brave-test-key")
        );

        // Tavily activates when only TAVILY_API_KEY is present.
        let tavily_body = json!({
            "results": [
                {
                    "title": "SQLite FTS5",
                    "url": "https://sqlite.org/fts5.html",
                    "content": "FTS5 provides BM25 ranking."
                }
            ]
        })
        .to_string();
        let fake_tavily = FakeHttp::ok("application/json", tavily_body);
        let tavily_tools = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake_tavily) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::with(&[(ENV_TAVILY_API_KEY, "tavily-key-99")]));

        let out2 = call(
            &tavily_tools,
            Trust::Family,
            json!({"query": "fts5 bm25", "max_results": 99, "site": "sqlite.org"}),
        );
        assert!(!out2.is_error, "{}", out2.content);
        let parsed2: WebSearchResponse = serde_json::from_str(&out2.content).unwrap();
        assert_eq!(parsed2.backend, SearchBackend::Tavily);
        assert_eq!(parsed2.results.len(), 1);
        let treqs = fake_tavily.recorded.lock().unwrap();
        assert_eq!(treqs[0].method, "POST");
        let payload = treqs[0].payload.as_ref().unwrap();
        assert_eq!(payload["max_results"], 10); // capped at MAX_RESULTS_CAP
        assert_eq!(payload["include_domains"], json!(["sqlite.org"]));
    }

    #[test]
    fn ssrf_safe_http_client_blocks_loopback_by_default_and_enforces_response_cap() {
        // Default client refuses loopback/private URLs.
        let strict = SsrfSafeHttpClient::new();
        let err = strict
            .get(
                "http://127.0.0.1:8080/search",
                &[],
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_err();
        assert!(err.contains("private, local, or non-routable"), "{err}");

        // Loopback mock server verifying response cap & end-to-end DDG GET flow.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let big_html = format!(
            "<a class=\"result__a\" href=\"/l/?uddg=https%3A%2F%2Fexample.com%2F1\">First</a>\
             <a class=\"result__snippet\">Short</a>{}",
            " ".repeat(2048)
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                big_html.len(),
                big_html
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut client = SsrfSafeHttpClient::new();
        client.allow_loopback = true;
        client.max_bytes = 512;
        let resp = client
            .get(
                &format!("http://{addr}/html/?q=test"),
                &[("User-Agent", "test")],
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        handle.join().unwrap();
        assert_eq!(resp.status, 200);
        assert!(resp.truncated);
        assert_eq!(resp.body.len(), 512);
        let hits = parse_ddg_html(&String::from_utf8_lossy(&resp.body), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://example.com/1");
    }

    #[test]
    fn input_validation_rejects_empty_query_zero_max_results_and_bad_site() {
        let tools = WebSearchTools::new()
            .with_http_client(FakeHttp::ok("text/html", ""))
            .with_key_provider(StaticKeys::empty());
        assert!(call(&tools, Trust::Friend, json!({"query": "   "})).is_error);
        assert!(
            call(
                &tools,
                Trust::Friend,
                json!({"query": "ok", "max_results": 0})
            )
            .is_error
        );
        assert!(
            call(
                &tools,
                Trust::Friend,
                json!({"query": "ok", "site": "bad site"})
            )
            .is_error
        );
    }

    #[test]
    fn ddg_posts_form_encoded_body_with_referer_and_origin() {
        let html = r#"<div class="result"><a class="result__a" href="https://rust-lang.org/">Rust</a><a class="result__snippet">Systems language</a></div>"#;
        let fake = FakeHttp::ok("text/html", html);
        let tools = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::empty());

        let out = call(
            &tools,
            Trust::Friend,
            json!({"query": "rust & cargo", "max_results": 5}),
        );
        assert!(!out.is_error, "{}", out.content);
        let reqs = fake.recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST_FORM");
        assert_eq!(reqs[0].url, DDG_HTML_ENDPOINT);
        assert_eq!(
            reqs[0].form_body.as_deref(),
            Some("q=rust+%26+cargo&b=&kl=us-en")
        );
        assert!(
            reqs[0]
                .headers
                .iter()
                .any(|(k, v)| k == "Referer" && v == "https://html.duckduckgo.com/")
        );
        assert!(
            reqs[0]
                .headers
                .iter()
                .any(|(k, v)| k == "Origin" && v == "https://html.duckduckgo.com")
        );
    }

    #[test]
    fn ddg_http_202_challenge_falls_back_to_lite_and_errors_if_both_challenged() {
        // 1. HTML returns HTTP 202 challenge -> falls back to Lite POST and parses Lite hits.
        let lite_html = r#"<table><tr><td><a class="result-link" href="/l/?uddg=https%3A%2F%2Fdocs.rs%2F">Docs.rs</a></td></tr><tr><td class="result-snippet">Rust crate documentation.</td></tr></table>"#;
        let fake_fallback = FakeHttp::sequence(vec![
            Ok(SearchHttpResponse {
                status: 202,
                content_type: "text/html".into(),
                body: b"<html><body>Unfortunately, bots use DuckDuckGo too.</body></html>".to_vec(),
                truncated: false,
            }),
            Ok(SearchHttpResponse {
                status: 200,
                content_type: "text/html".into(),
                body: lite_html.as_bytes().to_vec(),
                truncated: false,
            }),
        ]);
        let tools = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake_fallback) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::empty());

        let out = call(&tools, Trust::Friend, json!({"query": "rust docs"}));
        assert!(!out.is_error, "{}", out.content);
        let parsed: WebSearchResponse = serde_json::from_str(&out.content).unwrap();
        assert_eq!(parsed.backend, SearchBackend::Duckduckgo);
        assert_eq!(parsed.result_count, 1);
        assert_eq!(parsed.results[0].url, "https://docs.rs/");
        let reqs = fake_fallback.recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].url, DDG_HTML_ENDPOINT);
        assert_eq!(reqs[1].url, DDG_LITE_ENDPOINT);
        assert_eq!(reqs[1].method, "POST_FORM");
        assert_eq!(reqs[1].form_body.as_deref(), Some("q=rust+docs&kl=us-en"));
        assert!(
            reqs[1]
                .headers
                .iter()
                .any(|(k, v)| k == "Referer" && v == "https://lite.duckduckgo.com/")
        );

        // 2. Both HTML (202) and Lite (202) challenged -> clear error mentioning bot challenge
        //    and Brave/Tavily key configuration (never silently returning result_count: 0).
        let fake_both = FakeHttp::sequence(vec![
            Ok(SearchHttpResponse {
                status: 202,
                content_type: "text/html".into(),
                body: b"<html><div class=\"anomaly-modal\">challenge</div></html>".to_vec(),
                truncated: false,
            }),
            Ok(SearchHttpResponse {
                status: 202,
                content_type: "text/html".into(),
                body: b"<html><form id=\"challenge-form\">captcha</form></html>".to_vec(),
                truncated: false,
            }),
        ]);
        let tools_both = WebSearchTools::new()
            .with_http_client(fake_both)
            .with_key_provider(StaticKeys::empty());
        let err = call(&tools_both, Trust::Friend, json!({"query": "rust"}));
        assert!(
            err.is_error,
            "expected challenge error, got: {}",
            err.content
        );
        assert!(err.content.contains("bot challenge"), "{}", err.content);
        assert!(
            err.content.contains(ENV_BRAVE_SEARCH_API_KEY)
                && err.content.contains(ENV_TAVILY_API_KEY),
            "{}",
            err.content
        );

        // 3. HTTP 200 anomaly/CAPTCHA page with 0 hits also triggers Lite fallback.
        let fake_captcha_200 = FakeHttp::sequence(vec![
            Ok(SearchHttpResponse {
                status: 200,
                content_type: "text/html".into(),
                body: b"<html><body><script src=\"/anomaly.js\"></script></body></html>".to_vec(),
                truncated: false,
            }),
            Ok(SearchHttpResponse {
                status: 200,
                content_type: "text/html".into(),
                body: lite_html.as_bytes().to_vec(),
                truncated: false,
            }),
        ]);
        let tools_cap = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake_captcha_200) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::empty());
        let ok_cap = call(&tools_cap, Trust::Friend, json!({"query": "rust"}));
        assert!(!ok_cap.is_error, "{}", ok_cap.content);
        assert_eq!(fake_captcha_200.recorded.lock().unwrap().len(), 2);

        // 4. HTML POST rejected outright (HTTP 403 as Err from post_form) still
        //    falls back to Lite instead of failing the whole search.
        let fake_403 = FakeHttp::sequence(vec![
            Err("HTTP 403 posting form to search endpoint".into()),
            Ok(SearchHttpResponse {
                status: 200,
                content_type: "text/html".into(),
                body: lite_html.as_bytes().to_vec(),
                truncated: false,
            }),
        ]);
        let tools_403 = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake_403) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::empty());
        let ok_403 = call(&tools_403, Trust::Friend, json!({"query": "rust"}));
        assert!(!ok_403.is_error, "{}", ok_403.content);
        let parsed_403: WebSearchResponse = serde_json::from_str(&ok_403.content).unwrap();
        assert_eq!(parsed_403.result_count, 1);
        {
            let reqs = fake_403.recorded.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[1].url, DDG_LITE_ENDPOINT);
        }

        // 5. Both endpoints reject with 403 -> clear error naming both failures and the keys.
        let fake_403_both = FakeHttp::sequence(vec![
            Err("HTTP 403 posting form to search endpoint".into()),
            Err("HTTP 403 posting form to search endpoint".into()),
        ]);
        let tools_403_both = WebSearchTools::new()
            .with_http_client(fake_403_both)
            .with_key_provider(StaticKeys::empty());
        let err_403 = call(&tools_403_both, Trust::Friend, json!({"query": "rust"}));
        assert!(err_403.is_error, "{}", err_403.content);
        assert!(err_403.content.contains("HTTP 403"), "{}", err_403.content);
        assert!(
            err_403.content.contains("Lite fallback failed"),
            "{}",
            err_403.content
        );
        assert!(
            err_403.content.contains(ENV_BRAVE_SEARCH_API_KEY),
            "{}",
            err_403.content
        );
    }

    #[test]
    fn ssrf_safe_http_client_post_form_sends_form_content_type_and_body_and_blocks_loopback() {
        let strict = SsrfSafeHttpClient::new();
        let err = strict
            .post_form(
                "http://127.0.0.1:8080/html/",
                &[],
                "q=test&b=&kl=us-en",
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap_err();
        assert!(err.contains("private, local, or non-routable"), "{err}");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_srv = Arc::clone(&captured);
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut raw = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
                raw.push_str(&line);
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let mut body_buf = vec![0u8; content_len];
            let _ = std::io::Read::read_exact(&mut reader, &mut body_buf);
            raw.push_str(&String::from_utf8_lossy(&body_buf));
            *captured_srv.lock().unwrap() = raw;

            let body = "<html>challenge</html>";
            let resp = format!(
                "HTTP/1.1 202 Accepted\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut client = SsrfSafeHttpClient::new();
        client.allow_loopback = true;
        let resp = client
            .post_form(
                &format!("http://{addr}/html/"),
                &[
                    ("Referer", "https://html.duckduckgo.com/"),
                    ("Origin", "https://html.duckduckgo.com"),
                ],
                "q=hello+world&b=&kl=us-en",
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        handle.join().unwrap();
        assert_eq!(resp.status, 202);
        let req_text = captured.lock().unwrap();
        assert!(req_text.starts_with("POST /html/ HTTP/1.1"), "{req_text}");
        assert!(
            req_text
                .to_ascii_lowercase()
                .contains("content-type: application/x-www-form-urlencoded"),
            "{req_text}"
        );
        assert!(
            req_text.ends_with("q=hello+world&b=&kl=us-en"),
            "{req_text}"
        );
    }
}
