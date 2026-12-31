//! `recall_memory`, backed by `ouro-arc`, finds what I remember, with provenance. The promises
//! older versions kept are among it, as history: what a person asks for is on a desk card now.
//!
//! Friends are resolved exactly ([`FriendRoster::resolve_reference`]): an id, a handle, or a
//! name only one friend has. Lifecycle state (open or closed) always comes from
//! [`ArcStore::recall_memory`], the same reader the friend context uses.

use crate::friend_context::{
    FriendIdentity, FriendRoster, cite, cite_tag, kind_from_label, kind_label,
};
use crate::hands::memory_reader::{Chosen, MemoryReader, Picked};
use ouro_arc::{
    ArcStore, DEFAULT_MEMORY_LIMIT, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, MAX_MEMORY_LIMIT,
    MEMORY_KINDS, MemoryHit, MemorySearchOptions, day_from_ms, parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The kinds that hold the promises older versions kept.
pub const PROMISE_KINDS: [&str; 2] = [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER];
const MS_PER_DAY: u64 = 86_400_000;

pub struct MemoryTools {
    bundle_root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    reader: Option<Arc<MemoryReader>>,
}

fn optional_str<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim()).filter(|s| !s.is_empty())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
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

/// The `status` filter: `open`, `closed`, or one exact status such as `not_kept`.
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
                    .map(|s| s.trim().to_string())
                    .ok_or_else(|| "`kinds` entries must be strings".to_string())
            })
            // Some models fill every field, so a blank entry names no kind.
            .filter(|kind| kind.as_ref().map_or(true, |kind| !kind.is_empty()))
            .collect(),
        Some(_) => Err("`kinds` must be an array of strings".into()),
    }
}

/// How long a search waits for the model that reads the closest memories. Chosen 28 December 2026
/// by the agent building #4118: five reads of up to 1,000 lines took Claude Opus 5.6 between 5 and
/// 11 seconds, so this leaves room for a slower model. Few were timed, and none through a daemon.
const READING: Duration = Duration::from_secs(60);

/// Said when a search had only the caller's own words to go by.
const LESSER_SEARCH: &str = "only the words of `query`, which misses what was written in others; for a \
     fuller search, call again with `also`";

fn parse_also(input: &Value) -> Result<Vec<String>, String> {
    let words = match input.get("also") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(words)) => vec![words.trim().to_string()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(|word| word.trim().to_string()))
            .collect::<Option<Vec<_>>>()
            .ok_or("`also` entries must be strings")?,
        Some(_) => return Err("`also` must be an array of strings".into()),
    };
    Ok(words.into_iter().filter(|word| !word.is_empty()).collect())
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
pub fn parse_promise_ref(raw: &str) -> Result<String, String> {
    let token = raw
        .trim()
        .trim_start_matches('[')
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(']');
    let id = match token.split_once(':') {
        Some((label, rest)) => match kind_from_label(label) {
            Some(KIND_OBLIGATIONS | KIND_OBLIGATIONS_INNER) => rest,
            Some(kind) => {
                return Err(format!(
                    "`{raw}` cites a {} record, not a promise",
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
            reader: None,
        }
    }

    /// Has `reader` pick what matters from the closest few hundred memories, wherever a search
    /// finds more than it may return. Without it, or when it can't answer, word matching decides.
    #[must_use]
    pub fn with_reader(mut self, reader: Option<Arc<MemoryReader>>) -> Self {
        self.reader = reader;
        self
    }

    fn redacted_json(&self, payload: &Value) -> String {
        let scrubbed = self.redactor.redact_value(payload);
        self.redactor.redact(&scrubbed.to_string())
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
        if let Some(day) = &hit.newer_entry {
            obj.insert("newer_entry".into(), json!(day));
        }
        if let Some(found_as) = hit.found_as {
            obj.insert("found_as".into(), json!(found_as));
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

    fn recall_memory(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        ctx.needs_own("recall_memory")?;
        let query = optional_str(input, "query")?;
        let also = parse_also(input)?;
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
        let options = MemorySearchOptions {
            kinds: kinds.clone(),
            limit,
            now_ms,
        };
        // Before gathering a thousand memories nobody will read.
        let resting = self.reader.as_ref().and_then(|reader| reader.resting());
        let (read, mut unread) = match (query, &self.reader) {
            (Some(query), Some(reader)) if resting.is_none() => {
                match self.read_and_pick(reader, query, &also, &options, &keep, cancel)? {
                    Ok(picked) => (Some(picked), None),
                    Err(why) => (None, Some(why)),
                }
            }
            _ => (None, None),
        };
        let warnings_left_out = read.as_ref().is_some_and(|picked| picked.warnings_left_out);
        let (hits, chosen, more) = match (read, query) {
            (Some(picked), _) => (picked.hits, Some(picked.chosen), false),
            (None, Some(query)) => {
                let found = self.store.recall_closest(query, &also, &options, &keep);
                let found = found.map_err(|e| e.to_string())?;
                (found.hits, None, found.more)
            }
            (None, None) => {
                let listed = self.store.recall_memory(None, &options, &keep);
                (listed.map_err(|e| e.to_string())?, None, false)
            }
        };
        if more && let (Some(reader), Some(why)) = (&self.reader, &resting) {
            unread = Some(reader.skipped(why, now_ms));
        }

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
        let order = if chosen == Some(Chosen::ByReading) {
            "what matters most first, picked by reading the closest memories"
        } else if chosen == Some(Chosen::NoneMatters) {
            "the newest entry where every word matches, if one does, then warnings, then the rest"
        } else if hits.iter().all(|hit| hit.found_as.is_none()) {
            "newest first"
        } else {
            "newest first where every word matches, then warnings and close ones"
        };
        payload.insert("order".into(), json!(order));
        payload.insert("hit_count".into(), json!(hits.len()));
        payload.insert(
            "hits".into(),
            Value::Array(hits.iter().map(|h| self.hit_json(h)).collect()),
        );
        let mut lesser = Vec::new();
        match chosen {
            Some(Chosen::NoneMatters) => lesser.push(
                "the model that read the closest memories found none that matters, so these are \
                 only the nearest by their words"
                    .to_string(),
            ),
            Some(Chosen::OnePlace) => lesser.push(
                "by matching words alone, since the one place goes to the newest entry with every \
                 word; with a higher `limit` I read the closest and pick"
                    .to_string(),
            ),
            _ => {}
        }
        if warnings_left_out {
            lesser.push(
                "every place is taken, and lines that may be warnings were left out; a \
                 higher `limit` leaves room for them"
                    .to_string(),
            );
        }
        // A model would have had nothing to choose if all that matched is here.
        if let Some(why) = unread.filter(|_| more) {
            lesser.push(format!(
                "by matching words alone, since the model that reads the closest memories and \
                 picks what matters didn't answer ({}); what was written in other words may be \
                 missing",
                self.redactor.redact(&why)
            ));
        }
        if query.is_some() && also.is_empty() {
            lesser.push(LESSER_SEARCH.to_string());
        }
        if !lesser.is_empty() {
            payload.insert("searched".into(), json!(lesser.join("; ")));
        }
        if hits.is_empty() {
            payload.insert(
                "hint".into(),
                json!(
                    "Nothing matched; drop a filter or offer other words in `also` to widen the search."
                ),
            );
        }
        Ok(self.redacted_json(&Value::Object(payload)))
    }

    /// The memories a model picked from the closest few hundred, or why it couldn't. When they all
    /// fit there is nothing to pick, so no model is asked.
    fn read_and_pick(
        &self,
        reader: &MemoryReader,
        query: &str,
        also: &[String],
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
        cancel: &CancelToken,
    ) -> Result<Result<Picked, String>, String> {
        let mut found = self
            .store
            .recall_candidates(query, also, options, keep)
            .map_err(|e| e.to_string())?;
        for hit in &mut found.hits {
            hit.title = self.redactor.redact(&hit.title);
            hit.snippet = self.redactor.redact(&hit.snippet);
            for said in [&mut hit.status, &mut hit.due].into_iter().flatten() {
                *said = self.redactor.redact(said);
            }
        }
        Ok(reader.pick(
            &self.redactor.redact(query),
            found,
            options,
            READING,
            cancel,
        ))
    }

    /// One old promise whole: its record, what it says and who it is to. `None` when no promise has
    /// `id`. Not redacted: the caller does that.
    pub fn promise(&self, id: &str) -> Result<Option<Value>, String> {
        let mut found = None;
        for kind in PROMISE_KINDS {
            if let Some(record) = self.store.get_record(kind, id).map_err(|e| e.to_string())? {
                found = Some((kind, record));
                break;
            }
        }
        let Some((kind, record)) = found else {
            return Ok(None);
        };
        let body = record.body;
        let open = ouro_arc::lifecycle_open(kind, &body);
        let status = body["status"].as_str();
        let friend = ["owedTo", "origin"]
            .iter()
            .find_map(|by| body[*by]["friendId"].as_str())
            .map(|id| friend_json(&FriendRoster::load(&self.bundle_root).identity_for_turn(id)));
        let promise = ["content", "delegatedContent", "title", "summary"]
            .iter()
            .find_map(|key| body[*key].as_str());
        Ok(Some(json!({
            "id": record.id,
            "lane": if kind == KIND_OBLIGATIONS_INNER { "inner" } else { "outward" },
            "kind": kind,
            "cite": cite_tag(kind, &record.id, status, open, 0),
            "open": open,
            "status": status,
            "promise": promise,
            "friend": friend,
            "record": body,
        })))
    }
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "recall_memory",
                "Search what I remember: continuity records, diary, friend notes and profiles. This is history: for how something stands now, check its live source, such as App Store Connect, `gh` or CI. With many hits, I read the closest and put what matters first, in up to a minute. Hits are cited like `[obligation:<id> status=pending]`; `newer_entry: <date>` marks one that may be out of date. `found_as` marks a `warning`, which could keep somebody from harm, so read it whatever you were asked, and a `close` hit, which may be about something else. Read-only, redacts secrets, and needs Own or Family trust.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Who, what and when, in a few words, such as `Pip exam 14 June`; leave it out to list everything newest first."
                        },
                        "also": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "20 to 40 single words the note itself might use, since it seldom uses mine: picture the different things it could say, and take the telling words of each. Synonyms, objects, places, feelings, reasons, what they'd want or refuse, and what could hurt them (`dizzy`, `inhaler`, `ladder`), in every language they write in. Without it I find only the words of `query`."
                        },
                        "kinds": {
                            "type": "array",
                            "items": {"type": "string", "enum": MEMORY_KINDS},
                            "description": "Only these memory kinds."
                        },
                        "status": {
                            "type": "string",
                            "description": "`open` or `closed` promise-like records, or one exact status such as `pending` or `not_kept`."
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
                            "description": "Most hits to return (default 10, at most 30)."
                        }
                    }
                }),
            )
            .with_effect(Effect::Read, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        let result = match call.name.as_str() {
            "recall_memory" => self.recall_memory(&call.input, ctx, cancel),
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
            newer_entry: None,
            found_as: None,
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
