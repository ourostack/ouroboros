//! Lower-layer execution callbacks. Layers above implement these; layers below consume them,
//! so no crate imports upward.

use crate::message::{ContentBlock, Message, ToolDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Settable clock for deterministic tests (no wall-clock sleeps).
#[derive(Debug, Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn new(ms: u64) -> Self {
        Self(AtomicU64::new(ms))
    }

    pub fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub trait Rng: Send + Sync {
    fn fill(&self, buf: &mut [u8]);
}

pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        // A failing OS entropy source leaves zeros; nonce checks stay digest-bound regardless.
        let _ = getrandom::fill(buf);
    }
}

/// Counter-based deterministic RNG for tests and simulation.
#[derive(Debug, Default)]
pub struct SeqRng(AtomicU64);

impl Rng for SeqRng {
    fn fill(&self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = (self.0.fetch_add(1, Ordering::SeqCst) % 251) as u8;
        }
    }
}

pub fn random_hex(rng: &dyn Rng, bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }
}

/// Default output token ceiling for modern reasoning/tool-using models.
/// Provider adapters clamp this safely to each model's catalog `max_output_tokens`.
pub const DEFAULT_MAX_TOKENS: u32 = 16_384;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    /// Output hit the token limit; callers continue or surface truncation, never crash.
    MaxTokens,
    Other(String),
}

/// Reasoning effort level requested from models that support it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x-high" | "extra_high" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingConfig {
    pub adaptive: bool,
    pub budget_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemBlock {
    pub text: String,
    pub cache_control: Option<crate::message::CacheControl>,
}

impl SystemBlock {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: None,
        }
    }

    pub fn cached(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            cache_control: Some(crate::message::CacheControl::ephemeral()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    /// `outward` or `inner`; adapters never switch lanes on their own.
    pub lane: String,
    pub model: String,
    pub system: Vec<SystemBlock>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDescriptor>,
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

impl ModelRequest {
    pub fn new(lane: &str, model: &str, messages: Vec<Message>) -> Self {
        Self {
            lane: lane.into(),
            model: model.into(),
            system: Vec::new(),
            messages,
            tools: Vec::new(),
            max_tokens: DEFAULT_MAX_TOKENS,
            thinking: None,
            effort: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// A complete content block (tool use, thinking with signature, redacted thinking).
    Block(ContentBlock),
    Usage(Usage),
    Stop(StopReason),
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ModelError {
    #[error("rate limited (retry after {retry_after_ms:?} ms)")]
    RateLimited { retry_after_ms: Option<u64> },
    #[error("credits or quota exhausted: {0}")]
    QuotaExhausted(String),
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    #[error("provider rejected a stale thinking signature")]
    StaleThinkingSignature,
    #[error("invalid request or response: {0}")]
    Invalid(String),
    #[error("cancelled")]
    Cancelled,
}

impl ModelError {
    /// Outage-class errors where a deterministic non-LLM fallback beats failing the turn.
    pub fn is_outage(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::QuotaExhausted(_) | Self::Unavailable(_)
        )
    }
}

pub type ModelStream = Box<dyn Iterator<Item = Result<ModelEvent, ModelError>> + Send>;

pub trait ModelExecutor: Send + Sync {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelResponse {
    pub blocks: Vec<ContentBlock>,
    pub usage: Usage,
    pub stop: StopReason,
}

impl ModelResponse {
    pub fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn into_message(self) -> Message {
        Message::assistant(self.blocks)
    }
}

/// Folds a stream into one response: adjacent text deltas merge into one text block,
/// and thinking deltas not followed by a signed block are dropped (they are not replayable).
pub fn collect_response(stream: ModelStream) -> Result<ModelResponse, ModelError> {
    collect_response_streaming(stream, |_| {})
}

/// Folds a stream into one response while invoking `on_delta` for assistant `TextDelta` chunks in
/// real time.
///
/// Leading whitespace before the first non-whitespace character is buffered so a whitespace-only
/// response (which may trigger a blank-turn retry) never emits spurious deltas. Once a `ToolUse`
/// block arrives in the same step, any trailing text deltas are still collected into `blocks`
/// without being forwarded to `on_delta`.
pub fn collect_response_streaming(
    stream: ModelStream,
    mut on_delta: impl FnMut(&str),
) -> Result<ModelResponse, ModelError> {
    let mut blocks: Vec<ContentBlock> = Vec::new();
    let mut text = String::new();
    let mut pending_ws = String::new();
    let mut emitted_non_ws = false;
    let mut saw_tool_use = false;
    let mut usage = Usage::default();
    let mut stop = StopReason::EndTurn;
    let flush = |text: &mut String, blocks: &mut Vec<ContentBlock>| {
        if !text.is_empty() {
            blocks.push(ContentBlock::text(std::mem::take(text)));
        }
    };
    for event in stream {
        match event? {
            ModelEvent::TextDelta(t) => {
                if !t.is_empty() {
                    text.push_str(&t);
                    if !saw_tool_use {
                        if emitted_non_ws {
                            on_delta(&t);
                        } else if t.trim().is_empty() {
                            pending_ws.push_str(&t);
                        } else {
                            emitted_non_ws = true;
                            if !pending_ws.is_empty() {
                                let mut combined = std::mem::take(&mut pending_ws);
                                combined.push_str(&t);
                                on_delta(&combined);
                            } else {
                                on_delta(&t);
                            }
                        }
                    }
                }
            }
            ModelEvent::ThinkingDelta(_) => {}
            ModelEvent::Block(b) => {
                if matches!(b, ContentBlock::ToolUse { .. }) {
                    saw_tool_use = true;
                }
                flush(&mut text, &mut blocks);
                blocks.push(b);
            }
            ModelEvent::Usage(u) => usage.add(&u),
            ModelEvent::Stop(s) => stop = s,
        }
    }
    flush(&mut text, &mut blocks);
    Ok(ModelResponse {
        blocks,
        usage,
        stop,
    })
}

/// Friend trust ladder; `effective = min(friend, transport ceiling)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    Stranger,
    Acquaintance,
    Friend,
    Family,
}

pub fn effective_trust(friend: Trust, transport_ceiling: Trust) -> Trust {
    friend.min(transport_ceiling)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolContext {
    pub bundle_id: String,
    pub session_id: String,
    pub trust: Trust,
    /// True only when the turn loop verified a digest-bound approval for exactly this call.
    pub approved: bool,
    pub subagent_depth: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ContentBlock>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            media: Vec::new(),
        }
    }

    pub fn ok_with_media(content: impl Into<String>, media: Vec<ContentBlock>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            media,
        }
    }

    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            media: Vec::new(),
        }
    }
}

pub trait ToolExecutor: Send + Sync {
    fn descriptors(&self) -> Vec<ToolDescriptor>;
    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentSpec {
    pub task: String,
    pub context_slice: Vec<Message>,
    pub allowed_tools: Vec<String>,
    pub max_steps: u32,
    pub max_tokens: u64,
    pub timeout_ms: u64,
    pub sandbox_profile: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SubagentHandle {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Completed,
    Failed,
    BudgetExceeded,
    TimedOut,
    Cancelled,
    BlockedOnApproval,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentResult {
    pub status: SubagentStatus,
    pub summary: String,
    pub artifacts: Vec<String>,
    /// Tool-call ids whose results back the summary; empty means the report is unverified.
    pub evidence_refs: Vec<String>,
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpawnError {
    #[error("capability escalation: parent does not hold tool `{0}`")]
    CapabilityEscalation(String),
    #[error("sub-agent depth limit reached")]
    DepthLimit,
    #[error("unknown sub-agent `{0}`")]
    Unknown(String),
}

pub trait SubagentSpawner: Send + Sync {
    fn spawn(&self, spec: SubagentSpec, parent: &ToolContext)
    -> Result<SubagentHandle, SpawnError>;
    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult>;
    fn cancel(&self, handle: &SubagentHandle) -> bool;
}
