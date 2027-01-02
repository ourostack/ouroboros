//! OpenAI / Codex Responses API (`/v1/responses`) adapter with SSE streaming. GitHub Copilot's
//! `responses` route reuses it.

use crate::catalog::output_limit;
use crate::media::{self, MediaRef};
use crate::sse::SseEvent;
use crate::transport::{HttpRequest, HttpTransport};
use crate::wire::{
    DecodedStream, Decoder, ask_with_room, call_input, join_url, map_stream_error, parse_json,
    resolved_openai_effort, send_to_model, usage_with_cache,
};
use ouro_core::exec::{
    CancelToken, Clock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason,
};
use ouro_core::message::{ContentBlock, Role};
use serde_json::{Value, json};
use std::fmt;
use std::sync::Arc;

#[derive(Clone)]
pub struct ResponsesConfig {
    pub base_url: String,
    pub api_key: String,
    pub extra_headers: Vec<(String, String)>,
}

impl ResponsesConfig {
    pub fn openai(api_key: impl Into<String>) -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key: api_key.into(),
            extra_headers: Vec::new(),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

impl fmt::Debug for ResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResponsesConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

pub struct OpenAiResponsesProvider {
    config: ResponsesConfig,
    transport: Arc<dyn HttpTransport>,
}

impl OpenAiResponsesProvider {
    pub fn new(config: ResponsesConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![(
            "authorization".into(),
            format!("Bearer {}", self.config.api_key),
        )];
        h.extend(self.config.extra_headers.iter().cloned());
        h
    }

    pub fn model_catalog(&self, clock: Arc<dyn Clock>) -> crate::catalog::ModelCatalog {
        crate::catalog::ModelCatalog::new(
            "openai-responses",
            Some(crate::catalog::DiscoveryConfig {
                url: join_url(&self.config.base_url, "/models", &[]),
                headers: self.headers(),
            }),
            crate::catalog::EndpointFamily::Responses,
            self.transport.clone(),
            clock,
        )
    }
}

impl ModelExecutor for OpenAiResponsesProvider {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        run(
            self.transport.as_ref(),
            &join_url(&self.config.base_url, "/responses", &[]),
            &self.headers(),
            request,
            resolved_openai_effort(request),
            None,
            cancel,
        )
    }
}

pub(crate) fn run(
    transport: &dyn HttpTransport,
    url: &str,
    headers: &[(String, String)],
    request: &ModelRequest,
    effort: Option<&str>,
    max_output_tokens_limit: Option<u32>,
    cancel: &CancelToken,
) -> Result<ModelStream, ModelError> {
    cancel.skip_model_call();
    if cancel.is_cancelled() {
        return Err(ModelError::Cancelled);
    }
    let mut h = headers.to_vec();
    h.push(("accept".into(), "text/event-stream".into()));
    ask_with_room(request, max_output_tokens_limit, |request| {
        let body = build_body_with_limit(request, effort, max_output_tokens_limit)?;
        let call = cancel.dispatch_model(&request.model, None, None);
        let resp = send_to_model(
            transport,
            HttpRequest::post_json(url, h.clone(), &body),
            cancel,
        )?;
        let decoder = ResponsesDecoder {
            report: call.report(),
            ..Default::default()
        };
        let stream = DecodedStream::boxed(resp.body, decoder, cancel.clone());
        Ok(crate::discovery::restore(request, call.stream(stream)))
    })
}

pub fn build_body(req: &ModelRequest, effort: Option<&str>) -> Result<Value, ModelError> {
    build_body_with_limit(req, effort, None)
}

pub(crate) fn build_body_with_limit(
    req: &ModelRequest,
    effort: Option<&str>,
    max_output_tokens_limit: Option<u32>,
) -> Result<Value, ModelError> {
    let req = &crate::discovery::portable(req);
    let mut input = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::User => {
                let mut parts = Vec::new();
                for b in &m.content {
                    match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            media,
                            ..
                        } => {
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": tool_use_id,
                                "output": content,
                            }));
                            // Attach any tool-result images in the trailing user vision message
                            // so `function_call_output.output` remains a wire-universal string.
                            for mb in media {
                                match mb {
                                    ContentBlock::Media {
                                        handle,
                                        mime_type,
                                        alt_text,
                                    } => {
                                        let label = match alt_text
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            Some(alt) => format!(
                                                "[image returned by tool result {tool_use_id}: {alt}]"
                                            ),
                                            None => format!(
                                                "[image returned by tool result {tool_use_id}]"
                                            ),
                                        };
                                        let url = match media::resolve(handle, mime_type)? {
                                            MediaRef::Base64 { mime, data } => {
                                                media::data_url(mime, data)
                                            }
                                            MediaRef::Url(u) => u.to_string(),
                                        };
                                        parts.push(json!({ "type": "input_text", "text": label }));
                                        parts.push(json!({ "type": "input_image", "image_url": url }));
                                    }
                                    ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                                        parts.push(json!({ "type": "input_text", "text": text }));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                            parts.push(json!({ "type": "input_text", "text": text }));
                        }
                        ContentBlock::Media {
                            handle, mime_type, ..
                        } => {
                            let url = match media::resolve(handle, mime_type)? {
                                MediaRef::Base64 { mime, data } => media::data_url(mime, data),
                                MediaRef::Url(u) => u.to_string(),
                            };
                            parts.push(json!({ "type": "input_image", "image_url": url }));
                        }
                        ContentBlock::ToolReference { tool_name } => parts.push(
                            json!({ "type": "input_text", "text": format!("[tool available: {tool_name}]") }),
                        ),
                        ContentBlock::CompactionSummary { text, .. } => parts.push(json!({
                            "type": "input_text",
                            "text": format!("Summary of earlier conversation:\n{text}"),
                        })),
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    input.push(json!({ "type": "message", "role": "user", "content": parts }));
                }
            }
            Role::Assistant => {
                let text = m.text();
                if !text.trim().is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
                for (id, name, args) in m.tool_uses() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": args.to_string(),
                    }));
                }
            }
        }
    }
    let effective_max_tokens = output_limit(req, max_output_tokens_limit);
    let mut body = json!({
        "model": req.model,
        "input": input,
        "stream": true,
        "store": false,
        "max_output_tokens": effective_max_tokens,
    });
    let instructions: Vec<&str> = req
        .system
        .iter()
        .map(|s| s.text.as_str())
        .filter(|t| !t.is_empty())
        .collect();
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n\n"));
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                        // Left out, OpenAI makes optional fields required where it can, and the
                        // model fills in the ones it doesn't want:
                        // https://developers.openai.com/api/docs/guides/function-calling#strict-mode
                        "strict": false,
                    })
                })
                .collect(),
        );
    }
    if let Some(e) = effort {
        body["reasoning"] = json!({ "effort": e });
    }
    Ok(body)
}

/// A `function_call` item, held until the response ends: only `response.completed`
/// says the call belongs to a whole response (a dropped connection may never finish it, and an
/// incomplete response may have cut the call short).
struct HeldCall {
    id: String,
    name: String,
    args: String,
    status: Option<String>,
}

/// Everything from the first function call on, held in arrival order until the response ends,
/// so text that follows a call still comes after it.
enum Held {
    Call(HeldCall),
    Event(ModelEvent),
}

#[derive(Default)]
pub struct ResponsesDecoder {
    report: ouro_core::CallReport,
    held: Vec<Held>,
    /// A function call has started: what the response sends from here on is held with it.
    holding: bool,
    /// What the model has written of its refusal so far.
    refusing: Option<String>,
    done: bool,
}

impl ResponsesDecoder {
    /// Releases what was held, in order: the calls that are safe to run and the output that
    /// followed them. A call the response itself marks `incomplete` never runs. In a completed
    /// response every other call runs, and arguments that are not JSON fail it; in an
    /// incomplete one (`max_output_tokens`) only calls marked `completed` whose arguments parse
    /// run and the others are given as cut, and an incomplete response stopped for any other
    /// reason runs none.
    fn release_calls(
        &mut self,
        incomplete: Option<&StopReason>,
    ) -> Result<Vec<ModelEvent>, ModelError> {
        let mut out = Vec::new();
        for item in std::mem::take(&mut self.held) {
            let call = match item {
                Held::Event(event) => {
                    out.push(event);
                    continue;
                }
                Held::Call(call) => call,
            };
            let status = call.status.as_deref();
            let input = match incomplete {
                None if status != Some("incomplete") => call_input(&call.name, call.args, false)?,
                Some(StopReason::MaxTokens) if status == Some("completed") => {
                    call_input(&call.name, call.args, true)?
                }
                Some(StopReason::MaxTokens) => Value::String(call.args),
                _ => continue,
            };
            out.push(ModelEvent::Block(ContentBlock::ToolUse {
                id: call.id,
                name: call.name,
                input,
            }));
        }
        Ok(out)
    }

    fn terminal(&mut self, usage: Option<ouro_core::Usage>, stop: StopReason) -> Vec<ModelEvent> {
        self.done = true;
        let mut out = Vec::new();
        if let Some(usage) = usage {
            out.push(ModelEvent::Usage(usage));
        }
        out.push(ModelEvent::Stop(stop));
        out
    }

    pub(crate) fn usage(u: &Value) -> Option<ouro_core::Usage> {
        Self::reported_usage(u).map(|usage| usage.budget_usage())
    }

    pub(crate) fn reported_usage(u: &Value) -> Option<ouro_core::exec::ReportedUsage> {
        if !u.is_object() {
            return None;
        }
        // Responses names them `input_tokens*`; a gateway that relays the chat names
        // (`prompt_tokens*`) still gets its cached tokens counted rather than dropped.
        let get = |names: [&str; 2]| {
            names
                .iter()
                .find_map(|p| u.pointer(p).and_then(Value::as_u64))
        };
        let input = get(["/input_tokens", "/prompt_tokens"]);
        let output = get(["/output_tokens", "/completion_tokens"]);
        let cached = get([
            "/input_tokens_details/cached_tokens",
            "/prompt_tokens_details/cached_tokens",
        ]);
        let written = get([
            "/input_tokens_details/cache_write_tokens",
            "/prompt_tokens_details/cache_write_tokens",
        ]);
        // An empty object reports no measurement. An explicit zero does.
        input.or(output).or(cached).or(written)?;
        // Responses has no separate cache-creation charge. A gateway can report one.
        let written = written.unwrap_or(0);
        Some(ouro_core::exec::ReportedUsage {
            input_tokens: input
                .zip(cached)
                .map(|(total, cached)| total.saturating_sub(cached).saturating_sub(written)),
            cache_read_tokens: cached,
            cache_write_tokens: Some(written),
            output_tokens: output,
            total_input_tokens: input,
        })
    }
}

impl Decoder for ResponsesDecoder {
    fn refusing(&self) -> Option<ModelError> {
        self.refusing.as_deref().map(crate::wire::refused)
    }

    fn on_json(&self, response: &Value) {
        self.report.response(
            response["id"].as_str(),
            response["model"].as_str(),
            Self::reported_usage(&response["usage"]),
        );
    }

    fn on_event(&mut self, ev: &SseEvent) -> Result<Vec<ModelEvent>, ModelError> {
        if ev.is_done() {
            return Ok(Vec::new());
        }
        let v = parse_json(&ev.data)?;
        let kind = v["type"].as_str().or(ev.event.as_deref()).unwrap_or("");
        let response = &v["response"];
        let usage = Self::usage(&response["usage"]);
        if response.is_object() {
            self.report
                .response(
                    response["id"].as_str(),
                    response["model"].as_str(),
                    Self::reported_usage(&response["usage"]),
                );
        }
        let part = (v["part"]["type"] == "refusal").then(|| &v["part"]["refusal"]);
        if kind == "response.refusal.delta" || part.is_some() && !kind.ends_with(".done") {
            let words = part.unwrap_or(&v["delta"]).as_str().unwrap_or_default();
            self.refusing.get_or_insert_default().push_str(words);
            return Ok(Vec::new());
        }
        if kind == "response.refusal.done" || part.is_some() {
            let whole = part.unwrap_or(&v["refusal"]).as_str();
            return Err(crate::wire::refused(
                whole.or(self.refusing.as_deref()).unwrap_or_default(),
            ));
        }
        if let Some(refusal) = self.refusing() {
            let category = crate::wire::policy_error(&v["error"]);
            return Err(category.unwrap_or(refusal));
        }
        if let Some(error) = crate::wire::json_refusal(&v["response"])
            .or_else(|| crate::wire::json_refusal(&v["item"]))
            .or_else(|| crate::wire::policy_error(&v["error"]))
        {
            return Err(error);
        }
        let mut out = Vec::new();
        match kind {
            "response.output_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    out.push(ModelEvent::TextDelta(d.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = v["delta"].as_str().filter(|d| !d.is_empty()) {
                    out.push(ModelEvent::ThinkingDelta(d.to_string()));
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(Held::Call(call)), Some(d)) =
                    (self.held.last_mut(), v["delta"].as_str())
                {
                    call.args.push_str(d);
                }
            }
            // Held from its start: a call the limit cuts may never be `done`.
            "response.output_item.added" | "response.output_item.done" => {
                let item = &v["item"];
                if item["type"] == "function_call" {
                    self.holding = true;
                    let id = item["call_id"]
                        .as_str()
                        .or_else(|| item["id"].as_str())
                        .unwrap_or_default();
                    let started = kind == "response.output_item.added";
                    let status = item["status"].as_str().filter(|_| !started);
                    let call = HeldCall {
                        id: id.to_string(),
                        name: item["name"].as_str().unwrap_or_default().to_string(),
                        args: item["arguments"].as_str().unwrap_or_default().to_string(),
                        status: status
                            .or(started.then_some("incomplete"))
                            .map(str::to_string),
                    };
                    let begun = self.held.iter_mut().rev().find_map(|held| match held {
                        Held::Call(c)
                            if c.id == call.id && c.status.as_deref() == Some("incomplete") =>
                        {
                            Some(c)
                        }
                        _ => None,
                    });
                    match begun {
                        Some(begun) if !started => *begun = call,
                        _ => self.held.push(Held::Call(call)),
                    }
                }
            }
            "response.completed" => {
                out.extend(self.release_calls(None)?);
                let ran_a_call = out
                    .iter()
                    .any(|e| matches!(e, ModelEvent::Block(ContentBlock::ToolUse { .. })));
                let stop = if ran_a_call {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                out.extend(self.terminal(usage, stop));
            }
            "response.incomplete" => {
                let stop = match v["response"]["incomplete_details"]["reason"].as_str() {
                    Some("max_output_tokens") | None => StopReason::MaxTokens,
                    Some(other) => StopReason::Other(other.to_string()),
                };
                out.extend(self.release_calls(Some(&stop))?);
                out.extend(self.terminal(usage, stop));
            }
            "response.failed" => {
                let e = &v["response"]["error"];
                return Err(map_stream_error(
                    e["code"].as_str().unwrap_or("response_failed"),
                    e["message"].as_str().unwrap_or_default(),
                ));
            }
            "error" => {
                return Err(map_stream_error(
                    v["code"]
                        .as_str()
                        .or(v["error"]["code"].as_str())
                        .unwrap_or("error"),
                    v["message"]
                        .as_str()
                        .or(v["error"]["message"].as_str())
                        .unwrap_or_default(),
                ));
            }
            _ => {}
        }
        // Once a function call has started, what follows waits with it and keeps its place.
        if self.holding && !self.done {
            self.held.extend(out.drain(..).map(Held::Event));
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ModelError> {
        // A dropped connection: the held calls, and what followed them, are discarded, never
        // run from a partial response.
        Err(ModelError::Unavailable(
            "stream ended before response.completed".into(),
        ))
    }

    fn done(&self) -> bool {
        self.done
    }

    fn began_call(&self) -> bool {
        self.holding
    }
}
