//! Live `/models` discovery with a bounded TTL cache and per-field static fallback.

use crate::chat::OpenAiCompatConfig;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{
    anthropic_effort, anthropic_effort_levels, openai_effort, retry_after_hint_ms, send_checked,
    with_remaining_wait,
};
use ouro_core::exec::{Clock, DEFAULT_MAX_TOKENS, Effort, ModelError, ModelRequest};
use ouro_core::message::estimate_tokens;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

pub const DEFAULT_TTL_MS: u64 = 6 * 60 * 60 * 1000;
/// After a failed fetch, wait this long before asking again (so a dead endpoint is not hammered).
pub const FAILURE_BACKOFF_MS: u64 = 60 * 1000;
/// How long others wait for a listing one of them is reading before one of them asks again. As long
/// as a chat's request may be silent (Ari, #4823, 2026-12-28), so that its second request isn't
/// stuck behind the first.
const STUCK_MS: u64 = 30_000;
/// How soon a stuck listing is seen; a guess nobody can feel, not a limit.
const LOOK_EVERY: Duration = Duration::from_millis(10);
const MAX_MODELS: usize = 4096;
const BODY_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointFamily {
    ChatCompletions,
    Responses,
    Messages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldSource {
    Discovered,
    StaticFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Field<T> {
    pub value: T,
    pub source: FieldSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub context_window: Field<u32>,
    pub max_output_tokens: Field<u32>,
    pub vision: Field<bool>,
    pub reasoning_effort: Field<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_reasoning_efforts: Option<Vec<String>>,
    pub tool_calling: Field<bool>,
    pub endpoint: Field<EndpointFamily>,
}

impl ModelInfo {
    /// The effort a Copilot request for this model carries when it is `asked` for: `asked`, or the
    /// nearest below it that the model has. `None` when it carries none.
    pub(crate) fn effort(&self, asked: Effort) -> Option<String> {
        if !self.reasoning_effort.value {
            return None;
        }
        match (&self.supported_reasoning_efforts, self.endpoint.value) {
            (Some(levels), _) => negotiate_effort(asked, levels),
            (None, EndpointFamily::Messages) => Some(anthropic_effort(asked, &self.id).into()),
            (None, _) => Some(openai_effort(asked, &self.id).into()),
        }
    }

    /// Names of the fields currently served from the static table (for `provider status`).
    pub fn fallback_fields(&self) -> Vec<&'static str> {
        let flags = [
            ("context_window", self.context_window.source),
            ("max_output_tokens", self.max_output_tokens.source),
            ("vision", self.vision.source),
            ("reasoning_effort", self.reasoning_effort.source),
            ("tool_calling", self.tool_calling.source),
            ("endpoint", self.endpoint.source),
        ];
        flags
            .into_iter()
            .filter(|(_, s)| *s == FieldSource::StaticFallback)
            .map(|(n, _)| n)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticModel {
    pub prefix: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    pub vision: bool,
    pub reasoning_effort: bool,
    pub tool_calling: bool,
    pub endpoint: Option<EndpointFamily>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticTable {
    pub default: StaticModel,
    pub models: Vec<StaticModel>,
}

const STATIC_JSON: &str = include_str!("static_models.json");

pub fn static_table() -> &'static StaticTable {
    static TABLE: OnceLock<StaticTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        serde_json::from_str(STATIC_JSON).unwrap_or_else(|_| StaticTable {
            default: StaticModel {
                prefix: String::new(),
                context_window: 200_000,
                max_output_tokens: 16_384,
                vision: false,
                reasoning_effort: false,
                tool_calling: true,
                endpoint: None,
            },
            models: Vec::new(),
        })
    })
}

/// Longest-prefix match on the lowercased id (a `vendor/` prefix is ignored).
pub fn static_lookup(model: &str) -> &'static StaticModel {
    let id = model.to_ascii_lowercase();
    let id = id.rsplit('/').next().unwrap_or(&id);
    let table = static_table();
    table
        .models
        .iter()
        .filter(|m| id.starts_with(&m.prefix))
        .max_by_key(|m| m.prefix.len())
        .unwrap_or(&table.default)
}

/// The bytes of a request counted as one token when working out the room left for output.
// 3: slugger-mini-ouroboros-3921, 2026-12-30, fewer than the 4 the budget counts, since code and
// JSON pack tighter than prose; guess, not measured. A provider that finds the sum too big is asked
// again with the default limit (`wire::ask_with_room`), so a wrong guess costs one refused request.
const BYTES_PER_TOKEN: usize = 3;

/// The output token limit `req` is sent with. A limit the lane set wins, down to what the model can
/// write. With none set, it is all the model can write, as far as its context window has room beside
/// the prompt, and never below [`DEFAULT_MAX_TOKENS`] for want of room.
///
/// What it can write is what this route `discovered`, else the built-in table's figure. A listing
/// may be another provider's, so it never changes a limit the lane set; without one, a listing's
/// higher figure is tried, since a refusal of it is asked again (`wire::ask_with_room`). A model
/// nobody knows gets the default, or the lane's own number.
pub fn output_limit(req: &ModelRequest, discovered: Option<u32>) -> u32 {
    let entry = static_lookup(&req.model);
    let known = (!entry.prefix.is_empty()).then_some(entry.max_output_tokens);
    let most = discovered
        .or_else(|| match req.max_tokens {
            Some(_) => known,
            None => known.max(listed(&req.model).and_then(|d| d.max_output_tokens)),
        })
        .filter(|limit| *limit > 0);
    match (req.max_tokens, most) {
        (Some(asked), Some(most)) => asked.min(most).max(1),
        (Some(asked), None) => asked.max(1),
        (None, None) => DEFAULT_MAX_TOKENS,
        (None, Some(most)) => {
            let window = model_context_window(&req.model);
            let room = window.saturating_sub(prompt_bytes(req).div_ceil(BYTES_PER_TOKEN));
            let room = u32::try_from(room).unwrap_or(u32::MAX);
            most.min(room.max(DEFAULT_MAX_TOKENS))
        }
    }
}

/// How long a request's prompt is, with an image counted as the tokens it stands for and not as
/// its bytes, and without the tools a turn has only the names of.
fn prompt_bytes(req: &ModelRequest) -> usize {
    let system: usize = req.system.iter().map(|s| s.text.len()).sum();
    let tools: usize = req
        .tools
        .iter()
        .filter(|t| !t.defer_loading)
        .map(|t| t.name.len() + t.description.len() + t.input_schema.to_string().len())
        .sum();
    // It counts four bytes to a token.
    system + tools + estimate_tokens(&req.messages).saturating_mul(4)
}

/// Returns the model's context window: what a live provider listing in this process said of it,
/// else the static catalog (200k default), so a model no table knows yet gets its provider's.
pub fn model_context_window(model: &str) -> usize {
    if let Some(window) = listed(model).and_then(|d| d.context_window) {
        return window as usize;
    }
    static_lookup(model).context_window as usize
}

/// Returns whether `model` takes a reasoning effort: what a live provider listing in this process
/// said of it, else false for a known static-catalog entry without it; unknown models return
/// true so provider config decides.
pub fn model_supports_effort(model: &str) -> bool {
    if let Some(effort) = listed(model).and_then(|d| d.reasoning_effort) {
        return effort;
    }
    let entry = static_lookup(model);
    if !entry.prefix.is_empty() {
        entry.reasoning_effort
    } else {
        true
    }
}

/// Why a model takes no effort it was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoEffort {
    /// No effort reaches it.
    NoSetting,
    /// It has these levels, all above the one asked for.
    NoneSoLow(Vec<String>),
    /// Copilot's listing hasn't been read, and only that says what the model takes.
    NotRead,
}

/// The level `model` works at when `provider`, as `agent.json` names it, is `asked` for an effort:
/// `asked`, or the nearest below it that the model has. It is what that provider's next request
/// carries, so each arm asks what the provider's own adapter asks.
pub fn effort_taken(provider: &str, model: &str, asked: Effort) -> Result<String, NoEffort> {
    let level = match provider {
        "github-copilot" | "copilot" => {
            let listed = listings().lock().unwrap_or_else(|e| e.into_inner());
            return copilot_effort(&listed, model, asked);
        }
        "minimax" if !OpenAiCompatConfig::minimax("", None).send_reasoning_effort => None,
        "openai" | "openai-compat" | "openai-codex" | "minimax" => {
            model_supports_effort(model).then(|| openai_effort(asked, model))
        }
        _ => match anthropic_effort_levels(model) {
            Some([]) => None,
            None if !model_supports_effort(model) => None,
            _ => Some(anthropic_effort(asked, model)),
        },
    };
    level.map(str::to_string).ok_or(NoEffort::NoSetting)
}

/// [`effort_taken`] on Copilot, by what `listed` has of its listing.
fn copilot_effort(
    listed: &HashMap<String, Discovered>,
    model: &str,
    asked: Effort,
) -> Result<String, NoEffort> {
    let own = format!("{COPILOT}/");
    if !listed.keys().any(|key| key.starts_with(&own)) {
        return Err(NoEffort::NotRead);
    }
    let found = listed.get(&format!("{own}{model}"));
    let found = found.cloned().unwrap_or_default();
    let info = resolved(model, found, EndpointFamily::ChatCompletions);
    info.effort(asked).ok_or_else(|| {
        let mut levels = info.supported_reasoning_efforts.unwrap_or_default();
        levels.retain(|level| Effort::parse(level).is_some());
        if info.reasoning_effort.value && !levels.is_empty() {
            NoEffort::NoneSoLow(levels)
        } else {
            NoEffort::NoSetting
        }
    })
}

/// How Copilot's [`ModelCatalog`] names its provider.
pub(crate) const COPILOT: &str = "copilot";

/// What the live listings this process has read said of each model, by lowercased id without a
/// `vendor/` prefix; the newest listing to name a model wins. Each is also kept as
/// `<provider>/<id>`, as that provider listed it.
fn listings() -> &'static Mutex<HashMap<String, Discovered>> {
    static LISTED: OnceLock<Mutex<HashMap<String, Discovered>>> = OnceLock::new();
    LISTED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn listing_key(model: &str) -> String {
    let id = model.to_ascii_lowercase();
    id.rsplit('/').next().unwrap_or(&id).to_string()
}

fn listed(model: &str) -> Option<Discovered> {
    listings()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&listing_key(model))
        .cloned()
}

fn remember_listing(provider: &str, models: &HashMap<String, Discovered>) {
    let mut listed = listings().lock().unwrap_or_else(|e| e.into_inner());
    for (id, found) in models {
        listed.insert(listing_key(id), found.clone());
        listed.insert(format!("{provider}/{id}"), found.clone());
    }
}

/// Negotiates a desired [`Effort`] against a provider-advertised list of supported effort
/// strings, stepping down to the highest supported level at or below `desired` if needed.
pub fn negotiate_effort(desired: Effort, supported: &[String]) -> Option<String> {
    if supported.is_empty() {
        return None;
    }
    let ladder: &[&str] = match desired {
        Effort::Max => &["max", "xhigh", "high", "medium", "low"],
        Effort::Xhigh => &["xhigh", "high", "medium", "low"],
        Effort::High => &["high", "medium", "low"],
        Effort::Medium => &["medium", "low"],
        Effort::Low => &["low"],
    };
    for candidate in ladder {
        if let Some(exact) = supported.iter().find(|s| s.eq_ignore_ascii_case(candidate)) {
            return Some(exact.clone());
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Discovered {
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    vision: Option<bool>,
    reasoning_effort: Option<bool>,
    supported_reasoning_efforts: Option<Vec<String>>,
    tool_calling: Option<bool>,
    endpoint: Option<EndpointFamily>,
    /// Who made it, when the listing says and it is no experiment.
    maker: Option<String>,
    /// How the listing ranks it for a chat with tools: 2 powerful, 1 versatile, 0 neither.
    strength: u8,
}

fn first_u32(item: &Value, pointers: &[&str]) -> Option<u32> {
    pointers.iter().find_map(|p| {
        item.pointer(p)
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .and_then(|n| u32::try_from(n).ok())
    })
}

fn flag(item: &Value, pointer: &str) -> Option<bool> {
    match item.pointer(pointer)? {
        Value::Bool(b) => Some(*b),
        Value::Array(a) => Some(!a.is_empty()),
        _ => None,
    }
}

fn first_flag(item: &Value, pointers: &[&str]) -> Option<bool> {
    pointers.iter().find_map(|p| flag(item, p))
}

fn array_has(item: &Value, pointer: &str, needle: &str) -> Option<bool> {
    let a = item.pointer(pointer)?.as_array()?;
    Some(a.iter().any(|v| v.as_str() == Some(needle)))
}

fn endpoint_of(path: &str) -> Option<EndpointFamily> {
    let p = path.trim_end_matches('/');
    if p.ends_with("/chat/completions") {
        Some(EndpointFamily::ChatCompletions)
    } else if p.ends_with("/responses") {
        Some(EndpointFamily::Responses)
    } else if p.ends_with("/messages") {
        Some(EndpointFamily::Messages)
    } else {
        None
    }
}

fn parse_model(item: &Value, preference: &[EndpointFamily]) -> Discovered {
    let endpoint = item
        .get("supported_endpoints")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter_map(endpoint_of)
                .collect::<Vec<_>>()
        })
        .and_then(|supported| preference.iter().copied().find(|p| supported.contains(p)));
    let vision = first_flag(
        item,
        &[
            "/capabilities/supports/vision",
            "/capabilities/vision",
            "/capabilities/image_input/supported",
            "/supports_vision",
        ],
    )
    .or_else(|| array_has(item, "/architecture/input_modalities", "image"))
    .or_else(|| {
        item.pointer("/capabilities/limits/vision")
            .map(|v| v.is_object())
    });
    let supported_reasoning_efforts = item
        .pointer("/capabilities/supports/reasoning_effort")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
    Discovered {
        maker: (item["vendor"].as_str())
            .filter(|v| !v.is_empty() && *v != "Experimental")
            .map(str::to_string),
        strength: match item["model_picker_category"].as_str() {
            // One its owner hasn't been given, or nobody may pick, isn't offered in its own right.
            _ if item["model_picker_enabled"] != true
                || item["policy"]["state"] == "disabled"
                || flag(item, "/capabilities/supports/tool_calls") != Some(true) =>
            {
                0
            }
            Some("powerful") => 2,
            Some("versatile") => 1,
            _ => 0,
        },
        context_window: first_u32(
            item,
            &[
                "/capabilities/limits/max_context_window_tokens",
                "/context_window",
                "/context_length",
                "/max_input_tokens",
                "/top_provider/context_length",
            ],
        ),
        max_output_tokens: first_u32(
            item,
            &[
                "/capabilities/limits/max_output_tokens",
                "/max_output_tokens",
                "/max_completion_tokens",
                "/max_tokens",
                "/top_provider/max_completion_tokens",
            ],
        ),
        vision,
        reasoning_effort: first_flag(
            item,
            &[
                "/capabilities/supports/reasoning_effort",
                "/capabilities/thinking/supported",
                "/supports_reasoning",
            ],
        )
        .or_else(|| array_has(item, "/supported_parameters", "reasoning")),
        supported_reasoning_efforts,
        tool_calling: first_flag(
            item,
            &[
                "/capabilities/supports/tool_calls",
                "/supports_function_calling",
                "/supports_tools",
            ],
        )
        .or_else(|| array_has(item, "/supported_parameters", "tools")),
        endpoint,
    }
}

fn parse_listing(body: &Value, preference: &[EndpointFamily]) -> HashMap<String, Discovered> {
    let items = body
        .get("data")
        .or_else(|| body.get("models"))
        .unwrap_or(body)
        .as_array();
    let mut out = HashMap::new();
    for item in items.into_iter().flatten().take(MAX_MODELS) {
        if let Some(id) = item.get("id").and_then(Value::as_str) {
            out.insert(id.to_string(), parse_model(item, preference));
        }
    }
    out
}

#[derive(Default)]
struct State {
    models: HashMap<String, Discovered>,
    fetched_at: Option<u64>,
    last_failure: Option<(u64, ModelError)>,
    /// Since when the newest listing is being read.
    reading: Option<u64>,
    /// How many were read or are being read.
    reads: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CatalogStatus {
    pub provider: String,
    pub has_discovery: bool,
    pub discovered_models: usize,
    pub fetched_at_ms: Option<u64>,
    pub last_error: Option<String>,
    /// True when the cached listing is older than the TTL (or was never fetched).
    pub expired: bool,
}

pub struct ModelCatalog {
    provider: String,
    discovery: Mutex<Option<DiscoveryConfig>>,
    default_endpoint: EndpointFamily,
    transport: Arc<dyn HttpTransport>,
    clock: Arc<dyn Clock>,
    ttl_ms: u64,
    routes_requests: bool,
    preference: Vec<EndpointFamily>,
    state: Mutex<State>,
    read: Condvar,
}

impl ModelCatalog {
    pub fn new(
        provider: &str,
        discovery: Option<DiscoveryConfig>,
        default_endpoint: EndpointFamily,
        transport: Arc<dyn HttpTransport>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            provider: provider.into(),
            discovery: Mutex::new(discovery),
            default_endpoint,
            transport,
            clock,
            ttl_ms: DEFAULT_TTL_MS,
            routes_requests: false,
            preference: vec![
                EndpointFamily::Messages,
                EndpointFamily::Responses,
                EndpointFamily::ChatCompletions,
            ],
            state: Mutex::new(State::default()),
            read: Condvar::new(),
        }
    }

    /// Updates the discovery endpoint and headers (e.g. after a Copilot token exchange).
    pub fn update_discovery(&self, discovery: DiscoveryConfig) {
        *self.discovery.lock().unwrap_or_else(|e| e.into_inner()) = Some(discovery);
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.ttl_ms = ttl_ms;
        self
    }

    /// Metadata reads share the same discovery deadline as requests routed by this catalog.
    pub(crate) fn for_routing(mut self) -> Self {
        self.routes_requests = true;
        self
    }

    /// Order in which a model's discovered `supported_endpoints` are picked.
    pub fn with_endpoint_preference(mut self, preference: Vec<EndpointFamily>) -> Self {
        self.preference = preference;
        self
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The state once nobody is reading a listing, or once the one being read is stuck.
    fn settled(&self) -> MutexGuard<'_, State> {
        let mut state = self.state();
        while let Some(since) = state.reading
            && self.clock.now_ms().saturating_sub(since) < STUCK_MS
        {
            let woken = self.read.wait_timeout(state, LOOK_EVERY);
            state = woken.unwrap_or_else(|e| e.into_inner()).0;
        }
        state
    }

    /// Reads the listing without holding the state, so a stuck one stops nobody else.
    fn fetch<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
    ) -> (MutexGuard<'a, State>, Result<usize, ModelError>) {
        let now = self.clock.now_ms();
        state.reads += 1;
        let this = state.reads;
        state.reading = Some(now);
        drop(state);
        let result = self.fetch_listing();
        let mut state = self.state();
        let newest = state.reads == this;
        if newest {
            state.reading = None;
            self.read.notify_all();
        }
        let result = match result {
            Ok(models) => {
                let n = models.len();
                // A stuck one can come back after a newer one did.
                if state.fetched_at.is_none_or(|at| at <= now) {
                    remember_listing(&self.provider, &models);
                    state.models = models;
                    state.fetched_at = Some(now);
                    state.last_failure = None;
                }
                Ok(n)
            }
            Err(e) => {
                if newest {
                    state.last_failure = Some((self.clock.now_ms(), e.clone()));
                }
                Err(e)
            }
        };
        (state, result)
    }

    fn fetch_listing(&self) -> Result<HashMap<String, Discovered>, ModelError> {
        let d = self
            .discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(d) = d else {
            return Err(ModelError::Invalid(format!(
                "{} has no model discovery endpoint",
                self.provider
            )));
        };
        let resp = send_checked(self.transport.as_ref(), HttpRequest::get(&d.url, d.headers))?;
        let text = resp.read_body_capped(BODY_LIMIT);
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| ModelError::Invalid(format!("/models returned invalid JSON: {e}")))?;
        Ok(parse_listing(&body, &self.preference))
    }

    /// Forces a re-fetch (the `ouro provider refresh` path); returns the number of models listed.
    pub fn refresh(&self) -> Result<usize, ModelError> {
        self.fetch(self.settled()).1
    }

    /// Tests a backup sign-in without publishing its models to the active lanes' catalog.
    pub fn lists_models(&self) -> Result<bool, ModelError> {
        Ok(self.fetch_listing()?.keys().any(|id| !id.trim().is_empty()))
    }

    /// Asks `/models` now: the URL it asked and the ids it lists, sorted. What `doctor` checks a
    /// lane's model against.
    pub fn offered(&self) -> Result<(String, Vec<String>), ModelError> {
        let (state, read) = self.fetch(self.settled());
        read?;
        let url = self
            .discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|d| d.url.clone())
            .unwrap_or_default();
        let mut ids: Vec<String> = state.models.keys().cloned().collect();
        ids.sort();
        Ok((url, ids))
    }

    fn has_discovery(&self) -> bool {
        self.discovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The state with a new enough listing, or with what kept this from reading one.
    fn fresh(&self) -> (MutexGuard<'_, State>, Result<(), ModelError>) {
        let state = self.settled();
        if !self.has_discovery() {
            return (state, Ok(()));
        }
        let now = self.clock.now_ms();
        let fresh = state
            .fetched_at
            .is_some_and(|t| now.saturating_sub(t) < self.ttl_ms);
        let backing_off = state.last_failure.as_ref().is_some_and(|(at, error)| {
            let requested = if self.routes_requests {
                retry_after_hint_ms(error).unwrap_or(0)
            } else {
                0
            };
            now.saturating_sub(*at) < FAILURE_BACKOFF_MS.max(requested)
        });
        if fresh || backing_off {
            return (state, Ok(()));
        }
        let (state, read) = self.fetch(state);
        (state, read.map(drop))
    }

    /// Metadata for `model`: every field the provider reported is `Discovered`; omitted fields,
    /// unlisted models and failed fetches fall back to the static table per field.
    pub fn info(&self, model: &str) -> ModelInfo {
        let (state, _) = self.fresh();
        self.resolve(model, &state)
    }

    /// A failed listing must not turn the provider default into a guessed route. A request
    /// `beside_another` reads no listing for a route that is known already: the other one may be
    /// stuck on that very reading.
    pub(crate) fn routing_info(
        &self,
        model: &str,
        beside_another: bool,
    ) -> Result<ModelInfo, ModelError> {
        let listed = |state: &State| {
            state
                .models
                .get(model)
                .is_some_and(|d| d.endpoint.is_some())
        };
        let missing_route =
            |state: &State| !listed(state) && static_lookup(model).endpoint.is_none();
        let state = self.state();
        if beside_another && !missing_route(&state) {
            return Ok(self.resolve(model, &state));
        }
        drop(state);
        let mut state = self.settled();
        if state.reading.is_some() && !missing_route(&state) {
            return Ok(self.resolve(model, &state));
        }
        if missing_route(&state)
            && let Some((at, error)) = &state.last_failure
        {
            if !self.has_discovery() {
                return Ok(self.resolve(model, &state));
            }
            let elapsed = self.clock.now_ms().saturating_sub(*at);
            // The caller already backs off. A positive Retry-After sets one shared
            // deadline, so a short wait can recover and a long wait isn't restarted.
            if let Some(wait) = retry_after_hint_ms(error).filter(|ms| *ms > 0) {
                if elapsed < wait {
                    return Err(with_remaining_wait(error, wait - elapsed));
                }
            } else if elapsed < FAILURE_BACKOFF_MS {
                return Err(error.clone());
            }
            // A forced refresh can fail while the old listing is fresh but lacks this route.
            let read;
            (state, read) = self.fetch(state);
            read?;
        } else {
            drop(state);
            let read;
            (state, read) = self.fresh();
            if missing_route(&state) {
                read?;
                if let Some((_, error)) = &state.last_failure {
                    return Err(error.clone());
                }
            }
        }
        Ok(self.resolve(model, &state))
    }

    fn resolve(&self, model: &str, state: &State) -> ModelInfo {
        let discovered = state.models.get(model).cloned().unwrap_or_default();
        resolved(model, discovered, self.default_endpoint)
    }

    /// Every listed model resolved through `info`, sorted by id.
    pub fn list(&self) -> Vec<ModelInfo> {
        let mut ids: Vec<String> = {
            let (state, _) = self.fresh();
            state.models.keys().cloned().collect()
        };
        ids.sort();
        ids.iter().map(|id| self.info(id)).collect()
    }

    /// What the last listing offers, without asking for a new one. `None` before there is one.
    pub(crate) fn known_models(&self) -> Option<Vec<crate::refusal_fallback::Offered>> {
        let state = self.state();
        let offer = |(id, found): (&String, &Discovered)| crate::refusal_fallback::Offered {
            id: id.clone(),
            maker: found.maker.clone(),
            strength: found.strength,
        };
        let models: Vec<_> = state.models.iter().map(offer).collect();
        (!models.is_empty()).then_some(models)
    }

    pub fn status(&self) -> CatalogStatus {
        let state = self.state();
        let now = self.clock.now_ms();
        CatalogStatus {
            provider: self.provider.clone(),
            has_discovery: self.has_discovery(),
            discovered_models: state.models.len(),
            fetched_at_ms: state.fetched_at,
            last_error: state.last_failure.as_ref().map(|(_, e)| e.to_string()),
            expired: state
                .fetched_at
                .is_none_or(|t| now.saturating_sub(t) >= self.ttl_ms),
        }
    }
}

/// What `discovered` says of `model`, with the static table for each field it leaves out.
fn resolved(model: &str, discovered: Discovered, default_endpoint: EndpointFamily) -> ModelInfo {
    fn pick<T: Copy>(found: Option<T>, fallback: T) -> Field<T> {
        match found {
            Some(value) => Field {
                value,
                source: FieldSource::Discovered,
            },
            None => Field {
                value: fallback,
                source: FieldSource::StaticFallback,
            },
        }
    }
    let fallback = static_lookup(model);
    ModelInfo {
        id: model.to_string(),
        context_window: pick(discovered.context_window, fallback.context_window),
        max_output_tokens: pick(discovered.max_output_tokens, fallback.max_output_tokens),
        vision: pick(discovered.vision, fallback.vision),
        reasoning_effort: pick(discovered.reasoning_effort, fallback.reasoning_effort),
        supported_reasoning_efforts: discovered.supported_reasoning_efforts,
        tool_calling: pick(discovered.tool_calling, fallback.tool_calling),
        endpoint: pick(
            discovered.endpoint,
            fallback.endpoint.unwrap_or(default_endpoint),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_says_nothing_of_a_models_effort_before_its_listing_is_read() {
        let mut listed = HashMap::from([("gpt-5".to_string(), Discovered::default())]);
        let high = |listed: &_, model| copilot_effort(listed, model, Effort::High);
        assert_eq!(high(&listed, "gpt-5"), Err(NoEffort::NotRead));
        let levels = |levels: &[&str]| Discovered {
            reasoning_effort: Some(true),
            supported_reasoning_efforts: Some(levels.iter().map(|l| l.to_string()).collect()),
            ..Discovered::default()
        };
        listed.insert("copilot/gpt-5".into(), levels(&["low", "medium"]));
        listed.insert("copilot/odd".into(), levels(&["minimal"]));
        assert_eq!(high(&listed, "gpt-5").as_deref(), Ok("medium"));
        assert_eq!(high(&listed, "odd"), Err(NoEffort::NoSetting));
    }

    #[test]
    fn static_table_schema_is_complete_and_sane() {
        let raw: Value = serde_json::from_str(STATIC_JSON).unwrap();
        let mut entries: Vec<&Value> = raw["models"].as_array().unwrap().iter().collect();
        entries.push(&raw["default"]);
        for e in &entries {
            let keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
            for required in [
                "prefix",
                "context_window",
                "max_output_tokens",
                "vision",
                "reasoning_effort",
                "tool_calling",
                "endpoint",
            ] {
                assert!(keys.contains(&required), "{e} lacks {required}");
            }
        }
        let table: StaticTable = serde_json::from_str(STATIC_JSON).unwrap();
        assert_eq!(table.default.prefix, "");
        let mut seen = std::collections::HashSet::new();
        for m in table.models.iter().chain(std::iter::once(&table.default)) {
            assert!(
                seen.insert(m.prefix.clone()),
                "duplicate prefix {}",
                m.prefix
            );
            assert!(m.prefix == m.prefix.to_ascii_lowercase());
            assert!(
                (1_000..=10_000_000).contains(&m.context_window),
                "{}",
                m.prefix
            );
            assert!(m.max_output_tokens >= 256, "{}", m.prefix);
            assert!(m.max_output_tokens <= m.context_window, "{}", m.prefix);
        }
        assert!(table.models.iter().all(|m| !m.prefix.is_empty()));
    }

    #[test]
    fn static_lookup_longest_prefix_and_default() {
        assert_eq!(static_lookup("gpt-5-codex-mini").prefix, "gpt-5-codex");
        assert_eq!(static_lookup("GPT-5.1").prefix, "gpt-5");
        assert_eq!(
            static_lookup("vendor/claude-sonnet-4.5").prefix,
            "claude-sonnet-4"
        );
        assert_eq!(static_lookup("totally-new-model").prefix, "");
        assert_eq!(
            static_lookup("gpt-5-codex").endpoint,
            Some(EndpointFamily::Responses)
        );
        let neon = static_lookup("gemini-4-neon");
        assert_eq!(neon.prefix, "gemini-4-neon");
        assert_eq!(neon.context_window, 1_048_576);
        assert_eq!(neon.max_output_tokens, 65_536);
        assert!(neon.vision);
        assert!(neon.reasoning_effort);
        assert!(neon.tool_calling);
        assert_eq!(neon.endpoint, Some(EndpointFamily::ChatCompletions));
        assert_eq!(static_lookup("gemini-4-argon").prefix, "gemini-4");
    }

    #[test]
    fn a_model_no_table_knows_gets_the_window_and_effort_its_listing_gives() {
        use crate::transport::{FakeResponse, FakeTransport};
        let id = "zz-brand-new-model-9";
        assert_eq!(model_context_window(id), 200_000);
        assert!(model_supports_effort(id));
        let t = Arc::new(FakeTransport::new());
        t.push(FakeResponse::json(
            200,
            &serde_json::json!({"data": [{"id": id, "capabilities": {
                "limits": {"max_context_window_tokens": 777_000},
                "supports": {"reasoning_effort": []},
            }}]}),
        ));
        let catalog = ModelCatalog::new(
            "test",
            Some(DiscoveryConfig {
                url: "https://api.test/models".into(),
                headers: vec![],
            }),
            EndpointFamily::ChatCompletions,
            t,
            Arc::new(ouro_core::exec::ManualClock::new(0)),
        );
        assert_eq!(catalog.refresh().unwrap(), 1);
        assert_eq!(model_context_window(id), 777_000);
        assert_eq!(model_context_window("vendor/ZZ-Brand-New-Model-9"), 777_000);
        assert!(!model_supports_effort(id));
        assert_eq!(model_context_window("totally-new-model"), 200_000);
    }
}
