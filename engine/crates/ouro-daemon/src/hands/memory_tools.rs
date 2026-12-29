//! Personal memory tools backed by `ouro-arc`: `recall_memory` finds what I remember with
//! provenance, and `track_promise` opens and closes the promises that lead each friend's
//! continuity context.
//!
//! Friends are resolved exactly ([`FriendRoster::resolve_reference`]): an id, a handle, or a
//! name only one friend has. Lifecycle state (open or closed) always comes from
//! [`ArcStore::recall_memory`], the same reader the friend context uses.

use crate::friend_context::{
    FriendIdentity, FriendRoster, cite, cite_tag, kind_from_label, kind_label,
};
use crate::hands::memory_reader::{Chosen, MemoryReader, Picked};
use crate::heart::obligations::{
    ASKED, Keeper, OUTCOMES, PROMISE_KINDS, close_obligation, deadline, keeper, steps_left, title,
    unfinished_ask, unkept,
};
use ouro_arc::{
    ArcError, ArcStore, Calendar, DEFAULT_MEMORY_LIMIT, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    MAX_MEMORY_LIMIT, MEMORY_KINDS, Mark, MemoryHit, MemorySearchOptions, Moment, MomentKind,
    Record, Span, format_iso8601_utc, parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Upper bound on a summary, reason, promise or note written by these tools.
const MAX_MEMORY_TEXT_CHARS: usize = 2_000;
const PROMISE_ACTIONS: &[&str] = &["open", "step", "link", "close"];
/// What `told` says when the person needs no message.
const NOT_NEEDED: &str = "not needed";

pub struct MemoryTools {
    bundle_root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sequence: AtomicU64,
    reader: Option<Arc<MemoryReader>>,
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

/// Epoch milliseconds for an ISO date (`2026-12-01`, the start of that day in UTC) or an RFC-3339
/// UTC date-time (`2026-12-01T17:00:00Z`).
fn parse_when(key: &str, raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    let full = if raw.len() == 10 {
        format!("{raw}T00:00:00Z")
    } else {
        raw.to_string()
    };
    parse_iso8601_utc_ms(&full).map_err(|e| {
        format!(
            "`{key}` must be an ISO date like 2026-12-01 or a UTC date-time like \
             2026-12-01T17:00:00Z ({e})"
        )
    })
}

fn format_when(ms: u64) -> String {
    let stamp = format_iso8601_utc(ms);
    match ms % 1_000 {
        0 => stamp,
        fraction => format!("{}.{fraction:03}Z", stamp.trim_end_matches('Z')),
    }
}

/// Where a range of memories starts or ends: a day compares with the day a memory is kept under, and
/// a time with when it was written.
struct Edge {
    at_ms: u64,
    day: Option<String>,
}

impl Edge {
    fn is_before(&self, hit: &MemoryHit) -> bool {
        match &self.day {
            Some(day) => hit.day.as_ref() >= Some(day),
            None => hit.updated_at_ms >= self.at_ms,
        }
    }

    fn is_after(&self, hit: &MemoryHit) -> bool {
        hit.updated_at_ms > 0
            && match &self.day {
                Some(day) => hit.day.as_ref() <= Some(day),
                None => hit.updated_at_ms <= self.at_ms,
            }
    }
}

fn parse_edge(key: &str, raw: &str, last: bool, calendar: &Calendar) -> Result<Edge, String> {
    let at = parse_when(key, raw)?;
    let day = Some(raw.trim().to_string()).filter(|raw| raw.len() == 10);
    let edge = day.as_deref().and_then(|day| {
        if last {
            calendar.end(day)
        } else {
            calendar.start(day)
        }
    });
    Ok(Edge {
        at_ms: edge.unwrap_or(at),
        day,
    })
}

/// `due` in `tz` as UTC milliseconds. A date alone is due at the end of that day there; a time that
/// carries its own offset keeps it.
fn due_in_zone(tz: &jiff::tz::TimeZone, raw: &str, now_ms: u64) -> Result<u64, String> {
    if let Ok(ms) = parse_iso8601_utc_ms(raw) {
        return Ok(ms);
    }
    match jiff::fmt::temporal::Pieces::parse(raw) {
        Ok(p) if p.time().is_none() && p.time_zone_annotation().is_none() => {
            crate::local_time::end_of_day_ms(tz, p.date())
        }
        _ => crate::local_time::local_time_ms(tz, "due", raw, now_ms),
    }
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
            on_arc_write: None,
            sequence: AtomicU64::new(0),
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

    /// Calls `hook` after every continuity record these tools write, so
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

    fn hit_json(&self, hit: &MemoryHit) -> Result<Value, String> {
        let mut obj = Map::new();
        obj.insert("cite".into(), json!(cite(hit)));
        obj.insert("kind".into(), json!(hit.kind));
        obj.insert("id".into(), json!(self.redactor.redact(&hit.id)));
        obj.insert("title".into(), json!(self.redactor.redact(&hit.title)));
        obj.insert("snippet".into(), json!(self.redactor.redact(&hit.snippet)));
        if let Some(day) = &hit.day {
            obj.insert("when".into(), json!(day));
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
        if PROMISE_KINDS.contains(&hit.kind.as_str()) {
            let record = self
                .store
                .get_record(&hit.kind, &hit.id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!(
                        "Promise `{}` changed during the search; repeat recall_memory",
                        hit.id
                    )
                })?;
            if let Some(due) = deadline(
                &record.body,
                &crate::local_time::owner_calendar(&self.bundle_root),
            ) {
                obj.entry("due")
                    .or_insert_with(|| json!(format_when(due.at_ms)));
                obj.insert("due_day".into(), json!(due.day));
                obj.insert("due_at_ms".into(), json!(due.at_ms));
                obj.insert(
                    "overdue".into(),
                    json!(hit.open == Some(true) && due.overdue(self.clock.now_ms())),
                );
            }
        }
        if !hit.friend_ids.is_empty() {
            obj.insert("friend_ids".into(), json!(hit.friend_ids));
        }
        Ok(Value::Object(obj))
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
        let calendar = crate::local_time::owner_calendar(&self.bundle_root);
        let since = since_raw
            .map(|raw| parse_edge("since", raw, false, &calendar))
            .transpose()?;
        let until = until_raw
            .map(|raw| parse_edge("until", raw, true, &calendar))
            .transpose()?;
        if let (Some(from), Some(to)) = (&since, &until)
            && from.at_ms > to.at_ms
        {
            return Err("`since` is after `until`".into());
        }

        let now_ms = self.clock.now_ms();
        self.store
            .sync_memory_index(Some(&self.bundle_root), now_ms, &calendar)
            .map_err(|e| e.to_string())?;
        let keep = |hit: &MemoryHit| {
            status.as_ref().is_none_or(|s| s.accepts(hit))
                && friend.as_ref().is_none_or(|f| roster.links(f, hit))
                && since.as_ref().is_none_or(|from| from.is_before(hit))
                && until.as_ref().is_none_or(|to| to.is_after(hit))
        };
        let options = MemorySearchOptions {
            kinds: kinds.clone(),
            limit,
            now_ms,
            calendar,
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
            Value::Array(
                hits.iter()
                    .map(|h| self.hit_json(h))
                    .collect::<Result<_, _>>()?,
            ),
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
        if warnings_left_out && chosen == Some(Chosen::ByReading) {
            lesser.push(
                "what was picked fills every place, and lines that may be warnings were left out; \
                 a higher `limit` leaves room for them"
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

    fn track_promise(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_own("track_promise")?;
        match required_str(input, "action", "`open`, `step`, `link` or `close`")? {
            "open" => self.open_promise(input, ctx),
            "step" => self.finish_step(input),
            "link" => self.link_promise(input),
            "close" => self.close_promise(input),
            old @ ("done" | "cancel") => Err(format!(
                "`{old}` is now `close` with an `outcome`: {}",
                OUTCOMES.join(", ")
            )),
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
        let words = optional_str(input, "words")?;
        let quoted = words
            .map(|words| self.check_words(&friend.id, words))
            .transpose()?;
        let promise = match words {
            Some(words) => optional_str(input, "promise")?.unwrap_or(words),
            None => required_str(input, "promise", "what I promised, in a sentence")?,
        };
        let steps = steps(input)?;
        if words.is_none() && !steps.is_empty() {
            return Err("`steps` go with `words`, what the person asked for".into());
        }
        let now_ms = self.clock.now_ms();
        let now = format_when(now_ms);
        let zone = optional_str(input, "time_zone")?
            .map(|name| {
                crate::local_time::zone_named(Some(&self.bundle_root), name).map_err(|e| {
                    match roster.resolve_reference(name) {
                        Ok(_) => e,
                        Err(why) => format!("{e}: {why}"),
                    }
                })
            })
            .transpose()?;
        let due = match optional_str(input, "due")? {
            Some(raw) if raw.len() == 10 && raw.parse::<jiff::civil::Date>().is_ok() => {
                let calendar = zone
                    .as_ref()
                    .map(|(tz, _)| Calendar::new(tz.clone()))
                    .unwrap_or_else(|| crate::local_time::owner_calendar(&self.bundle_root));
                calendar
                    .end(raw)
                    .and_then(|at| at.checked_add(1))
                    .ok_or_else(|| "`due` is outside the supported calendar".to_string())?;
                Some(raw.to_string())
            }
            Some(raw) => Some(match &zone {
                Some((tz, _)) => format_when(due_in_zone(tz, raw, now_ms)?),
                None => {
                    parse_when("due", raw)
                        .map_err(|e| format!("{e}; for a local time, add `time_zone`"))?;
                    raw.to_string()
                }
            }),
            None if words.is_some() => None,
            None => Some(format_when(
                now_ms.saturating_add(crate::heart::obligations::DEFAULT_DUE_MS),
            )),
        };
        let status = words.map_or("pending", |_| ASKED);
        let kept_by = self.kept_by(input)?;
        if let Some(by) = &kept_by
            && let Keeper::Done(evidence) | Keeper::Told(evidence) =
                keeper(&self.store, &self.bundle_root, by)
        {
            return Err(format!(
                "`kept_by`: {evidence}, before this promise was made; name the work still to do"
            ));
        }
        let id = format!(
            "{now_ms}-{}",
            self.short_hash(now_ms, &[promise, &friend.id, &ctx.session_id])
        );
        let channel = ctx
            .session_id
            .split_once(':')
            .map_or("session", |(channel, _)| channel);
        let body = json!({
            "id": id,
            "origin": {"friendId": friend.id, "channel": channel, "key": ctx.session_id},
            "sourceProvenance": {
                "kind": "agent_promise",
                "source": "track_promise",
                "ref": ctx.session_id
            },
            "content": bounded_text(promise),
            "words": words,
            "steps": steps,
            "status": status,
            "createdAt": now,
            "updatedAt": now,
            "dueAt": due,
            // The board shows the day it is due there, which can be another day in UTC.
            "dueZone": zone.as_ref().filter(|_| due.is_some()).and_then(|(tz, _)| tz.iana_name()),
            "keptBy": kept_by,
        });
        let source = match quoted {
            Some(source) => source,
            None => self
                .store
                .tool_source(ctx, now_ms)
                .map_err(|e| e.to_string())?,
        };
        self.store
            .transaction(|tx| tx.put_record_from(KIND_OBLIGATIONS, &id, &body, &source))
            .map_err(|e| e.to_string())?;
        self.after_write();

        let mut payload = json!({
            "opened": cite_tag(KIND_OBLIGATIONS, &id, Some(status), Some(true), None),
            "id": id,
            "friend": friend_json(&friend),
            "promise": bounded_text(promise),
            "due": due,
            "kept_by": kept_by.as_deref().unwrap_or(
                "nothing yet, so it is on every turn's now board until I `link` the card or task doing it or `close` it"
            ),
        });
        if let Some(due) = deadline(&body, &crate::local_time::owner_calendar(&self.bundle_root)) {
            payload["due_day"] = json!(due.day);
            payload["due_at_ms"] = json!(due.at_ms);
            if due.date_only {
                let zone = zone
                    .as_ref()
                    .map(|(_, whose)| format!(" ({whose})"))
                    .unwrap_or_default();
                payload["due_local"] = json!(format!("by the end of {}{zone}", due.day));
            } else if let Some((tz, whose)) = &zone {
                payload["due_local"] = json!(crate::local_time::local_label(tz, due.at_ms, whose));
            }
        }
        Ok(self.redacted_json(&payload))
    }

    /// Whether the friend `id` wrote `words` to me, in any chat; what another agent says they said
    /// is not theirs.
    fn check_words(&self, id: &str, words: &str) -> Result<ouro_arc::Source, String> {
        let plain = |s: &str| {
            let letters = s.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' });
            let words = letters.collect::<String>().to_lowercase();
            format!(
                " {} ",
                words.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        };
        let friends = BundleFriends::new(&self.bundle_root).records();
        let person = friends.iter().find(|f| f.id == id);
        let name = person.map_or(id, |p| p.name.as_str());
        if person.is_some_and(|p| p.kind.as_deref() == Some("agent")) {
            return Err(format!(
                "`words` are a person's, and {name} is an agent; `promise` alone tracks this"
            ));
        }
        let quoted = plain(words);
        // Known only when they were let in and the account is nobody else's: people share phones.
        let confirmed = |payload: &Value| {
            let p = &payload["params"];
            let meta = &p["transport_meta"];
            let tenant = meta["tenant_id"].as_str().or(meta["tenantId"].as_str());
            let transport = p["transport"].as_str().unwrap_or_default();
            let sender = p["sender_external_id"].as_str().unwrap_or_default();
            let has = |f: &FriendRecord| {
                (f.external_ids.iter()).any(|e| e.matches(transport, sender, tenant))
            };
            let shared = friends.iter().any(|f| f.id != id && has(f));
            person
                .filter(|p| p.admission_state.as_deref() == Some("active") && !shared && has(p))
                .map(|p| p.id.as_str())
        };
        let mut source = None;
        let wrote = self.store.find_message(
            id,
            None,
            |transport, sender, tenant| {
                person.is_some_and(|p| {
                    let ids = &p.external_ids;
                    ids.iter().any(|e| e.matches(transport, sender, tenant))
                })
            },
            |at, payload| {
                let blocks = payload["params"]["content_blocks"].as_array();
                let text: Vec<&str> = match blocks {
                    Some(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect(),
                    None => payload["message"].as_str().into_iter().collect(),
                };
                if !plain(&text.join(" ")).contains(&quoted) {
                    return None;
                }
                let here = ouro_arc::Source::inbound(payload, at, confirmed(payload));
                // The same words somewhere else don't invalidate the quote. They do make its
                // origin uncertain.
                match &source {
                    Some(newest) if !here.agrees_with(newest) => Some(ouro_arc::Source::default()),
                    Some(_) => None,
                    None => {
                        source = Some(here);
                        None
                    }
                }
            },
        );
        match wrote.map_err(|e| e.to_string())?.or(source) {
            Some(mut source) if !quoted.trim().is_empty() => {
                if source.place != ouro_arc::Place::Unknown {
                    source.machine = self.store.machine();
                }
                Ok(source)
            }
            _ => Err(format!(
                "no message from {name} says `{words}`; quote one of theirs exactly, or leave \
                 `words` out and track my own `promise`"
            )),
        }
    }

    /// Marks one step of what a person asked as done; the last one closes it as kept.
    fn finish_step(&self, input: &Value) -> Result<String, String> {
        let done = required_str(input, "note", "what was done, in a sentence")?;
        let (kind, record) = self.find_promise(input)?;
        let id = record.id;
        let mut body = record.body;
        if body["status"] != ASKED {
            return Err(format!(
                "`{id}` is not an open promise in a person's `words`, so it has no steps"
            ));
        }
        let steps = body["steps"].as_array_mut().map_or(&mut [][..], |s| s);
        let left = |s: &Value| s["done"].is_null();
        let number = step_number(input, &id, steps)?;
        let step = &mut steps[number - 1];
        let wanted = step["step"].clone();
        step["done"] = json!(bounded_text(done));
        let open = steps.iter().filter(|s| left(s)).count();
        let now = format_iso8601_utc(self.clock.now_ms());
        body["updatedAt"] = json!(now);
        if open == 0
            && let Some(obj) = body.as_object_mut()
        {
            close_obligation(obj, &now, "kept", Some("every step is done"));
        }
        let told = if open == 0 {
            self.told(&mut body, input)?
        } else {
            Value::Null
        };
        self.store
            .cas_update(kind, &id, record.generation, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();
        Ok(self.redacted_json(&json!({
            "done": wanted, "step_number": number, "left": open, "status": body["status"], "id": id, "told": told,
        })))
    }

    /// The `kept_by` in `input`, once it names work that can still keep a promise or has.
    fn kept_by(&self, input: &Value) -> Result<Option<String>, String> {
        let Some(by) = optional_str(input, "kept_by")? else {
            return Ok(None);
        };
        match keeper(&self.store, &self.bundle_root, by) {
            Keeper::Gone(why) => Err(format!(
                "`kept_by`: {why}; give a desk card as `track/slug`, or the id of a one-time task \
                 that sends to a chat, from list_scheduled_tasks"
            )),
            _ => Ok(Some(by.to_string())),
        }
    }

    /// Names what keeps an open promise, and closes it at once when that has already told them.
    fn link_promise(&self, input: &Value) -> Result<String, String> {
        required_str(input, "kept_by", "the desk card or scheduled task doing it")?;
        let kept_by = self.kept_by(input)?.unwrap_or_default();
        let (kind, record) = self.find_promise(input)?;
        let id = record.id;
        if ouro_arc::lifecycle_open(kind, &record.body) != Some(true) {
            return Err(format!(
                "promise `{id}` is closed, and `link` is for open ones; `close` corrects its outcome"
            ));
        }
        if !unfinished_ask(&record.body)
            && let Keeper::Told(evidence) = keeper(&self.store, &self.bundle_root, &kept_by)
        {
            return self.close_promise(&json!({
                "id": id, "outcome": "kept", "note": evidence, "told": NOT_NEEDED
            }));
        }
        let mut body = record.body;
        body["keptBy"] = json!(kept_by);
        body["updatedAt"] = json!(format_iso8601_utc(self.clock.now_ms()));
        self.store
            .cas_update(kind, &id, record.generation, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();
        let next = unkept(&self.store, &self.bundle_root, &body);
        Ok(self.redacted_json(&json!({"linked": id, "kept_by": kept_by, "next": next})))
    }

    /// The promise `id` names. Outward and inner promises close the same way; an id names one in
    /// either lane.
    fn find_promise(&self, input: &Value) -> Result<(&'static str, Record), String> {
        let id = parse_promise_ref(required_str(
            input,
            "id",
            "the promise id or its `[obligation:<id> ...]` citation",
        )?)?;
        self.promise_record(&id)?.ok_or_else(|| {
            format!(
                "no promise has id `{id}`; recall_memory with status `open` lists open promises \
                 and their ids"
            )
        })
    }

    /// The promise `id` names in either lane, and the lane's kind.
    fn promise_record(&self, id: &str) -> Result<Option<(&'static str, Record)>, String> {
        for kind in PROMISE_KINDS {
            if let Some(record) = self.store.get_record(kind, id).map_err(|e| e.to_string())? {
                return Ok(Some((kind, record)));
            }
        }
        Ok(None)
    }

    /// One promise whole: its record, what it says, who it is to and how the work that keeps it
    /// stands. `None` when no promise has `id`. Not redacted: the caller does that.
    pub fn promise(&self, id: &str) -> Result<Option<Value>, String> {
        let Some((kind, record)) = self.promise_record(id)? else {
            return Ok(None);
        };
        let body = record.body;
        let open = ouro_arc::lifecycle_open(kind, &body);
        let status = body["status"].as_str();
        let friend = ["owedTo", "origin"]
            .iter()
            .find_map(|by| body[*by]["friendId"].as_str())
            .map(|id| friend_json(&FriendRoster::load(&self.bundle_root).identity_for_turn(id)));
        let keeping = body["keptBy"].as_str().map(|by| {
            let (state, how) = match keeper(&self.store, &self.bundle_root, by) {
                Keeper::Told(evidence) => ("told", evidence),
                Keeper::Done(evidence) => ("done", evidence),
                Keeper::Working => ("working", format!("{by}, still under way")),
                Keeper::Gone(why) => ("gone", why),
            };
            json!({"by": by, "state": state, "how": how})
        });
        Ok(Some(json!({
            "id": record.id,
            "lane": if kind == KIND_OBLIGATIONS_INNER { "inner" } else { "outward" },
            "kind": kind,
            "cite": cite_tag(kind, &record.id, status, open, None),
            "open": open,
            "status": status,
            "promise": title(&body),
            "friend": friend,
            "kept_by": keeping,
            "record": body,
        })))
    }

    /// Closes a promise with its outcome. Closing a closed one corrects its outcome.
    fn close_promise(&self, input: &Value) -> Result<String, String> {
        let what = "how it ended: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown`";
        let outcome = required_str(input, "outcome", what)?;
        if !OUTCOMES.contains(&outcome) {
            return Err(format!("`outcome` is {what}, not `{outcome}`"));
        }
        let (kind, record) = self.find_promise(input)?;
        let id = record.id.clone();
        let note = optional_str(input, "note")?;
        let now_ms = self.clock.now_ms();
        let current = self
            .store
            .recall_memory(
                None,
                &MemorySearchOptions {
                    kinds: vec![kind.to_string()],
                    limit: 1,
                    now_ms,
                    ..MemorySearchOptions::default()
                },
                &|hit: &MemoryHit| hit.id == id,
            )
            .map_err(|e| e.to_string())?;
        // What a promise already closed was closed as, so a correction shows what it replaced.
        let was = (ouro_arc::lifecycle_open(kind, &record.body) == Some(false)).then(|| {
            record.body["status"]
                .as_str()
                .unwrap_or("closed")
                .to_string()
        });
        let mut body = record.body.clone();
        let Some(obj) = body.as_object_mut() else {
            return Err(format!(
                "promise `{id}` is not a JSON object; inspect it with arc_query"
            ));
        };
        let now = format_iso8601_utc(now_ms);
        // A correction given no note says what it replaced, so the old note cannot contradict it.
        let note = note.map(bounded_text).or_else(|| {
            let old = obj.get("latestNote").and_then(Value::as_str);
            Some(format!(
                "was {}: {}",
                was.as_ref()?,
                old.unwrap_or("no note")
            ))
        });
        close_obligation(obj, &now, outcome, note.as_deref());
        let told = if outcome == "kept" {
            self.told(&mut body, input)?
        } else {
            Value::Null
        };
        let title = current
            .first()
            .map(|hit| hit.title.clone())
            .unwrap_or_else(|| id.clone());
        self.store
            .cas_update(kind, &id, record.generation, &body)
            .map_err(|e| match e {
                ArcError::Conflict { .. } => {
                    format!("promise `{id}` changed while closing it; call track_promise again")
                }
                other => other.to_string(),
            })?;
        self.after_write();

        let mut payload = json!({
            "closed": cite_tag(kind, &id, Some(outcome), Some(false), None),
            "outcome": outcome,
            "id": id,
            "promise": title,
            "told": told,
        });
        if note.is_none() && outcome != "kept" {
            let older = record.body["latestNote"].as_str();
            payload["note"] = json!(format!(
                "you gave none, so {}; `close` it again with a `note` to say why it ended this way",
                older.map_or("the promise has none".into(), |n| format!(
                    "its latest is still the older `{n}`"
                ))
            ));
        }
        let friend = record.body["origin"]["friendId"].as_str();
        if let Some(was) = &was {
            payload["was"] = json!(was);
        } else if let Some(id) = friend.filter(|_| outcome != "kept") {
            let roster = FriendRoster::load(&self.bundle_root);
            let friend = roster.identity_for_turn(id);
            payload["next"] = json!(format!(
                "tell {} it is `{outcome}` and why, unless they already know",
                friend.display_name()
            ));
        }
        Ok(self.redacted_json(&payload))
    }
}

impl MemoryTools {
    /// Keeps on a promise closed as kept which message told the person, as `told` in `input` says,
    /// or that none is named yet. Returns their words beside that message's, or beside the last
    /// one they were sent since, to read together: a newer message may be about something else.
    /// Nothing for a promise to an agent or to myself.
    fn told(&self, body: &mut Value, input: &Value) -> Result<Value, String> {
        let friends = BundleFriends::new(&self.bundle_root).records();
        let person = friends.iter().find(|f| body["origin"]["friendId"] == f.id);
        let Some(person) = person.filter(|f| f.kind.as_deref() != Some("agent")) else {
            return Ok(Value::Null);
        };
        let given = optional_str(input, "told")?;
        if !body["told"].is_string() {
            body["told"] = json!(false);
        } else if given.is_none() {
            return Ok(Value::Null);
        }
        if given == Some(NOT_NEEDED) {
            body["told"] = json!(NOT_NEEDED);
            return Ok(Value::Null);
        }
        let made = body["createdAt"].as_str();
        let made = made.and_then(|at| parse_iso8601_utc_ms(at).ok());
        // A message went to them if it went to a chat they have written in. Agents speak for
        // people over MCP.
        let theirs = |m: &Moment| {
            let Some((transport, conv)) = m.session.split_once(':') else {
                return false;
            };
            let chat = conv.split_once('#').map_or(conv, |(chat, _)| chat);
            let wrote = self.store.find_message(
                &person.id,
                None,
                |transport, sender, tenant| {
                    let mut ids = person.external_ids.iter();
                    ids.any(|e| e.matches(transport, sender, tenant))
                },
                |_, payload| (payload["params"]["conversation_id"] == chat).then_some(()),
            );
            transport != "mcp" && matches!(wrote, Ok(Some(())))
        };
        let since = |m: &Moment| m.kind == MomentKind::Sent && made.is_none_or(|at| m.at_ms > at);
        let named = match given {
            Some(id) => self.store.moments_named(id, None),
            None => Ok(Vec::new()),
        };
        let named = named.map_err(|e| e.to_string())?;
        let named = named.into_iter().find(|m| since(m) && theirs(m));
        let name = &person.name;
        let read = "read the two together: if it doesn't tell them, tell them now, then `close` \
                    this again with that message as `told`";
        let words = body["words"].as_str().or_else(|| title(body));
        let mut said = json!({"they_asked": words, "steps_left": steps_left(body)});
        if let Some(m) = named {
            said["you_sent"] = json!(m.text);
            said["next"] = json!(read);
            body["told"] = json!(m.key);
            return Ok(said);
        }
        let span = Span {
            since: made.map(Mark::at),
            own: true,
            ..Span::default()
        };
        let sent = self.store.timeline(&span).map_err(|e| e.to_string())?;
        // One chat has many messages, so each chat is looked up once.
        let mut chats = std::collections::BTreeMap::new();
        let last = sent
            .into_iter()
            .find(|m| since(m) && *chats.entry(m.session.clone()).or_insert_with(|| theirs(m)));
        let why = given.map_or_else(
            || "no message is named as telling them".to_string(),
            |id| format!("`{id}` is not a message sent to {name} since this promise"),
        );
        said["next"] = json!(match &last {
            Some(_) => format!(
                "{why}. If `last_sent` told them, `close` this again with its id as `told`; else \
                 tell them and give that one, or `{NOT_NEEDED}`. Until then the now board shows \
                 it as done, not told"
            ),
            None => format!(
                "{why}, and nothing was sent to {name} since. Tell them, then `close` this again \
                 with that message's id as `told`, or `{NOT_NEEDED}`"
            ),
        });
        if let Some(m) = last {
            said["last_sent"] = json!({"id": m.message_id.unwrap_or(m.key), "text": m.text});
        }
        Ok(said)
    }
}

/// Resolve a completion against the original list. Retrying a label after one of two
/// identical steps was ticked must not silently finish the other one.
fn step_number(input: &Value, id: &str, steps: &[Value]) -> Result<usize, String> {
    let label = optional_str(input, "step")?;
    if steps.is_empty() {
        return Err(format!("`{id}` has no steps; use `close` with the outcome"));
    }
    if !input["step_number"].is_null() {
        let n = input["step_number"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok());
        let Some(n) = n.filter(|n| (1..=steps.len()).contains(n)) else {
            return Err(format!(
                "`step_number` must be an original step number for `{id}` (1 to {})",
                steps.len()
            ));
        };
        let step = &steps[n - 1];
        if !step["done"].is_null() {
            return Err(format!(
                "`{id}` step #{n} is already done; see the now board for what is left"
            ));
        }
        if !step["step"].is_string() || label.is_some_and(|s| step["step"] != s) {
            return Err(format!(
                "`step` doesn't match `{id}` step #{n}; check the now board and retry with `step_number`"
            ));
        }
        return Ok(n);
    }
    let wanted = label.ok_or("give `step_number` from the now board or a unique `step`")?;
    let mut matches = steps
        .iter()
        .enumerate()
        .filter(|(_, s)| s["step"] == wanted);
    if let Some((i, step)) = matches.next() {
        if matches.next().is_some() {
            return Err(format!(
                "`{wanted}` names more than one step of `{id}`; retry track_promise with `step_number` from the now board instead"
            ));
        }
        if step["done"].is_null() {
            return Ok(i + 1);
        }
    }
    let open: Vec<_> = steps
        .iter()
        .filter(|s| s["done"].is_null())
        .filter_map(|s| s["step"].as_str())
        .collect();
    Err(format!(
        "no step left is called `{wanted}`; left: {}",
        open.join("; ")
    ))
}

/// The `steps` in `input`, none of them done.
fn steps(input: &Value) -> Result<Vec<Value>, String> {
    let given = match &input["steps"] {
        Value::Null => return Ok(Vec::new()),
        Value::Array(steps) => steps,
        _ => return Err("`steps` is a list of strings".into()),
    };
    let step = |s: &Value| Some(json!({"step": bounded_text(s.as_str()?.trim()), "done": null}));
    // Some models fill every field, so a blank entry is no step.
    let named = |s: &&Value| s.as_str().is_none_or(|s| !s.trim().is_empty());
    let steps = given.iter().filter(named).map(step).collect::<Option<_>>();
    steps.ok_or_else(|| "each of `steps` is a few words".into())
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "recall_memory",
                "Search what I remember: continuity records, diary, friend notes and profiles. This is history: for how something stands now, check its live source, such as App Store Connect, `gh` or CI. With many hits, I read the closest and put what matters first, in up to a minute. Hits are cited like `[obligation:<id> status=pending]`; `newer_entry: <date>` marks one that may be out of date. Promises keep raw `due` and add effective `due_day`, `due_at_ms` and `overdue`. `found_as` marks a `warning`, which could keep somebody from harm, so read it whatever you were asked, and a `close` hit, which may be about something else. Read-only, redacts secrets, and needs Friend or Family trust.",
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
                            "description": "Only memories dated on or after this ISO date (`2026-12-01`, my owner's day) or UTC date-time."
                        },
                        "until": {
                            "type": "string",
                            "description": "Only memories dated on or before this ISO date (my owner's day, all of it) or UTC date-time."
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
            ToolDescriptor::new(
                "track_promise",
                "Track a promise: `open` with `friend`, `promise` and `due`. For an ask that outlasts this turn, give their exact `words` and its `steps`. Finish each `step` by its original number; the last closes it. `kept_by`, or `link` later, names a card or task. Delivery closes a promise only with no steps left. After a card is done, tell them, then `close`. Unkept promises stay on the now board. `close` needs the true `outcome` and, unless `kept`, a `note` saying why. Close again to correct it. To move a date, close as `moot` and reopen. Needs Own or Family trust.",
                json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": {"type": "string", "enum": PROMISE_ACTIONS, "description": "`open` a new promise, finish a `step` of it, `link` it to the work that keeps it, or `close` it."},
                        "friend": {"type": "string", "description": "For `open`: who the promise is to, as a friend id, a `transport:handle`, or a name only one friend has."},
                        "promise": {"type": "string", "description": "For `open`: what I promised, in a sentence; optional with `words`."},
                        "words": {"type": "string", "description": "For `open`: what the person asked, copied exactly from a message they sent me."},
                        "steps": {"type": "array", "items": {"type": "string"}, "description": "For `open` with `words`: each thing they asked for, in order. To show who has a step, put `Promise-Step: id#number` on its own line in the session brief or task/watch prompt."},
                        "step_number": {"type": "integer", "minimum": 1, "description": "For `step`: its original number, starting at 1, not its place among the steps left. Give the promise `id` and a `note` saying what was done."},
                        "step": {"type": "string", "description": "For `step`, instead of `step_number`: the exact words of a step with a unique name."},
                        "due": {"type": "string", "description": "For `open`: an ISO date means the whole day in the owner's calendar, or `time_zone` if given. A UTC date-time remains an exact instant (default 14 elapsed days from now; none with `words`). With `time_zone`, also accepts local `2026-12-21T12:00`, `12:00` or `9am` (next occurrence)."},
                        "time_zone": {"type": "string", "description": "For `open`: read `due` as local time here: an IANA zone (`Europe/London`) or a friend's id or name for their time. The reply gives the deadline back in it as `due_local`."},
                        "kept_by": {"type": "string", "description": "For `open` and `link`: what keeps it, as a desk card's `track/slug` or a one-time scheduled task's id. A task that sends to their chat closes it on delivery. One that only wakes you doesn't: tell them, then `close` it."},
                        "id": {"type": "string", "description": "For `step`, `link` and `close`: the promise id or its citation, `[obligation:<id> ...]` or, for your own inner promises, `[inner-obligation:<id> ...]`."},
                        "told": {"type": "string", "description": "For `close` as `kept`, and the last `step`: the id of the message that told them, or `not needed`. Without it the promise still closes, and the now board shows it as done, not told."},
                        "outcome": {"type": "string", "enum": OUTCOMES, "description": "For `close`: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown` (I cannot tell whether it was kept)."},
                        "note": {"type": "string", "description": "For `step` and `close`: what happened, in a sentence. `step` needs one."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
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
        let hour = 3_600_000;
        let utc = Calendar::default();
        let la = Calendar::new(jiff::tz::TimeZone::get("America/Los_Angeles").unwrap());
        let edge = |raw, last, calendar| parse_edge("since", raw, last, calendar).unwrap().at_ms;
        let (first, last) = ("2026-10-31", "2026-11-01");
        let day = edge(last, false, &utc);
        assert_eq!(day, 1_793_491_200_000);
        assert_eq!(edge(last, true, &utc), day + 24 * hour - 1);
        // The clocks go back that night, so the day has 25 hours.
        assert_eq!(edge(first, false, &la), day - 17 * hour);
        assert_eq!(edge(last, false, &la), day + 7 * hour);
        assert_eq!(edge(last, true, &la), day + 32 * hour - 1);
        // A time says its own zone.
        let time = "2026-11-01T17:00:00Z";
        assert_eq!(edge(time, true, &la), day + 17 * hour);
        assert_eq!(parse_when("due", last).unwrap(), day);
        let err = parse_edge("since", "last week", false, &la).err().unwrap();
        assert!(err.contains("ISO date like 2026-12-01"), "{err}");

        let hit = |status: Option<&str>, open: Option<bool>| MemoryHit {
            kind: KIND_OBLIGATIONS.into(),
            id: "x".into(),
            title: String::new(),
            snippet: String::new(),
            updated_at_ms: 0,
            day: None,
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
