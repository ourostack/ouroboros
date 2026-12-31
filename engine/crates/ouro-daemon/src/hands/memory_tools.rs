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
use crate::hands::tools::CopiesSlot;
use crate::heart::obligations::{
    ASKED, Keeper, OUTCOMES, PROMISE_KINDS, ask, close_obligation, keeper, rows, steps_left, title,
    unfinished_ask, unkept,
};
use crate::proprioception::now_board::View;
use crate::proprioception::steering::Steering;
use ouro_arc::{
    ArcError, ArcStore, DEFAULT_MEMORY_LIMIT, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    MAX_MEMORY_LIMIT, MEMORY_KINDS, Mark, MemoryHit, MemorySearchOptions, Moment, MomentKind,
    Record, Span, day_from_ms, format_iso8601_utc, parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_sense_host::friends::{BundleFriends, FriendDirectory, FriendRecord};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod decisions;

/// Upper bound on a summary, reason, promise or note written by these tools.
const MAX_MEMORY_TEXT_CHARS: usize = 2_000;
const PROMISE_ACTIONS: &[&str] = &["open", "ask", "decide", "step", "link", "close", "list"];
/// What `told` says when the person needs no message.
const NOT_NEEDED: &str = "not needed";
/// Messages a finished step shows.
/// 5: Copilot 2026-12-28, enough to compare with one note at a glance; guess, not measured
const MAX_TOLD: usize = 5;
const MS_PER_DAY: u64 = 86_400_000;

pub struct MemoryTools {
    bundle_root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sequence: AtomicU64,
    /// What else is running, here and on the agent's other machines, to say who has a step.
    steering: Option<Arc<Steering>>,
    copies: CopiesSlot,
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
            steering: None,
            copies: CopiesSlot::default(),
        }
    }

    pub(crate) fn with_sessions(
        mut self,
        steering: Option<Arc<Steering>>,
        copies: CopiesSlot,
    ) -> Self {
        self.steering = steering;
        self.copies = copies;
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
        if hit.kind == KIND_OBLIGATIONS
            && hit.status.as_deref() == Some(ASKED)
            && let Some(record) = self
                .store
                .get_record(&hit.kind, &hit.id)
                .map_err(|e| e.to_string())?
            && let Value::Object(decision) = ask::view(&record.body, true)
        {
            obj.extend(decision);
        }
        Ok(Value::Object(obj))
    }

    fn recall_memory(
        &self,
        input: &Value,
        ctx: &ToolContext,
        exclude: Option<(&str, &str)>,
    ) -> Result<Value, String> {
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
            exclude != Some((hit.kind.as_str(), hit.id.as_str()))
                && status.as_ref().is_none_or(|s| s.accepts(hit))
                && friend.as_ref().is_none_or(|f| roster.links(f, hit))
                && since.is_none_or(|from| hit.updated_at_ms >= from)
                && until.is_none_or(|to| hit.updated_at_ms > 0 && hit.updated_at_ms <= to)
        };
        let hits = self
            .store
            .recall_memory_worded(
                query,
                &also,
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
        let order = if hits.iter().all(|hit| hit.found_as.is_none()) {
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
        if query.is_some() && also.is_empty() {
            payload.insert("searched".into(), json!(LESSER_SEARCH));
        }
        if hits.is_empty() {
            payload.insert(
                "hint".into(),
                json!(
                    "Nothing matched; drop a filter or offer other words in `also` to widen the search."
                ),
            );
        }
        Ok(Value::Object(payload))
    }

    fn track_promise(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        ctx.needs_own("track_promise")?;
        match required_str(
            input,
            "action",
            "`open`, `ask`, `decide`, `step`, `link`, `close` or `list`",
        )? {
            "open" => self.open_promise(input, ctx),
            "ask" => self.ask(input, ctx),
            "decide" => self.decide(input, ctx),
            "step" => self.finish_step(input, ctx),
            "link" => self.link_promise(input),
            "close" => self.close_promise(input),
            "list" => self.list_promises(input, ctx),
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

    /// Every open promise, with who has each step: what the now board only counts is here in full.
    fn list_promises(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let steering = self.steering.as_ref();
        let family = steering.is_some_and(|s| s.whole(&ctx.session_id));
        let Some(steering) = steering.filter(|_| ctx.trust >= Trust::Family && family) else {
            return Err(
                "`list` shows everyone's promises, so it works only where nobody below Family reads. If \
                 this chat is one, this turn went on after a restart or a long wait: call it again in \
                 the next turn here"
                    .into(),
            );
        };
        let friend = optional_str(input, "friend")?
            .map(|who| FriendRoster::load(&self.bundle_root).resolve_reference(who))
            .transpose()?;
        let view = View {
            arc: &self.store,
            bundle_root: &self.bundle_root,
            steering,
            session: &ctx.session_id,
            friend_id: None,
            whole: true,
            copies: self.copies.get().map(|copies| &**copies),
            hours: 0,
        };
        let friend = friend.as_ref().map(|f| f.id.as_str());
        let text = view
            .every_promise(friend, self.clock.now_ms())
            .map_err(|e| format!("couldn't read every promise: {e}"))?;
        Ok(self.redactor.redact_elsewhere(&text))
    }

    fn open_promise(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let roster = FriendRoster::load(&self.bundle_root);
        let friend = roster.resolve_reference(required_str(
            input,
            "friend",
            "who the promise is to: a friend id, a handle, or a name only one friend has",
        )?)?;
        let requested = optional_str(input, "words")?;
        let steps = steps(input)?;
        if requested.is_none() && !steps.is_empty() {
            return Err("`steps` go with `words`, what the person asked for".into());
        }
        if requested.is_none() && optional_str(input, "state")?.is_some() {
            return Err("an ask needs the person's `words`; a reference alone isn't a go".into());
        }
        let ask = requested
            .map(|_| self.new_ask(input, ctx, &friend.id, &steps))
            .transpose()?;
        let source = ask
            .as_ref()
            .and_then(ask::Ask::request)
            .and_then(|d| d.source.as_ref());
        // Origin lookup accepts a quote from any chat, but only the selected
        // message above can establish a decision. Don't attribute a paraphrase.
        let mut reading;
        let input = if let Some(text) = requested
            && (!text.chars().any(char::is_alphanumeric)
                || (source.is_none() && !self.has_quote(&friend.id, text)?))
        {
            reading = input.clone();
            reading["words"] = Value::Null;
            reading["promise"] = json!(optional_str(input, "promise")?.unwrap_or(text));
            &reading
        } else {
            input
        };
        let words = optional_str(input, "words")?;
        let quoted = words
            .map(|words| self.check_words(&friend.id, words))
            .transpose()?;
        let promise = match words {
            Some(words) => optional_str(input, "promise")?.unwrap_or(words),
            None => required_str(input, "promise", "what I promised, in a sentence")?,
        };
        let now_ms = self.clock.now_ms();
        let now = format_iso8601_utc(now_ms);
        let due = match optional_str(input, "due")? {
            Some(raw) => {
                parse_when("due", raw, false)?;
                Some(raw.trim().to_string())
            }
            None if ask.is_some() => None,
            None => Some(format_iso8601_utc(
                now_ms + crate::heart::obligations::DEFAULT_DUE_MS,
            )),
        };
        let status = if ask.is_some() { ASKED } else { "pending" };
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
        let session = source.map_or(ctx.session_id.as_str(), |s| s.session.as_str());
        let channel = session
            .split_once(':')
            .map_or("session", |(channel, _)| channel);
        let mut body = json!({
            "id": id,
            "origin": {"friendId": friend.id, "channel": channel, "key": session},
            "sourceProvenance": {
                "kind": "agent_promise",
                "source": "track_promise",
                "ref": ctx.session_id
            },
            "content": bounded_text(promise),
            "words": ask.as_ref().and_then(ask::Ask::request).map(|d| &d.words),
            "ask": ask,
            "steps": steps,
            "status": status,
            "createdAt": now,
            "updatedAt": now,
            "dueAt": due,
            "keptBy": kept_by,
        });
        let named = self.name_parts(&id, &mut body, &|_| true)?;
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
            "opened": cite_tag(KIND_OBLIGATIONS, &id, Some(status), Some(true), now_ms),
            "id": id,
            "friend": friend_json(&friend),
            "promise": bounded_text(promise),
            "due": due,
            "kept_by": kept_by.as_deref().unwrap_or(if ask.is_some() {
                "nothing linked"
            } else {
                "nothing yet, so it is on every turn's now board until I `link` the card or task doing it or `close` it"
            }),
        });
        ask::annotate(&mut payload, &body);
        self.card_updates(&mut payload, &body, &named);
        Ok(self.redacted_json(&payload))
    }

    /// The card rows that open asks other than `id` have, with or without a go for them.
    fn taken_rows(&self, id: &str) -> Result<HashSet<String>, String> {
        self.others_rows(id, false)
    }

    /// The card rows that open asks other than `id` have. `going` keeps only those with a go now.
    fn others_rows(&self, id: &str, going: bool) -> Result<HashSet<String>, String> {
        let asks = self.store.list(KIND_OBLIGATIONS);
        let mut taken = HashSet::new();
        for ask in asks.map_err(|e| e.to_string())? {
            if ask.id == id || !unfinished_ask(&ask.body) {
                continue;
            }
            let card = ask.body["keptBy"].as_str().unwrap_or_default();
            let decided = !ask.body["ask"].is_null();
            let agreed = ask::agreed(&ask.body);
            let steps = ask.body["steps"].as_array().map_or(&[][..], Vec::as_slice);
            for step in steps.iter().filter(|s| s["done"].is_null()) {
                if going && !step["step"].as_str().is_some_and(&agreed) {
                    continue;
                }
                taken.extend(match (step["keptBy"].as_str(), step["step"].as_str()) {
                    (Some(row), _) => Some(row.to_string()),
                    // An idea has no row yet, and one word has none until it's linked.
                    (None, Some(row)) if !decided || (row.contains('-') && agreed(row)) => {
                        Some(format!("{card}#{row}"))
                    }
                    (None, _) => None,
                });
            }
        }
        Ok(taken)
    }

    /// Gives the agreed parts of the ask `id` that are only in words rows of their own on its card.
    /// `new` says whether a part comes to a card for the first time.
    fn name_parts(
        &self,
        id: &str,
        body: &mut Value,
        new: &dyn Fn(&str) -> bool,
    ) -> Result<rows::Named, String> {
        if !unfinished_ask(body) {
            return Ok(rows::Named::default());
        }
        let taken = self.taken_rows(id)?;
        Ok(rows::Cards::default().name_parts(&self.bundle_root, body, &taken, new))
    }

    fn card_updates(&self, reply: &mut Value, body: &Value, named: &rows::Named) {
        if !unfinished_ask(body) {
            return;
        }
        let mut cards = rows::Cards::default();
        let updates = cards.updates(&self.bundle_root, body);
        let mut next: Vec<String> = reply["next"]
            .as_str()
            .map(str::to_string)
            .into_iter()
            .collect();
        if !named.others.is_empty() {
            next.push(
                "First look at other_rows, which are on the card already. If one of them is a step \
                 here, `link` that step to it by step_number, and run the card_updates that reply \
                 gives instead of these"
                    .into(),
            );
            let others = named.others.iter();
            let others = others.map(|(row, state)| json!({"row": row, "state": state}));
            reply["other_rows"] = others.collect();
        }
        next.extend(named.notes.iter().cloned());
        if cards.says_words(&self.bundle_root, body) {
            next.push(
                "Rows these card_updates add are named after your words for the steps. If the card's \
                 readers shouldn't see those, first `link` the step to a name of your own"
                    .into(),
            );
        }
        if !named.rows.is_empty() {
            let new = named.rows.iter();
            let new = new.map(|(number, row)| json!({"step_number": number, "row": row}));
            reply["new_rows"] = new.collect();
        }
        if !updates.is_empty() {
            next.push(
                "Run the card_updates through Desk so whoever reads the card knows to tell the \
                 requester. The card hasn't changed yet."
                    .into(),
            );
        }
        if !next.is_empty() {
            reply["next"] = json!(next.join(". "));
        }
        reply["card_updates"] = json!(updates);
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

    /// Marks one step of what a person asked as done; the last one closes it as kept. One
    /// they've been told about since stays open until this session has compared it with that.
    fn finish_step(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let done = required_str(input, "note", "what was done, in a sentence")?;
        let (kind, record) = self.find_promise(input)?;
        let id = record.id;
        let mut body = record.body;
        if body["status"] != ASKED {
            return Err(format!(
                "`{id}` is not an open promise in a person's `words`, so it has no steps"
            ));
        }
        let ask = ask::Ask::read(&body)?;
        let steps = body["steps"].as_array().map_or(&[][..], |s| s);
        let left = |s: &Value| s["done"].is_null();
        let number = step_number(input, &id, steps)?;
        let step = &steps[number - 1];
        let (wanted, compared) = (step["step"].clone(), &step["compared"]);
        if ask.is_some_and(|a| !wanted.as_str().is_some_and(|name| a.ready(name))) {
            return Err(format!(
                "`{wanted}` isn't ready. Check the decision and questions with `ask` before marking it done"
            ));
        }
        // Up to when this session has compared what they were told.
        let seen = compared["newest"].as_u64();
        let seen = seen.filter(|_| compared["in"] == ctx.session_id.as_str());
        let seen_messages = compared["messages"].as_array().filter(|_| seen.is_some());
        let now = format_iso8601_utc(self.clock.now_ms());
        if let Some(told) =
            self.told_about(&body, &wanted, seen, seen_messages.map(Vec::as_slice))?
            && told.unseen
        {
            body["steps"][number - 1]["compared"] = json!({
                "in": ctx.session_id, "newest": told.newest, "messages": told.messages
            });
            body["updatedAt"] = json!(now);
            let named = self.name_parts(&id, &mut body, &|_| false)?;
            self.store
                .cas_update(kind, &id, record.generation, &body)
                .map_err(|e| e.to_string())?;
            self.after_write();
            let mut reply = json!({
                "still_open": wanted, "step_number": number, "id": id,
                "you_told_them": told.said, "next": told.next,
            });
            self.card_updates(&mut reply, &body, &named);
            return Ok(self.redacted_json(&reply));
        }
        let on_card = rows::Cards::default().unfinished(&self.bundle_root, &body, number);
        let steps = body["steps"].as_array_mut().map_or(&mut [][..], |s| s);
        steps[number - 1]["done"] = json!(bounded_text(done));
        let open = steps.iter().filter(|s| left(s)).count();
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
        let named = self.name_parts(&id, &mut body, &|_| false)?;
        self.store
            .cas_update(kind, &id, record.generation, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();
        let mut reply = json!({
            "done": wanted, "step_number": number, "left": open, "status": body["status"], "id": id, "told": told,
        });
        if let Some((row, state)) = on_card {
            let shared = if self.taken_rows(&id)?.contains(&row) {
                ", and another open ask has it too"
            } else {
                ""
            };
            reply["next"] = json!(format!(
                "{row} still says `{state}`{shared}. If all its work is finished, set it to \
                 `delivered` through Desk, with the proof as its evidence"
            ));
        }
        if open > 0 {
            ask::annotate(&mut reply, &body);
        }
        self.card_updates(&mut reply, &body, &named);
        Ok(self.redacted_json(&reply))
    }

    /// The `kept_by` in `input`, once it names work that can still keep a promise or has.
    fn kept_by(&self, input: &Value) -> Result<Option<String>, String> {
        let Some(by) = optional_str(input, "kept_by")? else {
            return Ok(None);
        };
        match keeper(&self.store, &self.bundle_root, by) {
            Keeper::Gone(why) => Err(format!(
                "`kept_by`: {why}; give a desk card as `track/slug`, or the id of a one-time task, \
                 from list_scheduled_tasks"
            )),
            _ => Ok(Some(by.to_string())),
        }
    }

    /// Names the work keeping a promise or one of its steps.
    fn link_promise(&self, input: &Value) -> Result<String, String> {
        let kept_by = required_str(input, "kept_by", "the desk card or scheduled task doing it")?;
        let (kind, record) = self.find_promise(input)?;
        let id = record.id;
        if ouro_arc::lifecycle_open(kind, &record.body) != Some(true) {
            return Err(format!(
                "promise `{id}` is closed, and `link` is for open ones; `close` corrects its outcome"
            ));
        }
        let mut body = record.body;
        let on_a_card = body["keptBy"].as_str().is_some_and(|by| by.contains('/'));
        let new = !on_a_card && body["movedFrom"].is_null();
        let mut reply = json!({"linked": id, "kept_by": kept_by});
        if !input["step_number"].is_null()
            || optional_str(input, "step")?.is_some()
            || (kept_by.contains('/') && kept_by.contains('#'))
        {
            let steps = body["steps"].as_array().map_or(&[][..], Vec::as_slice);
            let number = step_number(input, &id, steps)?;
            let Some((card, row)) = kept_by
                .split_once('#')
                .filter(|(card, row)| card.contains('/') && rows::row_id(row))
            else {
                return Err("link a step with `kept_by` as track/slug#row, using the card's kebab-case row id".into());
            };
            if rows::Cards::default().refuses(&self.bundle_root, card, row) {
                return Err(format!(
                    "`kept_by`: {card} has no row `{row}`, and Desk takes at most 40 characters for a new one"
                ));
            }
            match keeper(&self.store, &self.bundle_root, card) {
                Keeper::Gone(why) => {
                    return Err(format!(
                        "`kept_by`: {why}; link a row on an existing card as track/slug#row"
                    ));
                }
                Keeper::Done(_) => {
                    reply["next"] = json!(format!(
                        "{card} is done, so there is no card edit. Check the result and tell the requester"
                    ));
                }
                Keeper::Working | Keeper::Told(_) => {}
            }
            body["steps"][number - 1]["keptBy"] = json!(kept_by);
            reply["step_number"] = json!(number);
        } else {
            self.kept_by(input)?;
            if !unfinished_ask(&body)
                && let Keeper::Told(evidence) = keeper(&self.store, &self.bundle_root, kept_by)
            {
                if !ask::task_told(&self.store, &body, kept_by) {
                    return Err("the task must tell the original chat after the whole ask is agreed. Check it with `ask`".into());
                }
                return self.close_promise(&json!({
                    "id": id, "outcome": "kept", "note": evidence, "told": NOT_NEEDED
                }));
            }
            // Its parts come along once it's on a card that can hold them; see `name_parts`.
            let was_on = body["keptBy"]
                .as_str()
                .filter(|by| by.contains('/') && *by != kept_by && unfinished_ask(&body));
            if let Some(was_on) = was_on.map(|by| json!(by)) {
                rows::Cards::default().keep_links(&self.bundle_root, &mut body);
                match body["movedFrom"].as_array_mut() {
                    Some(cards) if cards.contains(&was_on) => {}
                    Some(cards) => cards.push(was_on),
                    None => body["movedFrom"] = json!([was_on]),
                }
            }
            body["keptBy"] = json!(kept_by);
            reply["next"] = json!(unkept(&self.store, &self.bundle_root, &body));
        }
        let named = self.name_parts(&id, &mut body, &|_| new)?;
        body["updatedAt"] = json!(format_iso8601_utc(self.clock.now_ms()));
        self.store
            .cas_update(kind, &id, record.generation, &body)
            .map_err(|e| e.to_string())?;
        self.after_write();
        ask::annotate(&mut reply, &body);
        self.card_updates(&mut reply, &body, &named);
        Ok(self.redacted_json(&reply))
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
                Keeper::Told(_) if !ask::task_told(&self.store, &body, by) => (
                    "done",
                    "the task didn't cover this agreement in the original chat".into(),
                ),
                Keeper::Told(evidence) => ("told", evidence),
                Keeper::Done(evidence) => ("done", evidence),
                Keeper::Working => ("working", format!("{by}, still under way")),
                Keeper::Gone(why) => ("gone", why),
            };
            json!({"by": by, "state": state, "how": how})
        });
        let mut shown = json!({
            "id": record.id,
            "lane": if kind == KIND_OBLIGATIONS_INNER { "inner" } else { "outward" },
            "kind": kind,
            "cite": cite_tag(kind, &record.id, status, open, 0),
            "open": open,
            "status": status,
            "promise": title(&body),
            "friend": friend,
            "kept_by": keeping,
            "record": body,
        });
        ask::annotate(&mut shown, &body);
        Ok(Some(shown))
    }

    /// Closes a promise with its outcome. Closing a closed one corrects its outcome.
    fn close_promise(&self, input: &Value) -> Result<String, String> {
        let what = "how it ended: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown`";
        let outcome = required_str(input, "outcome", what)?;
        if !OUTCOMES.contains(&outcome) {
            return Err(format!("`outcome` is {what}, not `{outcome}`"));
        }
        let (kind, record) = self.find_promise(input)?;
        if outcome == "kept" && !ask::can_keep(&record.body) {
            return Err("the whole ask isn't agreed or is waiting for answers. Check it with `ask` before closing as kept".into());
        }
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
            "closed": cite_tag(kind, &id, Some(outcome), Some(false), now_ms),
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
        let Some(person) = self.asker(body) else {
            return Ok(Value::Null);
        };
        let person = &person;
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
        let ask = ask::Ask::read(body)?;
        let mut chats = std::collections::BTreeMap::new();
        let mut theirs = |m: &Moment| match &ask {
            Some(ask) => ask.told_by(&self.store, m),
            None => self.in_their_chat(person, m, &mut chats),
        };
        let since = |m: &Moment| {
            m.kind == MomentKind::Sent && (ask.is_some() || made.is_none_or(|at| m.at_ms > at))
        };
        let named = match given {
            Some(id) => self.store.moments_named(id, None),
            None => Ok(Vec::new()),
        };
        let named = named.map_err(|e| e.to_string())?;
        let named = named.into_iter().find(|m| since(m) && theirs(m));
        let name = &person.name;
        let read = "read the two together: if it doesn't tell them, tell them now, then `close` \
                    this again with that message as `told`";
        let words = body["words"]
            .as_str()
            .or_else(|| if ask.is_none() { title(body) } else { None });
        let mut said = json!({"they_asked": words, "steps_left": steps_left(body)});
        if let Some(m) = named {
            said["you_sent"] = json!(m.text);
            said["next"] = json!(read);
            body["told"] = json!(m.key);
            return Ok(said);
        }
        let sent = self.sent_candidates(ask.as_ref(), made)?;
        let last = if let Some(ask) = &ask {
            sent.into_iter()
                .filter(|m| since(m) && theirs(m))
                .max_by_key(|m| ask.delivered_at(&self.store, m))
        } else {
            sent.into_iter().find(|m| since(m) && theirs(m))
        };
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

    /// The person a promise is to. `None` for an agent or myself.
    fn asker(&self, body: &Value) -> Option<FriendRecord> {
        let friends = BundleFriends::new(&self.bundle_root).records();
        let mut friends = friends.into_iter();
        friends
            .find(|f| body["origin"]["friendId"] == f.id)
            .filter(|f| f.kind.as_deref() != Some("agent"))
    }

    /// Legacy promises infer the recipient from chats the person has written in.
    fn in_their_chat(
        &self,
        person: &FriendRecord,
        m: &Moment,
        chats: &mut std::collections::BTreeMap<String, bool>,
    ) -> bool {
        *chats.entry(m.session.clone()).or_insert_with(|| {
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
        })
    }

    fn sent_candidates(
        &self,
        ask: Option<&ask::Ask>,
        made: Option<u64>,
    ) -> Result<Vec<Moment>, String> {
        let source = ask
            .and_then(ask::Ask::request)
            .and_then(|d| d.source.as_ref());
        // A recovered delivery can retain an attempt timestamp from before the request.
        let span = Span {
            session: source.map(|s| s.session.as_str()),
            since: if ask.is_none() {
                made.map(Mark::at)
            } else {
                None
            },
            own: true,
            ..Span::default()
        };
        Ok(self
            .store
            .timeline(&span)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|m| m.kind == MomentKind::Sent)
            .collect())
    }

    /// What the person has been told about `step` since they asked: a step's own words can be met
    /// with less than a later message said they'd get. Those sent after `seen` come first.
    fn told_about(
        &self,
        body: &Value,
        step: &Value,
        seen: Option<u64>,
        seen_messages: Option<&[Value]>,
    ) -> Result<Option<ToldAbout>, String> {
        let Some(person) = self.asker(body) else {
            return Ok(None);
        };
        let ask = ask::Ask::read(body)?;
        let source = ask
            .as_ref()
            .and_then(ask::Ask::request)
            .and_then(|d| d.source.as_ref());
        let made = source.map(|s| s.at_ms).or_else(|| {
            body["createdAt"]
                .as_str()
                .and_then(|at| parse_iso8601_utc_ms(at).ok())
        });
        let mut known: std::collections::BTreeSet<_> = seen_messages
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let about = telling_words(step.as_str().unwrap_or_default());
        let sent = self.sent_candidates(ask.as_ref(), made)?;
        let mut chats = std::collections::BTreeMap::new();
        let mut hits: Vec<(usize, u64, Moment)> = (sent.into_iter())
            .filter_map(|m| {
                let at = match &ask {
                    Some(ask) => ask.delivered_at(&self.store, &m),
                    None => self
                        .in_their_chat(&person, &m, &mut chats)
                        .then_some(m.at_ms),
                }?;
                let shared = shared_words(&about, &telling_words(&m.text));
                (shared > 0 && made.is_none_or(|made| at > made)).then_some((shared, at, m))
            })
            .collect();
        let Some((_, newest, latest)) = hits.iter().max_by_key(|(_, at, _)| *at) else {
            return Ok(None);
        };
        let (newest, newest_key) = (*newest, latest.key.clone());
        let unseen = hits.iter().any(|(_, _, m)| !known.contains(m.key.as_str()));
        // Keep the latest receipt and prioritize messages this session hasn't considered.
        hits.sort_by_key(|(shared, at, m)| {
            std::cmp::Reverse((
                m.key == newest_key,
                !known.contains(m.key.as_str()),
                Some(*at) > seen,
                *shared,
                *at,
            ))
        });
        hits.truncate(MAX_TOLD);
        known.extend(hits.iter().map(|(_, _, m)| m.key.clone()));
        let messages = known.into_iter().collect();
        hits.sort_by_key(|(_, at, _)| *at);
        let said: Vec<Value> = (hits.iter())
            .map(|(_, at, m)| json!({"at": format_iso8601_utc(*at), "text": bounded_text(&m.text)}))
            .collect();
        let name = &person.name;
        Ok(Some(ToldAbout {
            said,
            newest,
            messages,
            unseen,
            next: format!(
                "not ticked yet: compare what you told {name} with your `note`. If it gives them \
                 all of that, call `step` again the same way. If it gives them less or something \
                 else and none of these says so, first tell {name} in their own chat what they have now, name what you'd told \
                 them they'd get that this isn't, and say whether that is still coming; telling \
                 whoever asked you for this doesn't reach {name}. Then \
                 leave the step open while more is coming, or call `step` again if this is all"
            ),
        }))
    }
}

/// What a person was told about a step, and what to do with it.
struct ToldAbout {
    said: Vec<Value>,
    /// When the newest of them was sent.
    newest: u64,
    messages: Vec<String>,
    unseen: bool,
    next: String,
}

/// The case-insensitive words naming or describing a step.
fn telling_words(text: &str) -> std::collections::BTreeSet<String> {
    let apostrophe = |c| matches!(c, '\'' | '\u{2019}');
    text.split(|c: char| !c.is_alphanumeric() && !apostrophe(c))
        .map(|word| word.trim_matches(apostrophe))
        .filter(|w| !w.is_empty())
        .map(|word| word.to_lowercase().replace('\u{2019}', "'"))
        .collect()
}

/// How many words of `about` are in `text`, a longer form such as a plural included.
fn shared_words(
    about: &std::collections::BTreeSet<String>,
    text: &std::collections::BTreeSet<String>,
) -> usize {
    fn base(word: &str) -> &str {
        word.strip_suffix("'s").unwrap_or(word)
    }
    let subject = |word: &String| {
        !matches!(
            base(word),
            "a" | "an"
                | "and"
                | "as"
                | "at"
                | "be"
                | "by"
                | "do"
                | "for"
                | "he"
                | "i"
                | "if"
                | "in"
                | "is"
                | "it"
                | "me"
                | "my"
                | "of"
                | "on"
                | "or"
                | "so"
                | "the"
                | "to"
                | "us"
                | "we"
                | "you"
        )
    };
    if !about.iter().any(subject) {
        return about
            .iter()
            .filter(|a| text.iter().any(|w| base(a) == base(w)))
            .count();
    }
    let form = |word: &str, stem: &str| {
        let stem = base(stem);
        base(word).strip_prefix(stem).is_some_and(|suffix| {
            matches!(
                suffix,
                "" | "s" | "es" | "ed" | "ing" | "ion" | "ions" | "ment" | "ments"
            ) ||
                // 4: Copilot, #3804, 2026-12-30: retain #4693's long-word matching,
                // but not incidental short prefixes (tax/taxi). Existing heuristic, not measured.
                (stem.chars().count() >= 4 && !suffix.starts_with('\''))
        })
    };
    let same = |a: &String| {
        text.iter()
            .filter(|word| subject(word))
            .any(|w| form(w.as_str(), a.as_str()) || form(a.as_str(), w.as_str()))
    };
    about.iter().filter(|a| subject(a) && same(a)).count()
}

/// Resolve a step against the original list. Retrying a label after one of two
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
    let step = |s: &Value| Some(json!({"step": s.as_str()?.trim(), "done": null}));
    // Some models fill every field, so a blank entry is no step.
    let named = |s: &&Value| s.as_str().is_none_or(|s| !s.trim().is_empty());
    let steps = given
        .iter()
        .filter(named)
        .map(step)
        .collect::<Option<Vec<_>>>()
        .ok_or("each of `steps` is a few words")?;
    let mut seen = std::collections::HashSet::new();
    for s in &steps {
        let name = s["step"].as_str().unwrap_or_default();
        if !seen.insert(name) || name.chars().count() > MAX_MEMORY_TEXT_CHARS {
            return Err(
                "give each step a short, unique name so a decision covers exactly that step".into(),
            );
        }
    }
    Ok(steps)
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "recall_memory",
                "Search what I remember: continuity records, diary, friend notes and profiles. This is history: for how something stands now, check its live source, such as App Store Connect, `gh` or CI. Hits with every word of `query` come newest first, cited like `[obligation:<id> status=pending]`; `newer_entry: <date>` marks one that may be out of date. The closest others follow. `found_as` marks a `warning`, which could keep somebody from harm, so read it whatever you were asked, and a `close` hit, which may be about something else. Read-only, redacts secrets, and needs Own or Family trust.",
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
            ToolDescriptor::new(
                "track_promise",
                "Track my `promise` or a person's ask. `open` with their whole `words`, why, steps and owners. An instruction is a `go` for exactly those steps; thinking aloud is `talking`. A reference never grants permission. `decide` updates the same ask. `ask` checks past answers and attempts before asking, without sending. Gather needed facts first. `link` work, mark each agreed `step` done by its original number or `close` with the true outcome. `card_updates` propose Desk edits; apply them there. Delivery closes only with no steps left. `list` shows all open ones in full. Tell the requester where they asked. Private memory; no guest turns.",
                json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": {"type": "string", "enum": PROMISE_ACTIONS, "description": "`open` once. Use the same id to look up the `ask`, `decide`, finish a `step`, `link` or `close`. `list` every open one with its decision and who has each step. For an agreed step, newer relevant sent messages are shown first and leave it open; compare before calling again."},
                        "friend": {"type": "string", "description": "For `open`: who the promise is to; for `list`: only this person's. As a friend id, a `transport:handle`, or a name only one friend has."},
                        "promise": {"type": "string", "description": "For `open`: what I promised, in a sentence; optional with `words`."},
                        "step_number": {"type": "integer", "minimum": 1, "description": "For `step` or `link`: its original number, starting at 1, not its place among the steps left. For `step`, give the promise `id` and a `note` saying what was done."},
                        "step": {"type": "string", "description": "For `step` or `link`, instead of `step_number`: the exact words of a step with a unique name."},
                        "words": {"type": "string", "description": "For `open` or `decide`: the person's complete message, including limits. Unmatched words on open are my reading only."},
                        "state": {"type":"string","enum":["talking","go","later","stopped"],"description":"For `open` (default talking) or `decide`. Record what the person decided; a result or a reaction isn't a decision."},
                        "why": {"type":"string","description":"For `open`: what they want to achieve."},
                        "owners": {"type":"array","items":{"type":"string"},"description":"Whose thing or money this is. Name all owners on `open`, or on `decide` if not yet known. Use separate asks for different ownership."},
                        "reversible": {"type":"boolean","description":"For `open`: true if any one co-owner can agree because the work can be undone. Otherwise all must agree."},
                        "who": {"type":"string","description":"For `decide`: who said it, if not the requester."},
                        "message": {"type":"string","description":"The source message id or journal key. Omit only for that person's latest message here."},
                        "standing": {"type":"boolean","description":"For a standing go, name its original `message` and `words`."},
                        "covers": {"type":"array","items":{"type":"string"},"description":"For `go`: only the exact unfinished step names agreed to. Exclude other ideas."},
                        "needs": {"type":"array","description":"For `open` or `decide`: questions still to answer before starting. Once answered, give an empty list.","items":{"type":"object","required":["question","of","by","if_no_answer"],"properties":{"question":{"type":"string"},"of":{"type":"string"},"by":{"type":"string"},"if_no_answer":{"type":"string"}}}},
                        "query": {"type":"string","description":"For `ask`: what to look up before asking, by default the request."},
                        "steps": {"type": "array", "items": {"type": "string"}, "description": "Give each step a unique name on `open`, or on `decide` if there was no plan yet. A few words each, or the exact id of a row already on the card in `kept_by`, e.g. [\"book-boat\", \"tell Sam\"]. Each one in words gets its own row there; the reply has the `card_updates` that add them. To assign it, put `Promise-Step: id#number` on its own line in the session brief or task/watch prompt."},
                        "due": {"type": "string", "description": "For `open`: when it is due, as an ISO date or UTC date-time (default 14 days from now; none with `words`)."},
                        "kept_by": {"type": "string", "description": "For `open` or `link`: a desk card's `track/slug` or a one-time scheduled task's id. To `link` one step, give `step_number` and track/slug#row. A task's original-chat delivery counts only after all remaining steps are agreed and no questions remain; it closes only with no steps left. One that only wakes you doesn't: tell them, then `close` it. While a row waits, end its Evidence with a sentence that says for what: `waits for owner/repo#12`, `waits for owner/repo#12 to merge`, `waits for owner/repo#12 to be released in v2-*` or `waits for 2027-01-04`. The now board reports when it has happened."},
                        "id": {"type": "string", "description": "Except for `open`: the promise id or its citation, `[obligation:<id> ...]` or, for your own inner promises, `[inner-obligation:<id> ...]`."},
                        "told": {"type": "string", "description": "For `close` as `kept`, and the last `step`: the id of the message that told them, or `not needed`. Without it the promise still closes, and the now board shows it as done, not told."},
                        "outcome": {"type": "string", "enum": OUTCOMES, "description": "For `close`: `kept`, `not_kept`, `moot` (it stopped mattering) or `unknown` (I cannot tell whether it was kept)."},
                        "note": {"type": "string", "description": "For `step` and `close`: what happened, in a sentence. `step` needs one."}
                    }
                }),
            )
            .with_effect(Effect::Write, false)
            .in_chat(),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "recall_memory" => self
                .recall_memory(&call.input, ctx, None)
                .map(|reply| self.redacted_json(&reply)),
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
