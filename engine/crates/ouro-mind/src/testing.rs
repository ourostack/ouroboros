//! Deterministic in-crate fakes for `ModelExecutor`, `ToolExecutor` and event ordering.
//! Public so higher layers can reuse them in their own tests; nothing here sleeps.

use crate::transcript::{MemoryTranscriptSink, TranscriptError, TranscriptSink};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust,
};
use std::sync::{Arc, Mutex};

/// Shared, ordered log of what the fakes saw.
pub type EventLog = Arc<Mutex<Vec<String>>>;

pub fn new_log() -> EventLog {
    Arc::new(Mutex::new(Vec::new()))
}

fn push(log: &Option<EventLog>, entry: String) {
    if let Some(l) = log {
        l.lock().unwrap_or_else(|e| e.into_inner()).push(entry);
    }
}

pub type Handler =
    Box<dyn Fn(&ModelRequest, usize) -> Result<Vec<ModelEvent>, ModelError> + Send + Sync>;

/// A model whose answers come from a closure `(request, call index)`.
pub struct ScriptedModel {
    handler: Handler,
    requests: Mutex<Vec<ModelRequest>>,
    log: Option<EventLog>,
}

impl ScriptedModel {
    pub fn new(handler: Handler) -> Self {
        Self {
            handler,
            requests: Mutex::new(Vec::new()),
            log: None,
        }
    }

    pub fn with_log(mut self, log: EventLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Echoes the references found in the span it was given (file paths and obligation ids) as
    /// the summary; on a restricted-tool (flush) request it calls `desk_record_write` once and
    /// also tries a forbidden `shell` call.
    pub fn echo() -> Self {
        Self::new(Box::new(|req, _| {
            if req.tools.is_empty() {
                let text = req.messages.first().map(Message::text).unwrap_or_default();
                let join = |set: std::collections::BTreeSet<String>| {
                    set.into_iter().collect::<Vec<_>>().join(", ")
                };
                Ok(vec![
                    ModelEvent::TextDelta(format!(
                        "Goals/decisions recap.\nFiles: {}\nObligations: {}",
                        join(crate::extract::extract_paths(&text)),
                        join(crate::extract::extract_obligation_ids(&text)),
                    )),
                    ModelEvent::Stop(StopReason::EndTurn),
                ])
            } else {
                Ok(vec![
                    ModelEvent::Block(ContentBlock::tool_use(
                        "flush-1",
                        "desk_record_write",
                        serde_json::json!({"text": "remember"}),
                    )),
                    ModelEvent::Block(ContentBlock::tool_use(
                        "flush-2",
                        "shell",
                        serde_json::json!({"cmd": "rm -rf /"}),
                    )),
                    ModelEvent::Stop(StopReason::ToolUse),
                ])
            }
        }))
    }

    /// Always fails with `error` (for example a 429 storm).
    pub fn failing(error: ModelError) -> Self {
        Self::new(Box::new(move |_, _| Err(error.clone())))
    }

    pub fn call_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ModelExecutor for ScriptedModel {
    fn complete(
        &self,
        request: &ModelRequest,
        _cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let index = {
            let mut reqs = self.requests.lock().unwrap_or_else(|e| e.into_inner());
            reqs.push(request.clone());
            reqs.len() - 1
        };
        push(
            &self.log,
            if request.tools.is_empty() {
                "model:summary".into()
            } else {
                "model:flush".into()
            },
        );
        let events = (self.handler)(request, index)?;
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

/// Tool executor exposing the given tool names and recording every executed call.
pub struct RecordingTools {
    names: Vec<String>,
    executed: Mutex<Vec<ToolCall>>,
    log: Option<EventLog>,
}

impl RecordingTools {
    pub fn new(names: &[&str]) -> Self {
        Self {
            names: names.iter().map(|n| (*n).to_string()).collect(),
            executed: Mutex::new(Vec::new()),
            log: None,
        }
    }

    pub fn with_log(mut self, log: EventLog) -> Self {
        self.log = Some(log);
        self
    }

    pub fn executed(&self) -> Vec<ToolCall> {
        self.executed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ToolExecutor for RecordingTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.names
            .iter()
            .map(|n| {
                ToolDescriptor::new(
                    n.as_str(),
                    "test tool",
                    serde_json::json!({"type": "object"}),
                )
            })
            .collect()
    }

    fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> ToolOutcome {
        push(&self.log, format!("tool:{}", call.name));
        self.executed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(call.clone());
        ToolOutcome::ok("recorded")
    }
}

pub fn tool_context() -> ToolContext {
    ToolContext {
        bundle_id: "testagent".into(),
        session_id: "session-1".into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    }
}

/// Transcript sink that logs to an `EventLog` and delegates to memory.
pub struct LoggedSink {
    inner: MemoryTranscriptSink,
    log: EventLog,
}

impl LoggedSink {
    pub fn new(log: EventLog) -> Self {
        Self {
            inner: MemoryTranscriptSink::new(),
            log,
        }
    }

    pub fn inner(&self) -> &MemoryTranscriptSink {
        &self.inner
    }
}

impl TranscriptSink for LoggedSink {
    fn persist(
        &self,
        session_id: &str,
        label: &str,
        messages: &[Message],
    ) -> Result<String, TranscriptError> {
        push(&Some(self.log.clone()), format!("sink:{label}"));
        self.inner.persist(session_id, label, messages)
    }
}
