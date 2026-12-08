//! The daemon's built-in tools: the durable-memory writes the `beforeTrim` flush may use.

use ouro_arc::ArcStore;
use ouro_core::{Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use ouro_mind::{DeskKind, DeskRecord};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub struct DaemonTools {
    desk: DeskRecord,
    bundle_root: PathBuf,
    clock: Arc<dyn Clock>,
}

impl DaemonTools {
    pub fn new(bundle_root: PathBuf, clock: Arc<dyn Clock>) -> Self {
        Self {
            desk: DeskRecord::new(&bundle_root),
            bundle_root,
            clock,
        }
    }

    fn arc_upsert(&self, input: &Value) -> Result<String, String> {
        let kind = input["kind"].as_str().ok_or("`kind` is required")?;
        let id = input["id"].as_str().ok_or("`id` is required")?;
        let body = input.get("body").ok_or("`body` is required")?;
        let store = ArcStore::open_bundle(&self.bundle_root).map_err(|e| e.to_string())?;
        let generation = match store.get_record(kind, id).map_err(|e| e.to_string())? {
            Some(existing) => store
                .cas_update(kind, id, existing.generation, body)
                .map_err(|e| e.to_string())?,
            None => store
                .put_record(kind, id, body)
                .map_err(|e| e.to_string())?,
        };
        Ok(format!("{kind}/{id} saved at generation {generation}"))
    }
}

impl ToolExecutor for DaemonTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "desk_record_write",
                "Append a note to today's diary in desk/_record.",
                json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "friend_note_write",
                "Append a note about a friend to desk/_record/notes.",
                json!({"type":"object","properties":{"friend":{"type":"string"},"text":{"type":"string"}},"required":["friend","text"]}),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "arc_upsert",
                "Create or update one arc record (obligation, care, intention, commitment...).",
                json!({"type":"object","properties":{"kind":{"type":"string"},"id":{"type":"string"},"body":{"type":"object"}},"required":["kind","id","body"]}),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "desk_record_write" => call.input["text"]
                .as_str()
                .ok_or_else(|| "`text` is required".to_string())
                .and_then(|text| {
                    self.desk
                        .append(
                            DeskKind::Diary,
                            &ouro_arc::day_from_ms(self.clock.now_ms()),
                            text,
                        )
                        .map(|p| format!("appended to {}", p.display()))
                        .map_err(|e| e.to_string())
                }),
            "friend_note_write" => {
                match (call.input["friend"].as_str(), call.input["text"].as_str()) {
                    (Some(friend), Some(text)) => self
                        .desk
                        .append(DeskKind::Notes, &format!("friend-{friend}"), text)
                        .map(|p| format!("appended to {}", p.display()))
                        .map_err(|e| e.to_string()),
                    _ => Err("`friend` and `text` are required".into()),
                }
            }
            "arc_upsert" => self.arc_upsert(&call.input),
            other => Err(format!(
                "unknown tool `{other}` in session {}",
                ctx.session_id
            )),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}
