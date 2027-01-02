//! Anthropic Messages API (`/v1/messages`) adapter: streaming SSE, lossless thinking replay,
//! explicit cache breakpoints and `defer_loading`. The Copilot `messages` route reuses it.

use crate::catalog::{self, negotiate_effort, output_limit};
use crate::media::{self, MediaRef};
use crate::sse::SseEvent;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{
    DecodedStream, Decoder, Refusal, ThinkingShape, anthropic_effort, anthropic_effort_levels,
    anthropic_effort_needs_beta, anthropic_thinking_shape, ask_with_room, call_input, effort_for,
    join_url, map_stream_error, parse_json, send_to_model,
};
use ouro_core::exec::{
    CancelToken, Clock, DEFAULT_MAX_TOKENS, Effort, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason, Usage,
};
use ouro_core::message::{CacheControl, ContentBlock, Message, Role};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

/// Provider label stamped on thinking blocks; only these are replayed to Anthropic.
pub const THINKING_PROVIDER: &str = "anthropic";
const MAX_BREAKPOINTS: usize = 4;
/// The smallest `thinking.budget_tokens` the Messages API accepts.
const MIN_THINKING_BUDGET: u32 = 1024;
/// The beta Opus 4.5 needs before it accepts `output_config.effort` (GA from 4.6 on).
const EFFORT_BETA: &str = "effort-2025-11-24";

#[derive(Clone)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: String,
    pub version: String,
    /// Sent as `anthropic-beta` (comma-joined) when non-empty, e.g. for tool search.
    pub betas: Vec<String>,
}

impl AnthropicConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: "https://api.anthropic.com".into(),
            api_key: api_key.into(),
            version: "2023-06-01".into(),
            betas: Vec::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .field("version", &self.version)
            .field("betas", &self.betas)
            .finish()
    }
}

pub struct AnthropicProvider {
    config: AnthropicConfig,
    transport: Arc<dyn HttpTransport>,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    pub fn model_catalog(&self, clock: Arc<dyn Clock>) -> crate::catalog::ModelCatalog {
        crate::catalog::ModelCatalog::new(
            "anthropic",
            Some(crate::catalog::DiscoveryConfig {
                url: join_url(
                    &self.config.base_url,
                    "/v1/models",
                    &[("limit".into(), "1000".into())],
                ),
                headers: self.headers(),
            }),
            crate::catalog::EndpointFamily::Messages,
            self.transport.clone(),
            clock,
        )
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![
            ("x-api-key".into(), self.config.api_key.clone()),
            ("anthropic-version".into(), self.config.version.clone()),
        ];
        if !self.config.betas.is_empty() {
            h.push(("anthropic-beta".into(), self.config.betas.join(",")));
        }
        h
    }
}

impl ModelExecutor for AnthropicProvider {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        cancel.skip_model_call();
        let asked = &*request.for_its_fallback()?;
        let answer = run(
            self.transport.as_ref(),
            &join_url(&self.config.base_url, "/v1/messages", &[]),
            &self.headers(),
            asked,
            cancel,
        );
        // Not looked up: a model this key can't use is told by the one try it gets.
        crate::refusal_fallback::naming_fallback(answer, request, None, cancel)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AnthropicOptions {
    pub max_output_tokens_limit: Option<u32>,
    pub allow_effort: Option<bool>,
    pub supported_efforts: Option<Vec<String>>,
}

fn attempt(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    options: &AnthropicOptions,
    cancel: &CancelToken,
) -> Result<ModelStream, Refusal> {
    let body = build_body_with_options(request, options)?;
    let mut h = headers.to_vec();
    if body.pointer("/output_config/effort").is_some()
        && anthropic_effort_needs_beta(&request.model)
    {
        add_beta(&mut h, EFFORT_BETA);
    }
    h.push(("accept".into(), "text/event-stream".into()));
    let call = cancel.dispatch_model(&request.model, None, None);
    let resp = send_to_model(transport, HttpRequest::post_json(url, h, &body), cancel)?;
    let stream = DecodedStream::boxed(
        resp.body,
        AnthropicDecoder {
            report: call.report(),
            ..Default::default()
        },
        cancel.clone(),
    );
    Ok(call.stream(stream))
}

/// Adds `beta` to the request's `anthropic-beta` list (creating the header if needed) unless
/// it is already there.
fn add_beta(headers: &mut Vec<(String, String)>, beta: &str) {
    match headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
    {
        Some((_, v)) if v.split(',').any(|b| b.trim() == beta) => {}
        Some((_, v)) if v.trim().is_empty() => *v = beta.to_string(),
        Some((_, v)) => {
            v.push(',');
            v.push_str(beta);
        }
        None => headers.push(("anthropic-beta".into(), beta.into())),
    }
}

/// Sends the request. A refused one comes back as [`ModelError::InvalidRequest`] for the turn
/// to repair and send once more (see [`ModelRequest::repaired`]).
pub(crate) fn run(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    run_with_options(
        transport,
        url,
        headers,
        request,
        &AnthropicOptions::default(),
        cancel,
    )
}

pub(crate) fn run_with_options(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    options: &AnthropicOptions,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    if cancel.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    ask_with_room(request, options.max_output_tokens_limit, |request| {
        attempt(transport, url, headers, request, options, cancel)
    })
}

fn cache_json(cc: &CacheControl) -> Value {
    json!({ "type": cc.kind })
}

fn text_block(text: &str, cc: Option<&CacheControl>) -> Value {
    let mut b = json!({ "type": "text", "text": text });
    if let Some(cc) = cc {
        b["cache_control"] = cache_json(cc);
    }
    b
}

fn image_block(handle: &str, mime_type: &str) -> Result<Value, ModelError> {
    Ok(match media::resolve(handle, mime_type)? {
        MediaRef::Base64 { mime, data } => json!({
            "type": "image",
            "source": { "type": "base64", "media_type": mime, "data": data }
        }),
        MediaRef::Url(url) => json!({
            "type": "image",
            "source": { "type": "url", "url": url }
        }),
    })
}

fn convert_message(
    index: usize,
    message: &Message,
    dropped: &HashSet<(usize, usize)>,
    deferred: &HashSet<&str>,
) -> Result<Option<Value>, ModelError> {
    let mut blocks: Vec<Value> = Vec::new();
    for (bi, block) in message.content.iter().enumerate() {
        let keep_cc = |cc: &Option<CacheControl>| -> Option<CacheControl> {
            cc.clone().filter(|_| !dropped.contains(&(index, bi)))
        };
        match block {
            ContentBlock::Text {
                text,
                cache_control,
            } => blocks.push(text_block(text, keep_cc(cache_control).as_ref())),
            ContentBlock::ToolUse { id, name, input } => {
                blocks.push(json!({ "type": "tool_use", "id": id, "name": name, "input": input }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control,
                media,
                ..
            } => {
                let wire_content = if media.is_empty() {
                    json!(content)
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": content })];
                    for mb in media {
                        match mb {
                            ContentBlock::Media {
                                handle, mime_type, ..
                            } => parts.push(image_block(handle, mime_type)?),
                            ContentBlock::Text { text, .. } => {
                                parts.push(json!({ "type": "text", "text": text }));
                            }
                            ContentBlock::ToolReference { tool_name }
                                if !is_error && deferred.contains(tool_name.as_str()) =>
                            {
                                parts.push(json!({"type":"tool_reference", "tool_name":tool_name}));
                            }
                            _ => {}
                        }
                    }
                    Value::Array(parts)
                };
                let mut b = json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": wire_content,
                });
                if *is_error {
                    b["is_error"] = json!(true);
                }
                if let Some(cc) = keep_cc(cache_control) {
                    b["cache_control"] = cache_json(&cc);
                }
                blocks.push(b);
            }
            ContentBlock::Thinking {
                provider,
                thinking,
                signature: Some(signature),
            } if provider == THINKING_PROVIDER => {
                blocks.push(
                    json!({ "type": "thinking", "thinking": thinking, "signature": signature }),
                );
            }
            ContentBlock::RedactedThinking { provider, data } if provider == THINKING_PROVIDER => {
                blocks.push(json!({ "type": "redacted_thinking", "data": data }));
            }
            // Unsigned or foreign-provider thinking cannot be replayed to Anthropic, and
            // `sendable()` has already taken out blocks this version can't read.
            ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. }
            | ContentBlock::Unknown(_) => {}
            ContentBlock::Media {
                handle, mime_type, ..
            } => blocks.push(image_block(handle, mime_type)?),
            ContentBlock::ToolReference { tool_name } => {
                if !deferred.contains(tool_name.as_str()) {
                    continue;
                }
                let target = blocks.iter_mut().rev().find(|b| b["type"] == "tool_result");
                match target {
                    Some(result) => {
                        let mut parts = match result["content"].take() {
                            Value::String(s) if !s.trim().is_empty() => {
                                vec![json!({ "type": "text", "text": s })]
                            }
                            Value::Array(a) => a,
                            _ => Vec::new(),
                        };
                        parts.push(json!({ "type": "tool_reference", "tool_name": tool_name }));
                        result["content"] = Value::Array(parts);
                    }
                    None => {
                        blocks.push(text_block(&format!("[tool available: {tool_name}]"), None))
                    }
                }
            }
            ContentBlock::CompactionSummary { text, .. } => blocks.push(text_block(
                &format!("Summary of earlier conversation:\n{text}"),
                None,
            )),
        }
    }
    // The API refuses a result with a reference and anything else in it, and wants every result
    // before the message's other blocks. So what a search said follows the last result.
    let mut said = Vec::new();
    for block in &mut blocks {
        if let Some(parts) = block.get_mut("content").and_then(Value::as_array_mut)
            && parts.iter().any(|p| p["type"] == "tool_reference")
        {
            said.extend(parts.extract_if(.., |p| p["type"] != "tool_reference"));
        }
    }
    if let Some(last) = blocks.iter().rposition(|b| b["type"] == "tool_result") {
        blocks.splice(last + 1..last + 1, said);
    }
    if blocks.is_empty() {
        return Ok(None);
    }
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    Ok(Some(json!({ "role": role, "content": blocks })))
}

pub fn build_body(req: &ModelRequest) -> Result<Value, ModelError> {
    build_body_with_options(req, &AnthropicOptions::default())
}

pub(crate) fn build_body_with_options(
    req: &ModelRequest,
    options: &AnthropicOptions,
) -> Result<Value, ModelError> {
    let mut req = req.sendable();
    // A tool called before any search in view named it, as when a trim took the search, is sent in
    // full. A later search leaves it so: tools come first in the cached prefix.
    let mut in_full = HashSet::new();
    let mut referenced = HashSet::new();
    for block in req.messages.iter().flat_map(|m| &m.content) {
        match block {
            ContentBlock::ToolUse { name, .. } if !referenced.contains(name.as_str()) => {
                in_full.insert(name.as_str());
            }
            ContentBlock::ToolResult {
                media,
                is_error: false,
                ..
            } => {
                for part in media {
                    if let ContentBlock::ToolReference { tool_name } = part {
                        referenced.insert(tool_name.as_str());
                    }
                }
            }
            ContentBlock::ToolReference { tool_name } => {
                referenced.insert(tool_name.as_str());
            }
            _ => {}
        }
    }
    for tool in &mut req.tools {
        tool.defer_loading &= !in_full.contains(tool.name.as_str());
    }
    if req.tools.iter().all(|t| t.defer_loading) {
        for t in &mut req.tools {
            t.defer_loading = false;
        }
    }
    req.tools.sort_by_key(|t| t.defer_loading);
    let deferred: HashSet<_> = req
        .tools
        .iter()
        .filter(|t| t.defer_loading)
        .map(|t| t.name.as_str())
        .collect();
    let req = &req;
    let effective_max_tokens = output_limit(req, options.max_output_tokens_limit);
    let system_bps = req
        .system
        .iter()
        .filter(|s| s.cache_control.is_some())
        .count();
    let tool_bp = usize::from(!req.tools.is_empty());
    let mut message_bps = Vec::new();
    for (mi, m) in req.messages.iter().enumerate() {
        for (bi, b) in m.content.iter().enumerate() {
            let has = match b {
                ContentBlock::Text { cache_control, .. } => cache_control.is_some(),
                ContentBlock::ToolResult { cache_control, .. } => cache_control.is_some(),
                _ => false,
            };
            if has {
                message_bps.push((mi, bi));
            }
        }
    }
    // The API allows four breakpoints; the oldest conversation checkpoints give way first.
    let allowed = MAX_BREAKPOINTS.saturating_sub(system_bps + tool_bp);
    let drop_count = message_bps.len().saturating_sub(allowed);
    let dropped: HashSet<(usize, usize)> = message_bps.into_iter().take(drop_count).collect();

    let mut messages = Vec::new();
    for (i, m) in req.messages.iter().enumerate() {
        if let Some(v) = convert_message(i, m, &dropped, &deferred)? {
            messages.push(v);
        }
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": effective_max_tokens,
        "stream": true,
        "messages": messages,
    });
    let system: Vec<Value> = req
        .system
        .iter()
        .map(|s| text_block(&s.text, s.cache_control.as_ref()))
        .collect();
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if !req.tools.is_empty() {
        let last = req.tools.iter().rposition(|t| !t.defer_loading);
        let tools: Vec<Value> = req
            .tools
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut v = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                });
                if t.defer_loading {
                    v["defer_loading"] = json!(true);
                }
                if Some(i) == last {
                    v["cache_control"] = cache_json(&CacheControl::ephemeral());
                }
                v
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    // Thinking takes the one shape the model accepts: 4.7 and later reject `budget_tokens`, models
    // before 4.6 know only `budget_tokens`, and a budget must be at least 1024 and below
    // `max_tokens` (with no room for that, thinking is left off rather than sent to fail).
    let shape = anthropic_thinking_shape(&req.model);
    let mut effort = req.effort;
    if let Some(t) = &req.thinking {
        let adaptive = match shape {
            Some(ThinkingShape::AdaptiveOnly) => true,
            Some(ThinkingShape::BudgetOnly) => false,
            Some(ThinkingShape::Either) | None => t.adaptive,
        };
        if adaptive {
            body["thinking"] = json!({ "type": "adaptive" });
            // A budget asked of an adaptive-only model becomes the effort it stands for, as on
            // the OpenAI routes, unless an effort was asked for outright.
            if !t.adaptive && effort.is_none() {
                effort = Effort::parse(effort_for(t));
            }
        } else if effective_max_tokens > MIN_THINKING_BUDGET {
            // Half of a limit the lane set. Without one, thinking keeps the share it had when every
            // step's limit was the default, and what the model can write beyond that is for
            // writing: a bigger budget is a cost the lane asks for with `budgetTokens`.
            let half = match req.max_tokens {
                Some(_) => effective_max_tokens / 2,
                None => effective_max_tokens.min(DEFAULT_MAX_TOKENS) / 2,
            };
            let budget = t
                .budget_tokens
                .unwrap_or(half)
                .clamp(MIN_THINKING_BUDGET, effective_max_tokens - 1);
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        }
    }
    if let Some(effort) = effort {
        // A known Claude model's own effort table decides (sending `effort` to Sonnet or Haiku
        // 4.5 is a 400); the catalog decides for ids the table does not recognize.
        let allowed_effort = options.allow_effort.unwrap_or_else(|| {
            anthropic_effort_levels(&req.model).map_or_else(
                || catalog::model_supports_effort(&req.model),
                |levels| !levels.is_empty(),
            )
        });
        if allowed_effort {
            let wire_effort = match options.supported_efforts.as_deref() {
                Some(supported) => negotiate_effort(effort, supported),
                None => Some(anthropic_effort(effort, &req.model).to_string()),
            };
            if let Some(level) = wire_effort {
                body["output_config"] = json!({ "effort": level });
            }
        }
    }
    Ok(body)
}

enum Partial {
    Text,
    Tool {
        id: String,
        name: String,
        json: String,
    },
    Thinking {
        text: String,
        signature: String,
    },
    Ignored,
}

/// A tool call whose block closed, held until the message ends: only a finished message says
/// whether the call is whole (a `max_tokens` stop cuts the last block short, and a dropped
/// connection may never finish the message at all).
struct HeldTool {
    index: u64,
    id: String,
    name: String,
    json: String,
}

/// Everything from the first tool call on, held in arrival order until the message ends, so
/// text or thinking that follows a call still comes after it.
enum Held {
    Tool(HeldTool),
    Event(ModelEvent),
}

#[derive(Default)]
pub struct AnthropicDecoder {
    report: ouro_core::CallReport,
    blocks: BTreeMap<u64, Partial>,
    held: Vec<Held>,
    /// A tool call has started: what the message sends from here on is held with it.
    holding: bool,
    last_index: Option<u64>,
    usage: Option<ouro_core::exec::ReportedUsage>,
    stop: Option<StopReason>,
    done: bool,
}

impl AnthropicDecoder {
    /// Ends the message: releases what was held, in order (the tool calls that are safe to run
    /// and the output that followed them), then usage and the stop reason. On a `max_tokens` stop
    /// the call that was cut (the last block) and any call whose arguments do not parse are
    /// given as cut. A refusal ends the stream before this point. Otherwise a tool block left
    /// open, or arguments that are not JSON, fail the response instead of running a partial call.
    fn finish_events(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        self.done = true;
        let stop = self.stop.take().unwrap_or(StopReason::EndTurn);
        let truncated = stop == StopReason::MaxTokens;
        let open_tool = self
            .blocks
            .values()
            .any(|b| matches!(b, Partial::Tool { .. }));
        if open_tool && !truncated {
            return Err(ModelError::Unavailable(
                "stream ended inside a tool call".into(),
            ));
        }
        // A block the limit cut may never have been closed.
        for (index, block) in std::mem::take(&mut self.blocks) {
            if let Partial::Tool { id, name, json } = block {
                self.held.push(Held::Tool(HeldTool {
                    index,
                    id,
                    name,
                    json,
                }));
            }
        }
        let mut out = Vec::new();
        for item in std::mem::take(&mut self.held) {
            let tool = match item {
                Held::Event(event) => {
                    out.push(event);
                    continue;
                }
                Held::Tool(tool) => tool,
            };
            let input = if truncated && Some(tool.index) == self.last_index {
                Value::String(tool.json)
            } else {
                call_input(&tool.name, tool.json, truncated)?
            };
            out.push(ModelEvent::Block(ContentBlock::ToolUse {
                id: tool.id,
                name: tool.name,
                input,
            }));
        }
        if let Some(usage) = self.usage {
            out.push(ModelEvent::Usage(usage.budget_usage()));
        }
        out.push(ModelEvent::Stop(stop));
        Ok(out)
    }
}

/// Folds one `usage` object into the running totals. Anthropic's counts are cumulative, so a
/// later event never lowers one: a `message_delta` (or a proxy) that repeats a count as 0 or
/// leaves it out keeps what `message_start` reported. Cache writes come from
/// `cache_creation_input_tokens`, or from the per-TTL `cache_creation` breakdown when only that
/// is sent.
fn merge_usage(usage: &mut Option<ouro_core::exec::ReportedUsage>, u: &Value) {
    let field = |p: &str| u.pointer(p).and_then(Value::as_u64);
    let input = field("/input_tokens");
    let output = field("/output_tokens");
    let cache_read = field("/cache_read_input_tokens");
    let cache_write = field("/cache_creation_input_tokens").or_else(|| {
        u.get("cache_creation")
            .and_then(Value::as_object)
            .and_then(|parts| {
                parts
                    .values()
                    .filter_map(Value::as_u64)
                    .reduce(u64::saturating_add)
            })
    });
    if input.or(output).or(cache_read).or(cache_write).is_none() {
        return;
    }
    let usage = usage.get_or_insert_default();
    for (slot, value) in [
        (&mut usage.input_tokens, input),
        (&mut usage.output_tokens, output),
        (&mut usage.cache_read_tokens, cache_read),
        (&mut usage.cache_write_tokens, cache_write),
    ] {
        if let Some(n) = value {
            *slot = Some(slot.unwrap_or(0).max(n));
        }
    }
    usage.total_input_tokens = usage
        .input_tokens
        .zip(usage.cache_read_tokens)
        .zip(usage.cache_write_tokens)
        .and_then(|((input, cached), written)| input.checked_add(cached)?.checked_add(written));
}

fn map_stop(reason: &str) -> StopReason {
    match reason {
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        // The window filled before the step's own limit, so the step was cut all the same.
        "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
        other => StopReason::Other(other.to_string()),
    }
}

impl Decoder for AnthropicDecoder {
    fn on_json(&self, message: &Value) {
        let mut usage = None;
        merge_usage(&mut usage, &message["usage"]);
        self.report
            .response(message["id"].as_str(), message["model"].as_str(), usage);
    }

    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>, ModelError> {
        if ev.is_done() {
            return self.on_eof();
        }
        let v = parse_json(&ev.data)?;
        let kind = v["type"].as_str().or(ev.event.as_deref()).unwrap_or("");
        let index = v["index"].as_u64().unwrap_or(0);
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let message = &v["message"];
                merge_usage(&mut self.usage, &message["usage"]);
                self.report.response(
                    message["id"].as_str(),
                    message["model"].as_str(),
                    self.usage,
                );
            }
            "content_block_start" => {
                let cb = &v["content_block"];
                let partial = match cb["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = cb["text"].as_str().filter(|t| !t.is_empty()) {
                            out.push(ModelEvent::TextDelta(t.to_string()));
                        }
                        Partial::Text
                    }
                    "tool_use" => {
                        self.holding = true;
                        Partial::Tool {
                            id: cb["id"].as_str().unwrap_or_default().to_string(),
                            name: cb["name"].as_str().unwrap_or_default().to_string(),
                            json: String::new(),
                        }
                    }
                    "thinking" => Partial::Thinking {
                        text: cb["thinking"].as_str().unwrap_or_default().to_string(),
                        signature: String::new(),
                    },
                    "redacted_thinking" => {
                        out.push(ModelEvent::Block(ContentBlock::RedactedThinking {
                            provider: THINKING_PROVIDER.into(),
                            data: cb["data"].as_str().unwrap_or_default().to_string(),
                        }));
                        Partial::Ignored
                    }
                    _ => Partial::Ignored,
                };
                self.blocks.insert(index, partial);
                self.last_index = self.last_index.max(Some(index));
            }
            "content_block_delta" => {
                let d = &v["delta"];
                match (
                    d["type"].as_str().unwrap_or(""),
                    self.blocks.get_mut(&index),
                ) {
                    ("text_delta", _) => {
                        if let Some(t) = d["text"].as_str() {
                            out.push(ModelEvent::TextDelta(t.to_string()));
                        }
                    }
                    ("thinking_delta", Some(Partial::Thinking { text, .. })) => {
                        let t = d["thinking"].as_str().unwrap_or_default();
                        text.push_str(t);
                        out.push(ModelEvent::ThinkingDelta(t.to_string()));
                    }
                    ("signature_delta", Some(Partial::Thinking { signature, .. })) => {
                        signature.push_str(d["signature"].as_str().unwrap_or_default());
                    }
                    ("input_json_delta", Some(Partial::Tool { json, .. })) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or_default());
                    }
                    _ => {}
                }
            }
            "content_block_stop" => match self.blocks.remove(&index) {
                Some(Partial::Tool { id, name, json }) => {
                    self.held.push(Held::Tool(HeldTool {
                        index,
                        id,
                        name,
                        json,
                    }));
                }
                Some(Partial::Thinking { text, signature }) => {
                    out.push(ModelEvent::Block(ContentBlock::Thinking {
                        provider: THINKING_PROVIDER.into(),
                        thinking: text,
                        signature: (!signature.is_empty()).then_some(signature),
                    }));
                }
                _ => {}
            },
            "message_delta" => {
                if v["usage"].is_object() {
                    merge_usage(&mut self.usage, &v["usage"]);
                    self.report.response(None, None, self.usage);
                }
                if let Some(r) = v["delta"]["stop_reason"]
                    .as_str()
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                {
                    if let Some(error) = crate::wire::refusal(r, &v["delta"]) {
                        return Err(error);
                    }
                    self.stop = Some(map_stop(r));
                }
            }
            "message_stop" => out.extend(self.finish_events()?),
            "error" => {
                if let Some(error) = crate::wire::policy_error(&v["error"]) {
                    return Err(error);
                }
                return Err(map_stream_error(
                    v["error"]["type"].as_str().unwrap_or("error"),
                    v["error"]["message"].as_str().unwrap_or_default(),
                ));
            }
            _ => {}
        }
        // Once a tool call has started, what follows waits with it and keeps its place.
        if self.holding && !self.done {
            self.held.extend(out.drain(..).map(Held::Event));
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        // `message_delta` carried the stop reason, so every block had closed: only the bare
        // `message_stop` went missing. Anything earlier is a dropped connection, and the tool
        // calls held, with what followed them, are discarded with it.
        if self.stop.is_some() {
            return self.finish_events();
        }
        Err(ModelError::Unavailable(
            "stream ended before message_stop".into(),
        ))
    }

    fn done(&self) -> bool {
        self.done
    }

    fn began_call(&self) -> bool {
        self.holding
    }

    fn interrupted_usage(&mut self) -> Usage {
        self.usage
            .take()
            .map(|usage| usage.budget_usage())
            .unwrap_or_default()
    }
}
