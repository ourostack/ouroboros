//! SQLite FTS5 + BM25 + recency personal memory index (`memory_fts`).
//!
//! Incrementally indexes:
//! - SQLite continuity tables: `episodes`, `obligations`, `obligations/inner`, `cares`,
//!   `packets`, and `habits`.
//! - Bundle markdown & friend records: `desk/_record/diary/*.md`, `desk/_record/notes/*.md`,
//!   and `friends/*.json`.
//!
//! Queries are sanitized against FTS5 syntax hazards (unbalanced quotes, hyphens, colons,
//! operators, punctuation) with graceful fallback from exact AND -> prefix AND,
//! ranked by BM25 relevance combined with a smooth recency boost. Entries with every word come first;
//! the places left go to single lines that are close to the question ([`crate::lines`]).
//!
//! Every hit carries provenance read from the canonical record at query time, never from the
//! index: lifecycle status, whether a promise-like record is still open, when it is due, and
//! the friends and people it names. A hit whose canonical record no longer exists is dropped, so
//! recall never cites a memory that is gone. [`ArcStore::look_up`] filters candidates on
//! that provenance *before* ranking and truncation, so narrow questions ("what did I promise
//! Jordan?") never lose matches that rank below the limit.

use crate::error::{ArcError, Result};
use crate::lines::{self, Line, Match};
use crate::schedule::format_iso8601_utc;
use crate::store::{
    ArcStore, KIND_CARES, KIND_EPISODES, KIND_HABITS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    KIND_PACKETS, Tx,
};
use crate::util::{day_from_ms, sha256_hex, to_i64};
use ouro_core::friend_files::read_friends;
use ouro_core::redact::{SecretRedactor, stands_in};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

pub const DEFAULT_MEMORY_LIMIT: usize = 10;
/// 30 hits: slugger 12-27, the first thirty are what ourostack/ouroboros#4118 counts; guess, the reply's
/// length was not measured.
pub const MAX_MEMORY_LIMIT: usize = 30;
/// 201 records: ourostack/ouroboros#5324 12-30, agents asked for lists of 100 and 200 promises and one more
/// says whether there are others; guess, the reply's length was not measured.
pub const MAX_LISTED_RECORDS: usize = 201;

/// What someone said that was missed in the moment, in their own words, kept when the day was
/// read back.
pub const KIND_KEPT_WORDS: &str = "kept_words";
pub const KIND_DIARY: &str = "diary";
pub const KIND_NOTES: &str = "notes";
pub const KIND_FRIENDS: &str = "friends";

/// SQLite continuity kinds indexed automatically into `memory_fts`.
pub const MEMORY_INDEXED_SQLITE_KINDS: &[&str] = &[
    KIND_EPISODES,
    KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER,
    KIND_CARES,
    KIND_PACKETS,
    KIND_HABITS,
    KIND_KEPT_WORDS,
];

/// Every memory kind supported by `memory_fts` and `look_up`.
pub const MEMORY_KINDS: &[&str] = &[
    KIND_EPISODES,
    KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER,
    KIND_CARES,
    KIND_PACKETS,
    KIND_HABITS,
    KIND_KEPT_WORDS,
    KIND_DIARY,
    KIND_NOTES,
    KIND_FRIENDS,
];

/// Upper bound on one JSON record's flattened text; diary and notes files are indexed whole.
const MAX_INDEXED_BODY_BYTES: usize = 128 * 1024;
const MAX_SNIPPET_CHARS: usize = 320;
const MAX_TITLE_CHARS: usize = 180;
/// 120 characters: slugger 12-27, enough of the line above to say who a line is about; guess, not
/// measured.
const MAX_ABOVE_CHARS: usize = 120;
const RECENCY_HALF_LIFE_DAYS: f64 = 30.0;

/// Upper bound on BM25 candidates ranked per query before provenance filtering.
const MAX_RANKED_CANDIDATES: i64 = 5_000;
/// Upper bound on friend/person references kept per hit, and on each reference's length.
const MAX_LINK_VALUES: usize = 16;
const MAX_LINK_VALUE_CHARS: usize = 120;
const MAX_DUE_CHARS: usize = 64;

/// Kinds with a lifecycle: a promise or concern that stays open until it is closed.
const LIFECYCLE_KINDS: &[&str] = &[
    KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER,
    KIND_CARES,
    KIND_PACKETS,
];

/// Statuses that close a lifecycle record (compared after lowercasing, with spaces and hyphens
/// read as underscores). Covers v1 obligations (`fulfilled`), return obligations (`returned`,
/// `deferred`), cares (`resolved`, `dormant`) and v1 intentions (`done`, `dismissed`). `lapsed`
/// is not one: it names no outcome, so such a record is still open.
const CLOSED_STATUSES: &[&str] = &[
    "done",
    "completed",
    "complete",
    "closed",
    "resolved",
    "cancelled",
    "canceled",
    "fulfilled",
    "kept",
    "not_kept",
    "moot",
    "finished",
    "archived",
    "dropped",
    "dismissed",
    "expired",
    "returned",
    "deferred",
    "released",
    "let_go",
    "abandoned",
    "superseded",
    "withdrawn",
    "declined",
    "rejected",
    "dormant",
];

/// A non-empty value under any of these keys closes a lifecycle record whatever its status says.
const CLOSED_AT_KEYS: &[&str] = &[
    "fulfilledAt",
    "fulfilled_at",
    "completedAt",
    "completed_at",
    "closedAt",
    "closed_at",
    "resolvedAt",
    "resolved_at",
    "cancelledAt",
    "cancelled_at",
    "canceledAt",
    "canceled_at",
    "dismissedAt",
    "dismissed_at",
    "doneAt",
    "done_at",
    "returnedAt",
    "returned_at",
];

/// Boolean flags that close a lifecycle record when `true`.
const CLOSED_FLAG_KEYS: &[&str] = &[
    "done",
    "completed",
    "closed",
    "fulfilled",
    "resolved",
    "cancelled",
    "canceled",
    "archived",
];

/// When a record next needs attention, in priority order.
const DUE_KEYS: &[&str] = &[
    "dueAt",
    "due_at",
    "due",
    "dueBy",
    "due_by",
    "dueDate",
    "due_date",
    "deadline",
    "nextCheckAt",
    "next_check_at",
    "nudgeAfter",
    "nudge_after",
    "remindAt",
    "remind_at",
];

/// Explicit friend-id link fields (strings or arrays of strings).
const FRIEND_ID_KEYS: &[&str] = &[
    "friendId",
    "friend_id",
    "friendIds",
    "friend_ids",
    "relatedFriendId",
    "related_friend_id",
    "relatedFriendIds",
    "related_friend_ids",
];

/// Objects whose `friendId` names the friend a record belongs to (v1 obligations).
const FRIEND_REF_OBJECT_KEYS: &[&str] = &["origin", "owedTo", "owed_to"];

/// Person fields whose values are names, ids or handles, kept verbatim.
const PEOPLE_KEYS: &[&str] = &[
    "person",
    "people",
    "who",
    "with",
    "for",
    "counterparty",
    "friend",
    "friendName",
    "friend_name",
    "participants",
    "relatedEntities",
    "related_entities",
];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MemorySyncReceipt {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
}

/// One recalled memory with provenance the agent can cite and verify.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryHit {
    pub kind: String,
    pub id: String,
    pub title: String,
    pub snippet: String,
    /// The record's own time (`updatedAt`, `timestamp`, `createdAt`, ...), else when the index
    /// first saw it; `0` when neither is known.
    pub updated_at_ms: u64,
    /// BM25 relevance with recency boost; `0.0` when listed by recency without a query.
    pub score: f64,
    /// Lifecycle status exactly as the canonical record states it (`pending`, `fulfilled`, ...);
    /// `None` for diary, notes and friend profiles and for records without a `status`.
    pub status: Option<String>,
    /// For promise-like kinds (obligations, cares, packets): whether the
    /// record is still open. A closed status, a closure time (`fulfilledAt`, `resolvedAt`, ...)
    /// or a closed flag (`done: true`, `open: false`) closes it. `None` for every other kind.
    pub open: Option<bool>,
    /// When the record next needs attention (`dueAt`, `nextCheckAt`, `nudgeAfter`, ...), as
    /// written.
    pub due: Option<String>,
    /// `due` as Unix epoch milliseconds when it is an ISO date, date-time or epoch number.
    pub due_at_ms: Option<u64>,
    /// Friend ids named in explicit friend-link fields (`friendId`, `origin.friendId`,
    /// `owedTo.friendId`, `relatedFriendIds`, `meaning.waitingOn`); a friend profile lists its
    /// own id.
    pub friend_ids: Vec<String>,
    /// Names, ids or handles listed in person fields (`person`, `who`, `for`, `participants`,
    /// `relatedEntities`, ...), verbatim; a `friend-<x>.md` note lists `<x>`.
    pub people: Vec<String>,
    /// The day of the newest hit on the same subject, when that is a later day than this one's:
    /// this hit may be out of date.
    pub newer_entry: Option<String>,
    /// What a hit was found as; `None` when it only has every word of the query.
    pub found_as: Option<FoundAs>,
    /// What the texts above were cut from, for [`hide_secrets`].
    #[serde(skip)]
    pub source: HitSource,
}

/// The whole texts a hit's were cut from.
#[derive(Clone, Default, PartialEq)]
pub struct HitSource {
    /// The file, profile or record as it is indexed.
    text: Arc<str>,
    /// The canonical record; `None` for a diary entry, note or friend profile.
    record: Option<Arc<Value>>,
    /// How many bytes of the snippet are the line above, before its ` / `.
    above: usize,
}

impl HitSource {
    /// The record the hit is of; `None` for a diary entry, note or friend profile.
    pub fn record(&self) -> Option<&Value> {
        self.record.as_deref()
    }
}

/// `body` of a `kind` document with its `held` lines blank, so the others keep their places.
/// `None` when it has none.
fn without_held(kind: &str, body: &str, held: &HashSet<String>) -> Option<String> {
    if held.is_empty() || !is_bundle_kind(kind) || body.lines().all(|l| !held.contains(l.trim())) {
        return None;
    }
    let kept = body.lines().map(|line| match held.contains(line.trim()) {
        true => "",
        false => line,
    });
    Some(kept.collect::<Vec<_>>().join("\n"))
}

/// The title of a document that [`without_held`] changed to `body`: a held heading names it no more.
fn title_left(kind: &str, id: &str, title: &str, body: &str) -> String {
    match is_file(kind) {
        true => extract_markdown_title(body, id),
        false => title.to_owned(),
    }
}

impl std::fmt::Debug for HitSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HitSource")
    }
}

/// How a hit earned its place, beside having every word of the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FoundAs {
    /// It warns about somebody or something the query names.
    Warning,
    /// It is close to the query by its words, its day or the lines above it.
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySearchOptions {
    pub kinds: Vec<String>,
    pub limit: usize,
    pub now_ms: u64,
    /// Lines of the diary, the notes and friends' profiles that are searched and shown as if they
    /// weren't there, each trimmed.
    pub held: HashSet<String>,
}

impl Default for MemorySearchOptions {
    fn default() -> Self {
        Self {
            kinds: Vec::new(),
            limit: DEFAULT_MEMORY_LIMIT,
            now_ms: 0,
            held: HashSet::new(),
        }
    }
}

struct PendingDoc {
    doc_id: String,
    kind: String,
    title: String,
    body: String,
    explicit_ts_ms: Option<u64>,
    content_sha256: String,
}

impl PendingDoc {
    fn new(kind: &str, id: &str, title: String, body: String, explicit_ts_ms: Option<u64>) -> Self {
        let clean_title = whole_words(&title, MAX_TITLE_CHARS - 3);
        let body = body.trim().to_string();
        let doc_id = format!("{kind}:{id}");
        let mut digest_input =
            String::with_capacity(kind.len() + clean_title.len() + body.len() + 4);
        digest_input.push_str(kind);
        digest_input.push('\0');
        digest_input.push_str(&clean_title);
        digest_input.push('\0');
        digest_input.push_str(&body);
        let content_sha256 = sha256_hex(digest_input.as_bytes());
        Self {
            doc_id,
            kind: kind.to_string(),
            title: clean_title,
            body,
            explicit_ts_ms,
            content_sha256,
        }
    }
}

fn is_bundle_kind(kind: &str) -> bool {
    matches!(kind, KIND_DIARY | KIND_NOTES | KIND_FRIENDS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    format!(
        "{}...",
        ouro_core::redact::cut_before_key(text, max_chars - 3)
    )
}

fn file_mtime_ms(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Pure-integer civil date -> days since Unix epoch (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parses `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SSZ`, fractional seconds, or `±HH:MM` offsets into
/// Unix epoch milliseconds.
pub(crate) fn parse_iso_timestamp_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 10 {
        return None;
    }
    let b = s.as_bytes();
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }

    let mut hour: u64 = 0;
    let mut minute: u64 = 0;
    let mut second: u64 = 0;
    let mut millis: u64 = 0;
    let mut tz_offset_secs: i64 = 0;

    if s.len() >= 19 && matches!(b.get(10), Some(b'T' | b't' | b' ')) {
        hour = s.get(11..13)?.parse().ok()?;
        minute = s.get(14..16)?.parse().ok()?;
        second = s.get(17..19)?.parse().ok()?;
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let mut rest = &s[19..];
        if let Some(after_dot) = rest.strip_prefix('.') {
            let frac_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
            let frac = &after_dot[..frac_len];
            if !frac.is_empty() {
                let mut ms_str = frac.chars().take(3).collect::<String>();
                while ms_str.len() < 3 {
                    ms_str.push('0');
                }
                millis = ms_str.parse().unwrap_or(0);
            }
            rest = &after_dot[frac_len..];
        }
        if let Some(sign_ch) = rest.chars().next()
            && (sign_ch == '+' || sign_ch == '-')
            && rest.len() >= 6
            && rest.as_bytes().get(3) == Some(&b':')
        {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = rest.get(4..6)?.parse().ok()?;
            let sign = if sign_ch == '+' { 1 } else { -1 };
            tz_offset_secs = sign * (oh * 3600 + om * 60);
        }
    }

    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(i64::try_from(hour * 3600 + minute * 60 + second).ok()?)?
        .checked_sub(tz_offset_secs)?;
    if total_secs < 0 {
        return None;
    }
    u64::try_from(total_secs)
        .ok()?
        .checked_mul(1000)?
        .checked_add(millis)
}

fn extract_timestamp_value(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        if n >= 100_000_000_000 {
            return Some(n);
        }
        if n >= 1_000_000_000 {
            return n.checked_mul(1000);
        }
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.trim().parse::<u64>() {
            if n >= 100_000_000_000 {
                return Some(n);
            }
            if n >= 1_000_000_000 {
                return n.checked_mul(1000);
            }
        }
        return parse_iso_timestamp_ms(s);
    }
    None
}

fn extract_timestamp_ms(body: &Value) -> Option<u64> {
    let obj = body.as_object()?;
    for key in [
        "updatedAtMs",
        "updated_at_ms",
        "updatedAt",
        "updated_at",
        "lastModified",
        "last_modified",
        "timestamp",
        "lastRun",
        "last_run",
        "createdAtMs",
        "created_at_ms",
        "createdAt",
        "created_at",
    ] {
        if let Some(val) = obj.get(key)
            && let Some(ts) = extract_timestamp_value(val)
        {
            return Some(ts);
        }
    }
    None
}

fn extract_json_title(body: &Value, fallback_id: &str) -> String {
    if let Some(obj) = body.as_object() {
        for key in [
            "title",
            "summary",
            "name",
            "subject",
            "label",
            "description",
            "content",
            "text",
        ] {
            if let Some(s) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return s.to_string();
            }
        }
    }
    fallback_id.to_string()
}

fn flatten_json_into(value: &Value, prefix: Option<&str>, out: &mut String, budget: usize) {
    if out.len() >= budget {
        return;
    }
    match value {
        Value::Null => {}
        Value::Bool(b) => {
            if let Some(k) = prefix {
                out.push_str(k);
                out.push_str(": ");
            }
            out.push_str(if *b { "true" } else { "false" });
            out.push('\n');
        }
        Value::Number(n) => {
            if let Some(k) = prefix {
                out.push_str(k);
                out.push_str(": ");
            }
            out.push_str(&n.to_string());
            out.push('\n');
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return;
            }
            if let Some(k) = prefix {
                out.push_str(k);
                out.push_str(": ");
            }
            out.push_str(trimmed);
            out.push('\n');
        }
        Value::Array(items) => {
            for item in items {
                flatten_json_into(item, prefix, out, budget);
                if out.len() >= budget {
                    break;
                }
            }
        }
        Value::Object(map) => {
            // Skip metadata-only noise keys like `savedAt` when a nested object carries a `value`.
            if let Some(inner_val) = map.get("value")
                && map.len() <= 3
                && map
                    .keys()
                    .all(|k| matches!(k.as_str(), "value" | "savedAt" | "saved_at" | "source"))
            {
                flatten_json_into(inner_val, prefix, out, budget);
                return;
            }
            for (k, v) in map {
                flatten_json_into(v, Some(k.as_str()), out, budget);
                if out.len() >= budget {
                    break;
                }
            }
        }
    }
}

fn flatten_json_text(body: &Value) -> String {
    let mut out = String::new();
    flatten_json_into(body, None, &mut out, MAX_INDEXED_BODY_BYTES);
    out.trim().to_string()
}

/// The first heading, without its `#`s.
fn heading(markdown: &str) -> Option<&str> {
    markdown.lines().find_map(|line| {
        let heading = line.trim().strip_prefix('#')?;
        Some(heading.trim_start_matches('#').trim()).filter(|clean| !clean.is_empty())
    })
}

fn extract_markdown_title(markdown: &str, rel_path: &str) -> String {
    if let Some(heading) = heading(markdown) {
        return heading.to_string();
    }
    Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path)
        .to_string()
}

/// When a diary or notes file was written: the day its name starts with, else its mtime.
pub fn record_file_ms(rel_path: &str, full_path: &Path) -> Option<u64> {
    let stem = Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(rel_path);
    let mtime = file_mtime_ms(full_path);
    if let Some(day) = stem.get(..10)
        && let Some(day_start_ms) = parse_iso_timestamp_ms(day)
    {
        // If mtime falls on the exact same UTC calendar day as the filename, preserve intra-day
        // mtime ordering; otherwise anchor at 12:00Z of the diary's date so copied historical
        // diary files retain their real date instead of today's copy mtime.
        if let Some(mt) = mtime
            && day_from_ms(mt) == day
        {
            return Some(mt);
        }
        return Some(day_start_ms + 12 * 3_600_000);
    }
    mtime
}

/// Each line of a diary or notes file with when it was written. A file named for a day was written
/// that day. Any other is dated by the ISO day that starts a line, or a JSON line's `createdAt`, at
/// or above this one, never later than the file itself, so an old line in a note I still add to
/// keeps its age.
pub fn dated_lines<'a>(
    rel_path: &str,
    text: &'a str,
    file_ms: u64,
) -> impl Iterator<Item = (u64, &'a str)> {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let day = |s: &str| parse_iso_timestamp_ms(s.get(..10)?);
    let by_name = day(name).is_some();
    let line_ms = move |line: &str| {
        let stamp = line
            .split_once("\"createdAt\":\"")
            .map_or(line, |(_, stamp)| stamp);
        let ms = day(stamp.trim_start_matches(['-', '*', '#', '[', '(', ' ']))?;
        (!by_name).then_some(ms.min(file_ms))
    };
    let mut at_ms = text.lines().find_map(line_ms).unwrap_or(file_ms);
    text.lines().map(move |line| {
        at_ms = line_ms(line).unwrap_or(at_ms);
        (at_ms, line)
    })
}

fn collect_markdown_files(base: &Path, dir: &Path, out: &mut Vec<(String, std::path::PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_markdown_files(base, &path, out);
        } else if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && let Ok(rel) = path.strip_prefix(base)
        {
            let rel_str = rel
                .components()
                .filter_map(|c| c.as_os_str().to_str())
                .collect::<Vec<_>>()
                .join("/");
            if !rel_str.is_empty() {
                out.push((rel_str, path));
            }
        }
    }
}

fn format_friend_body(val: &Value) -> String {
    let mut out = String::new();
    let Some(obj) = val.as_object() else {
        return out;
    };
    for key in [
        "name",
        "relationship",
        "role",
        "trustLevel",
        "trust",
        "about",
        "summary",
        "preferences",
        "notes",
        "tags",
    ] {
        if let Some(v) = obj.get(key) {
            flatten_json_into(v, Some(key), &mut out, MAX_INDEXED_BODY_BYTES);
        }
    }
    if let Some(ext) = obj.get("externalIds").and_then(Value::as_array) {
        for item in ext {
            if let Some(m) = item.as_object() {
                let provider = m.get("provider").and_then(Value::as_str).unwrap_or("");
                let handle = m
                    .get("externalId")
                    .or_else(|| m.get("external_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !provider.is_empty() && !handle.is_empty() {
                    out.push_str(&format!("handle ({provider}): {handle}\n"));
                }
            }
        }
    }
    out.trim().to_string()
}

/// Entries `@ouro.bot/friends` keeps, without those that were forgotten. Git keeps both sides' lines
/// when it merges two copies, so until friends next reads the file it can hold something and, on
/// any other line, `{"id", "forgotten"}` for it.
pub fn without_forgotten(mut entries: Vec<Value>) -> Vec<Value> {
    let gone: HashSet<String> = entries
        .iter()
        .filter(|e| !e["forgotten"].is_null())
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    entries.retain(|e| e["id"].as_str().is_none_or(|id| !gone.contains(id)));
    entries
}

/// The active impressions `@ouro.bot/friends` keeps beside the friend records, in a file it names by hash:
/// `.jsonl`, or `.json` from before it kept one entry a line. Either is one JSON array.
pub fn friend_impressions(friends_dir: &Path, id: &str) -> Result<Vec<Value>> {
    let mut name = sha256_hex(format!("person:{id}").as_bytes());
    name.truncate(32);
    for kind in ["jsonl", "json"] {
        let path = friends_dir
            .join("_impressions")
            .join(format!("{name}.{kind}"));
        match std::fs::read_to_string(&path) {
            Ok(raw) => return Ok(without_forgotten(serde_json::from_str(&raw)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(crate::error::io_err(&path, e)),
        }
    }
    Ok(Vec::new())
}

/// What a friend works on and what matters to them, one line each with the day it last held.
fn friend_world(friends_dir: &Path, id: &str) -> String {
    let kept = friend_impressions(friends_dir, id).unwrap_or_default();
    let lines = kept.iter().filter_map(friend_world_line);
    lines.collect()
}

/// How a friend's profile words what friends has as `impression`, for the kinds it shows.
pub fn friend_world_line(impression: &Value) -> Option<String> {
    let label = match impression["kind"].as_str()? {
        "works_on" => "works on",
        "matters" => "what matters to them",
        _ => return None,
    };
    let day = impression["lastConfirmedAt"].as_str()?.get(..10)?;
    let text = impression["text"].as_str()?;
    Some(format!("{label} (as of {day}): {text}\n"))
}

/// Every line of the diary and the notes in `bundle_root`.
pub(crate) fn desk_lines(bundle_root: &Path) -> HashSet<String> {
    let mut lines = HashSet::new();
    for folder in ["diary", "notes"] {
        let dir = bundle_root.join("desk").join("_record").join(folder);
        let mut files = Vec::new();
        collect_markdown_files(&dir, &dir, &mut files);
        for text in files
            .iter()
            .filter_map(|(_, path)| std::fs::read_to_string(path).ok())
        {
            lines.extend(text.lines().map(|line| line.trim().to_owned()));
        }
    }
    lines.remove("");
    lines
}

fn collect_bundle_docs(bundle_root: &Path) -> Vec<PendingDoc> {
    let mut docs = Vec::new();

    // 1. desk/_record/diary/*.md
    let diary_dir = bundle_root.join("desk").join("_record").join("diary");
    let mut diary_files = Vec::new();
    collect_markdown_files(&diary_dir, &diary_dir, &mut diary_files);
    for (rel, path) in diary_files {
        if let Ok(text) = std::fs::read_to_string(&path)
            && !text.trim().is_empty()
        {
            let title = extract_markdown_title(&text, &rel);
            let ts = record_file_ms(&rel, &path);
            docs.push(PendingDoc::new(KIND_DIARY, &rel, title, text, ts));
        }
    }

    // 2. desk/_record/notes/*.md
    let notes_dir = bundle_root.join("desk").join("_record").join("notes");
    let mut note_files = Vec::new();
    collect_markdown_files(&notes_dir, &notes_dir, &mut note_files);
    for (rel, path) in note_files {
        if let Ok(text) = std::fs::read_to_string(&path)
            && !text.trim().is_empty()
        {
            let title = extract_markdown_title(&text, &rel);
            let ts = file_mtime_ms(&path);
            docs.push(PendingDoc::new(KIND_NOTES, &rel, title, text, ts));
        }
    }

    // 3. friends/*.json
    let friends_dir = bundle_root.join("friends");
    for (path, record) in read_friends(&friends_dir) {
        let Ok(val) = record else {
            continue;
        };
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("friend")
            .to_string();
        let id = val
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&stem)
            .to_string();
        let title = val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let world = friend_world(&friends_dir, &id);
        let body = format!("{}\n{world}", format_friend_body(&val));
        let body = body.trim().to_string();
        if body.is_empty() && title.is_empty() {
            continue;
        }
        let ts = extract_timestamp_ms(&val).or_else(|| file_mtime_ms(&path));
        docs.push(PendingDoc::new(KIND_FRIENDS, &id, title, body, ts));
    }

    docs
}

fn extract_alnum_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn quote_fts_term(term: &str) -> String {
    let escaped = term.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

/// Builds a prioritized list of safe, syntax-valid FTS5 `MATCH` queries from arbitrary user text:
/// 1. Exact quoted AND (preserving balanced `"quoted phrases"` when present),
/// 2. Prefix AND (`"tok"* "tok2"*`),
/// 3. Prefix OR (`"tok"* OR "tok2"*`) for natural-language/punctuated queries with partial overlap.
pub fn build_fts_query_candidates(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut phrases: Vec<String> = Vec::new();
    let mut loose_tokens: Vec<String> = Vec::new();

    // Extract balanced quoted phrases if the quote count is even and >= 2.
    let quote_count = trimmed.chars().filter(|&c| c == '"').count();
    if quote_count >= 2 && quote_count.is_multiple_of(2) {
        let mut in_quotes = false;
        let mut buf = String::new();
        for ch in trimmed.chars() {
            if ch == '"' {
                if in_quotes {
                    let words = extract_alnum_tokens(&buf);
                    if words.len() >= 2 {
                        phrases.push(words.join(" "));
                    } else {
                        loose_tokens.extend(words);
                    }
                    buf.clear();
                    in_quotes = false;
                } else {
                    loose_tokens.extend(extract_alnum_tokens(&buf));
                    buf.clear();
                    in_quotes = true;
                }
            } else {
                buf.push(ch);
            }
        }
        loose_tokens.extend(extract_alnum_tokens(&buf));
    } else {
        loose_tokens = extract_alnum_tokens(trimmed);
    }

    // Collect every individual word across phrases + loose tokens for prefix/OR fallbacks.
    let mut all_words: Vec<String> = Vec::new();
    for p in &phrases {
        all_words.extend(extract_alnum_tokens(p));
    }
    all_words.extend(loose_tokens.iter().cloned());

    // Drop single-character possessive fragments (e.g. `"s"` from `"Ari's"`) when longer words exist.
    let has_multi_char = all_words.iter().any(|w| w.chars().count() >= 2);
    let filter_words = |words: Vec<String>| -> Vec<String> {
        let mut seen = HashSet::new();
        words
            .into_iter()
            .filter(|w| !has_multi_char || w.chars().count() >= 2)
            .filter(|w| seen.insert(w.to_ascii_lowercase()))
            .collect()
    };

    let filtered_loose = filter_words(loose_tokens);
    let filtered_all = filter_words(all_words);

    if phrases.is_empty() && filtered_all.is_empty() {
        return Vec::new();
    }

    let mut candidates: Vec<String> = Vec::new();
    let mut push_unique = |q: String| {
        if !q.is_empty() && !candidates.contains(&q) {
            candidates.push(q);
        }
    };

    // 1. Exact AND (with preserved phrases if any)
    let mut exact_parts: Vec<String> = phrases.iter().map(|p| quote_fts_term(p)).collect();
    exact_parts.extend(filtered_loose.iter().map(|t| quote_fts_term(t)));
    if !exact_parts.is_empty() {
        push_unique(exact_parts.join(" "));
    }

    // 2. Prefix AND across all filtered words
    if !filtered_all.is_empty() {
        let prefix_and = filtered_all
            .iter()
            .map(|t| format!("{}*", quote_fts_term(t)))
            .collect::<Vec<_>>()
            .join(" ");
        push_unique(prefix_and);
    }

    // 3. Prefix OR across all filtered words (only needed when 2+ words exist)
    if filtered_all.len() >= 2 {
        let prefix_or = filtered_all
            .iter()
            .map(|t| format!("{}*", quote_fts_term(t)))
            .collect::<Vec<_>>()
            .join(" OR ");
        push_unique(prefix_or);
    }

    candidates
}

fn score_bm25_with_recency(bm25_val: f64, updated_at_ms: u64, now_ms: u64) -> f64 {
    // SQLite FTS5 bm25() returns negative numbers where more negative means more relevant.
    let raw_bm25 = if bm25_val.is_finite() {
        (-bm25_val).max(0.0)
    } else {
        0.0
    };
    let recency_factor = if updated_at_ms == 0 || now_ms == 0 {
        0.0
    } else if now_ms <= updated_at_ms {
        1.0
    } else {
        let age_days = (now_ms - updated_at_ms) as f64 / 86_400_000.0;
        (-age_days * std::f64::consts::LN_2 / RECENCY_HALF_LIFE_DAYS).exp()
    };
    let combined = raw_bm25 * (1.0 + 0.35 * recency_factor) + (0.15 * recency_factor);
    (combined * 10_000.0).round() / 10_000.0
}

fn sql_value_to_u64(v: Sql) -> u64 {
    match v {
        Sql::Integer(i) => u64::try_from(i).unwrap_or(0),
        Sql::Real(f) if f.is_finite() && f >= 0.0 => f as u64,
        Sql::Text(s) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn clean_snippet(raw: &str, fallback_body: &str, fallback_title: &str) -> String {
    let source = if !raw.trim().is_empty() {
        raw
    } else if !fallback_body.trim().is_empty() {
        fallback_body
    } else {
        fallback_title
    };
    // Never partway through a word: half a secret is one the redactor can't recognise.
    whole_words(source, MAX_SNIPPET_CHARS - 3)
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lowercases a status and reads spaces and hyphens as underscores, so `Let go` and `let-go`
/// compare equal to `let_go`.
fn normalize_status(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '-' { '_' } else { c })
        .collect()
}

fn is_closed_status(raw: &str) -> bool {
    CLOSED_STATUSES.contains(&normalize_status(raw).as_str())
}

fn non_empty_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// A closure time counts when it holds anything but `null`, `false` or an empty string.
fn is_present(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    }
}

/// Whether a lifecycle record is still open: `None` for kinds without a lifecycle.
pub fn lifecycle_open(kind: &str, body: &Value) -> Option<bool> {
    if !LIFECYCLE_KINDS.contains(&kind) {
        return None;
    }
    let Some(obj) = body.as_object() else {
        return Some(true);
    };
    let closed = non_empty_str(obj, "status").is_some_and(is_closed_status)
        || CLOSED_AT_KEYS
            .iter()
            .any(|key| obj.get(*key).is_some_and(is_present))
        || CLOSED_FLAG_KEYS
            .iter()
            .any(|key| obj.get(*key) == Some(&Value::Bool(true)))
        || obj.get("open") == Some(&Value::Bool(false))
        || obj.get("active") == Some(&Value::Bool(false));
    Some(!closed)
}

/// A record's own time (`updatedAt`, `timestamp`, `createdAt`, ...), as epoch milliseconds.
pub fn record_time_ms(body: &Value) -> Option<u64> {
    extract_timestamp_ms(body)
}

/// When a record was made, as epoch milliseconds.
pub fn created_ms(body: &Value) -> Option<u64> {
    let keys = ["createdAtMs", "created_at_ms", "createdAt", "created_at"];
    keys.iter()
        .find_map(|key| extract_timestamp_value(body.get(key)?))
}

/// When a lifecycle record was closed, as epoch milliseconds, if it says.
pub fn closed_ms(body: &Value) -> Option<u64> {
    CLOSED_AT_KEYS
        .iter()
        .find_map(|key| extract_timestamp_value(body.get(key)?))
}

/// The record's status as written, bounded for display.
fn extract_status(body: &Value) -> Option<String> {
    body.as_object()
        .and_then(|obj| non_empty_str(obj, "status"))
        .map(|s| truncate_chars(&collapse_ws(s), MAX_LINK_VALUE_CHARS))
}

/// When a record next needs attention: the first non-empty due field, as written (numbers as
/// ISO-8601 UTC), with its epoch milliseconds when it parses.
fn extract_due(body: &Value) -> (Option<String>, Option<u64>) {
    let Some(obj) = body.as_object() else {
        return (None, None);
    };
    for key in DUE_KEYS {
        match obj.get(*key) {
            Some(value @ Value::String(s)) if !s.trim().is_empty() => {
                return (
                    Some(truncate_chars(&collapse_ws(s), MAX_DUE_CHARS)),
                    extract_timestamp_value(value),
                );
            }
            Some(value @ Value::Number(_)) => {
                if let Some(ms) = extract_timestamp_value(value) {
                    return (Some(format_iso8601_utc(ms)), Some(ms));
                }
            }
            _ => {}
        }
    }
    (None, None)
}

fn push_link(out: &mut Vec<String>, raw: &str) {
    let clean = collapse_ws(raw);
    if clean.is_empty() || out.len() >= MAX_LINK_VALUES {
        return;
    }
    let bounded = truncate_chars(&clean, MAX_LINK_VALUE_CHARS);
    if !out.contains(&bounded) {
        out.push(bounded);
    }
}

/// Collects string link values: a string, an array of strings, or reference objects carrying
/// `friendId`, `id`, `name` or `handle`.
fn collect_link_values(value: &Value, out: &mut Vec<String>, depth: usize) {
    match value {
        Value::String(s) => push_link(out, s),
        Value::Array(items) if depth == 0 => {
            for item in items {
                collect_link_values(item, out, depth + 1);
            }
        }
        Value::Object(map) => {
            for key in ["friendId", "friend_id", "id", "name", "handle"] {
                if let Some(s) = non_empty_str(map, key) {
                    push_link(out, s);
                }
            }
        }
        _ => {}
    }
}

/// Friend ids from explicit link fields, and names, ids or handles from person fields.
fn extract_links(body: &Value) -> (Vec<String>, Vec<String>) {
    let mut friend_ids = Vec::new();
    let mut people = Vec::new();
    let Some(obj) = body.as_object() else {
        return (friend_ids, people);
    };
    for key in FRIEND_ID_KEYS {
        if let Some(value) = obj.get(*key) {
            match value {
                Value::String(_) | Value::Array(_) => {
                    collect_link_values(value, &mut friend_ids, 0);
                }
                _ => {}
            }
        }
    }
    for key in FRIEND_REF_OBJECT_KEYS {
        if let Some(reference) = obj.get(*key).and_then(Value::as_object) {
            for id_key in ["friendId", "friend_id"] {
                if let Some(s) = non_empty_str(reference, id_key) {
                    push_link(&mut friend_ids, s);
                }
            }
        }
    }
    // v1 obligations: `meaning.waitingOn = { kind: "friend", target: <friend id> }`.
    if let Some(waiting) = obj
        .get("meaning")
        .and_then(|m| m.get("waitingOn"))
        .and_then(Value::as_object)
        && non_empty_str(waiting, "kind") == Some("friend")
        && let Some(target) = non_empty_str(waiting, "target")
    {
        push_link(&mut friend_ids, target);
    }
    for key in PEOPLE_KEYS {
        if let Some(value) = obj.get(*key) {
            collect_link_values(value, &mut people, 0);
        }
    }
    (friend_ids, people)
}

/// `<x>` for a `friend-<x>.md` note, at any depth under `desk/_record/notes/`.
fn note_person(rel_path: &str) -> Option<String> {
    let stem = Path::new(rel_path).file_stem()?.to_str()?;
    let person = stem.strip_prefix("friend-")?.trim();
    (!person.is_empty()).then(|| person.to_string())
}

/// A hit for a continuity record, with provenance read from its canonical body.
fn record_hit(kind: &str, id: &str, body: &Value, fallback_ms: u64) -> MemoryHit {
    let title = whole_words(&extract_json_title(body, id), MAX_TITLE_CHARS - 3);
    let (due, due_at_ms) = extract_due(body);
    let (friend_ids, people) = extract_links(body);
    MemoryHit {
        kind: kind.to_string(),
        id: id.to_string(),
        title,
        snippet: String::new(),
        updated_at_ms: extract_timestamp_ms(body).unwrap_or(fallback_ms),
        score: 0.0,
        status: extract_status(body),
        open: lifecycle_open(kind, body),
        due,
        due_at_ms,
        friend_ids,
        people,
        newer_entry: None,
        found_as: None,
        source: HitSource::default(),
    }
}

/// [`record_hit`] for a record this hit keeps, to hide its secrets later.
fn kept_record_hit(kind: &str, id: &str, body: Value, fallback_ms: u64) -> MemoryHit {
    let mut hit = record_hit(kind, id, &body, fallback_ms);
    hit.source.record = Some(Arc::new(body));
    hit
}

/// A hit for a diary entry, note or friend profile, whose canonical copy is a bundle file.
fn bundle_hit(kind: &str, id: &str, title: &str, updated_at_ms: u64) -> MemoryHit {
    let (friend_ids, people) = match kind {
        KIND_FRIENDS => {
            let mut people = Vec::new();
            if title != id {
                push_link(&mut people, title);
            }
            (vec![id.to_string()], people)
        }
        KIND_NOTES => (Vec::new(), note_person(id).into_iter().collect()),
        _ => (Vec::new(), Vec::new()),
    };
    MemoryHit {
        kind: kind.to_string(),
        id: id.to_string(),
        title: title.to_string(),
        snippet: String::new(),
        updated_at_ms,
        score: 0.0,
        status: None,
        open: None,
        due: None,
        due_at_ms: None,
        friend_ids,
        people,
        newer_entry: None,
        found_as: None,
        source: HitSource::default(),
    }
}

/// A text with its secrets masked, both on one line as snippets are.
struct Masked {
    text: String,
    raw_line: String,
    line: Vec<char>,
}

impl Masked {
    fn new(redactor: &SecretRedactor, text: &str, by_line: bool) -> Option<Self> {
        let lines = redactor.masked(text, true);
        // File lines inherit standalone or assignment-style labels, not prose ending in "bearer".
        // Whole records also keep matches spanning any line end.
        let over = redactor.masked(text, false);
        let labelled = text
            .split_inclusive('\n')
            .scan(false, |above, line| {
                let allowed = !by_line || *above;
                let label = line
                    .trim()
                    .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\''));
                if !label.is_empty() {
                    *above = label.ends_with([':', '=']) || label.split_whitespace().count() == 1;
                }
                Some(line.chars().map(move |_| allowed))
            })
            .flatten();
        let masked = match (lines, over) {
            (Some(lines), Some(over)) => text
                .chars()
                .zip(lines.chars().zip(over.chars()))
                .zip(labelled)
                .map(
                    |((raw, (line, over)), allowed)| {
                        if !allowed || over == raw { line } else { over }
                    },
                )
                .collect(),
            (Some(lines), None) => lines,
            (None, Some(over)) => text
                .chars()
                .zip(over.chars())
                .zip(labelled)
                .map(|((raw, over), allowed)| if allowed { over } else { raw })
                .collect(),
            (None, None) => return None,
        };
        Some(Self {
            raw_line: collapse_ws(text),
            line: collapse_ws(&masked).chars().collect(),
            text: masked,
        })
    }

    /// `shown`, a part of the text, as the masked text has it; `None` when it isn't from this text.
    /// What is in more than one place is hidden if any of them is in a secret.
    fn part(&self, shown: &str) -> Option<String> {
        let core = uncut(shown);
        let start = core.as_ptr() as usize - shown.as_ptr() as usize;
        let one = core.chars().next()?.len_utf8();
        let mut masked: Vec<char> = core.chars().collect();
        let (mut from, mut chars, mut found) = (0, 0, false);
        while let Some(at) = self.raw_line[from..].find(core) {
            chars += self.raw_line[from..from + at].chars().count();
            let here = core.chars().zip(&self.line[chars..]);
            for (out, (raw, here)) in masked.iter_mut().zip(here) {
                if raw != *here {
                    *out = *here;
                }
            }
            found = true;
            from += at + one;
            chars += 1;
        }
        let masked: String = masked.into_iter().collect();
        let end = &shown[start + core.len()..];
        found.then(|| format!("{}{masked}{end}", &shown[..start]))
    }
}

/// `shown` without the dots that say it was cut.
fn uncut(shown: &str) -> &str {
    let shown = shown.trim_start_matches("...").trim_start();
    shown.trim_end_matches("...").trim_end()
}

/// The title of a file or friend with its secrets masked, read where the title was taken from: what
/// it says can be in a secret elsewhere without being one. With it comes what it was cut from.
fn masked_title(
    redactor: &SecretRedactor,
    hit: &MemoryHit,
    text: Option<&Masked>,
) -> Option<(String, Masked)> {
    let raw = &*hit.source.text;
    let taken = match hit.kind.as_str() {
        KIND_FRIENDS => raw.strip_prefix("name: "),
        _ => heading(raw),
    };
    let title = collapse_ws(&hit.title);
    let shown = uncut(&title);
    let as_shown = |masked: String| {
        let full = Masked {
            raw_line: title.clone(),
            line: masked.chars().collect(),
            text: masked.clone(),
        };
        (masked, full)
    };
    if let Some(taken) = taken {
        let start = taken.as_ptr() as usize - raw.as_ptr() as usize;
        if collapse_ws(&raw[start..]).starts_with(shown) {
            let masked = text?.text.chars().skip(raw[..start].chars().count());
            let masked = collapse_ws(&masked.collect::<String>());
            let masked: String = masked.chars().take(shown.chars().count()).collect();
            return Some(as_shown(masked + &title[shown.len()..]));
        }
    }
    let names = [&extract_markdown_title("", &hit.id), &hit.id];
    let name = names
        .into_iter()
        .find(|name| whole_words(name, MAX_TITLE_CHARS - 3) == hit.title);
    match name {
        Some(name) => {
            let full = Masked::new(redactor, name, false)?;
            Some((whole_words(&full.text, MAX_TITLE_CHARS - 3), full))
        }
        None => text.map(|text| as_shown(masked_pieces(&title, |shown| text.part(shown)))),
    }
}

/// `value` with the secrets in its strings masked; `found` says whether there were any.
fn masked_record(redactor: &SecretRedactor, value: &Value, found: &mut bool) -> Value {
    match value {
        Value::String(s) => match Masked::new(redactor, s, false) {
            Some(masked) => {
                *found = true;
                Value::String(masked.text)
            }
            None => value.clone(),
        },
        Value::Array(items) => {
            let items = items.iter().map(|v| masked_record(redactor, v, found));
            Value::Array(items.collect())
        }
        Value::Object(map) => {
            let fields = map.iter();
            let fields = fields.map(|(k, v)| (k.clone(), masked_record(redactor, v, found)));
            Value::Object(fields.collect())
        }
        _ => value.clone(),
    }
}

/// The secrets of what one file, profile or record says.
struct MaskedDoc {
    /// The whole text, where a secret can run over a line's end.
    joined: Option<Masked>,
    /// A file's text, whose lines are shown one by one.
    by_line: Option<Masked>,
    /// The lines of a file that has a secret, as snippets show them.
    lines: Vec<String>,
    /// A file's or friend's title, and what it was cut from.
    title: Option<(String, Masked)>,
}

impl MaskedDoc {
    fn new(redactor: &SecretRedactor, hit: &MemoryHit) -> Self {
        let joined = Masked::new(redactor, &hit.source.text, false);
        let (mut by_line, mut lines) = (None, Vec::new());
        if is_file(&hit.kind) && joined.is_some() {
            by_line = Masked::new(redactor, &hit.source.text, true);
            lines = hit.source.text.lines().map(collapse_ws).collect();
        }
        let title = hit.source.record.is_none().then(|| {
            let text = if is_file(&hit.kind) {
                &by_line
            } else {
                &joined
            };
            masked_title(redactor, hit, text.as_ref())
        });
        let title = title.flatten().filter(|(title, _)| *title != hit.title);
        Self {
            joined,
            by_line,
            lines,
            title,
        }
    }
}

/// `shown` as `part` has it, which finds it in a text. Where long words were left out of it, each
/// piece between them is found by itself, even when the text also has the same words with dots that
/// somebody wrote.
fn masked_pieces(shown: &str, part: impl Fn(&str) -> Option<String>) -> String {
    let whole = part(shown);
    let pieces = shown.split(LEFT_OUT);
    let pieces = pieces.map(|piece| part(piece).unwrap_or_else(|| piece.to_string()));
    let pieces = pieces.collect::<Vec<_>>().join(LEFT_OUT);
    match whole {
        // The mark may have been written inside a secret, or may stand for an omitted word.
        Some(whole) => whole
            .chars()
            .zip(pieces.chars())
            .map(|(whole, piece)| if stands_in(whole) { whole } else { piece })
            .collect(),
        None => pieces,
    }
}

/// Hides every secret `redactor` knows in what `hits` show, a secret that was cut to length
/// included. The hits stay the same ones: they are found, filtered and cut by what was written, and
/// each cut is made again here where the whole secret can still be seen. Call it once, right before
/// anything leaves, so a secret saved since the search is hidden too.
pub fn hide_secrets(hits: &mut [MemoryHit], redactor: &SecretRedactor) {
    let mut docs: HashMap<(String, String), MaskedDoc> = HashMap::new();
    for hit in hits {
        let marked = |texts: Vec<String>| texts.iter().map(|t| redactor.marked(t)).collect();
        let doc = &*docs
            .entry((hit.kind.clone(), hit.id.clone()))
            .or_insert_with(|| MaskedDoc::new(redactor, hit));
        // What only the title matched has the title as its snippet.
        let mut full_title = None;
        if let Some(record) = &hit.source.record {
            let mut found = false;
            let masked = masked_record(redactor, record, &mut found);
            if found {
                let id = Masked::new(redactor, &hit.id, false)
                    .map_or_else(|| hit.id.clone(), |id| id.text);
                let shown = record_hit(&hit.kind, &id, &masked, 0);
                hit.title = redactor.marked(&shown.title);
                hit.status = shown.status.map(|status| redactor.marked(&status));
                hit.due = shown.due.map(|due| redactor.marked(&due));
                hit.friend_ids = marked(shown.friend_ids);
                hit.people = marked(shown.people);
            }
            full_title = Masked::new(redactor, &extract_json_title(record, &hit.id), false);
            if let Some(full) = full_title.as_ref().filter(|_| !found) {
                hit.title = redactor.marked(&whole_words(&full.text, MAX_TITLE_CHARS - 3));
            }
        }
        if let Some((title, _)) = &doc.title {
            let shown = bundle_hit(&hit.kind, &hit.id, title, 0);
            hit.title = redactor.marked(&shown.title);
            hit.people = marked(shown.people);
        }
        let part = |shown: &str| {
            let on_a_line = doc.lines.iter().any(|line| line.contains(uncut(shown)));
            let text = match on_a_line {
                true => doc.by_line.as_ref(),
                false => doc.joined.as_ref(),
            };
            let title = doc.title.as_ref().map(|(_, full)| full);
            let mut sources = text.into_iter().chain(&full_title).chain(title);
            sources.find_map(|source| source.part(shown))
        };
        let hidden = |shown: &str| redactor.marked(&masked_pieces(shown, part));
        let (above, line) = hit.snippet.split_at(hit.source.above);
        hit.snippet = match line.strip_prefix(" / ").filter(|_| !above.is_empty()) {
            Some(line) => format!("{} / {}", hidden(above), hidden(line)),
            None => hidden(line),
        };
        hit.source.above = 0;
    }
}

fn normalize_kinds(kinds: &[String]) -> Result<Vec<String>> {
    let mut normalized: Vec<String> = Vec::new();
    for raw_kind in kinds {
        let trimmed = raw_kind.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !MEMORY_KINDS.contains(&trimmed) {
            return Err(ArcError::Invalid {
                what: "kinds",
                detail: format!(
                    "unknown memory kind `{trimmed}`; valid kinds: {}",
                    MEMORY_KINDS.join(", ")
                ),
            });
        }
        if !normalized.iter().any(|k| k == trimmed) {
            normalized.push(trimmed.to_string());
        }
    }
    Ok(normalized)
}

fn effective_limit(limit: usize) -> usize {
    if limit == 0 {
        DEFAULT_MEMORY_LIMIT
    } else {
        limit.min(MAX_LISTED_RECORDS)
    }
}

fn doc_local_id<'a>(doc_id: &'a str, kind: &str) -> &'a str {
    doc_id
        .strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(doc_id)
}

/// Loads a continuity record's canonical body; a missing or unparseable row is no hit.
fn canonical_body(tx: &Tx<'_>, kind: &str, id: &str) -> Result<Option<Value>> {
    match tx.get_record(kind, id) {
        Ok(found) => Ok(found.map(|rec| rec.body)),
        Err(ArcError::CorruptRow { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

struct RankedRow {
    rowid: i64,
    kind: String,
    id: String,
    title: String,
    indexed_ms: u64,
    score: f64,
}

/// Every row matching one FTS query, scored and sorted. `None` when SQLite rejects the query.
fn ranked_rows(
    conn: &Connection,
    fts_query: &str,
    kinds: &[String],
    now_ms: u64,
) -> Option<Vec<RankedRow>> {
    let mut sql = String::from(
        "SELECT rowid, doc_id, kind, title, updated_at_ms, \
         bm25(memory_fts, 0.0, 0.0, 2.0, 1.0, 0.0) AS rank \
         FROM memory_fts WHERE memory_fts MATCH ?1",
    );
    let mut bind_args: Vec<Sql> = vec![Sql::Text(fts_query.to_string())];
    if !kinds.is_empty() {
        let placeholders: Vec<String> = kinds
            .iter()
            .enumerate()
            .map(|(i, k)| {
                bind_args.push(Sql::Text(k.clone()));
                format!("?{}", i + 2)
            })
            .collect();
        sql.push_str(&format!(" AND kind IN ({})", placeholders.join(", ")));
    }
    let limit_idx = bind_args.len() + 1;
    sql.push_str(&format!(" ORDER BY rank ASC LIMIT ?{limit_idx}"));
    bind_args.push(Sql::Integer(MAX_RANKED_CANDIDATES));

    let mut stmt = conn.prepare(&sql).ok()?;
    let rows = stmt
        .query_map(params_from_iter(bind_args), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Sql>(4)?,
                r.get::<_, f64>(5)?,
            ))
        })
        .ok()?
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    let mut ranked: Vec<RankedRow> = rows
        .into_iter()
        .map(|(rowid, doc_id, kind, title, raw_ts, bm25_val)| {
            let indexed_ms = sql_value_to_u64(raw_ts);
            RankedRow {
                rowid,
                id: doc_local_id(&doc_id, &kind).to_string(),
                kind,
                title,
                indexed_ms,
                score: score_bm25_with_recency(bm25_val, indexed_ms, now_ms),
            }
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.indexed_ms.cmp(&a.indexed_ms))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    Some(ranked)
}

/// The latest diary or notes line about the query: the file's last word on the subject, not its
/// first. A line counts when it matches more than half as well as the best one, and longer words
/// weigh more, so "Gatefold is live" outlasts an earlier "watching the Gatefold review". `None`
/// when only word stems match.
fn latest_line(fts_query: &str, name: &str, body: &str, file_ms: u64) -> Option<(u64, String)> {
    let words: Vec<String> = extract_alnum_tokens(fts_query)
        .into_iter()
        .filter(|w| w != "OR")
        .map(|w| w.to_lowercase())
        .collect();
    let weighed: Vec<(usize, u64, &str)> = dated_lines(name, body, file_ms)
        .map(|(at_ms, line)| {
            let lower = line.to_lowercase();
            let matched = words.iter().filter(|w| lower.contains(w.as_str()));
            (matched.map(|w| w.len().pow(2)).sum(), at_ms, line)
        })
        .collect();
    let best = weighed.iter().map(|(weight, ..)| *weight).max()?;
    let (_, at_ms, line) = weighed
        .into_iter()
        .rfind(|(weight, ..)| weight * 2 > best)?;
    Some((at_ms, around_match(line, &words)?))
}

/// A line as a snippet, cut to keep the longest word it has in view. `None` when it has none.
fn around_match(line: &str, words: &[String]) -> Option<String> {
    let lower = line.to_lowercase();
    let longest = words.iter().filter(|w| lower.contains(w.as_str()));
    let start = lower.find(longest.max_by_key(|w| w.len())?.as_str())?;
    Some(around(line, lower[..start].chars().count()))
}

/// A line as a snippet with what is `before` characters into it in view, cut between words so
/// redaction still sees tokens.
fn around(line: &str, before: usize) -> String {
    let head: String = line.chars().take(before.saturating_sub(80)).collect();
    let shown = match head.rfind(char::is_whitespace) {
        Some(cut) if before > MAX_SNIPPET_CHARS / 2 => format!("...{}", line[cut..].trim_start()),
        _ => line.to_string(),
    };
    clean_snippet(&shown, "", "")
}

/// Whether a word ends at this character: a space, a quote in packed JSON, or a letter from Thai on,
/// where scripts mostly run words together and no key or token is written. A character that stands
/// in for a secret's is in the middle of one.
fn ends_word(c: char) -> bool {
    c.is_whitespace() || c == '"' || (c >= '\u{0E00}' && !stands_in(c))
}

/// What is shown in the place of a word too long to show.
const LEFT_OUT: &str = "[...]";

/// The start of a text, cut between words so redaction still sees tokens. A word that would take
/// more than half the room, such as a long link, becomes `[...]`.
fn whole_words(text: &str, max_chars: usize) -> String {
    let text = collapse_ws(text);
    if text.chars().count() <= max_chars {
        return text;
    }
    let text = without_long_words(&text, max_chars / 2);
    if text.chars().count() <= max_chars {
        return text;
    }
    let head: String = text.chars().take(max_chars).collect();
    let cut = head
        .char_indices()
        .rev()
        .find(|(_, c)| ends_word(*c))
        .map_or(0, |(at, c)| match c {
            c if c.is_whitespace() || c == '"' => at,
            c => at + c.len_utf8(),
        });
    format!("{}...", &head[..cut])
}

fn without_long_words(text: &str, max_chars: usize) -> String {
    text.split_inclusive(ends_word)
        .map(|run| {
            let word = run.trim_end_matches(ends_word);
            if word.chars().count() > max_chars {
                format!("{LEFT_OUT}{}", &run[word.len()..])
            } else {
                run.to_string()
            }
        })
        .collect()
}

/// How many characters into a text the longest of the words it has is, in any form, such as
/// "battery" for "batteries".
fn said_at(text: &str, words: &[String]) -> Option<usize> {
    let mut longest: Vec<&String> = words.iter().collect();
    longest.sort_by_key(|w| std::cmp::Reverse(w.len()));
    longest.into_iter().find_map(|sought| {
        let mut at = 0;
        text.split_inclusive(char::is_whitespace).find_map(|word| {
            let start = at;
            at += word.chars().count();
            lines::says(word, sought).then_some(start)
        })
    })
}

/// Whether a snippet already shows a line.
fn shows(snippet: &str, line: &str) -> bool {
    let (line, shown) = (collapse_ws(line), snippet.trim_matches('.').trim());
    let short = without_long_words(&line, (MAX_SNIPPET_CHARS - 3) / 2);
    let start: String = short.chars().take(MAX_SNIPPET_CHARS / 2).collect();
    !shown.is_empty()
        && (line.contains(shown)
            || short.contains(shown)
            || shown.contains(start.trim_matches('.').trim()))
}

/// Fills a hit's snippet from its indexed row: the latest matching line of a diary or notes file,
/// with the time that line was written, else the text around the match. False for a file that
/// has no one line with every word.
fn fill_ranked_snippet(
    conn: &Connection,
    fts_query: &str,
    words: &[String],
    rowid: i64,
    hit: &mut MemoryHit,
    held: &HashSet<String>,
) -> bool {
    let mut body: String = conn
        .query_row(
            "SELECT body FROM memory_fts WHERE rowid = ?1",
            params![rowid],
            |r| r.get(0),
        )
        .unwrap_or_default();
    if let Some(left) = without_held(&hit.kind, &body, held) {
        let title = title_left(&hit.kind, &hit.id, &hit.title, &left);
        // It may have matched by a held line alone.
        if left.trim().is_empty() || !words.iter().all(|w| has_word(&title, &left, w)) {
            return false;
        }
        (body, hit.title) = (left, title);
    }
    hit.source.text = body.as_str().into();
    // FTS stems more than `lines::says` does; a word only it can see can't be placed on a line.
    let seen: Vec<&String> = words
        .iter()
        .filter(|w| has_word(&hit.title, &body, w))
        .collect();
    if is_file(&hit.kind)
        && !body
            .lines()
            .any(|line| seen.iter().all(|w| has_word(&hit.title, line, w)))
    {
        return false;
    }
    let line = is_file(&hit.kind)
        .then(|| latest_line(fts_query, &hit.id, &body, hit.updated_at_ms))
        .flatten();
    (hit.updated_at_ms, hit.snippet) = line.unwrap_or_else(|| {
        // Not FTS5's own `snippet`, which cuts at a hyphen and so inside a key.
        let whole = collapse_ws(&body);
        let snippet = said_at(&whole, words)
            .map(|at| around(&whole, at))
            .or_else(|| around_match(&whole, words))
            .unwrap_or_else(|| clean_snippet(&whole, "", &hit.title));
        (hit.updated_at_ms, snippet)
    });
    true
}

/// One indexed document as the line ranker reads it.
struct IndexedText {
    kind: String,
    id: String,
    title: String,
    body: Arc<str>,
    at_ms: u64,
}

/// Whether a kind's documents are files of dated lines, not one record each.
fn is_file(kind: &str) -> bool {
    matches!(kind, KIND_DIARY | KIND_NOTES)
}

fn indexed_texts(
    conn: &Connection,
    kinds: &[String],
    held: &HashSet<String>,
) -> Result<Vec<IndexedText>> {
    let mut stmt =
        conn.prepare("SELECT doc_id, kind, title, body, updated_at_ms FROM memory_fts")?;
    let rows = stmt.query_map([], |r| {
        let doc_id: String = r.get(0)?;
        let kind: String = r.get(1)?;
        Ok(IndexedText {
            id: doc_local_id(&doc_id, &kind).to_string(),
            kind,
            title: r.get(2)?,
            body: r.get::<_, String>(3)?.into(),
            at_ms: sql_value_to_u64(r.get(4)?),
        })
    })?;
    let mut texts = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    texts.retain(|t| kinds.is_empty() || kinds.contains(&t.kind));
    for text in &mut texts {
        if let Some(left) = without_held(&text.kind, &text.body, held) {
            text.title = title_left(&text.kind, &text.id, &text.title, &left);
            text.body = left.into();
        }
    }
    Ok(texts)
}

fn query_words(query: &str) -> Vec<String> {
    let mut words = extract_alnum_tokens(&query.to_lowercase());
    if words.iter().any(|w| w.chars().count() > 1) {
        words.retain(|w| w.chars().count() > 1);
    }
    words
}

/// The part of a message around the words of `query`, or `None` unless it has every one of them.
/// A word is found where one starts, so `hen` finds `hens` and not `then`; in a script that
/// joins words together, anywhere. Redact the text first: with no space near the match, the
/// excerpt starts in the middle of a word.
pub fn message_excerpt(text: &str, query: &str) -> Option<String> {
    // One character for each, so a place in the folded text is the same place in the text.
    let fold = |text: &str| -> String {
        text.chars()
            .map(|c| c.to_lowercase().next().unwrap_or(c))
            .collect()
    };
    let folded = fold(text);
    let mut longest: Option<(usize, usize)> = None;
    for word in query_words(&fold(query)) {
        let at = folded.match_indices(&word).map(|(at, _)| at).find(|&at| {
            !word.is_ascii() || !folded[..at].ends_with(|c: char| c.is_alphanumeric())
        })?;
        if longest.is_none_or(|(len, _)| word.len() > len) {
            longest = Some((word.len(), at));
        }
    }
    let (len, at) = longest?;
    let before = folded[..at].chars().count();
    let excerpt = around(text, before);
    if fold(&excerpt).contains(&folded[at..at + len]) {
        return Some(excerpt);
    }
    let near: String = text.chars().skip(before.saturating_sub(80)).collect();
    Some(clean_snippet(&format!("...{near}"), "", ""))
}

/// Whether a text, or the title it is under, has a word.
fn has_word(title: &str, text: &str, word: &str) -> bool {
    [title, text]
        .iter()
        .any(|t| t.to_lowercase().contains(word) || lines::says(t, word))
}

/// Memories to pick from. `newest` is where in `hits` the newest entry that has every word asked
/// for is, if any has them. A profile or habit is it only when nothing else has them. `more` says
/// that something else matched and had no place.
pub struct Candidates {
    pub hits: Vec<MemoryHit>,
    pub newest: Option<usize>,
    pub more: bool,
}

/// How many hits a search returns, and how many of those warnings may take.
#[derive(Clone, Copy)]
struct Places {
    limit: usize,
    warnings: usize,
}

/// How many of `limit` places a word search keeps for warnings: a third, and one of any two. More
/// warnings take only places nothing else needs.
pub fn warning_places(limit: usize) -> usize {
    (limit / 3).max(usize::from(limit > 1))
}

/// What a model reads to pick from. Chosen 28 December 2026 by the agent building #4118: in a
/// made-up year of 20,000 lines, the line that mattered was among the first 500 for 46 of 50
/// English questions and among the first 1,000 for 48, at about 80 KB a search. Sure of it for
/// piles that size.
const CANDIDATES: Places = Places {
    limit: 1000,
    warnings: 100,
};

/// Recall in three parts: entries that have every word, warnings about whoever or whatever the
/// query names, then the closest lines. Warnings keep up to a third of the places.
#[allow(clippy::too_many_arguments)]
fn worded_recall(
    tx: &Tx<'_>,
    query: &str,
    also: &[String],
    message: Option<&str>,
    kinds: &[String],
    places: Places,
    options: &MemorySearchOptions,
    keep: &dyn Fn(&MemoryHit) -> bool,
) -> Result<Candidates> {
    let (now_ms, held) = (options.now_ms, &options.held);
    let limit = places.limit;
    let texts = indexed_texts(tx.conn(), kinds, held)?;
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut text_of: Vec<usize> = Vec::new();
    for (at, text) in texts.iter().enumerate() {
        let title = text.title.as_str();
        if is_file(&text.kind) {
            let mut last_ms = None;
            for (at_ms, line) in dated_lines(&text.id, &text.body, text.at_ms) {
                if line.trim().is_empty() {
                    continue;
                }
                text_of.push(at);
                lines.push(Line {
                    title,
                    text: line,
                    at_ms,
                    follows: last_ms == Some(at_ms),
                });
                last_ms = Some(at_ms);
            }
        } else {
            text_of.push(at);
            lines.push(Line {
                title,
                text: &text.body,
                at_ms: text.at_ms,
                follows: false,
            });
        }
    }
    let mut shown_words = query_words(query);
    for offered in also {
        shown_words.extend(extract_alnum_tokens(&offered.to_lowercase()));
    }
    let message_words = query_words(message.unwrap_or_default());

    let hit_of = |found: &Match, found_as: FoundAs| -> Result<Option<MemoryHit>> {
        let (Some(line), Some(text)) = (
            lines.get(found.line),
            text_of.get(found.line).and_then(|at| texts.get(*at)),
        ) else {
            return Ok(None);
        };
        let mut hit = if is_bundle_kind(&text.kind) {
            bundle_hit(&text.kind, &text.id, &text.title, line.at_ms)
        } else {
            match canonical_body(tx, &text.kind, &text.id)? {
                Some(body) => kept_record_hit(&text.kind, &text.id, body, text.at_ms),
                None => return Ok(None),
            }
        };
        // A heading says what is under it, and nothing by itself.
        let heading = is_file(&text.kind) && line.text.trim_start().starts_with('#');
        if heading || !keep(&hit) {
            return Ok(None);
        }
        hit.score = (found.score * 10_000.0).round() / 10_000.0;
        hit.found_as = Some(found_as);
        hit.source.text = Arc::clone(&text.body);
        // A record's text is long, so its snippet starts near the first word that matched.
        let whole = collapse_ws(line.text);
        let alarm = found.alarm.as_deref();
        hit.snippet = alarm
            .and_then(|alarm| lines::position(&whole, alarm))
            .map(|at| around(&whole, at))
            .or_else(|| around_match(&whole, &shown_words))
            .or_else(|| around_match(&whole, &message_words))
            .unwrap_or_else(|| clean_snippet(&whole, "", &text.title));
        if let Some(above) = found.above.and_then(|at| lines.get(at)) {
            let above = whole_words(above.text, MAX_ABOVE_CHARS);
            hit.snippet = format!("{above} / {}", hit.snippet);
            hit.source.above = above.len();
        }
        Ok(Some(hit))
    };

    let offered: Vec<String> = (also.iter().map(String::as_str))
        .chain(message)
        .map(Into::into)
        .collect();
    let ranked = lines::rank(&lines, query, &offered, now_ms);
    let mut warnings: Vec<(usize, MemoryHit)> = Vec::new();
    for found in &ranked.warnings {
        if warnings.len() >= places.warnings {
            break;
        }
        if let Some(hit) = hit_of(found, FoundAs::Warning)? {
            warnings.push((found.line, hit));
        }
    }
    let room = limit - warnings.len();
    let mut hits = every_word_recall(tx, query, kinds, room, now_ms, keep, held)?;
    // A record is one hit; a file has one for each line worth showing.
    let same = |shown: &MemoryHit, hit: &MemoryHit, line: usize| {
        shown.kind == hit.kind
            && shown.id == hit.id
            && (!is_file(&hit.kind) || shows(&shown.snippet, lines[line].text))
    };
    warnings.retain(|(line, warning)| {
        match hits.iter_mut().find(|hit| same(hit, warning, *line)) {
            Some(hit) => {
                hit.found_as = Some(FoundAs::Warning);
                hit.snippet.clone_from(&warning.snippet);
                hit.source.clone_from(&warning.source);
                false
            }
            None => true,
        }
    });
    let every_word = hits.len();
    let mut seen: HashSet<usize> = warnings.iter().map(|(line, _)| *line).collect();
    hits.extend(warnings.into_iter().map(|(_, warning)| warning));
    let close = ranked.close.iter().map(|found| (found, FoundAs::Close));
    let warnings = ranked
        .warnings
        .iter()
        .map(|found| (found, FoundAs::Warning));
    let mut more = false;
    for (found, found_as) in close.chain(warnings) {
        if !seen.insert(found.line) {
            continue;
        }
        let Some(hit) = hit_of(found, found_as)? else {
            continue;
        };
        if hits[..every_word]
            .iter()
            .any(|shown| same(shown, &hit, found.line))
        {
            continue;
        }
        if hits.len() >= limit {
            more = true;
            break;
        }
        hits.push(hit);
    }
    // The index also matches the start of a word, which the ranker may not.
    if !more && every_word >= room {
        let wider = every_word_recall(tx, query, kinds, limit + 1, now_ms, keep, held)?;
        let shown = |hit: &MemoryHit| hits.iter().any(|h| h.kind == hit.kind && h.id == hit.id);
        more = !wider.iter().all(shown);
    }
    let newest = hits[..every_word]
        .iter()
        .position(|hit| is_news(&hit.kind))
        .or((every_word > 0).then_some(0));
    Ok(Candidates { hits, newest, more })
}

/// A profile's or habit's time is its last touch, not news on the subject.
fn is_news(kind: &str) -> bool {
    !matches!(kind, KIND_FRIENDS | KIND_HABITS)
}

/// Entries that have every word of the query, newest first.
fn every_word_recall(
    tx: &Tx<'_>,
    query: &str,
    kinds: &[String],
    limit: usize,
    now_ms: u64,
    keep: &dyn Fn(&MemoryHit) -> bool,
    held: &HashSet<String>,
) -> Result<Vec<MemoryHit>> {
    let conn = tx.conn();
    let words = query_words(query);
    let all_words = build_fts_query_candidates(query);
    for fts_query in all_words.iter().filter(|q| !q.contains("* OR \"")) {
        let Some(rows) = ranked_rows(conn, fts_query, kinds, now_ms) else {
            continue;
        };
        let mut hits: Vec<MemoryHit> = Vec::new();
        let mut newest_ms = 0;
        for row in rows {
            // Past the limit, only a newer entry on the subject still earns a place.
            let full = hits.len() >= limit;
            if full && !(is_news(&row.kind) && row.indexed_ms > newest_ms) {
                continue;
            }
            let mut hit = if is_bundle_kind(&row.kind) {
                bundle_hit(&row.kind, &row.id, &row.title, row.indexed_ms)
            } else {
                match canonical_body(tx, &row.kind, &row.id)? {
                    Some(body) => kept_record_hit(&row.kind, &row.id, body, row.indexed_ms),
                    // The index is ahead of a deletion; never cite a record that is gone.
                    None => continue,
                }
            };
            hit.score = row.score;
            // A note's matching line may be older than its file, so a note is judged once dated.
            if hit.kind != KIND_NOTES && !keep(&hit) {
                continue;
            }
            // A day that has the words in different lines isn't about them together.
            if !fill_ranked_snippet(conn, fts_query, &words, row.rowid, &mut hit, held) {
                continue;
            }
            if !keep(&hit) || (full && hit.updated_at_ms <= newest_ms) {
                continue;
            }
            if full {
                hits.pop();
            }
            if is_news(&hit.kind) {
                newest_ms = newest_ms.max(hit.updated_at_ms);
            }
            hits.push(hit);
        }
        hits.sort_by_key(|hit| std::cmp::Reverse(hit.updated_at_ms));
        let newest = day_from_ms(newest_ms);
        for hit in &mut hits {
            hit.newer_entry = (day_from_ms(hit.updated_at_ms) < newest).then(|| newest.clone());
        }
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    Ok(Vec::new())
}

enum ListedSource {
    Indexed(i64),
    Record,
}

fn listed_recall(
    tx: &Tx<'_>,
    kinds: &[String],
    limit: usize,
    keep: &dyn Fn(&MemoryHit) -> bool,
    held: &HashSet<String>,
) -> Result<Vec<MemoryHit>> {
    let conn = tx.conn();
    let wanted: Vec<&str> = if kinds.is_empty() {
        MEMORY_KINDS.to_vec()
    } else {
        kinds.iter().map(String::as_str).collect()
    };

    // When the index first saw each document: the time of a record that carries none.
    let mut first_seen: HashMap<String, u64> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT doc_id, updated_at_ms FROM memory_fts_meta")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (doc_id, ts) in rows {
            first_seen.insert(doc_id, u64::try_from(ts).unwrap_or(0));
        }
    }

    let mut listed: Vec<(MemoryHit, ListedSource)> = Vec::new();
    for kind in wanted {
        if is_bundle_kind(kind) {
            let mut stmt = conn.prepare(
                "SELECT m.doc_id, f.title, m.updated_at_ms, f.rowid \
                 FROM memory_fts_meta m JOIN memory_fts f ON f.rowid = m.fts_rowid \
                 WHERE m.kind = ?1",
            )?;
            let rows = stmt
                .query_map(params![kind], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (doc_id, title, ts, rowid) in rows {
                let id = doc_local_id(&doc_id, kind);
                let hit = bundle_hit(kind, id, &title, u64::try_from(ts).unwrap_or(0));
                if keep(&hit) {
                    listed.push((hit, ListedSource::Indexed(rowid)));
                }
            }
        } else {
            for rec in tx.list_records(kind)? {
                let seen = first_seen
                    .get(&format!("{kind}:{}", rec.id))
                    .copied()
                    .unwrap_or(0);
                let hit = kept_record_hit(kind, &rec.id, rec.body, seen);
                if keep(&hit) {
                    listed.push((hit, ListedSource::Record));
                }
            }
        }
    }

    listed.sort_by(|(a, _), (b, _)| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut hits = Vec::with_capacity(limit.min(listed.len()));
    for (mut hit, source) in listed {
        if hits.len() == limit {
            break;
        }
        let mut body = match source {
            ListedSource::Indexed(rowid) => conn
                .query_row(
                    "SELECT body FROM memory_fts WHERE rowid = ?1",
                    params![rowid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_default(),
            ListedSource::Record => hit
                .source
                .record
                .as_deref()
                .map(flatten_json_text)
                .unwrap_or_default(),
        };
        if let Some(left) = without_held(&hit.kind, &body, held) {
            if left.trim().is_empty() {
                continue;
            }
            hit.title = title_left(&hit.kind, &hit.id, &hit.title, &left);
            body = left;
        }
        hit.source.text = body.as_str().into();
        hit.snippet = clean_snippet("", &body, &hit.title);
        hits.push(hit);
    }
    Ok(hits)
}

impl ArcStore {
    /// Returns `true` when bundled SQLite has FTS5 enabled and `memory_fts` is present.
    pub fn fts5_available(&self) -> Result<bool> {
        let conn = self.lock_conn();
        let compiled: i64 =
            conn.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| {
                r.get(0)
            })?;
        let table_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'memory_fts'",
            [],
            |r| r.get(0),
        )?;
        Ok(compiled == 1 && table_exists == 1)
    }

    /// Incrementally synchronizes `memory_fts` across SQLite continuity tables and (when
    /// `bundle_root` is provided) `desk/_record/diary/*.md`, `desk/_record/notes/*.md`, and
    /// `friends/*.json`. Unchanged documents incur zero FTS writes.
    pub fn sync_memory_index(
        &self,
        bundle_root: Option<&Path>,
        now_ms: u64,
    ) -> Result<MemorySyncReceipt> {
        // Perform filesystem reads before acquiring the SQLite write lock.
        let bundle_docs = bundle_root.map(collect_bundle_docs).unwrap_or_default();
        let sync_bundle = bundle_root.is_some();

        self.transaction(|tx| {
            let conn = tx.conn();

            // Collect current SQLite continuity documents inside the transaction snapshot.
            let mut docs: Vec<PendingDoc> = Vec::new();
            for &kind in MEMORY_INDEXED_SQLITE_KINDS {
                for rec in tx.list_records(kind)? {
                    let title = extract_json_title(&rec.body, &rec.id);
                    let body = flatten_json_text(&rec.body);
                    let explicit_ts = extract_timestamp_ms(&rec.body);
                    docs.push(PendingDoc::new(kind, &rec.id, title, body, explicit_ts));
                }
            }
            docs.extend(bundle_docs);

            // Load existing index metadata: doc_id -> (fts_rowid, kind, sha, updated_at_ms).
            let mut existing: HashMap<String, (i64, String, String, u64)> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT doc_id, fts_rowid, kind, content_sha256, updated_at_ms \
                     FROM memory_fts_meta",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                for (doc_id, rowid, kind, sha, ts) in rows {
                    existing.insert(doc_id, (rowid, kind, sha, u64::try_from(ts).unwrap_or(0)));
                }
            }

            let mut receipt = MemorySyncReceipt::default();
            let mut seen: HashSet<String> = HashSet::with_capacity(docs.len());

            for mut doc in docs {
                doc.doc_id = self.hide_chat_text(&doc.doc_id)?;
                doc.title = self.hide_chat_text(&doc.title)?;
                doc.body = self.hide_chat_text(&doc.body)?;
                doc.content_sha256 =
                    sha256_hex(format!("{}\0{}\0{}", doc.kind, doc.title, doc.body).as_bytes());
                if !seen.insert(doc.doc_id.clone()) {
                    continue;
                }
                if let Some((old_rowid, old_kind, old_sha, old_ts)) = existing.get(&doc.doc_id) {
                    let ts_unchanged = match doc.explicit_ts_ms {
                        Some(explicit) => explicit == *old_ts,
                        None => true,
                    };
                    if *old_kind == doc.kind && *old_sha == doc.content_sha256 && ts_unchanged {
                        receipt.unchanged += 1;
                        continue;
                    }
                    let new_ts = doc.explicit_ts_ms.unwrap_or(now_ms);
                    let ts_i64 = to_i64(new_ts, "updated_at_ms")?;
                    conn.execute(
                        "DELETE FROM memory_fts WHERE rowid = ?1",
                        params![old_rowid],
                    )?;
                    conn.execute(
                        "INSERT INTO memory_fts (doc_id, kind, title, body, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![doc.doc_id, doc.kind, doc.title, doc.body, ts_i64],
                    )?;
                    let new_rowid = conn.last_insert_rowid();
                    conn.execute(
                        "UPDATE memory_fts_meta \
                         SET fts_rowid = ?1, kind = ?2, content_sha256 = ?3, updated_at_ms = ?4 \
                         WHERE doc_id = ?5",
                        params![new_rowid, doc.kind, doc.content_sha256, ts_i64, doc.doc_id],
                    )?;
                    receipt.updated += 1;
                } else {
                    let new_ts = doc.explicit_ts_ms.unwrap_or(now_ms);
                    let ts_i64 = to_i64(new_ts, "updated_at_ms")?;
                    conn.execute(
                        "INSERT INTO memory_fts (doc_id, kind, title, body, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![doc.doc_id, doc.kind, doc.title, doc.body, ts_i64],
                    )?;
                    let new_rowid = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO memory_fts_meta \
                         (doc_id, fts_rowid, kind, content_sha256, updated_at_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![doc.doc_id, new_rowid, doc.kind, doc.content_sha256, ts_i64],
                    )?;
                    receipt.inserted += 1;
                }
            }

            // Prune stale documents removed from SQLite (and bundle files if bundle_root was given).
            for (doc_id, (old_rowid, old_kind, _, _)) in existing {
                if seen.contains(&doc_id) {
                    continue;
                }
                if is_bundle_kind(&old_kind) && !sync_bundle {
                    continue;
                }
                conn.execute(
                    "DELETE FROM memory_fts WHERE rowid = ?1",
                    params![old_rowid],
                )?;
                conn.execute(
                    "DELETE FROM memory_fts_meta WHERE doc_id = ?1",
                    params![doc_id],
                )?;
                receipt.removed += 1;
            }

            Ok(receipt)
        })
    }

    /// Searches `memory_fts` using safe sanitized FTS5 queries with BM25 relevance + recency boost.
    /// A query with no searchable words finds nothing.
    pub fn search_memory(
        &self,
        query: &str,
        options: &MemorySearchOptions,
    ) -> Result<Vec<MemoryHit>> {
        normalize_kinds(&options.kinds)?;
        if build_fts_query_candidates(query).is_empty() {
            return Ok(Vec::new());
        }
        self.look_up(Some(query), options, &|_| true)
    }

    /// Recalls memories with provenance, keeping only hits `keep` accepts.
    ///
    /// With a query, entries with every word come first, by exact words and then by word starts:
    /// they are one subject, so its newest entry always gets a place, they come newest first, and
    /// older days carry `newer_entry`. Then come lines that warn about whoever or whatever the query
    /// names, and then the lines closest to it; both say so in `found_as`.
    /// Without a query (`None` or blank), lists records newest first:
    /// continuity records straight from their tables, diary, notes and friend profiles from the
    /// index. `keep` sees each hit's provenance before truncation to `options.limit`, and a hit
    /// whose canonical record is gone or unreadable is dropped. Call
    /// [`ArcStore::sync_memory_index`] first when ranked recall should see the latest writes.
    pub fn look_up(
        &self,
        query: Option<&str>,
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Vec<MemoryHit>> {
        self.look_up_worded(query, &[], options, keep)
    }

    /// [`ArcStore::look_up`], where `also` is other words the memory may have been written in.
    /// They find warnings and close lines, and never count as words of the query itself.
    pub fn look_up_worded(
        &self,
        query: Option<&str>,
        also: &[String],
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Vec<MemoryHit>> {
        if let Some(query) = query.map(str::trim).filter(|q| !q.is_empty()) {
            let found = self.recall_closest(query, also, options, keep)?;
            return Ok(found.hits);
        }
        let kinds = normalize_kinds(&options.kinds)?;
        let limit = effective_limit(options.limit);
        self.read_transaction(|tx| listed_recall(tx, &kinds, limit, keep, &options.held))
    }

    /// [`ArcStore::look_up_worded`] for a query, saying whether `options.limit` left any
    /// match out.
    pub fn recall_closest(
        &self,
        query: &str,
        also: &[String],
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Candidates> {
        let kinds = normalize_kinds(&options.kinds)?;
        let limit = effective_limit(options.limit);
        let warnings = warning_places(limit);
        let places = Places { limit, warnings };
        self.read_transaction(|tx| {
            worded_recall(tx, query, also, None, &kinds, places, options, keep)
        })
    }

    /// The hits [`ArcStore::look_up_worded`] would choose from, in its order: far more than
    /// anybody should be shown, for a model to read and pick from. `options.limit` is ignored.
    /// The words of `message`, which the search is made to answer, find lines as `also` does.
    pub fn recall_candidates(
        &self,
        query: &str,
        also: &[String],
        message: Option<&str>,
        options: &MemorySearchOptions,
        keep: &dyn Fn(&MemoryHit) -> bool,
    ) -> Result<Candidates> {
        let kinds = normalize_kinds(&options.kinds)?;
        self.read_transaction(|tx| {
            worded_recall(
                tx,
                query,
                also,
                message,
                &kinds,
                CANDIDATES,
                options,
                keep,
            )
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_sanitizer_handles_punctuation_quotes_and_operators() {
        let q1 = build_fts_query_candidates("What's Ari's coffee-order? (urgent!)");
        assert!(!q1.is_empty());
        assert_eq!(q1[0], r#""What" "Ari" "coffee" "order" "urgent""#);
        assert!(q1.last().unwrap().contains(" OR "));

        let q2 = build_fts_query_candidates(r#"NOT OR AND "unclosed quote: foo/bar-baz"#);
        assert!(!q2.is_empty());
        assert!(q2[0].contains(r#""NOT""#));
        assert!(q2[0].contains(r#""baz""#));

        let q3 = build_fts_query_candidates(r#""no emojis" ari"#);
        assert_eq!(q3[0], r#""no emojis" "ari""#);

        assert!(build_fts_query_candidates("??? --- !!!").is_empty());
        assert!(build_fts_query_candidates("   ").is_empty());
    }

    #[test]
    fn a_long_snippet_is_never_cut_inside_a_token() {
        let token = "k".repeat(40);
        let spaced = format!("{} {token}", "word ".repeat(60));
        let part = "n".repeat(140);
        let packed = format!(r#"{{"a":"{part}","b":"{part}","key":"{token}"}}"#);
        for text in [spaced, packed] {
            let shown = clean_snippet(&text, "", "");
            assert!(shown.len() > 200 && !shown.contains("kk"), "{shown}");
        }
        let unspaced = clean_snippet(&format!("2026 {}", "\u{6f22}".repeat(400)), "", "");
        assert_eq!(unspaced.chars().count(), MAX_SNIPPET_CHARS);

        // A link too long to show neither empties a snippet nor hides the file's other lines.
        let link = format!("- https://example.com/{} is the kiln", "a".repeat(400));
        let shown = clean_snippet(&link, "", "");
        assert_eq!(shown, "- [...] is the kiln");
        assert!(shows(&shown, &link));
        assert!(!shows(&shown, "- The kiln broke today"));
        let late = format!("{} kiln {}", "word ".repeat(50), "a".repeat(400));
        let shown = around_match(&late, &["kiln".into()]).unwrap();
        assert!(
            shown.starts_with("...") && shown.ends_with("kiln [...]"),
            "{shown}"
        );
        assert!(shows(&shown, &late));
    }

    #[test]
    fn a_long_record_is_shown_around_the_word_in_any_form() {
        let text = format!("{}the battery died at the lake", "located here ".repeat(40));
        let at = said_at(&text, &["batteries".into()]).unwrap();
        assert!(around(&text, at).contains("battery died"));
        assert_eq!(said_at(&text, &["cat".into()]), None);
    }

    #[test]
    fn shortened_record_metadata_never_holds_part_of_a_private_links_key() {
        let text = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
        for max in 4..text.len() {
            let shown = ouro_core::redact::hide_link_keys(&truncate_chars(text, max));
            assert!(!shown.contains("/s/q"), "{max}: {shown}");
        }
    }

    #[test]
    fn iso_timestamp_parser_handles_dates_utc_and_offsets() {
        let day = parse_iso_timestamp_ms("2026-01-01").unwrap();
        assert_eq!(day, 1_767_225_600_000);
        let full = parse_iso_timestamp_ms("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(full, 1_767_225_600_000);
        let with_offset = parse_iso_timestamp_ms("2026-01-01T01:00:00+01:00").unwrap();
        assert_eq!(with_offset, 1_767_225_600_000);
        assert!(parse_iso_timestamp_ms("not-a-date").is_none());
    }

    #[test]
    fn bm25_recency_boost_prefers_newer_equal_matches_without_overpowering_relevance() {
        let now = 1_796_860_800_000u64; // 2026-12-10
        let recent = now - 86_400_000; // 1 day ago
        let old = now - 90 * 86_400_000; // 90 days ago

        // Identical BM25 -> newer strictly wins.
        let s_recent = score_bm25_with_recency(-2.5, recent, now);
        let s_old = score_bm25_with_recency(-2.5, old, now);
        assert!(s_recent > s_old, "{s_recent} vs {s_old}");

        // Much stronger BM25 on older doc still beats weak recent doc.
        let s_strong_old = score_bm25_with_recency(-8.0, old, now);
        let s_weak_recent = score_bm25_with_recency(-0.5, recent, now);
        assert!(
            s_strong_old > s_weak_recent,
            "{s_strong_old} vs {s_weak_recent}"
        );
    }

    use serde_json::json;

    const NOW: u64 = 1_796_860_800_000; // 2026-12-10T00:00:00Z

    fn temp_store() -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        (dir, store)
    }

    fn options(kinds: &[&str], limit: usize) -> MemorySearchOptions {
        MemorySearchOptions {
            kinds: kinds.iter().map(|k| (*k).to_string()).collect(),
            limit,
            now_ms: NOW,
            ..MemorySearchOptions::default()
        }
    }

    #[test]
    fn lifecycle_reads_closed_statuses_closure_times_and_flags() {
        let open = |kind: &str, body: Value| lifecycle_open(kind, &body);
        assert_eq!(
            open(KIND_OBLIGATIONS, json!({"status": "pending"})),
            Some(true)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS, json!({"status": "investigating"})),
            Some(true)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS, json!({"status": "fulfilled"})),
            Some(false)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS, json!({"status": "Let go"})),
            Some(false)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS_INNER, json!({"status": "returned"})),
            Some(false)
        );
        assert_eq!(
            open(
                KIND_OBLIGATIONS,
                json!({"status": "pending", "fulfilledAt": "2026-12-01T00:00:00Z"})
            ),
            Some(false),
            "a closure time closes the record whatever its status says"
        );
        assert_eq!(
            open(KIND_OBLIGATIONS_INNER, json!({"done": true})),
            Some(false)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS_INNER, json!({"open": false})),
            Some(false)
        );
        assert_eq!(open(KIND_CARES, json!({"status": "watching"})), Some(true));
        assert_eq!(open(KIND_CARES, json!({"status": "dormant"})), Some(false));
        assert_eq!(
            open(KIND_OBLIGATIONS_INNER, json!({"status": "dismissed"})),
            Some(false)
        );
        assert_eq!(
            open(KIND_OBLIGATIONS_INNER, json!({"status": "lapsed"})),
            Some(true),
            "a lapse says nothing about how it ended"
        );
        assert_eq!(
            open(KIND_CARES, json!({"summary": "no status"})),
            Some(true)
        );
        assert_eq!(open(KIND_CARES, json!({"resolvedAt": ""})), Some(true));
        assert_eq!(open(KIND_EPISODES, json!({"status": "pending"})), None);
        assert_eq!(open(KIND_HABITS, json!({"status": "active"})), None);
    }

    #[test]
    fn provenance_extracts_due_times_and_explicit_links() {
        let (due, due_ms) = extract_due(&json!({"dueAt": "2026-12-12", "nextCheckAt": "x"}));
        assert_eq!(due.as_deref(), Some("2026-12-12"));
        assert_eq!(due_ms, Some(1_797_033_600_000));
        let (due, due_ms) = extract_due(&json!({"nudgeAfter": 1_797_033_600_000u64}));
        assert_eq!(due.as_deref(), Some("2026-12-12T00:00:00Z"));
        assert_eq!(due_ms, Some(1_797_033_600_000));
        let (due, due_ms) = extract_due(&json!({"due": "next week"}));
        assert_eq!(due.as_deref(), Some("next week"));
        assert_eq!(due_ms, None);

        let (friend_ids, people) = extract_links(&json!({
            "friendId": "friend-jordan",
            "relatedFriendIds": ["friend-sam", "friend-jordan"],
            "origin": {"friendId": "friend-lee", "channel": "imessage", "key": "chat"},
            "owedTo": {"friendId": "friend-kim"},
            "meaning": {"waitingOn": {"kind": "friend", "target": "friend-max"}},
            "person": "Jordan Rivera",
            "relatedEntities": ["Sam", "  Sam  "],
            "participants": [{"name": "Lee Park", "id": "friend-lee"}],
            "status": "pending"
        }));
        assert_eq!(
            friend_ids,
            vec![
                "friend-jordan",
                "friend-sam",
                "friend-lee",
                "friend-kim",
                "friend-max"
            ]
        );
        assert_eq!(
            people,
            vec!["Jordan Rivera", "friend-lee", "Lee Park", "Sam"]
        );
        assert_eq!(note_person("friend-jordan.md").as_deref(), Some("jordan"));
        assert_eq!(
            note_person("people/friend-sam-lee.md").as_deref(),
            Some("sam-lee")
        );
        assert_eq!(note_person("rust.md"), None);
    }

    #[test]
    fn filtered_recall_keeps_matches_that_rank_below_the_limit() {
        let (_dir, store) = temp_store();
        for i in 0..30 {
            store
                .put_record(
                    KIND_OBLIGATIONS,
                    &format!("bob-{i:02}"),
                    &json!({
                        "content": format!("Bring coffee coffee coffee beans to Bob, round {i}"),
                        "origin": {"friendId": "friend-bob"},
                        "status": "pending"
                    }),
                )
                .unwrap();
        }
        store
            .put_record(
                KIND_OBLIGATIONS,
                "jordan-1",
                &json!({
                    "content": "Send Jordan the coffee shop list",
                    "origin": {"friendId": "friend-jordan"},
                    "status": "pending",
                    "dueAt": "2026-12-12"
                }),
            )
            .unwrap();
        store.sync_memory_index(None, NOW).unwrap();

        let for_jordan = |h: &MemoryHit| h.friend_ids.iter().any(|f| f == "friend-jordan");
        let hits = store
            .look_up(Some("coffee"), &options(&[], 5), &for_jordan)
            .unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        let hit = &hits[0];
        assert_eq!(
            (hit.kind.as_str(), hit.id.as_str()),
            (KIND_OBLIGATIONS, "jordan-1")
        );
        assert_eq!(hit.title, "Send Jordan the coffee shop list");
        assert_eq!(hit.status.as_deref(), Some("pending"));
        assert_eq!(hit.open, Some(true));
        assert_eq!(hit.due.as_deref(), Some("2026-12-12"));
        assert!(hit.score > 0.0);
        assert!(hit.snippet.contains("coffee"), "{hit:?}");

        // Status comes from the canonical record at query time, not from the index.
        let current = store
            .get_record(KIND_OBLIGATIONS, "jordan-1")
            .unwrap()
            .unwrap();
        let mut body = current.body.clone();
        body["status"] = json!("fulfilled");
        store
            .cas_update(KIND_OBLIGATIONS, "jordan-1", current.generation, &body)
            .unwrap();
        let open_for_jordan = |h: &MemoryHit| for_jordan(h) && h.open == Some(true);
        assert!(
            store
                .look_up(Some("coffee"), &options(&[], 5), &open_for_jordan)
                .unwrap()
                .is_empty()
        );
        let closed = store
            .look_up(Some("coffee"), &options(&[], 5), &for_jordan)
            .unwrap();
        assert_eq!(closed[0].status.as_deref(), Some("fulfilled"));
        assert_eq!(closed[0].open, Some(false));
    }

    #[test]
    fn recall_never_cites_a_deleted_record() {
        let (_dir, store) = temp_store();
        store
            .put_record(
                KIND_EPISODES,
                "ep-gone",
                &json!({"summary": "Kayak trip planning"}),
            )
            .unwrap();
        store.sync_memory_index(None, NOW).unwrap();
        assert_eq!(
            store
                .search_memory("kayak", &options(&[], 5))
                .unwrap()
                .len(),
            1
        );
        store.delete_record(KIND_EPISODES, "ep-gone", 1).unwrap();
        assert!(
            store
                .search_memory("kayak", &options(&[], 5))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_message_is_found_by_every_word_where_one_starts() {
        let found = |text: &str, query: &str| message_excerpt(text, query);
        assert_eq!(
            found("Feed the HENS\nand then go", "hen go").as_deref(),
            Some("Feed the HENS and then go")
        );
        assert_eq!(found("Feed them, then go", "hen"), None);
        assert_eq!(found("Feed the hens", "hens kayak"), None);
        assert_eq!(found("Feed the hens", "?!"), None);
        assert_eq!(found("ΟΣ", "ΟΣ").as_deref(), Some("ΟΣ"));
        assert_eq!(found("İstanbul", "İstanbul").as_deref(), Some("İstanbul"));
        // Scripts that join words together match anywhere in them.
        assert_eq!(
            found("记得关鸡舍的门", "鸡舍").as_deref(),
            Some("记得关鸡舍的门")
        );
        let text = format!("早安 {}鸡舍的门要关好", "浇花".repeat(400));
        let excerpt = found(&text, "鸡舍").unwrap();
        assert!(excerpt.starts_with("...浇花") && excerpt.ends_with("鸡舍的门要关好"));
        // A letter that grows when lowercased doesn't move the excerpt off the match.
        let text = format!("{}the hens are out", "İ ".repeat(900));
        assert!(found(&text, "hens").unwrap().ends_with("the hens are out"));
    }

    #[test]
    fn listing_without_a_query_goes_newest_first_with_snippets() {
        let (_dir, store) = temp_store();
        for (id, ts, summary) in [
            ("ep-old", "2026-11-01T10:00:00Z", "Old walk"),
            ("ep-new", "2026-12-09T10:00:00Z", "New walk"),
            ("ep-mid", "2026-12-01T10:00:00Z", "Mid walk"),
        ] {
            store
                .put_record(
                    KIND_EPISODES,
                    id,
                    &json!({"timestamp": ts, "summary": summary, "whyItMattered": "fresh air"}),
                )
                .unwrap();
        }
        let hits = store
            .look_up(None, &options(&[KIND_EPISODES], 2), &|_| true)
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["ep-new", "ep-mid"]);
        assert_eq!(
            hits[0].updated_at_ms,
            parse_iso_timestamp_ms("2026-12-09T10:00:00Z").unwrap()
        );
        assert_eq!(hits[0].score, 0.0);
        assert_eq!(hits[0].open, None);
        assert!(hits[0].snippet.contains("fresh air"), "{:?}", hits[0]);

        // Blank queries list; punctuation-only searches find nothing; unknown kinds fail.
        assert_eq!(
            store
                .look_up(Some("   "), &options(&[KIND_EPISODES], 5), &|_| true)
                .unwrap()
                .len(),
            3
        );
        assert!(
            store
                .search_memory("???", &options(&[KIND_EPISODES], 5))
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .look_up(None, &options(&["gossip"], 5), &|_| true)
                .is_err()
        );
    }
}
