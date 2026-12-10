//! Personal memory recall tool (`recall_memory`) backed by `ouro-arc`'s SQLite FTS5 BM25 index.

use ouro_arc::{
    ArcStore, DEFAULT_MEMORY_LIMIT, MAX_MEMORY_LIMIT, MEMORY_KINDS, MemorySearchOptions,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub struct MemoryTools {
    bundle_root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
}

impl MemoryTools {
    pub fn new(
        bundle_root: PathBuf,
        store: Arc<ArcStore>,
        clock: Arc<dyn Clock>,
        redactor: Arc<SecretRedactor>,
    ) -> Self {
        Self {
            bundle_root,
            store,
            clock,
            redactor,
        }
    }

    fn recall_memory(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`recall_memory` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`query` (non-empty string) is required".to_string())?;

        let kinds: Vec<String> = match input.get("kinds") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let s = item
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "`kinds` entries must be non-empty strings".to_string())?;
                    out.push(s.to_string());
                }
                out
            }
            Some(_) => return Err("`kinds` must be an array of strings".into()),
        };

        let limit = match input.get("limit") {
            None | Some(Value::Null) => DEFAULT_MEMORY_LIMIT,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`limit` must be a positive integer".to_string())?;
                if raw == 0 {
                    return Err("`limit` must be at least 1".into());
                }
                usize::try_from(raw)
                    .unwrap_or(MAX_MEMORY_LIMIT)
                    .min(MAX_MEMORY_LIMIT)
            }
        };

        let now_ms = self.clock.now_ms();
        self.store
            .sync_memory_index(Some(&self.bundle_root), now_ms)
            .map_err(|e| e.to_string())?;

        let hits = self
            .store
            .search_memory(
                query,
                &MemorySearchOptions {
                    kinds,
                    limit,
                    now_ms,
                },
            )
            .map_err(|e| e.to_string())?;

        let redacted_hits: Vec<Value> = hits
            .into_iter()
            .map(|h| {
                json!({
                    "kind": h.kind,
                    "id": self.redactor.redact(&h.id),
                    "title": self.redactor.redact(&h.title),
                    "snippet": self.redactor.redact(&h.snippet),
                    "updated_at_ms": h.updated_at_ms,
                    "score": h.score,
                })
            })
            .collect();

        let payload = json!({
            "query": self.redactor.redact(query),
            "hit_count": redacted_hits.len(),
            "hits": redacted_hits,
        });
        let scrubbed = self.redactor.redact_value(&payload);
        Ok(self.redactor.redact(&scrubbed.to_string()))
    }
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "recall_memory",
                "Search personal memory using SQLite FTS5 full-text search ranked by BM25 relevance and recency across continuity records (episodes, obligations, cares, commitments, intentions, packets, habits), diary entries, friend notes, and friend profiles. Accepts a required query string plus optional kinds filter and limit (default 10, capped at 25), incrementally syncing new or updated records before searching. Redacts secrets from all returned hits, requires Friend or Family trust, and performs no destructive mutations. Use this first for natural-language recall across memory; use desk_search for exact literal substring grep and arc_query for structured SQL filtering or counts over state/ouro.db.",
                json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Natural-language search query or keywords to recall from personal memory."
                        },
                        "kinds": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": MEMORY_KINDS
                            },
                            "description": "Optional list of memory kinds to restrict search to."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_MEMORY_LIMIT,
                            "description": "Maximum ranked hits to return (default 10, capped at 25)."
                        }
                    }
                }),
            )
            .with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        if call.name != "recall_memory" {
            return ToolOutcome::error(format!("unknown tool `{}`", call.name));
        }
        match self.recall_memory(&call.input, ctx) {
            Ok(text) => ToolOutcome::ok(text),
            Err(err) => ToolOutcome::error(err),
        }
    }
}
