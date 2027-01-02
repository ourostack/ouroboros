//! `look_up`, backed by `ouro-arc`, finds what I remember, with provenance. The promises
//! older versions kept are among it, as history: what a person asks for is on a desk card now.
//!
//! Friends are resolved exactly ([`FriendRoster::resolve_reference`]): an id, a handle, or a
//! name only one friend has. Lifecycle state (open or closed) always comes from
//! [`ArcStore::look_up`].

mod kept_words;

use crate::friend_context::{
    FriendIdentity, FriendRoster, cite, cite_tag, kind_from_label, kind_label,
};
use crate::hands::memory_reader::{Asked, Chosen, MemoryReader, Picked};
use crate::proprioception::applies::{MESSAGE, last};
use crate::proprioception::shown::{NO_PLACE, Shown};
use crate::proprioception::steering::Steering;
use ouro_arc::{
    ArcStore, Candidates, DEFAULT_MEMORY_LIMIT, FoundAs, KIND_KEPT_WORDS, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER, MAX_MEMORY_LIMIT, MEMORY_KINDS, MemoryHit, MemorySearchOptions,
    day_from_ms, hide_secrets, parse_iso8601_utc_ms,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    given,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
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
    steering: Option<Arc<Steering>>,
    /// The most hits one `look_up` returns, whatever its `limit` asks.
    most_hits: usize,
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

fn parse_limit(input: &Value, most_hits: usize) -> Result<usize, String> {
    match given(input, "limit") {
        None => Ok(DEFAULT_MEMORY_LIMIT),
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| "`limit` must be a positive integer".to_string())?;
            Ok(usize::try_from(raw).map_or(most_hits, |asked| asked.min(most_hits)))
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
            steering: None,
            most_hits: MAX_MEMORY_LIMIT,
        }
    }

    /// Has `reader` pick what matters from the closest few hundred memories, wherever a search
    /// finds more than it may return. Without it, or when it can't answer, word matching decides.
    #[must_use]
    pub fn with_reader(mut self, reader: Option<Arc<MemoryReader>>) -> Self {
        self.reader = reader;
        self
    }

    /// Says who reads a turn's chat, and so which kept words it may see. Without it, a Family turn's
    /// chat counts as read by Family alone.
    #[must_use]
    pub(crate) fn with_steering(mut self, steering: Option<Arc<Steering>>) -> Self {
        self.steering = steering;
        self
    }

    /// Lets one `look_up` return up to `most_hits`, for a caller that lists records for a
    /// person. The agent's own tool keeps to [`MAX_MEMORY_LIMIT`].
    pub fn with_most_hits(mut self, most_hits: usize) -> Self {
        self.most_hits = most_hits;
        self
    }

    fn redacted_json(&self, payload: &Value) -> String {
        let mut scrubbed = self.redactor.redact_value(payload);
        if scrubbed.to_string().contains(ouro_core::redact::LINK_KEY) {
            scrubbed["hidden"] = json!(crate::recent_exchange::WHOLE_LINK_IN_RECORD);
        }
        self.redactor.redact(&scrubbed.to_string())
    }

    fn hit_json(&self, hit: &MemoryHit, session: &str) -> Result<Value, String> {
        let mut obj = Map::new();
        obj.insert("cite".into(), json!(cite(hit)));
        obj.insert("kind".into(), json!(hit.kind));
        // Bundle notes are the agent's own; other records may quote another chat.
        let own = [
            ouro_arc::KIND_DIARY,
            ouro_arc::KIND_NOTES,
            ouro_arc::KIND_FRIENDS,
        ]
        .contains(&hit.kind.as_str())
            || PROMISE_KINDS.contains(&hit.kind.as_str())
                && self
                    .store
                    .get_record(&hit.kind, &hit.id)
                    .map_err(|e| format!("couldn't read promise `{}`: {e}", hit.id))?
                    .is_some_and(|record| reads_whole(&record.body, session));
        let shown = |text: &str| match own {
            true => self.redactor.redact(text),
            false => self.redactor.redact_elsewhere(text),
        };
        obj.insert("id".into(), json!(self.redactor.redact(&hit.id)));
        obj.insert("title".into(), json!(shown(&hit.title)));
        obj.insert("snippet".into(), json!(shown(&hit.snippet)));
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
        let shown = Value::Object(obj);
        Ok(match own {
            true => shown,
            false => ouro_core::redact::hide_link_keys_in(&shown),
        })
    }

    fn look_up(
        &self,
        input: &Value,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        let query = optional_str(input, "query")?;
        let also = parse_also(input)?;
        let mut kinds = parse_kinds(input)?;
        // A guest's turn may read what was said in its own chat, and nothing else.
        let guest = ctx.trust.is_guest();
        if guest {
            if kinds.iter().any(|kind| kind != KIND_KEPT_WORDS)
                || optional_str(input, "friend")?.is_some()
            {
                ctx.needs_own("look_up")?;
            }
            kinds = vec![KIND_KEPT_WORDS.into()];
        }
        let only_chat = self.only_chat(ctx)?;
        let (store, root, now_ms) = (&self.store, &self.bundle_root, self.clock.now_ms());
        let may = Shown::to_call(store, root, self.steering.as_deref(), ctx, now_ms);
        let mut kept = self.kept_words(only_chat.as_deref())?;
        kept.retain(|id, line| may.record(store, KIND_KEPT_WORDS, id, line));
        let limit = parse_limit(input, self.most_hits)?;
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

        self.store
            .sync_memory_index(Some(&self.bundle_root), now_ms)
            .map_err(|e| e.to_string())?;
        let passes = |hit: &MemoryHit| {
            status.as_ref().is_none_or(|s| s.accepts(hit))
                && friend.as_ref().is_none_or(|f| roster.links(f, hit))
                && since.is_none_or(|from| hit.updated_at_ms >= from)
                && until.is_none_or(|to| hit.updated_at_ms > 0 && hit.updated_at_ms <= to)
                && (hit.source.record())
                    .is_none_or(|body| may.record(store, &hit.kind, &hit.id, body))
        };
        let options = MemorySearchOptions {
            kinds: kinds.clone(),
            limit,
            now_ms,
            held: may.held_lines(store, root)?,
        };
        // A restricted turn matches only what its chat saw, never the private note in the index.
        let public = if only_chat.is_some()
            && (kinds.is_empty() || kinds.iter().any(|kind| kind == KIND_KEPT_WORDS))
        {
            let also: &[String] = if guest { &[] } else { &also };
            self.public_lines(&kept, query, also, &options, &passes)?
        } else {
            kept_words::Public::default()
        };
        let keep = |hit: &MemoryHit| {
            passes(hit)
                && (hit.kind != KIND_KEPT_WORDS
                    || (only_chat.is_none() && kept.contains_key(&hit.id)))
        };
        let indexed = query.filter(|_| !guest);
        // Before gathering a thousand memories nobody will read.
        let resting = self.reader.as_ref().and_then(|reader| reader.resting());
        let (read, mut unread) = match (indexed, &self.reader) {
            (Some(query), Some(reader)) if resting.is_none() => {
                match self.read_and_pick(reader, query, &also, &options, &keep, &public, cancel)? {
                    Ok(picked) => (Some(picked), None),
                    Err(why) => (None, Some(why)),
                }
            }
            _ => (None, None),
        };
        let warnings_left_out = read.as_ref().is_some_and(|picked| picked.warnings_left_out);
        let (mut hits, chosen, more) = match (read, indexed) {
            (Some(picked), _) => (picked.hits, Some(picked.chosen), false),
            (None, Some(query)) => {
                let found = self.store.recall_closest(query, &also, &options, &keep);
                let mut found = found.map_err(|e| e.to_string())?;
                public.join(&mut found);
                let cut = kept_words::fit(&mut found.hits, limit);
                (found.hits, None, found.more || cut)
            }
            (None, None) => {
                let listed = self.store.look_up(None, &options, &keep);
                let mut found = Candidates {
                    hits: listed.map_err(|e| e.to_string())?,
                    newest: None,
                    more: false,
                };
                public.join(&mut found);
                kept_words::fit(&mut found.hits, limit);
                (found.hits, None, false)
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

        let marked = may.marked_lines(store, root)?;
        let unplaced = |hit: &MemoryHit| match hit.source.record() {
            Some(body) => may.marks_record(store, &hit.kind, &hit.id, body),
            None => marked.iter().any(|line| {
                let mut shown = hit.snippet.lines().map(str::trim);
                shown.any(|shown| {
                    !shown.is_empty() && (shown.contains(line) || line.contains(shown))
                })
            }),
        };
        let show = |hit: &MemoryHit| -> Result<Value, String> {
            let mut shown = self.hit_json(hit, ctx.starting_session())?;
            if unplaced(hit) {
                shown["place"] = json!(NO_PLACE);
            }
            let Some(line) = kept.get(&hit.id).filter(|_| hit.kind == KIND_KEPT_WORDS) else {
                return Ok(shown);
            };
            for (name, field) in [
                ("who", "who"),
                ("words", "words"),
                ("said_at", "createdAt"),
                ("chat", "chat"),
                ("session", "session"),
                ("message_id", "messageId"),
            ] {
                shown[name] = match field {
                    "words" if line["session"] != ctx.starting_session() => {
                        ouro_core::redact::hide_link_keys_in(&line[field])
                    }
                    _ => line[field].clone(),
                };
            }
            if only_chat.is_some()
                && let Some(shown) = shown.as_object_mut()
            {
                // Why it was kept is the agent's own note. The chat gets what it already saw.
                shown.remove("title");
                shown.remove("snippet");
            }
            Ok(shown)
        };
        let mut payload = Map::new();
        if let Some(query) = query {
            payload.insert("query".into(), json!(query));
        }
        if !filters.is_empty() {
            payload.insert("filters".into(), Value::Object(filters));
        }
        hide_secrets(&mut hits, &self.redactor);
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
            Value::Array(hits.iter().map(show).collect::<Result<_, _>>()?),
        );
        let found = |as_what| hits.iter().any(|hit| hit.found_as == Some(as_what));
        let mut marks = Map::new();
        if found(FoundAs::Warning) {
            let means = "could keep somebody from harm, so read it whatever you were asked";
            marks.insert("warning".into(), json!(means));
        }
        if found(FoundAs::Close) {
            marks.insert("close".into(), json!("may be about something else"));
        }
        if hits.iter().any(|hit| hit.newer_entry.is_some()) {
            marks.insert("newer_entry".into(), json!("may be out of date"));
        }
        if !marks.is_empty() {
            payload.insert("marks".into(), Value::Object(marks));
        }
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
        if indexed.is_some() && also.is_empty() {
            lesser.push(LESSER_SEARCH.to_string());
        }
        if !lesser.is_empty() {
            payload.insert("searched".into(), json!(lesser.join("; ")));
        }
        if hits.is_empty() {
            payload.insert(
                "hint".into(),
                if guest {
                    json!(format!(
                        "Nothing kept from this chat matched, and a turn below Own trust searches nothing \
                         else. Fix: {}.",
                        ctx.private_fix()
                    ))
                } else if only_chat.is_some() {
                    json!(
                        "Nothing matched. What this turn finds isn't known to stay among Family, so what people said in other chats isn't searched here."
                    )
                } else if let Some(others) = self.other_kinds(query, &also, &options, &keep)? {
                    json!(format!(
                        "Nothing of these `kinds` matched, but memories of other kinds did: \
                         {others}. Fix: search again without `kinds`."
                    ))
                } else {
                    json!(
                        "Nothing matched; drop a filter or offer other words in `also` to widen the search."
                    )
                },
            );
        }
        Ok(self.redacted_json(&Value::Object(payload)))
    }

    /// The kinds that `query` would find something in if the search weren't kept to some, when it
    /// was and there are any.
    fn other_kinds(
        &self,
        query: Option<&str>,
        also: &[String],
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Option<String>, String> {
        let Some(query) = query.filter(|_| !options.kinds.is_empty()) else {
            return Ok(None);
        };
        let every = MemorySearchOptions {
            kinds: Vec::new(),
            ..options.clone()
        };
        let found = self.store.recall_closest(query, also, &every, keep);
        let found = found.map_err(|e| e.to_string())?;
        let kinds: BTreeSet<_> = found.hits.iter().map(|hit| hit.kind.as_str()).collect();
        let kinds = kinds.into_iter().map(|kind| format!("`{kind}`"));
        let kinds = kinds.collect::<Vec<_>>().join(", ");
        Ok(Some(kinds).filter(|kinds| !kinds.is_empty()))
    }

    /// The memories a model picked from the closest few hundred, or why it couldn't. When they all
    /// fit there is nothing to pick, so no model is asked. `public` lines are read beside them.
    #[allow(clippy::too_many_arguments)]
    fn read_and_pick(
        &self,
        reader: &MemoryReader,
        query: &str,
        also: &[String],
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
        public: &kept_words::Public,
        cancel: &CancelToken,
    ) -> Result<Result<Picked, String>, String> {
        let message = self.steering.as_ref().and_then(|s| s.asked());
        // A picture may come without words.
        let message = message.filter(|said| !said.trim().is_empty());
        // A secret is hidden however it was wrapped, and before the cut, which could leave half.
        let message = message.map(|said| match self.redactor.masked(&said, false) {
            Some(masked) => self.redactor.marked(&last(&masked, MESSAGE)),
            None => last(&said, MESSAGE),
        });
        let gather = |message| {
            let found = self
                .store
                .recall_candidates(query, also, message, options, keep);
            let mut found = found.map_err(|e| e.to_string())?;
            public.join(&mut found);
            Ok::<_, String>(found)
        };
        let mut found = gather(None)?;
        // The message often names what the search doesn't, and a note nobody finds can't be picked.
        // Only a model can tell which of those matter, so none is added when all that matched fits.
        if message.is_some() && found.hits.len() > options.limit {
            found = gather(message.as_deref())?;
        }
        Ok(reader.pick(
            &Asked {
                query: &self.redactor.redact(query),
                message: message.as_deref(),
            },
            found,
            options,
            &self.redactor,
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

fn reads_whole(body: &Value, session: &str) -> bool {
    let made_here = body["origin"]["key"].as_str().is_some_and(|by| {
        let by = match body["origin"]["channel"]
            .as_str()
            .filter(|channel| !channel.is_empty())
        {
            Some(channel) if !by.starts_with(&format!("{channel}:")) => format!("{channel}:{by}"),
            _ => by.to_string(),
        };
        by.strip_prefix(session).is_some_and(|rest| {
            let rest = rest
                .strip_prefix(ouro_core::waiting::BESIDE)
                .unwrap_or(rest);
            rest.is_empty() || rest.starts_with("/sub-")
        })
    });
    let mut since = body.clone();
    if let Some(record) = since.as_object_mut() {
        record.remove("content");
        record.remove("words");
    }
    for step in since
        .get_mut("steps")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        *step = step["done"].clone();
    }
    made_here && ouro_core::redact::hide_link_keys_in(&since) == since
}

impl ToolExecutor for MemoryTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "look_up",
                "Search what I remember: records, diary, friend notes, profiles and `kept_words` (people's own lines, kept daily). Search before I do, draft, book, pay for or advise on anything to do with a person, animal, thing or plan I may have notes on, even when the message seems complete: a note may say why not. It's history, not how things stand now, and mostly lacks today: read that chat with `peek_session` before saying nobody told me. Can take a minute. Own or Family trust; a turn below Own trust finds only its own chat's `kept_words`.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Who, what and when, such as `Pip exam 14 June`; leave it out to list everything newest first."
                        },
                        "also": {
                            "type": "array",
                            "items": {"type": "string"},
                            "description": "20 to 40 single words the note itself might use, since it seldom uses mine: synonyms, objects, places, feelings, reasons, what they'd refuse, what could hurt them (`dizzy`, `inhaler`), in every language they write in."
                        },
                        "kinds": {
                            "type": "array",
                            "items": {"type": "string", "enum": MEMORY_KINDS}
                        },
                        "status": {
                            "type": "string",
                            "description": "`open`, `closed`, or one exact status such as `not_kept`."
                        },
                        "friend": {
                            "type": "string",
                            "description": "An id, a `transport:handle`, or a name only one has."
                        },
                        "since": {
                            "type": "string",
                            "description": "From this ISO date or UTC date-time."
                        },
                        "until": {
                            "type": "string",
                            "description": "Up to this one; the whole day counts."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_MEMORY_LIMIT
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
            "look_up" => self.look_up(&call.input, ctx, cancel),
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
            source: ouro_arc::HitSource::default(),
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
