//! Generic OpenAI-style Chat Completions adapter with real SSE streaming. Serves OpenAI chat,
//! Azure OpenAI, MiniMax, GitHub Copilot's chat route and any compatible endpoint.

use crate::catalog::output_limit;
use crate::media::{self, MediaRef};
use crate::minimax::{self, MiniMaxDecoder};
use crate::sse::SseEvent;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{
    DecodedStream, Decoder, ask_with_room, call_input, join_url, map_stream_error, parse_json,
    resolved_openai_effort, send_to_model,
};
use ouro_core::exec::{
    CallReport, CancelToken, Clock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason,
};
use ouro_core::message::{ContentBlock, Message, Role};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`
    Bearer,
    /// A named header carrying the bare key (Azure uses `api-key`).
    Header(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

impl MaxTokensField {
    fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

#[derive(Clone)]
pub struct OpenAiCompatConfig {
    /// Label used in telemetry and in `Thinking.provider` bookkeeping.
    pub name: String,
    pub base_url: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub auth: AuthScheme,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
    pub max_tokens_field: MaxTokensField,
    /// Send `reasoning_effort` when the request asks for thinking. MiniMax's goes by its model
    /// instead (`minimax::effort`).
    pub send_reasoning_effort: bool,
    /// Send and read what only MiniMax does (see `minimax.rs`).
    pub minimax: bool,
}

impl OpenAiCompatConfig {
    /// Any compatible endpoint: bearer auth, `max_tokens`, no reasoning effort.
    pub fn generic(name: &str, base_url: &str, api_key: &str) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            path: "/chat/completions".into(),
            query: Vec::new(),
            auth: AuthScheme::Bearer,
            api_key: api_key.into(),
            extra_headers: Vec::new(),
            max_tokens_field: MaxTokensField::MaxTokens,
            send_reasoning_effort: false,
            minimax: false,
        }
    }

    pub fn openai(api_key: &str) -> Self {
        Self {
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            send_reasoning_effort: true,
            ..Self::generic("openai", "https://api.openai.com/v1", api_key)
        }
    }

    /// MiniMax's OpenAI-compatible endpoint; `base_url` overrides the default host.
    pub fn minimax(api_key: &str, base_url: Option<&str>) -> Self {
        Self {
            minimax: true,
            ..Self::generic(
                "minimax",
                base_url.unwrap_or("https://api.minimax.io/v1"),
                api_key,
            )
        }
    }

    pub fn azure(config: &AzureConfig) -> Self {
        Self {
            name: "azure".into(),
            base_url: config.endpoint.clone(),
            path: format!("/openai/deployments/{}/chat/completions", config.deployment),
            query: vec![("api-version".into(), config.api_version.clone())],
            auth: AuthScheme::Header("api-key".into()),
            api_key: config.api_key.clone(),
            extra_headers: Vec::new(),
            max_tokens_field: MaxTokensField::MaxCompletionTokens,
            send_reasoning_effort: true,
            minimax: false,
        }
    }
}

impl fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("path", &self.path)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

#[derive(Clone)]
pub struct AzureConfig {
    /// e.g. `https://my-resource.openai.azure.com`
    pub endpoint: String,
    pub deployment: String,
    pub api_version: String,
    pub api_key: String,
}

impl fmt::Debug for AzureConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureConfig")
            .field("endpoint", &self.endpoint)
            .field("deployment", &self.deployment)
            .field("api_version", &self.api_version)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

pub struct OpenAiCompatibleProvider {
    config: OpenAiCompatConfig,
    transport: Arc<dyn HttpTransport>,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: OpenAiCompatConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    pub fn azure(config: &AzureConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self::new(OpenAiCompatConfig::azure(config), transport)
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    fn auth_headers(&self) -> Vec<(String, String)> {
        let mut h = match &self.config.auth {
            AuthScheme::Bearer => vec![(
                "authorization".into(),
                format!("Bearer {}", self.config.api_key),
            )],
            AuthScheme::Header(name) => vec![(name.clone(), self.config.api_key.clone())],
        };
        h.extend(self.config.extra_headers.iter().cloned());
        h
    }

    /// Discovery catalog over `{base_url}/models` (OpenAI-style listings carry few fields, so
    /// most values come from the static table, marked as such).
    pub fn model_catalog(&self, clock: Arc<dyn Clock>) -> crate::catalog::ModelCatalog {
        crate::catalog::ModelCatalog::new(
            &self.config.name,
            Some(crate::catalog::DiscoveryConfig {
                url: join_url(&self.config.base_url, "/models", &self.config.query),
                headers: self.auth_headers(),
            }),
            crate::catalog::EndpointFamily::ChatCompletions,
            self.transport.clone(),
            clock,
        )
    }
}

impl ModelExecutor for OpenAiCompatibleProvider {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let effort = if self.config.minimax {
            (request.effort).and_then(|asked| minimax::effort(asked, &request.model))
        } else if self.config.send_reasoning_effort {
            resolved_openai_effort(request)
        } else {
            None
        };
        let transport = self.transport.as_ref();
        let url = join_url(&self.config.base_url, &self.config.path, &self.config.query);
        let headers = self.auth_headers();
        let options = ChatOptions {
            max_tokens_field: self.config.max_tokens_field,
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens_limit: None,
        };
        if !self.config.minimax {
            return run(transport, &url, &headers, request, options, cancel);
        }
        let ask = |request: &ModelRequest| {
            let mut body = build_body(request, &options)?;
            minimax::add_thinking(request, &mut body);
            Ok(body)
        };
        send(
            transport,
            &url,
            &headers,
            request,
            None,
            ask,
            MiniMaxDecoder::reporting,
            cancel,
        )
    }
}

#[derive(Debug, Clone)]
pub struct ChatOptions {
    pub max_tokens_field: MaxTokensField,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens_limit: Option<u32>,
}

pub(crate) fn run(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    options: ChatOptions,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    let limit = options.max_output_tokens_limit;
    let ask = |request: &ModelRequest| build_body(request, &options);
    send(
        transport,
        url,
        headers,
        request,
        limit,
        ask,
        ChatDecoder::reporting,
        cancel,
    )
}

/// Posts the body `ask` makes of `request`, and reads the reply with the decoder `reading` makes.
#[allow(clippy::too_many_arguments)]
fn send<D: Decoder + 'static>(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    limit: Option<u32>,
    ask: impl Fn(&ModelRequest) -> Result<Value, ModelError>,
    reading: impl Fn(CallReport) -> D,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    cancel.skip_model_call();
    if cancel.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    let mut h = headers.to_vec();
    h.push(("accept".into(), "text/event-stream".into()));
    ask_with_room(request, limit, |request| {
        let body = ask(request)?;
        let post = HttpRequest::post_json(url, h.clone(), &body);
        let call = cancel.dispatch_model(&request.model, None, None);
        let resp = send_to_model(transport, post, cancel)?;
        let stream = DecodedStream::boxed(resp.body, reading(call.report()), cancel.clone());
        Ok(crate::discovery::restore(request, call.stream(stream)))
    })
}

fn image_url_part(handle: &str, mime_type: &str) -> Result<Value, ModelError> {
    let url = match media::resolve(handle, mime_type)? {
        MediaRef::Base64 { mime, data } => media::data_url(mime, data),
        MediaRef::Url(u) => u.to_string(),
    };
    Ok(json!({ "type": "image_url", "image_url": { "url": url } }))
}

fn user_parts(
    blocks: &[&ContentBlock],
    tool_media: &[(&str, &ContentBlock)],
) -> Result<Value, ModelError> {
    let mut parts = Vec::new();
    for b in blocks {
        match b {
            ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                parts.push(json!({ "type": "text", "text": text }));
            }
            ContentBlock::Media {
                handle, mime_type, ..
            } => parts.push(image_url_part(handle, mime_type)?),
            ContentBlock::ToolReference { tool_name } => {
                parts.push(json!({ "type": "text", "text": format!("[tool available: {tool_name}]") }));
            }
            ContentBlock::CompactionSummary { text, .. } => parts.push(
                json!({ "type": "text", "text": format!("Summary of earlier conversation:\n{text}") }),
            ),
            _ => {}
        }
    }
    for (tool_use_id, mb) in tool_media {
        match mb {
            ContentBlock::Media {
                handle,
                mime_type,
                alt_text,
            } => {
                let label = match alt_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(alt) => format!("[image returned by tool result {tool_use_id}: {alt}]"),
                    None => format!("[image returned by tool result {tool_use_id}]"),
                };
                parts.push(json!({ "type": "text", "text": label }));
                parts.push(image_url_part(handle, mime_type)?);
            }
            ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                parts.push(json!({ "type": "text", "text": text }));
            }
            _ => {}
        }
    }
    let only_text = parts.iter().all(|p| p["type"] == "text");
    if only_text {
        let joined: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
        return Ok(Value::String(joined.join("\n")));
    }
    Ok(Value::Array(parts))
}

fn convert_message(m: &Message, out: &mut Vec<Value>) -> Result<(), ModelError> {
    match m.role {
        Role::User => {
            // Tool messages must directly follow the assistant tool_calls they answer.
            // OpenAI Chat Completions rejects `image_url` inside `role: "tool"`, so any images
            // returned by tools are attached in one follow-up `role: "user"` vision message.
            let mut tool_media: Vec<(&str, &ContentBlock)> = Vec::new();
            for b in &m.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    media,
                    ..
                } = b
                {
                    out.push(
                        json!({ "role": "tool", "tool_call_id": tool_use_id, "content": content }),
                    );
                    for mb in media {
                        tool_media.push((tool_use_id.as_str(), mb));
                    }
                }
            }
            let rest: Vec<&ContentBlock> = m
                .content
                .iter()
                .filter(|b| !matches!(b, ContentBlock::ToolResult { .. }))
                .collect();
            let content = user_parts(&rest, &tool_media)?;
            let empty = match &content {
                Value::String(s) => s.is_empty(),
                Value::Array(a) => a.is_empty(),
                _ => true,
            };
            if !empty {
                out.push(json!({ "role": "user", "content": content }));
            }
        }
        Role::Assistant => {
            let text = m.text();
            let calls: Vec<Value> = m
                .tool_uses()
                .into_iter()
                .map(|(id, name, input)| {
                    json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": input.to_string() }
                    })
                })
                .collect();
            if text.trim().is_empty() && calls.is_empty() {
                return Ok(());
            }
            let mut msg = json!({
                "role": "assistant",
                "content": if text.trim().is_empty() { Value::Null } else { Value::String(text) },
            });
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        }
    }
    Ok(())
}

pub fn build_body(req: &ModelRequest, options: &ChatOptions) -> Result<Value, ModelError> {
    let req = &crate::discovery::portable(req);
    let mut messages = Vec::new();
    let system: Vec<&str> = req.system.iter().map(|s| s.text.as_str()).collect();
    if !system.is_empty() {
        messages.push(json!({ "role": "system", "content": system.join("\n\n") }));
    }
    for m in &req.messages {
        convert_message(m, &mut messages)?;
    }
    let effective_max_tokens = output_limit(req, options.max_output_tokens_limit);
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    body[options.max_tokens_field.name()] = json!(effective_max_tokens);
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect(),
        );
    }
    if let Some(effort) = &options.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    Ok(body)
}

struct PartialCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
pub struct ChatDecoder {
    report: CallReport,
    calls: BTreeMap<u64, PartialCall>,
    finish: Option<String>,
    flushed: bool,
    usage: Option<ouro_core::exec::Usage>,
    saw_calls: bool,
    began_call: bool,
    /// What the model has written of its refusal so far.
    refusing: Option<String>,
    done: bool,
}

impl ChatDecoder {
    pub(crate) fn reporting(report: CallReport) -> Self {
        Self {
            report,
            ..Self::default()
        }
    }

    fn flush_calls(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        self.flushed = true;
        let truncated = self.finish.as_deref() == Some("length");
        let mut out = Vec::new();
        let last = self.calls.keys().next_back().copied();
        for (index, call) in std::mem::take(&mut self.calls) {
            let cut = truncated && Some(index) == last;
            if call.name.is_empty() {
                if cut {
                    continue;
                }
                return Err(ModelError::Invalid(format!(
                    "tool call {index} arrived without a name"
                )));
            }
            let input = if cut {
                Value::String(call.args)
            } else {
                call_input(&call.name, call.args, truncated)?
            };
            let id = if call.id.is_empty() {
                format!("call_{index}")
            } else {
                call.id
            };
            self.saw_calls = true;
            out.push(ModelEvent::Block(ContentBlock::ToolUse {
                id,
                name: call.name,
                input,
            }));
        }
        Ok(out)
    }

    fn tail(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        self.done = true;
        let mut out = if self.flushed {
            Vec::new()
        } else {
            self.flush_calls()?
        };
        if let Some(u) = self.usage.take() {
            out.push(ModelEvent::Usage(u));
        }
        let stop = match self.finish.as_deref() {
            Some("length") => StopReason::MaxTokens,
            _ if self.saw_calls => StopReason::ToolUse,
            Some("stop") | None => StopReason::EndTurn,
            Some("tool_calls" | "function_call") => StopReason::ToolUse,
            Some(other) => StopReason::Other(other.to_string()),
        };
        out.push(ModelEvent::Stop(stop));
        Ok(out)
    }
}

impl Decoder for ChatDecoder {
    fn refusing(&self) -> Option<ModelError> {
        self.refusing.as_deref().map(crate::wire::refused)
    }

    fn on_json(&self, response: &Value) {
        self.report.response(
            response["id"].as_str(),
            response["model"].as_str(),
            crate::responses::ResponsesDecoder::reported_usage(&response["usage"]),
        );
    }

    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>, ModelError> {
        if ev.is_done() {
            return match self.refusing() {
                Some(refusal) => Err(refusal),
                None => self.tail(),
            };
        }
        let v = parse_json(&ev.data)?;
        self.usage = crate::responses::ResponsesDecoder::usage(&v["usage"]).or(self.usage);
        self.report.response(
            v["id"].as_str(),
            v["model"].as_str(),
            crate::responses::ResponsesDecoder::reported_usage(&v["usage"]),
        );
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            if let Some(error) = crate::wire::policy_error(err) {
                return Err(error);
            }
            let kind = err["type"]
                .as_str()
                .or_else(|| err["code"].as_str())
                .unwrap_or("error");
            let msg = err["message"].as_str().or(err.as_str()).unwrap_or_default();
            return Err(map_stream_error(kind, msg));
        }
        let mut out = Vec::new();
        let Some(choice) = v["choices"].get(0) else {
            return Ok(out);
        };
        let delta = &choice["delta"];
        if let Some(error) = choice["finish_reason"]
            .as_str()
            .and_then(|r| crate::wire::refusal(r, choice))
        {
            return Err(error);
        }
        let written = |v: &Value| {
            let words = v.as_str().unwrap_or_default();
            (!words.is_empty() && (self.refusing.is_some() || !words.trim().is_empty()))
                .then(|| words.to_string())
        };
        if let Some(words) = written(&choice["message"]["refusal"]) {
            return Err(crate::wire::refused(&words));
        }
        let more = written(&delta["refusal"]);
        if let Some(words) = &more {
            self.refusing.get_or_insert_default().push_str(words);
        }
        if let Some(refusal) = self.refusing() {
            return match more.is_some() && choice["finish_reason"].is_null() {
                true => Ok(out),
                false => Err(refusal),
            };
        }
        if let Some(t) = delta["content"].as_str().filter(|t| !t.is_empty()) {
            out.push(ModelEvent::TextDelta(t.to_string()));
        }
        if let Some(t) = delta["reasoning_content"]
            .as_str()
            .filter(|t| !t.is_empty())
        {
            out.push(ModelEvent::ThinkingDelta(t.to_string()));
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            self.began_call |= !calls.is_empty();
            for (pos, c) in calls.iter().enumerate() {
                let index = c["index"].as_u64().unwrap_or(pos as u64);
                let slot = self.calls.entry(index).or_insert_with(|| PartialCall {
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                });
                if let Some(id) = c["id"].as_str().filter(|s| !s.is_empty()) {
                    slot.id = id.to_string();
                }
                if let Some(n) = c["function"]["name"].as_str().filter(|s| !s.is_empty()) {
                    slot.name = n.to_string();
                }
                if let Some(a) = c["function"]["arguments"].as_str() {
                    slot.args.push_str(a);
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish = Some(reason.to_string());
            out.extend(self.flush_calls()?);
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        if self.finish.is_some() {
            return self.tail();
        }
        Err(ModelError::Unavailable(
            "stream ended before a finish_reason".into(),
        ))
    }

    fn done(&self) -> bool {
        self.done
    }

    fn began_call(&self) -> bool {
        self.began_call
    }

    fn interrupted_usage(&mut self) -> ouro_core::exec::Usage {
        self.usage.take().unwrap_or_default()
    }
}
