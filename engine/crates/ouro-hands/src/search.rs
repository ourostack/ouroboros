//! SSRF-hardened `web_search` tool for open-ended web discovery.
//!
//! Security & operational properties:
//! - Requires `Trust::Friend` or `Trust::Family` (refuses `Stranger` and `Acquaintance`).
//! - Reuses `crate::web`'s DNS-pinned SSRF guards on every request and redirect hop,
//!   enforcing a 20s timeout per backend and a 1 MiB response cap.
//! - Backends, tried in order until one answers: GitHub Copilot's hosted web search (through
//!   the agent's own `github-copilot` credential, via [`HostedSearch`]), Brave Search
//!   (`brave-search` key), Tavily (`tavily` key), then Wikipedia's keyless search API. A failed backend falls through to
//!   the next one and is named in the response's `notes`.
//! - Keys come from a [`SearchKeyProvider`]; the daemon reads them from the agent's provider
//!   credential store (`ouro-v2 auth --provider tavily --credential-stdin`).
//! - A search of amazon.com reads Amazon's own results page instead, under an `Agent/<name>`
//!   User-Agent as Amazon's Conditions of Use ask. When Amazon refuses, the answer says so and
//!   carries the plain search link; no other backend is asked for what Amazon declined to show.
//! - DuckDuckGo is not used: it answers automated requests with bot challenges.

use crate::amazon::{parse_amazon_results, search_terms as amazon_search_terms};
use crate::web::{
    PinnedResolver, agent_user_agent, decode_html_entities, parse_and_check_url_syntax,
    read_response_body, remaining_timeout, strip_all_tags, validate_and_resolve,
};
use ouro_core::panics;
use ouro_core::telemetry::Turn;
use ouro_core::{
    CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, given,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use url::Url;

pub const DEFAULT_MAX_RESULTS: usize = 5;
pub const MAX_RESULTS_CAP: usize = 10;
pub const MAX_SEARCH_RESPONSE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
pub const MAX_SEARCH_REDIRECTS: usize = 5;

const MAX_TITLE_CHARS: usize = 200;
const MAX_SNIPPET_CHARS: usize = 400;

const BRAVE_SEARCH_ENDPOINT: &str = "https://api.search.brave.com/res/v1/web/search";
const TAVILY_SEARCH_ENDPOINT: &str = "https://api.tavily.com/search";
const AMAZON_SEARCH_URL: &str = "https://www.amazon.com/s";
const WIKIPEDIA_API_ENDPOINT: &str = "https://en.wikipedia.org/w/api.php";
const WIKIPEDIA_ARTICLE_BASE: &str = "https://en.wikipedia.org/wiki/";

pub const ENV_BRAVE_SEARCH_API_KEY: &str = "BRAVE_SEARCH_API_KEY";
pub const ENV_TAVILY_API_KEY: &str = "TAVILY_API_KEY";

/// What a failed search tells the agent to do next.
const NEXT_STEPS: &str = "Next: open a known URL with fetch_url (for example https://en.wikipedia.org/wiki/<Topic> or the project's own docs). For full web search, give this agent a github-copilot credential, or have its person run `ouro connect search`, which takes a Tavily or Brave Search key.";

/// How often a search looks whether its turn still wants it.
// 20 ms: agent 2027-01-02, #6716, too short to notice; guess
const LOOK_EVERY: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchBackend {
    Copilot,
    Brave,
    Tavily,
    Wikipedia,
    Amazon,
}

impl SearchBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copilot => "copilot",
            Self::Brave => "brave",
            Self::Tavily => "tavily",
            Self::Wikipedia => "wikipedia",
            Self::Amazon => "amazon",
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
    /// Backends that were skipped or failed before `backend` answered, and caveats about it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// A search run by a model provider's own hosted search tool (GitHub Copilot's `web_search`).
/// Implemented in the daemon so `ouro-hands` stays independent of provider credentials.
pub trait HostedSearch: Send + Sync {
    /// Runs `query` (already carrying any `site:` filter) and returns up to `max_results` hits.
    fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchHit>, String>;
}

/// Resolves optional search API keys (`BRAVE_SEARCH_API_KEY`, `TAVILY_API_KEY`) without
/// coupling `ouro-hands` to `ouro-daemon`.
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
}

#[derive(Clone)]
pub struct WebSearchTools {
    http: Arc<dyn SearchHttpClient>,
    keys: Arc<dyn SearchKeyProvider>,
    hosted: Option<Arc<dyn HostedSearch>>,
    timeout: Duration,
    user_agent: String,
    brave_endpoint: String,
    tavily_endpoint: String,
    wikipedia_endpoint: String,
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
            hosted: None,
            timeout: DEFAULT_SEARCH_TIMEOUT,
            user_agent: agent_user_agent("ouro"),
            brave_endpoint: BRAVE_SEARCH_ENDPOINT.to_string(),
            tavily_endpoint: TAVILY_SEARCH_ENDPOINT.to_string(),
            wikipedia_endpoint: WIKIPEDIA_API_ENDPOINT.to_string(),
        }
    }

    pub fn with_key_provider(mut self, keys: Arc<dyn SearchKeyProvider>) -> Self {
        self.keys = keys;
        self
    }

    /// Names the agent in every request's User-Agent.
    pub fn with_agent_name(mut self, name: &str) -> Self {
        self.user_agent = agent_user_agent(name);
        self
    }

    /// Adds a provider-hosted search, tried before every keyed backend.
    pub fn with_hosted_search(mut self, hosted: Arc<dyn HostedSearch>) -> Self {
        self.hosted = Some(hosted);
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

    /// Tries Copilot, then Brave, then Tavily, then Wikipedia. Each backend that is skipped or fails is
    /// recorded; the first one that answers wins and carries those records as `notes`.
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
        if let Some(terms) = amazon_search_terms(trimmed_query, clean_site.as_deref()) {
            return self.search_amazon(trimmed_query, &terms, max_results);
        }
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

        let mut failures: Vec<String> = Vec::new();
        let mut answered: Option<(SearchBackend, Vec<SearchHit>)> = None;
        for backend in [
            SearchBackend::Copilot,
            SearchBackend::Brave,
            SearchBackend::Tavily,
            SearchBackend::Wikipedia,
        ] {
            let deadline = Instant::now() + self.timeout;
            let attempt = match backend {
                SearchBackend::Amazon => continue,
                SearchBackend::Copilot => match &self.hosted {
                    Some(hosted) => hosted
                        .search(&effective_query, max_results)
                        .map(|hits| clean_hosted_hits(hits, max_results)),
                    None => Err("no github-copilot credential".to_string()),
                },
                SearchBackend::Brave => self
                    .keys
                    .get_key(ENV_BRAVE_SEARCH_API_KEY)
                    .ok_or_else(|| "no brave-search key stored".to_string())
                    .and_then(|key| {
                        self.search_brave(&effective_query, max_results, &key, deadline)
                    }),
                SearchBackend::Tavily => self
                    .keys
                    .get_key(ENV_TAVILY_API_KEY)
                    .ok_or_else(|| "no tavily key stored".to_string())
                    .and_then(|key| {
                        self.search_tavily(
                            trimmed_query,
                            clean_site.as_deref(),
                            max_results,
                            &key,
                            deadline,
                        )
                    }),
                SearchBackend::Wikipedia => match clean_site.as_deref() {
                    Some(s) if !is_wikipedia_site(s) => Err(format!(
                        "skipped, the `site` filter `{s}` is not wikipedia.org"
                    )),
                    _ => self.search_wikipedia(trimmed_query, max_results, deadline),
                },
            };
            match attempt {
                Ok(hits) => {
                    answered = Some((backend, hits));
                    break;
                }
                Err(e) => failures.push(format!("{}: {e}", backend.as_str())),
            }
        }

        let Some((backend, results)) = answered else {
            return Err(format!(
                "web_search found no working backend ({}). {NEXT_STEPS}",
                failures.join("; ")
            ));
        };
        let mut notes = failures;
        if backend == SearchBackend::Wikipedia {
            notes.push(
                "wikipedia: keyless fallback that covers encyclopedia topics only; full web search needs a github-copilot credential, or a Tavily or Brave Search key saved with `ouro connect search`".into(),
            );
        }
        Ok(WebSearchResponse {
            query: trimmed_query.to_string(),
            effective_query,
            site: clean_site,
            backend,
            result_count: results.len(),
            results,
            notes,
        })
    }

    fn search_amazon(
        &self,
        query: &str,
        terms: &str,
        max_results: usize,
    ) -> Result<WebSearchResponse, String> {
        let link: String = Url::parse_with_params(AMAZON_SEARCH_URL, [("k", terms)])
            .map_err(|e| format!("invalid Amazon search URL: {e}"))?
            .into();
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "text/html"),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Accept-Encoding", "identity"),
        ];
        let read = self
            .http
            .get(&link, &headers, Instant::now() + self.timeout)
            .and_then(|page| {
                let html = String::from_utf8_lossy(&page.body);
                parse_amazon_results(&html, page.truncated, max_results)
            });
        let (results, note) = match read {
            Ok(hits) if hits.is_empty() => (
                hits,
                format!(
                    "amazon: only ads came back, so nothing matches. Try other words, or open {link}"
                ),
            ),
            Ok(hits) => (
                hits,
                format!(
                    "amazon: prices are what a signed-out visitor sees right now, and ads are left out. fetch_url a result for its details. All results: {link}"
                ),
            ),
            Err(e) => (
                vec![SearchHit {
                    title: format!("Amazon search: {terms}"),
                    url: link,
                    snippet: "Not read. Give the person this link to open themselves.".into(),
                }],
                format!(
                    "amazon: could not read the results ({e}). No products, prices or ratings are known from this search."
                ),
            ),
        };
        Ok(WebSearchResponse {
            query: query.to_string(),
            effective_query: terms.to_string(),
            site: Some("amazon.com".into()),
            backend: SearchBackend::Amazon,
            result_count: results.len(),
            results,
            notes: vec![note],
        })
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
            ("User-Agent", self.user_agent.as_str()),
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
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "application/json"),
        ];
        let resp = self
            .http
            .post_json(&self.tavily_endpoint, &headers, &payload, deadline)?;
        parse_tavily_json(&resp.body, max_results)
    }

    fn search_wikipedia(
        &self,
        query: &str,
        max_results: usize,
        deadline: Instant,
    ) -> Result<Vec<SearchHit>, String> {
        let mut url = Url::parse(&self.wikipedia_endpoint)
            .map_err(|e| format!("invalid Wikipedia endpoint: {e}"))?;
        let limit = max_results.to_string();
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("list", "search")
            .append_pair("srsearch", query)
            .append_pair("srlimit", &limit)
            .append_pair("format", "json")
            .append_pair("utf8", "1");
        let headers = [
            ("User-Agent", self.user_agent.as_str()),
            ("Accept", "application/json"),
            ("Accept-Encoding", "identity"),
        ];
        let resp = self.http.get(url.as_str(), &headers, deadline)?;
        parse_wikipedia_json(&resp.body, max_results)
    }

    fn run_search(&self, input: &Value) -> Result<String, String> {
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`query` (non-empty string) is required".to_string())?;
        let max_results = match given(input, "max_results") {
            None => DEFAULT_MAX_RESULTS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`max_results` must be a positive integer".to_string())?;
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
                "Search the public web. Needs Friend trust or higher.",
                json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {
                            "type": "string"
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_RESULTS_CAP,
                            "description": "Default 5."
                        },
                        "site": {
                            "type": "string",
                            "description": "Only this domain. `amazon.com` gives products with price and rating, not help pages."
                        }
                    }
                }),
            )
            .for_nothing()
            .for_web_lookup()
            .in_chat()
            .with_outside("web search results"),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "web_search" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        if let Err(why) = ctx.needs_friend("web_search") {
            return ToolOutcome::error(why);
        }
        match self.run_search(&call.input) {
            Ok(text) => ToolOutcome::ok(text),
            Err(err) => ToolOutcome::error(err),
        }
    }

    /// A site can take long to answer, and nothing stops the request to it. So that runs on a thread
    /// of its own, which a turn that no longer wants it leaves behind.
    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let (done, found) = channel();
        let (tools, turn) = (self.clone(), Turn::current());
        let (asks, as_who) = (call.clone(), ctx.clone());
        let search = move || {
            let _turn = Turn::enter(turn);
            // Caught here, since a panic that nothing catches ends the whole process.
            let _ = done.send(panics::catch(|| tools.execute(&asks, &as_who)));
        };
        let helper = std::thread::Builder::new().name("ouro-tool".into());
        if helper.spawn(search).is_err() {
            return self.execute(call, ctx);
        }
        loop {
            match found.recv_timeout(LOOK_EVERY) {
                Ok(Ok(outcome)) => return outcome,
                Ok(Err(why)) => std::panic::resume_unwind(Box::new(why)),
                Err(RecvTimeoutError::Timeout) if cancel.is_cancelled() => {
                    return ToolOutcome::error("cancelled");
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return ToolOutcome::error("the search ended with no answer");
                }
            }
        }
    }
}

/// Keeps hosted hits to public http(s) URLs with clean, bounded text.
fn clean_hosted_hits(hits: Vec<SearchHit>, max_results: usize) -> Vec<SearchHit> {
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter_map(|hit| {
            let url: String = parse_and_check_url_syntax(hit.url.trim()).ok()?.into();
            if !seen.insert(url.clone()) {
                return None;
            }
            let title = clean_text(&hit.title, MAX_TITLE_CHARS);
            Some(SearchHit {
                title: if title.is_empty() { url.clone() } else { title },
                url,
                snippet: clean_text(&hit.snippet, MAX_SNIPPET_CHARS),
            })
        })
        .take(max_results)
        .collect()
}

fn is_wikipedia_site(site: &str) -> bool {
    let host = site.split('/').next().unwrap_or(site).to_ascii_lowercase();
    host == "wikipedia.org" || host.ends_with(".wikipedia.org")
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

pub(crate) fn clean_text(raw: &str, max_chars: usize) -> String {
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

/// Parses Wikipedia search API JSON (`query.search[]`) into article links.
pub fn parse_wikipedia_json(bytes: &[u8], max_results: usize) -> Result<Vec<SearchHit>, String> {
    let val: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid Wikipedia JSON: {e}"))?;
    if let Some(info) = val
        .get("error")
        .and_then(|e| e.get("info"))
        .and_then(Value::as_str)
    {
        return Err(format!("Wikipedia API error: {info}"));
    }
    let Some(items) = val
        .get("query")
        .and_then(|q| q.get("search"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::new();
    for item in items.iter().take(max_results) {
        let Some(title) = item.get("title").and_then(Value::as_str) else {
            continue;
        };
        let title = title.trim();
        if title.is_empty() {
            continue;
        }
        let Ok(mut url) = Url::parse(WIKIPEDIA_ARTICLE_BASE) else {
            continue;
        };
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.pop_if_empty().push(&title.replace(' ', "_"));
        }
        let snippet_raw = item
            .get("snippet")
            .and_then(Value::as_str)
            .unwrap_or_default();
        hits.push(SearchHit {
            title: clean_text(title, MAX_TITLE_CHARS),
            url: url.into(),
            snippet: clean_text(snippet_raw, MAX_SNIPPET_CHARS),
        });
    }
    Ok(hits)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_core::Trust;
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
            action_key: None,
            room_bytes: None,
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

    fn json_resp(body: Value) -> Result<SearchHttpResponse, String> {
        Ok(SearchHttpResponse {
            status: 200,
            content_type: "application/json".into(),
            body: body.to_string().into_bytes(),
            truncated: false,
        })
    }

    fn wiki_body() -> Value {
        json!({"query": {"search": [
            {"title": "Rust (programming language)", "snippet": "<span class=\"searchmatch\">Rust</span> is a general-purpose &amp; fast language"},
            {"title": "AC/DC", "snippet": ""}
        ]}})
    }

    fn brave_body() -> Value {
        json!({"web": {"results": [
            {"title": "<b>Rust</b> 2024 Edition", "url": "https://doc.rust-lang.org/edition-guide/", "description": "Guide to &amp; features of Rust 2024."}
        ]}})
    }

    fn tavily_body() -> Value {
        json!({"results": [
            {"title": "SQLite FTS5", "url": "https://sqlite.org/fts5.html", "content": "FTS5 provides BM25 ranking."}
        ]})
    }

    fn tools_with(
        http: Vec<Result<SearchHttpResponse, String>>,
        keys: &[(&str, &str)],
    ) -> (WebSearchTools, Arc<FakeHttp>) {
        let fake = FakeHttp::sequence(http);
        let tools = WebSearchTools::new()
            .with_http_client(Arc::clone(&fake) as Arc<dyn SearchHttpClient>)
            .with_key_provider(StaticKeys::with(keys));
        (tools, fake)
    }

    fn parse(out: &ToolOutcome) -> WebSearchResponse {
        assert!(!out.is_error, "{}", out.content);
        serde_json::from_str(&out.content).unwrap()
    }

    #[test]
    fn trust_gate_allows_friend_and_family_and_denies_stranger_and_acquaintance() {
        let tools = WebSearchTools::new()
            .with_http_client(FakeHttp::ok("application/json", wiki_body().to_string()))
            .with_key_provider(StaticKeys::empty());
        for low in [Trust::Stranger, Trust::Acquaintance] {
            let out = call(&tools, low, json!({"query": "rust"}));
            assert!(out.is_error, "expected denial for {low:?}");
            assert!(out.content.contains("requires Friend or Family trust"));
        }
        for high in [Trust::Friend, Trust::Family] {
            let parsed = parse(&call(&tools, high, json!({"query": "rust"})));
            assert_eq!(parsed.backend, SearchBackend::Wikipedia);
        }
        let other = tools.execute(
            &ToolCall {
                id: "x".into(),
                name: "other".into(),
                input: json!({}),
            },
            &ctx(Trust::Family),
        );
        assert!(other.content.contains("unknown tool"));
        assert_eq!(tools.descriptors()[0].name, "web_search");
    }

    #[test]
    fn brave_wins_when_both_keys_are_stored() {
        let (tools, fake) = tools_with(
            vec![json_resp(brave_body())],
            &[
                (ENV_BRAVE_SEARCH_API_KEY, "brave-test-key"),
                (ENV_TAVILY_API_KEY, "tavily-test-key"),
            ],
        );
        let parsed = parse(&call(
            &tools,
            Trust::Friend,
            json!({"query": "rust 2024", "max_results": 3, "site": "https://doc.rust-lang.org/"}),
        ));
        assert_eq!(parsed.backend, SearchBackend::Brave);
        assert_eq!(parsed.notes, vec!["copilot: no github-copilot credential"]);
        assert_eq!(parsed.site.as_deref(), Some("doc.rust-lang.org"));
        assert_eq!(parsed.effective_query, "rust 2024 site:doc.rust-lang.org");
        assert_eq!(parsed.results[0].title, "Rust 2024 Edition");
        assert_eq!(
            parsed.results[0].snippet,
            "Guide to & features of Rust 2024."
        );
        let reqs = fake.recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].url.contains("count=3"), "{}", reqs[0].url);
        assert!(
            reqs[0]
                .headers
                .iter()
                .any(|(k, v)| k == "X-Subscription-Token" && v == "brave-test-key")
        );
    }

    #[test]
    fn tavily_is_used_when_only_a_tavily_key_is_stored() {
        let (tools, fake) = tools_with(
            vec![json_resp(tavily_body())],
            &[(ENV_TAVILY_API_KEY, "tavily-key-99")],
        );
        let parsed = parse(&call(
            &tools,
            Trust::Family,
            json!({"query": "fts5 bm25", "max_results": 99, "site": "sqlite.org/docs"}),
        ));
        assert_eq!(parsed.backend, SearchBackend::Tavily);
        assert_eq!(
            parsed.notes,
            vec![
                "copilot: no github-copilot credential",
                "brave: no brave-search key stored"
            ]
        );
        let reqs = fake.recorded.lock().unwrap();
        assert_eq!(reqs[0].method, "POST");
        let payload = reqs[0].payload.as_ref().unwrap();
        assert_eq!(payload["max_results"], 10);
        assert_eq!(payload["include_domains"], json!(["sqlite.org"]));
        assert_eq!(payload["query"], "fts5 bm25 site:sqlite.org/docs");
    }

    #[test]
    fn wikipedia_answers_when_no_key_is_stored() {
        let (tools, fake) = tools_with(vec![json_resp(wiki_body())], &[]);
        let parsed = parse(&call(&tools, Trust::Friend, json!({"query": "rust lang"})));
        assert_eq!(parsed.backend, SearchBackend::Wikipedia);
        assert_eq!(parsed.result_count, 2);
        assert_eq!(
            parsed.results[0].url,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(parsed.results[0].title, "Rust (programming language)");
        assert_eq!(
            parsed.results[0].snippet,
            "Rust is a general-purpose & fast language"
        );
        assert_eq!(
            parsed.results[1].url,
            "https://en.wikipedia.org/wiki/AC%2FDC"
        );
        assert_eq!(parsed.notes.len(), 4, "{:?}", parsed.notes);
        assert!(parsed.notes[3].contains("encyclopedia topics only"));
        let reqs = fake.recorded.lock().unwrap();
        assert!(reqs[0].url.starts_with(WIKIPEDIA_API_ENDPOINT));
        assert!(
            reqs[0].url.contains("srsearch=rust+lang"),
            "{}",
            reqs[0].url
        );
        assert!(reqs[0].url.contains("srlimit=5"));
        assert!(
            reqs[0]
                .headers
                .iter()
                .any(|(k, v)| k == "User-Agent" && v.contains("github.com/ourostack"))
        );
    }

    #[test]
    fn failed_keyed_backends_fall_through_in_order() {
        // Brave fails -> Tavily answers, with a note naming the Brave failure.
        let (tools, fake) = tools_with(
            vec![
                Err("HTTP 429 querying search endpoint".into()),
                json_resp(tavily_body()),
            ],
            &[(ENV_BRAVE_SEARCH_API_KEY, "b"), (ENV_TAVILY_API_KEY, "t")],
        );
        let parsed = parse(&call(&tools, Trust::Friend, json!({"query": "fts5"})));
        assert_eq!(parsed.backend, SearchBackend::Tavily);
        assert_eq!(parsed.notes[1], "brave: HTTP 429 querying search endpoint");
        assert_eq!(fake.recorded.lock().unwrap().len(), 2);

        // Tavily fails (bad JSON) -> Wikipedia answers.
        let (tools, _) = tools_with(
            vec![
                Ok(SearchHttpResponse {
                    status: 200,
                    content_type: "text/html".into(),
                    body: b"<html>oops".to_vec(),
                    truncated: false,
                }),
                json_resp(wiki_body()),
            ],
            &[(ENV_TAVILY_API_KEY, "t")],
        );
        let parsed = parse(&call(&tools, Trust::Friend, json!({"query": "rust"})));
        assert_eq!(parsed.backend, SearchBackend::Wikipedia);
        assert!(parsed.notes[2].starts_with("tavily: invalid Tavily Search JSON"));
    }

    struct FakeHosted {
        result: Result<Vec<SearchHit>, String>,
        queries: Mutex<Vec<(String, usize)>>,
    }

    impl FakeHosted {
        fn new(result: Result<Vec<SearchHit>, String>) -> Arc<Self> {
            Arc::new(Self {
                result,
                queries: Mutex::new(Vec::new()),
            })
        }
    }

    impl HostedSearch for FakeHosted {
        fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchHit>, String> {
            self.queries
                .lock()
                .unwrap()
                .push((query.to_string(), max_results));
            self.result.clone()
        }
    }

    /// Says nothing for as long as the test holds the other end, and its turn ends meanwhile.
    struct Stuck(Mutex<std::sync::mpsc::Receiver<()>>, CancelToken);

    impl HostedSearch for Stuck {
        fn search(&self, _: &str, _: usize) -> Result<Vec<SearchHit>, String> {
            self.1.cancel();
            let _ = self.0.lock().unwrap().recv();
            Err("let go".into())
        }
    }

    /// The turn may have its answer another way by then (#6716).
    #[test]
    fn a_search_nobody_wants_any_more_is_left_behind() {
        let (hold, held) = channel();
        let turn = CancelToken::new();
        let stuck = Arc::new(Stuck(Mutex::new(held), turn.clone()));
        let (tools, _) = tools_with(vec![], &[]);
        let tools = tools.with_hosted_search(stuck);
        let asks = ToolCall {
            id: "s1".into(),
            name: "web_search".into(),
            input: json!({"query": "rust"}),
        };
        let out = tools.execute_cancellable(&asks, &ctx(Trust::Friend), &turn);
        assert!(out.is_error);
        drop(hold);
    }

    /// Panics, saying whether that is caught on its thread.
    #[derive(Debug)]
    struct Breaks;

    impl HostedSearch for Breaks {
        fn search(&self, _: &str, _: usize) -> Result<Vec<SearchHit>, String> {
            panic!("caught: {}", panics::caught());
        }
    }

    #[test]
    fn a_search_that_panics_ends_only_the_call() {
        let (tools, _) = tools_with(vec![], &[]);
        let tools = tools.with_hosted_search(Arc::new(Breaks));
        let asks = ToolCall {
            id: "s1".into(),
            name: "web_search".into(),
            input: json!({"query": "rust"}),
        };
        let (who, turn) = (ctx(Trust::Friend), CancelToken::new());
        let ran = panics::catch(|| tools.execute_cancellable(&asks, &who, &turn));
        assert_eq!(ran.unwrap_err(), "caught: true");
    }

    fn hit(title: &str, url: &str, snippet: &str) -> SearchHit {
        SearchHit {
            title: title.into(),
            url: url.into(),
            snippet: snippet.into(),
        }
    }

    #[test]
    fn copilot_hosted_search_goes_first_and_its_hits_are_cleaned() {
        let hosted = FakeHosted::new(Ok(vec![
            hit("<b>Rust</b> &amp; you", "https://rust-lang.org/", "fast"),
            hit("dup", "https://rust-lang.org/", "again"),
            hit("bad", "javascript:alert(1)", ""),
            hit("", "https://docs.rs/", ""),
        ]));
        let (tools, fake) = tools_with(vec![], &[(ENV_TAVILY_API_KEY, "t")]);
        let tools = tools.with_hosted_search(Arc::clone(&hosted) as Arc<dyn HostedSearch>);
        let parsed = parse(&call(
            &tools,
            Trust::Friend,
            json!({"query": "rust", "site": "rust-lang.org", "max_results": 3}),
        ));
        assert_eq!(parsed.backend, SearchBackend::Copilot);
        assert!(parsed.notes.is_empty(), "{:?}", parsed.notes);
        assert_eq!(parsed.result_count, 2);
        assert_eq!(parsed.results[0].title, "Rust & you");
        assert_eq!(parsed.results[1].title, "https://docs.rs/");
        assert_eq!(
            hosted.queries.lock().unwrap().as_slice(),
            [("rust site:rust-lang.org".to_string(), 3)]
        );
        assert!(fake.recorded.lock().unwrap().is_empty());
        assert_eq!(SearchBackend::Copilot.as_str(), "copilot");
    }

    #[test]
    fn full_chain_runs_copilot_brave_tavily_wikipedia_then_errors() {
        let hosted = FakeHosted::new(Err("HTTP 503: down".into()));
        let keys = [(ENV_BRAVE_SEARCH_API_KEY, "b"), (ENV_TAVILY_API_KEY, "t")];
        let run = |http: Vec<Result<SearchHttpResponse, String>>| {
            let (tools, _) = tools_with(http, &keys);
            let tools = tools.with_hosted_search(Arc::clone(&hosted) as Arc<dyn HostedSearch>);
            call(&tools, Trust::Friend, json!({"query": "q"}))
        };

        let parsed = parse(&run(vec![json_resp(brave_body())]));
        assert_eq!(parsed.backend, SearchBackend::Brave);
        assert_eq!(parsed.notes, vec!["copilot: HTTP 503: down"]);

        let parsed = parse(&run(vec![Err("HTTP 500".into()), json_resp(tavily_body())]));
        assert_eq!(parsed.backend, SearchBackend::Tavily);

        let parsed = parse(&run(vec![
            Err("HTTP 500".into()),
            Err("HTTP 500".into()),
            json_resp(wiki_body()),
        ]));
        assert_eq!(parsed.backend, SearchBackend::Wikipedia);

        let out = run(vec![
            Err("HTTP 500".into()),
            Err("HTTP 500".into()),
            Err("HTTP 503".into()),
        ]);
        assert!(out.is_error);
        assert!(
            out.content.contains(
                "copilot: HTTP 503: down; brave: HTTP 500; tavily: HTTP 500; wikipedia: HTTP 503"
            ),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("github-copilot credential"),
            "{}",
            out.content
        );
    }

    #[test]
    fn all_backends_failing_says_what_to_do_next_without_leaking_keys() {
        let (tools, _) = tools_with(
            vec![
                Err("HTTP 401 querying search endpoint".into()),
                Err("HTTP 432 posting to search endpoint".into()),
                json_resp(json!({"error": {"info": "rate limited"}})),
            ],
            &[
                (ENV_BRAVE_SEARCH_API_KEY, "secret-brave"),
                (ENV_TAVILY_API_KEY, "secret-tavily"),
            ],
        );
        let out = call(&tools, Trust::Friend, json!({"query": "rust"}));
        assert!(out.is_error);
        let msg = &out.content;
        assert!(msg.contains("brave: HTTP 401"), "{msg}");
        assert!(msg.contains("tavily: HTTP 432"), "{msg}");
        assert!(
            msg.contains("wikipedia: Wikipedia API error: rate limited"),
            "{msg}"
        );
        assert!(msg.contains("fetch_url"), "{msg}");
        assert!(
            msg.contains("https://en.wikipedia.org/wiki/<Topic>"),
            "{msg}"
        );
        assert!(msg.contains("`ouro connect search`"), "{msg}");
        assert!(!msg.contains("secret-"), "{msg}");
    }

    #[test]
    fn site_filter_outside_wikipedia_skips_the_wikipedia_fallback() {
        let (tools, fake) = tools_with(vec![], &[]);
        let out = call(
            &tools,
            Trust::Friend,
            json!({"query": "rusqlite", "site": "docs.rs"}),
        );
        assert!(out.is_error);
        assert!(
            out.content.contains("no brave-search key stored"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("no tavily key stored"),
            "{}",
            out.content
        );
        assert!(
            out.content
                .contains("`site` filter `docs.rs` is not wikipedia.org"),
            "{}",
            out.content
        );
        assert!(fake.recorded.lock().unwrap().is_empty());

        let (tools, _) = tools_with(vec![json_resp(wiki_body())], &[]);
        let parsed = parse(&call(
            &tools,
            Trust::Friend,
            json!({"query": "rust", "site": "en.wikipedia.org"}),
        ));
        assert_eq!(parsed.backend, SearchBackend::Wikipedia);
    }

    fn amazon_card(asin: &str, title: &str, inner: &str) -> String {
        format!(
            "<div role=\"listitem\" data-asin=\"{asin}\" data-index=\"3\" data-component-type=\"s-search-result\"><div><h2><span>Acme</span></h2></div><h2 aria-label=\"x\"><span>{title}</span></h2>{inner}</div>"
        )
    }

    fn amazon_price(asin: &str, price: &str) -> String {
        format!(
            "<a href=\"/Some-Name/dp/{asin}/ref=sr_1_1\"><span class=\"a-price\" data-a-size=\"xl\"><span class=\"a-offscreen\">{price}</span></span></a>"
        )
    }

    fn html_resp(body: String) -> Result<SearchHttpResponse, String> {
        Ok(SearchHttpResponse {
            status: 200,
            content_type: "text/html".into(),
            body: body.into_bytes(),
            truncated: false,
        })
    }

    #[test]
    fn amazon_search_gives_products_without_ads_or_borrowed_prices() {
        let rated = "<a aria-label=\"4.7 out of 5 stars, rating details\"></a><a aria-label=\"93,551 ratings\"></a>";
        let page = [
            amazon_card(
                "B0AD000001",
                "An ad",
                &format!(
                    "<a class=\"puis-sponsored-label-text\"></a>{}",
                    amazon_price("B0AD000001", "$1.00")
                ),
            ),
            amazon_card(
                "B088NRLMPV",
                "Anker USB C &amp; Cable",
                &format!("{rated}{}", amazon_price("B088NRLMPV", "$9.99")),
            ),
            // Only the Kindle edition is priced, then a widget prices something else.
            amazon_card(
                "B003GRIVR8",
                "Dune, 1965",
                &format!(
                    "<a aria-label=\"1 rating\"></a>{}",
                    amazon_price("B00B7NPRY8", "$0.00")
                ),
            ),
            format!(
                "<div data-asin=\"\" data-index=\"5\">{}</div>",
                amazon_price("B0GSFH2Q35", "$219.99")
            ),
        ]
        .concat();
        // `site`, a full URL and an inline `site:` all reach Amazon, ahead of a hosted search.
        for input in [
            json!({"query": "usb-c cable", "site": "amazon.com"}),
            json!({"query": "usb-c cable", "site": "https://www.amazon.com/dp/"}),
            json!({"query": "usb-c cable site:amazon.com"}),
        ] {
            let hosted = FakeHosted::new(Ok(vec![]));
            let (tools, fake) = tools_with(vec![html_resp(page.clone())], &[]);
            let tools = tools
                .with_agent_name("Slug ger\r\n")
                .with_hosted_search(Arc::clone(&hosted) as Arc<dyn HostedSearch>);
            let parsed = parse(&call(&tools, Trust::Friend, input));
            assert_eq!(parsed.backend, SearchBackend::Amazon);
            assert_eq!(
                parsed.results,
                vec![
                    hit(
                        "Acme Anker USB C & Cable",
                        "https://www.amazon.com/dp/B088NRLMPV",
                        "$9.99 · 4.7 out of 5 stars · 93,551 ratings"
                    ),
                    hit(
                        "Acme Dune, 1965",
                        "https://www.amazon.com/dp/B003GRIVR8",
                        "no price shown · 1 rating"
                    ),
                ]
            );
            let reqs = fake.recorded.lock().unwrap();
            assert_eq!(reqs[0].url, "https://www.amazon.com/s?k=usb-c+cable");
            assert!(
                reqs[0]
                    .headers
                    .iter()
                    .any(|(k, v)| k == "User-Agent" && v.ends_with(" Agent/Slug-ger")),
                "{:?}",
                reqs[0].headers
            );
            assert!(hosted.queries.lock().unwrap().is_empty());
        }
        assert_eq!(SearchBackend::Amazon.as_str(), "amazon");
        for (query, site) in [
            ("cable", Some("amazon.com.evil.example")),
            ("cable", None),
            ("site:amazon.com", None),
        ] {
            assert_eq!(amazon_search_terms(query, site), None);
        }
    }

    #[test]
    fn amazon_refusals_are_said_plainly_and_leave_a_link_to_open() {
        for (response, reason) in [
            (Err("HTTP 503 querying search endpoint".into()), "HTTP 503"),
            (
                html_resp("<form action=\"/errors/validateCaptcha\">".into()),
                "CAPTCHA",
            ),
            (html_resp("<p>Something new</p>".into()), "no product list"),
        ] {
            // A stored key is not used to get round the refusal.
            let (tools, fake) = tools_with(vec![response], &[(ENV_TAVILY_API_KEY, "t")]);
            let parsed = parse(&call(
                &tools,
                Trust::Friend,
                json!({"query": "a&b", "site": "amazon.com"}),
            ));
            assert!(parsed.notes[0].contains(reason), "{:?}", parsed.notes);
            assert_eq!(parsed.results.len(), 1);
            assert_eq!(parsed.results[0].url, "https://www.amazon.com/s?k=a%26b");
            assert!(parsed.results[0].snippet.starts_with("Not read."));
            assert_eq!(fake.recorded.lock().unwrap().len(), 1);
        }

        let ad = amazon_card("B0AD000001", "An ad", "puis-sponsored-label-text");
        let (tools, _) = tools_with(vec![html_resp(ad.clone())], &[]);
        let parsed = parse(&call(
            &tools,
            Trust::Friend,
            json!({"query": "zxqv", "site": "amazon.com"}),
        ));
        assert!(parsed.results.is_empty());
        assert!(parsed.notes[0].contains("only ads"), "{:?}", parsed.notes);

        // A download that stopped early drops the card it cut through.
        let cut = ad + &amazon_card("B088NRLMPV", "Cut", "");
        let refused = parse_amazon_results(&cut, true, 5).unwrap_err();
        assert!(refused.contains("part of the page"), "{refused}");
    }

    #[test]
    fn wikipedia_parser_tolerates_missing_and_malformed_fields() {
        assert!(parse_wikipedia_json(b"not json", 5).is_err());
        assert!(parse_wikipedia_json(b"{}", 5).unwrap().is_empty());
        let body = json!({"query": {"search": [
            {"snippet": "no title"},
            {"title": "   "},
            {"title": "One"},
            {"title": "Two"}
        ]}})
        .to_string();
        let hits = parse_wikipedia_json(body.as_bytes(), 3).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://en.wikipedia.org/wiki/One");
        assert_eq!(hits[0].snippet, "");
        assert!(is_wikipedia_site("wikipedia.org"));
        assert!(is_wikipedia_site("de.wikipedia.org/wiki"));
        assert!(!is_wikipedia_site("notwikipedia.org"));
        assert_eq!(SearchBackend::Wikipedia.as_str(), "wikipedia");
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

        // Loopback mock server verifying response cap & end-to-end GET flow.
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
        assert!(String::from_utf8_lossy(&resp.body).starts_with("<a class="));
    }

    #[test]
    fn a_max_results_of_0_is_the_same_as_leaving_it_out() {
        let hosted = FakeHosted::new(Ok(vec![hit("Rust", "https://rust-lang.org/", "fast")]));
        let (tools, _) = tools_with(vec![], &[]);
        let tools = tools.with_hosted_search(Arc::clone(&hosted) as Arc<dyn HostedSearch>);
        for input in [
            json!({"query": "q", "max_results": 0}),
            json!({"query": "q"}),
        ] {
            assert!(!call(&tools, Trust::Friend, input).is_error);
        }
        let usual = ("q".to_string(), DEFAULT_MAX_RESULTS);
        assert_eq!(*hosted.queries.lock().unwrap(), [usual.clone(), usual]);
    }

    #[test]
    fn input_validation_rejects_empty_query_negative_max_results_and_bad_site() {
        let tools = WebSearchTools::new()
            .with_http_client(FakeHttp::ok("text/html", ""))
            .with_key_provider(StaticKeys::empty());
        assert!(call(&tools, Trust::Friend, json!({"query": "   "})).is_error);
        let negative = call(
            &tools,
            Trust::Friend,
            json!({"query": "ok", "max_results": -1}),
        );
        assert!(negative.is_error);
        assert!(
            negative
                .content
                .contains("`max_results` must be a positive integer"),
            "{}",
            negative.content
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
}
