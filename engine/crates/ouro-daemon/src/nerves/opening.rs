//! What a conversation carries before a person's first word, counted on the latest family chat
//! turn. `ouro-v2 doctor` says it. A turn's context takes the room that the rest leaves
//! (`proprioception::room_left`); nothing else is ever left out because of it.

use ouro_core::ToolDescriptor;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

// 20k: Ari 2026-12-31, a hard cap of about 20k tokens on what loads before a person's first word;
// chosen, a guess at what is enough, not measured.
pub const OPENING_TOKENS_LIMIT: u64 = 20_000;

/// Bytes a token takes in prose and in a tool's JSON, as claude-opus-5.6 counted this engine's own
/// on 2026-12-31. Tools are denser, so one ratio for both would hide a quarter of them.
const PROSE_BYTES: f64 = 3.4;
const TOOL_BYTES: f64 = 2.65;
/// In a turn's context, which is full of ids, times and calls. 2.75: arimendelow 2027-01-02, from
/// 42 real ones of 1,500 bytes and up. claude-opus-5.6 counted a token for each 2.44 bytes (2.30 to
/// 2.58), and this gives that at the 1.13 below. In GPT they are denser than prose by as much.
const CONTEXT_BYTES: f64 = 2.75;
/// What a model is taken to count for each estimated token until it has counted a short chat.
/// 1.13: arimendelow 2027-01-02, what claude-opus-5.6 counted on two real agents, and the most of
/// nine models: the newer Claudes count alike, and older ones, GPT and Grok count less, so
/// with those a turn may leave out more than it has to until its first short chat.
const USUAL_SCALE: f64 = 1.13;

pub fn prose_tokens(bytes: usize) -> f64 {
    bytes as f64 / PROSE_BYTES
}

pub fn context_tokens(bytes: usize) -> f64 {
    bytes as f64 / CONTEXT_BYTES
}

pub(crate) fn context_bytes(tokens: f64) -> usize {
    (tokens * CONTEXT_BYTES) as usize
}

/// What `tool` costs, as a provider is sent it.
pub fn tool_tokens(tool: &ToolDescriptor) -> f64 {
    let sent = json!({
        "name": tool.name, "description": tool.description, "input_schema": tool.input_schema,
    });
    sent.to_string().len() as f64 / TOOL_BYTES
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Engine,
    /// The agent's own psyche files.
    Own,
    Skills,
    Tools,
    Board,
    /// The rest of the turn's context: who wrote, when, where to answer.
    Turn,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub kind: Kind,
    pub name: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opening {
    pub at_ms: u64,
    pub model: String,
    /// The agent's own `frontTools` chose the loaded tools.
    pub own_front: bool,
    /// The build that counted it. Empty: one from before this was kept.
    #[serde(default)]
    pub engine: String,
    /// What the provider counts for each estimated token. `None`: it has counted no short chat,
    /// and the parts are at [`USUAL_SCALE`].
    pub scale: Option<f64>,
    pub parts: Vec<Part>,
}

impl Opening {
    /// `parts` hold estimates, `others` the estimate for the rest of the request, and `counted`
    /// what the provider said the whole of it was. In a long chat that count is mostly about the
    /// history, so it uses the scale `last` has from a short one.
    pub(crate) fn new(
        at_ms: u64,
        model: &str,
        own_front: bool,
        parts: Vec<(Kind, String, f64)>,
        counted: u64,
        others: f64,
        last: Option<Self>,
    ) -> Self {
        let own: f64 = parts.iter().map(|p| p.2).sum();
        let scale = if others <= own / 4.0 {
            Some(counted as f64 / (own + others))
        } else {
            last.and_then(|l| l.counted_by(model))
        };
        let parts = parts.into_iter().map(|(kind, name, tokens)| Part {
            kind,
            name,
            tokens: (tokens * scale.unwrap_or(USUAL_SCALE)).round() as u64,
        });
        Self {
            at_ms,
            model: model.into(),
            own_front,
            engine: ouro_core::build::identity(),
            scale,
            parts: parts.collect(),
        }
    }

    fn counted_by(&self, model: &str) -> Option<f64> {
        // One with no build may be a stand-in's, which was once kept as the usual model's.
        self.scale
            .filter(|_| self.model == model && !self.engine.is_empty())
    }

    /// What `model` counts for each estimated token.
    pub(crate) fn scale_for(bundle_root: &Path, model: &str) -> f64 {
        let counted = Self::read(bundle_root).and_then(|last| last.counted_by(model));
        counted.unwrap_or(USUAL_SCALE)
    }

    pub fn total(&self) -> u64 {
        self.parts.iter().map(|p| p.tokens).sum()
    }

    fn path(bundle_root: &Path) -> PathBuf {
        bundle_root.join("state/opening.json")
    }

    /// The latest one counted, if any was.
    pub fn read(bundle_root: &Path) -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::path(bundle_root)).ok()?).ok()
    }

    pub(crate) fn save(&self, bundle_root: &Path) -> Result<(), String> {
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        crate::models::write_atomically(&Self::path(bundle_root), &text)
    }
}
