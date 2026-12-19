//! Personal memory tools backed by `ouro-arc`: `recall_memory` finds what I remember with
//! provenance, `record_episode` keeps what happened with someone, and `track_promise` opens and
//! closes the promises that lead each friend's continuity context.
//!
//! Friends are resolved exactly ([`FriendRoster::resolve_reference`]): an id, a handle, or a
//! name only one friend has. Lifecycle state (open or closed) always comes from
//! [`ArcStore::recall_memory`], the same reader the friend context uses.

use crate::friend_context::{
    FriendIdentity, FriendRoster, cite, cite_tag, kind_from_label, kind_label,
};
use ouro_arc::{
    ArcError, ArcStore, DEFAULT_MEMORY_LIMIT, KIND_EPISODES, KIND_OBLIGATIONS, MAX_MEMORY_LIMIT,
    MEMORY_KINDS, MemoryHit, MemorySearchOptions, day_from_ms, format_iso8601_utc,
    parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_mind::reflection::same_promise;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bound on a summary, reason, promise or note written by these tools.
const MAX_MEMORY_TEXT_CHARS: usize = 2_000;
const SALIENCE_LEVELS: &[&str] = &["low", "medium", "high", "critical"];
const PROMISE_ACTIONS: &[&str] = &["open", "done", "cancel"];
const MS_PER_DAY: u64 = 86_400_000;

pub struct MemoryTools {
    bundle_root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sequence: AtomicU64,
}

fn require_trust(tool: &str, ctx: &ToolContext) -> Result<(), String> {
    if ctx.trust < Trust::Friend {
        return Err(format!(
            "`{tool}` requires Friend or Family trust; effective trust is {:?}",
            ctx.trust
        ));
    }
    Ok(())
}

fn optional_str<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim()).filter(|s| !s.is_empty())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn required_str<'a>(input: &'a Value, key: &str, what: &str) -> Result<&'a str, String> {
    optional_str(input, key)?.ok_or_else(|| format!("`{key}` is required: {what}"))
}

fn bounded_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_MEMORY_TEXT_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_MEMORY_TEXT_CHARS - 3).collect();
    out.push_str("...");
    out
}

/// Epoch milliseconds for an ISO date (`2026-12-01`, the start of that UTC day, or its last
/// millisecond with `end_of_day`) or an RFC-3339 UTC date-time (`2026-12-01T17:00:00Z`).
fn parse_when(key: &str, raw: &str, end_of_day: bool) -> Result<u64, String> {
    let raw = raw.trim();
    let date_only = raw.len() == 10;
    let full = if date_only {
        format!("{raw}T00:00:00Z")
    } else {
        raw.to_string()
    };
    let ms = parse_iso8601_utc_ms(&full).map_err(|e| {
        format!(
            "`{key}` must be an ISO date like 2026-12-01 or a UTC date-time like \
             2026-12-01T17:00:00Z ({e})"
        )
    })?;
    Ok(if date_only && end_of_day {
        ms + MS_PER_DAY - 1
    } else {
        ms
    })
}

fn normalize_status(raw: &str) -> String {
    raw.trim().to_lowercase().replace([' ', '-'], "_")
}

/// The `status` filter: `open`, `closed`, or one exact status such as `fulfilled`.
enum StatusFilter {
    Open,
    Closed,
    Exactly(String),
}

impl StatusFilter {
    fn parse(raw: &str) -> Self {
        match normalize_status(raw).as_str() {
            "open" => Self::Open,
            "closed" => Self::Closed,
            other => Self::Exactly(other.to_string()),
        }
    }

    fn accepts(&self, hit: &MemoryHit) -> bool {
        match self {
            Self::Open => hit.open == Some(true),
            Self::Closed => hit.open == Some(false),
            Self::Exactly(status) => hit
                .status
                .as_deref()
                .is_some_and(|s| normalize_status(s) == *status),
        }
    }
}

fn parse_kinds(input: &Value) -> Result<Vec<String>, String> {
    match input.get("kinds") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| "`kinds` entries must be non-empty strings".to_string())
            })
            .collect(),
        Some(_) => Err("`kinds` must be an array of strings".into()),
    }
}

fn parse_limit(input: &Value) -> Result<usize, String> {
    match input.get("limit") {
        None | Some(Value::Null) => Ok(DEFAULT_MEMORY_LIMIT),
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| "`limit` must be a positive integer".to_string())?;
            if raw == 0 {
                return Err("`limit` must be at least 1".into());
            }
            Ok(usize::try_from(raw)
                .unwrap_or(MAX_MEMORY_LIMIT)
                .min(MAX_MEMORY_LIMIT))
        }
    }
}

/// A promise id from a bare id, `obligation:<id>` or a pasted `[obligation:<id> ...]` citation.
fn parse_promise_ref(raw: &str) -> Result<String, String> {
    let token = raw
        .trim()
        .trim_start_matches('[')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(']');
    let id = match token.split_once(':') {
        Some((label, rest)) => match kind_from_label(label) {
            Some(KIND_OBLIGATIONS) => rest,
            Some(kind) => {
                return Err(format!(
                    "`{raw}` cites a {} record, not a promise; track_promise closes obligations, \
                     and arc_upsert updates other records",
                    kind_label(kind)
                ));
            }
            None => token,
        },
        None => token,
    };
    if id.is_empty() {
        return Err(
            "`id` is empty; pass the promise id or its `[obligation:<id> ...]` citation".into(),
        );
    }
    Ok(id.to_string())
}

fn friend_json(friend: &FriendIdentity) -> Value {
    json!({"id": friend.id, "name": friend.display_name()})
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
            on_arc_write: None,
            sequence: AtomicU64::new(0),
        }
    }

    /// Calls `hook` after every continuity record these tools write, as `arc_upsert` does, so
    /// git-sync snapshots know they are dirty.
    pub fn with_arc_write_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_arc_write = Some(hook);
        self
    }

    fn after_write(&self) {
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
    }

    fn redacted_json(&self, payload: &Value) -> String {
        let scrubbed = self.redactor.redact_value(payload);
        self.redactor.redact(&scrubbed.to_string())
    }

    /// Eight hex characters that keep ids written in the same millisecond apart.
    fn short_hash(&self, now_ms: u64, parts: &[&str]) -> String {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Sha256::new();
        hasher.update(now_ms.to_le_bytes());
        hasher.update(sequence.to_le_bytes());
        for part in parts {
            hasher.update(part.as_bytes());
            hasher.update([0u8]);
        }
        hasher
            .finalize()
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn hit_json(&self, hit: &MemoryHit) -> Value {
        let mut obj = Map::new();
        obj.insert("cite".into(), json!(cite(hit)));
        obj.insert("kind".into(), json!(hit.kind));
        obj.insert("id".into(), json!(self.redactor.redact(&hit.id)));
        obj.insert("title".into(), json!(self.redactor.redact(&hit.title)));
        obj.insert("snippet".into(), json!(self.redactor.redact(&hit.snippet)));
        if hit.updated_at_ms > 0 {
            obj.insert("when".into(), json!(day_from_ms(hit.updated_at_ms)));
        }
        obj.insert("updated_at_ms".into(), json!(hit.updated_at_ms));
        obj.insert("score".into(), json!(hit.score));
        if let Some(status) = &hit.status {
            obj.insert("status".into(), json!(status));
        }
        if let Some(open) = hit.open {
            obj.insert("open".into(), json!(open));
        }
        if let Some(due) = &hit.due {
            obj.insert("due".into(), json!(due));
        }
        if !hit.friend_ids.is_empty() {
            obj.insert("friend_ids".into(), json!(hit.friend_ids));
        }
        Value::Object(obj)
    }

    fn recall_memory(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        require_trust("recall_memory", ctx)?;
        let query = optional_str(input, "query")?;
        let kinds = parse_kinds(input)?;
        let limit = parse_limit(input)?;
        let status_raw = optional_str(input, "status")?;
        let status = status_raw.map(StatusFilter::parse);
        let roster = FriendRoster::load(&self.bundle_root);
        let friend = optional_str(input, "friend")?
            .map(|raw| roster.resolve_reference(raw))
            .transpose()?;
        let since_raw = optional_str(input, "since")?;
        let until_raw = optional_str(input, "until")?;
        let since = since_raw
            .map(|raw| parse_when("since", raw, false))
            .transpose()?;
        let until = until_raw
            .map(|raw| parse_when("until", raw, true))
            .transpose()?;
        if let (Some(from), Some(to)) = (since, until)
            && from > to
        {
            return Err("`since` is after `until`".into());
        }

        let now_ms = self.clock.now_ms();
        self.store
            .sync_memory_index(Some(&self.bundle_root), now_ms)
            .map_err(|e| e.to_string())?;
        let keep = |hit: &MemoryHit| {
            status.as_ref().is_none_or(|s| s.accepts(hit))
                && friend.as_ref().is_none_or(|f| roster.links(f, hit))
                && since.is_none_or(|from| hit.updated_at_ms >= from)
                && until.is_none_or(|to| hit.updated_at_ms > 0 && hit.updated_at_ms <= to)
        };
        let hits = self
            .store
            .recall_memory(
                query,
                &MemorySearchOptions {
                    kinds: kinds.clone(),
                    limit,
                    now_ms,
                },
                &keep,
            )
            .map_err(|e| e.to_string())?;

        let mut filters = Map::new();
        if !kinds.is_empty() {
            filters.insert("kinds".into(), json!(kinds));
        }
        if let Some(raw) = status_raw {
            filters.insert("status".into(), json!(raw));
        }
        if let Some(friend) = &friend {
            filters.insert("friend".into(), friend_json(friend));
        }
        if let Some(raw) = since_raw {
            filters.insert("since".into(), json!(raw));
        }
        if let Some(raw) = until_raw {
            filters.insert("until".into(), json!(raw));
        }

        let mut payload = Map::new();
        if let Some(query) = query {
            payload.insert("query".into(), json!(query));
        }
        if !filters.is_empty() {
            payload.insert("filters".into(), Value::Object(filters));
        }
        let order = if query.is_some() {
            "relevance"
        } else {
            "newest first"
        };
        payload.insert("order".into(), json!(order));
        payload.insert("hit_count".into(), json!(hits.len()));
        payload.insert(
            "hits".into(),
            Value::Array(hits.iter().map(|h| self.hit_json(h)).collect()),
        );
        if hits.is_empty() {
            payload.insert(
                "hint".into(),
                json!(
                    "Nothing matched; drop a filter or use fewer query words to widen the search."
                ),
            );
        }
        Ok(self.redacted_json(&Value::Object(payload)))
    }

    fn record_episode(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        require_trust("record_episode", ctx)?;
        let summary = required_str(input, "summary", "a sentence or two on what happened")?;
        let why = optional_str(input, "why_it_mattered")?;
        let salience = optional_str(input, "salience")?
            .unwrap_or("medium")
            .to_lowercase();
        if !SALIENCE_LEVELS.contains(&salience.as_str()) {
            return Err(format!(
                "`salience` must be one of {}, not `{salience}`",
                SALIENCE_LEVELS.join(", ")
            ));
        }
        let roster = FriendRoster::load(&self.bundle_root);
        let friend = optional_str(input, "friend")?
            .map(|raw| roster.resolve_reference(raw))
            .transpose()?;
        let now_ms = self.clock.now_ms();
        let when_ms = optional_str(input, "when")?
            .map(|raw| parse_when("when", raw, false))
            .transpose()?
            .unwrap_or(now_ms);
        let timestamp = format_iso8601_utc(when_ms);
        let id = format!(
            "ep-{now_ms}-{}",
            self.short_hash(now_ms, &[summary, &ctx.session_id])
        );
        let friend_ids: Vec<&str> = friend.iter().map(|f| f.id.as_str()).collect();
        let mut body = json!({
            "id": id,
            "timestamp": timestamp,
            "kind": "turning_point",
            "summary": bounded_text(summary),
            "whyItMattered": why.map(bounded_text).unwrap_or_default(),
            "relatedEntities": friend_ids,
            "salience": salience,
            "meta": {"source": "record_episode", "sessionId": ctx.session_id},
        });
        if !friend_ids.is_empty() {
            body["friendIds"] = json!(friend_ids);
        }
        self.store
            .put_record(KIND_EPISODES, &id, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();

        let payload = json!({
            "recorded": cite_tag(KIND_EPISODES, &id, None, None, when_ms),
            "id": id,
            "timestamp": timestamp,
            "friend": friend.as_ref().map(friend_json),
        });
        Ok(self.redacted_json(&payload))
    }

    fn track_promise(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        require_trust("track_promise", ctx)?;
        match required_str(input, "action", "`open`, `done` or `cancel`")? {
            "open" => self.open_promise(input, ctx),
            "done" => self.close_promise(input, false),
            "cancel" => self.close_promise(input, true),
            other => Err(format!(
                "`action` must be one of {}, not `{other}`",
                PROMISE_ACTIONS.join(", ")
            )),
        }
    }

    fn open_promise(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let roster = FriendRoster::load(&self.bundle_root);
        let friend = roster.resolve_reference(required_str(
            input,
            "friend",
            "who the promise is to: a friend id, a handle, or a name only one friend has",
        )?)?;
        let promise = required_str(input, "promise", "what I promised, in a sentence")?;
        let due = optional_str(input, "due")?;
        if let Some(raw) = due {
            parse_when("due", raw, false)?;
        }
        let now_ms = self.clock.now_ms();
        let now = format_iso8601_utc(now_ms);
        let id = format!(
            "{now_ms}-{}",
            self.short_hash(now_ms, &[promise, &friend.id, &ctx.session_id])
        );
        let channel = ctx
            .session_id
            .split_once(':')
            .map_or("session", |(channel, _)| channel);
        let mut body = json!({
            "id": id,
            "origin": {"friendId": friend.id, "channel": channel, "key": ctx.session_id},
            "sourceProvenance": {
                "kind": "agent_promise",
                "source": "track_promise",
                "ref": ctx.session_id
            },
            "content": bounded_text(promise),
            "status": "pending",
            "createdAt": now,
            "updatedAt": now,
        });
        if let Some(raw) = due {
            body["dueAt"] = json!(raw);
        }
        self.store
            .put_record(KIND_OBLIGATIONS, &id, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();

        let payload = json!({
            "opened": cite_tag(KIND_OBLIGATIONS, &id, Some("pending"), Some(true), now_ms),
            "id": id,
            "friend": friend_json(&friend),
            "promise": bounded_text(promise),
            "due": due,
        });
        Ok(self.redacted_json(&payload))
    }

    fn close_promise(&self, input: &Value, cancel: bool) -> Result<String, String> {
        let id = parse_promise_ref(required_str(
            input,
            "id",
            "the promise id or its `[obligation:<id> ...]` citation",
        )?)?;
        let note = optional_str(input, "note")?;
        let now_ms = self.clock.now_ms();
        let record = self
            .store
            .get_record(KIND_OBLIGATIONS, &id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "no promise has id `{id}`; recall_memory with status `open` lists open promises \
                     and their ids"
                )
            })?;
        let current = self
            .store
            .recall_memory(
                None,
                &MemorySearchOptions {
                    kinds: vec![KIND_OBLIGATIONS.to_string()],
                    limit: 1,
                    now_ms,
                },
                &|hit: &MemoryHit| hit.id == id,
            )
            .map_err(|e| e.to_string())?;
        if let Some(hit) = current.first()
            && hit.open == Some(false)
        {
            let repeats = self.close_repeats(&id, &record.body, cancel, now_ms)?;
            let mut payload = json!({
                "already": cite(hit),
                "id": id,
                "promise": hit.title,
                "note": "already closed; nothing changed",
            });
            if !repeats.is_empty() {
                self.after_write();
                payload["note"] = json!("already closed; closed its repeats");
                payload["alsoClosed"] = json!(repeats);
            }
            return Ok(self.redacted_json(&payload));
        }

        let mut body = record.body.clone();
        let Some(obj) = body.as_object_mut() else {
            return Err(format!(
                "promise `{id}` is not a JSON object; inspect it with arc_query and repair it with \
                 arc_upsert"
            ));
        };
        let now = format_iso8601_utc(now_ms);
        let note = note.map(bounded_text);
        crate::close_obligation(obj, &now, cancel, note.as_deref());
        let title = current
            .first()
            .map(|hit| hit.title.clone())
            .unwrap_or_else(|| id.clone());
        self.store
            .cas_update(KIND_OBLIGATIONS, &id, record.generation, &body)
            .map_err(|e| match e {
                ArcError::Conflict { .. } => {
                    format!("promise `{id}` changed while closing it; call track_promise again")
                }
                other => other.to_string(),
            })?;
        let repeats = self.close_repeats(&id, &body, cancel, now_ms)?;
        self.after_write();

        let mut payload = json!({
            "closed": cite_tag(KIND_OBLIGATIONS, &id, Some("fulfilled"), Some(false), now_ms),
            "as": if cancel { "cancelled" } else { "done" },
            "id": id,
            "promise": title,
        });
        if !repeats.is_empty() {
            payload["alsoClosed"] = json!(repeats);
        }
        Ok(self.redacted_json(&payload))
    }

    /// Closes the open promises reflection extracted that say the same as promise `id` (`body`)
    /// to the same friend: said again in passing, they close with it. Returns their ids.
    fn close_repeats(
        &self,
        id: &str,
        body: &Value,
        cancel: bool,
        now_ms: u64,
    ) -> Result<Vec<String>, String> {
        let (Some(friend), Some(content)) = (crate::owed_friend(body), body["content"].as_str())
        else {
            return Ok(Vec::new());
        };
        crate::close_reflected_repeats(
            &self.store,
            friend,
            |other| same_promise(content, other),
            None,
            cancel,
            &format!("same promise as {id}"),
            now_ms,
        )
        .map_err(|e| e.to_string())
    }
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "recall_memory",
                "Recall what I remember, with provenance: continuity records (episodes, obligations, cares, commitments, intentions, packets, habits), diary entries, friend notes and friend profiles, each hit cited like `[obligation:<id> status=pending]` with its status, open or closed state, due time and date. With a query it ranks by FTS5 BM25 relevance plus recency; without one it lists newest first, and filters narrow either way: `status` (`open`, `closed` or an exact status), `friend` (a friend id, a handle, or a name only one friend has), and `since`/`until` dates, so \"what did I promise Jordan?\" is {\"friend\":\"Jordan\",\"status\":\"open\"} and \"what happened with Sam this month?\" is {\"friend\":\"Sam\",\"kinds\":[\"episodes\"],\"since\":\"2026-12-01\"}. Read-only apart from refreshing the search index, redacts secrets, and requires Friend or Family trust. Use desk_search for exact literal substrings and arc_query for SQL filtering or counts over state/ouro.db.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Words to search for, ranked by relevance; leave it out to list newest first."
                        },
                        "kinds": {
                            "type": "array",
                            "items": {"type": "string", "enum": MEMORY_KINDS},
                            "description": "Only these memory kinds."
                        },
                        "status": {
                            "type": "string",
                            "description": "`open` or `closed` promise-like records, or one exact status such as `pending` or `fulfilled`."
                        },
                        "friend": {
                            "type": "string",
                            "description": "Only memories explicitly linked to this friend: a friend id, a `transport:handle`, or a name only one friend has."
                        },
                        "since": {
                            "type": "string",
                            "description": "Only memories dated on or after this ISO date (`2026-12-01`) or UTC date-time."
                        },
                        "until": {
                            "type": "string",
                            "description": "Only memories dated on or before this ISO date (the whole day counts) or UTC date-time."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_MEMORY_LIMIT,
                            "description": "Most hits to return (default 10, at most 25)."
                        }
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "record_episode",
                "Keep something that happened as an episode in my continuity log: what happened, optionally why it mattered, when (an ISO date or UTC date-time, default now), how much it matters (`low`, `medium`, `high` or `critical`, default `medium`), and who it was with. A `friend` (a friend id, a handle, or a name only one friend has) links the episode to them, so it appears in their friend context and in recall_memory with that friend; a name more than one friend shares is refused with the friend ids to choose from. Writes one record to state/ouro.db, returns its citation like `[episode:<id> 2026-12-10]`, and requires Friend or Family trust. Use track_promise for something I owe someone, friend_note_write for a lasting fact about a person, and desk_record_write for diary prose.",
                json!({
                    "type": "object",
                    "required": ["summary"],
                    "properties": {
                        "summary": {"type": "string", "description": "What happened, in a sentence or two."},
                        "why_it_mattered": {"type": "string", "description": "Why it is worth remembering."},
                        "friend": {"type": "string", "description": "Who it happened with: a friend id, a `transport:handle`, or a name only one friend has."},
                        "when": {"type": "string", "description": "When it happened: an ISO date or UTC date-time (default now)."},
                        "salience": {"type": "string", "enum": SALIENCE_LEVELS, "description": "How much it matters (default `medium`)."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "track_promise",
                "Track a promise I made to a friend from start to finish: `open` records it (with `friend`, `promise`, and an optional `due` ISO date or UTC date-time), `done` marks it kept, and `cancel` drops it when it no longer applies (both take the promise `id` or its `[obligation:<id> ...]` citation, plus an optional `note`). Open promises lead that friend's context, soonest due first, until they are closed, and closing a promise that is already closed only reports its status. Closing one also closes the promises reflection picked up from my saying the same thing in passing to that friend, listed in `alsoClosed`. Writes the obligation to state/ouro.db in the v1 shape (a cancelled promise is stored as fulfilled with `cancelledAt`), returns its citation, and requires Friend or Family trust. Use recall_memory with status `open` to find open promises, and record_episode for things that happened.",
                json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": {"type": "string", "enum": PROMISE_ACTIONS, "description": "`open` a new promise, mark it `done`, or `cancel` it."},
                        "friend": {"type": "string", "description": "For `open`: who the promise is to, as a friend id, a `transport:handle`, or a name only one friend has."},
                        "promise": {"type": "string", "description": "For `open`: what I promised, in a sentence."},
                        "due": {"type": "string", "description": "For `open`: when it is due, as an ISO date or UTC date-time."},
                        "id": {"type": "string", "description": "For `done` and `cancel`: the promise id or its `[obligation:<id> ...]` citation."},
                        "note": {"type": "string", "description": "For `done` and `cancel`: how it was kept, or why it no longer applies."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "recall_memory" => self.recall_memory(&call.input, ctx),
            "record_episode" => self.record_episode(&call.input, ctx),
            "track_promise" => self.track_promise(&call.input, ctx),
            other => Err(format!("unknown tool `{other}`")),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(err) => ToolOutcome::error(err),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn parses_dates_statuses_and_promise_references() {
        assert_eq!(
            parse_when("since", "2026-12-01", false).unwrap(),
            1_796_083_200_000
        );
        assert_eq!(
            parse_when("until", "2026-12-01", true).unwrap(),
            1_796_083_200_000 + MS_PER_DAY - 1
        );
        assert_eq!(
            parse_when("when", "2026-12-01T17:00:00Z", true).unwrap(),
            1_796_083_200_000 + 17 * 3_600_000
        );
        let err = parse_when("since", "last week", false).unwrap_err();
        assert!(err.contains("ISO date like 2026-12-01"), "{err}");

        let hit = |status: Option<&str>, open: Option<bool>| MemoryHit {
            kind: KIND_OBLIGATIONS.into(),
            id: "x".into(),
            title: String::new(),
            snippet: String::new(),
            updated_at_ms: 0,
            score: 0.0,
            status: status.map(str::to_string),
            open,
            due: None,
            due_at_ms: None,
            friend_ids: Vec::new(),
            people: Vec::new(),
        };
        assert!(StatusFilter::parse("open").accepts(&hit(Some("pending"), Some(true))));
        assert!(!StatusFilter::parse("Open").accepts(&hit(Some("fulfilled"), Some(false))));
        assert!(StatusFilter::parse("closed").accepts(&hit(Some("fulfilled"), Some(false))));
        assert!(
            StatusFilter::parse("waiting-for merge")
                .accepts(&hit(Some("waiting_for_merge"), Some(true)))
        );
        assert!(!StatusFilter::parse("pending").accepts(&hit(None, None)));

        assert_eq!(parse_promise_ref("1796-abc").unwrap(), "1796-abc");
        assert_eq!(
            parse_promise_ref("obligation:1796-abc").unwrap(),
            "1796-abc"
        );
        assert_eq!(
            parse_promise_ref("[obligation:1796-abc status=pending]").unwrap(),
            "1796-abc"
        );
        assert_eq!(
            parse_promise_ref("[obligation:1796-abc]").unwrap(),
            "1796-abc"
        );
        let care = parse_promise_ref("[care:c-1 status=active]").unwrap_err();
        assert!(care.contains("cites a care record"), "{care}");
        assert!(parse_promise_ref("[]").is_err());
    }
}
