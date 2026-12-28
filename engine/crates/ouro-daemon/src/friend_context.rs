//! Who the person in this conversation is to me, and what is open between us.
//!
//! Appended inside `PromptInput.volatile_context` (the uncached trailing `SystemBlock::plain`)
//! whenever an inbound turn carries `friend_id`, so Breakpoint 1 prompt caching stays intact.
//! It is one line naming them (relationship and trust from their friend record) and the cares
//! linked to them, soonest due first. Promises are on the now board. Notes and
//! episodes are not injected: recall_memory reads them when I want them.
//!
//! Identity is exact. The person is the friend whose `friends/*.json` `id` equals the turn's
//! `friend_id`, else the one friend whose `externalIds` match a `transport:sender_id` handle.
//! A record belongs to them only through an explicit link (`friendId`, `origin.friendId`,
//! `relatedFriendIds`, or a person field such as `person` or `relatedEntities`) whose value
//! names them and no other friend. A first name two friends share links to neither of them, and
//! a transport display name never links anything. Every item carries a provenance tag such as
//! `[care:<id> status=active]`, and a closed record never appears as open.

use ouro_arc::{
    ArcStore, KIND_CARES, KIND_DIARY, KIND_EPISODES, KIND_FRIENDS, KIND_HABITS, KIND_NOTES,
    KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS, MAX_MEMORY_LIMIT, MemoryHit,
    MemorySearchOptions, day_from_ms,
};
use ouro_sense_host::friends::ExternalId;
use serde_json::Value;
use std::path::Path;

/// Default upper bound (in Unicode scalar values) on auto-surfaced per-friend context.
pub const MAX_FRIEND_CONTEXT_CHARS: usize = 2_000;

const MAX_HEADER_CHARS: usize = 200;
const MAX_ITEM_CHARS: usize = 200;
const MAX_OPEN_ITEMS: usize = 8;
/// Titles shrink to fit a tight budget, but never below this.
const MIN_TITLE_CHARS: usize = 16;
/// Friends listed in an error that asks the agent to pick one.
const MAX_LISTED_FRIENDS: usize = 12;

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn profile_text(profile: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| profile.get(*key))
        .find_map(|v| v.as_str().map(collapse_ws).filter(|s| !s.is_empty()))
}

/// The short label a kind is cited by: `obligation`, `care`, `episode`, ...
pub(crate) fn kind_label(kind: &str) -> &str {
    match kind {
        KIND_OBLIGATIONS => "obligation",
        KIND_OBLIGATIONS_INNER => "inner-obligation",
        KIND_CARES => "care",
        KIND_PACKETS => "packet",
        KIND_EPISODES => "episode",
        KIND_HABITS => "habit",
        KIND_DIARY => "diary",
        KIND_NOTES => "note",
        KIND_FRIENDS => "friend",
        other => other,
    }
}

/// The kind a citation label names; memory kind names are accepted as themselves.
pub(crate) fn kind_from_label(label: &str) -> Option<&'static str> {
    ouro_arc::MEMORY_KINDS
        .iter()
        .copied()
        .find(|kind| *kind == label || kind_label(kind) == label)
}

/// The provenance tag for a hit: `[obligation:<id> status=pending]` for lifecycle records,
/// `[episode:<id> 2026-12-01]` for everything dated, `[note:<id>]` otherwise.
pub(crate) fn cite(hit: &MemoryHit) -> String {
    cite_tag(
        &hit.kind,
        &hit.id,
        hit.status.as_deref(),
        hit.open,
        hit.updated_at_ms,
    )
}

/// [`cite`] for a record known by its parts, such as one just written.
pub(crate) fn cite_tag(
    kind: &str,
    id: &str,
    status: Option<&str>,
    open: Option<bool>,
    updated_at_ms: u64,
) -> String {
    let label = kind_label(kind);
    match open {
        Some(open) => {
            let status = status
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join("_"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| if open { "open" } else { "closed" }.to_string());
            format!("[{label}:{id} status={status}]")
        }
        None if updated_at_ms > 0 => format!("[{label}:{id} {}]", day_from_ms(updated_at_ms)),
        None => format!("[{label}:{id}]"),
    }
}

fn norm_key(raw: &str) -> String {
    collapse_ws(raw).to_lowercase()
}

fn push_key(keys: &mut Vec<String>, raw: &str) {
    let key = norm_key(raw);
    if !key.is_empty() && !keys.contains(&key) {
        keys.push(key);
    }
}

/// Every value a friend answers to: id (with and without a `friend-` prefix), handles
/// (`externalId` and `provider:externalId`), full name and its slug, and the first name and its
/// slug when the name has more than one word. Keys are compared case-insensitively.
fn claim_keys(id: &str, name: Option<&str>, external_ids: &[ExternalId]) -> Vec<String> {
    let mut keys = Vec::new();
    push_key(&mut keys, id);
    if let Some(stripped) = id.strip_prefix("friend-") {
        push_key(&mut keys, stripped);
    }
    for ext in external_ids {
        push_key(&mut keys, &ext.external_id);
        push_key(&mut keys, &format!("{}:{}", ext.provider, ext.external_id));
    }
    if let Some(name) = name {
        push_key(&mut keys, name);
        push_key(&mut keys, &slugify(name));
        let mut words = name.split_whitespace();
        if let (Some(first), Some(_)) = (words.next(), words.next())
            && first.chars().count() >= 2
        {
            push_key(&mut keys, first);
            push_key(&mut keys, &slugify(first));
        }
    }
    keys
}

struct RosterEntry {
    id: String,
    name: Option<String>,
    profile: Value,
    external_ids: Vec<ExternalId>,
    keys: Vec<String>,
}

/// The person a turn, a record or a tool argument resolves to.
pub(crate) struct FriendIdentity {
    pub id: String,
    pub name: Option<String>,
    profile: Option<Value>,
    keys: Vec<String>,
    roster_index: Option<usize>,
}

impl FriendIdentity {
    pub(crate) fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// Check the profile's own words, including notes stored as lists, without
    /// mistaking an escaped quote in JSON for a change to what it says.
    pub(crate) fn profile_contains(&self, text: &str) -> Option<bool> {
        fn contains(value: &Value, text: &str) -> bool {
            match value {
                Value::String(s) => s.contains(text),
                Value::Array(items) => items.iter().any(|v| contains(v, text)),
                Value::Object(fields) => fields.values().any(|v| contains(v, text)),
                _ => false,
            }
        }
        Some(contains(self.profile.as_ref()?, text))
    }
}

/// Every friend in `<bundle>/friends/*.json`, read once per use.
pub(crate) struct FriendRoster {
    entries: Vec<RosterEntry>,
}

impl FriendRoster {
    /// Reads `<bundle>/friends/*.json` in file-name order; unreadable or non-object files are
    /// skipped, and a record without an `id` takes its file stem.
    pub(crate) fn load(bundle_root: &Path) -> Self {
        let mut entries = Vec::new();
        let Ok(rd) = std::fs::read_dir(bundle_root.join("friends")) else {
            return Self { entries };
        };
        let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for path in files {
            if !path.is_file()
                || path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            let Some(profile) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(Value::is_object)
            else {
                continue;
            };
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let id = profile
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(stem)
                .to_string();
            if id.is_empty() {
                continue;
            }
            let name = profile_text(&profile, &["name"]);
            let external_ids: Vec<ExternalId> = profile
                .get("externalIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| serde_json::from_value(item.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            let keys = claim_keys(&id, name.as_deref(), &external_ids);
            entries.push(RosterEntry {
                id,
                name,
                profile,
                external_ids,
                keys,
            });
        }
        Self { entries }
    }

    fn resolved(&self, index: usize, extra_key: Option<&str>) -> Option<FriendIdentity> {
        let entry = self.entries.get(index)?;
        let mut keys = entry.keys.clone();
        if let Some(key) = extra_key {
            push_key(&mut keys, key);
        }
        Some(FriendIdentity {
            id: entry.id.clone(),
            name: entry.name.clone(),
            profile: Some(entry.profile.clone()),
            keys,
            roster_index: Some(index),
        })
    }

    fn unresolved(friend_id: &str) -> FriendIdentity {
        FriendIdentity {
            id: friend_id.to_string(),
            name: None,
            profile: None,
            keys: claim_keys(friend_id, None, &[]),
            roster_index: None,
        }
    }

    fn by_id(&self, id: &str) -> Vec<usize> {
        (0..self.entries.len())
            .filter(|&i| self.entries[i].id == id)
            .collect()
    }

    /// Friends whose `externalIds` match a `transport:sender_id` handle.
    fn by_handle(&self, handle: &str) -> Vec<usize> {
        let Some((transport, sender)) = handle.split_once(':') else {
            return Vec::new();
        };
        if transport.trim().is_empty() || sender.trim().is_empty() {
            return Vec::new();
        }
        (0..self.entries.len())
            .filter(|&i| {
                self.entries[i]
                    .external_ids
                    .iter()
                    .any(|ext| ext.matches(transport, sender, None))
            })
            .collect()
    }

    /// The person behind a turn's `friend_id`: the friend with exactly that `id`, else the one
    /// friend a `transport:sender_id` handle matches. Anything else (no match, or two friends
    /// claiming the same id or handle) is an unresolved identity that only exact links reach.
    pub(crate) fn identity_for_turn(&self, friend_id: &str) -> FriendIdentity {
        let exact = self.by_id(friend_id);
        if let [only] = exact.as_slice() {
            return self
                .resolved(*only, None)
                .unwrap_or_else(|| Self::unresolved(friend_id));
        }
        if exact.is_empty()
            && let [only] = self.by_handle(friend_id).as_slice()
        {
            return self
                .resolved(*only, Some(friend_id))
                .unwrap_or_else(|| Self::unresolved(friend_id));
        }
        Self::unresolved(friend_id)
    }

    /// The friend a tool argument names: an exact id, an exact `transport:sender_id` handle, or
    /// any name, slug or handle that exactly one friend answers to. The error says why nothing
    /// resolved and lists friend ids to pass instead.
    pub(crate) fn resolve_reference(&self, raw: &str) -> Result<FriendIdentity, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("`friend` is empty; pass a friend id from `friends/`".into());
        }
        if let [only] = self.by_id(raw).as_slice() {
            return self
                .resolved(*only, None)
                .ok_or_else(|| format!("friend `{raw}` could not be read"));
        }
        if let [only] = self.by_handle(raw).as_slice() {
            return self
                .resolved(*only, Some(raw))
                .ok_or_else(|| format!("friend `{raw}` could not be read"));
        }
        let key = norm_key(raw);
        let claimants: Vec<usize> = (0..self.entries.len())
            .filter(|&i| self.entries[i].keys.contains(&key))
            .collect();
        match claimants.as_slice() {
            [only] => self
                .resolved(*only, None)
                .ok_or_else(|| format!("friend `{raw}` could not be read")),
            [] => Err(format!(
                "no friend matches `{raw}`; pass one of these friend ids: {}",
                self.describe(&(0..self.entries.len()).collect::<Vec<_>>())
            )),
            many => Err(format!(
                "`{raw}` could mean more than one friend: {}; pass the friend id",
                self.describe(many)
            )),
        }
    }

    fn describe(&self, indexes: &[usize]) -> String {
        if indexes.is_empty() {
            return "(no friend records yet)".into();
        }
        let mut listed: Vec<String> = indexes
            .iter()
            .take(MAX_LISTED_FRIENDS)
            .filter_map(|&i| self.entries.get(i))
            .map(|e| match &e.name {
                Some(name) => format!("`{}` ({name})", e.id),
                None => format!("`{}`", e.id),
            })
            .collect();
        if indexes.len() > MAX_LISTED_FRIENDS {
            listed.push(format!("and {} more", indexes.len() - MAX_LISTED_FRIENDS));
        }
        listed.join(", ")
    }

    /// Whether `value` names `identity` and no other friend.
    pub(crate) fn links_value(&self, identity: &FriendIdentity, value: &str) -> bool {
        let key = norm_key(value);
        if key.is_empty() || !identity.keys.contains(&key) {
            return false;
        }
        !self
            .entries
            .iter()
            .enumerate()
            .any(|(i, entry)| Some(i) != identity.roster_index && entry.keys.contains(&key))
    }

    /// Whether a recalled memory is explicitly linked to `identity`: a friend-id field or a
    /// person field that names them and no other friend.
    pub(crate) fn links(&self, identity: &FriendIdentity, hit: &MemoryHit) -> bool {
        hit.friend_ids
            .iter()
            .chain(hit.people.iter())
            .any(|value| self.links_value(identity, value))
    }
}

/// Context lines appended within a fixed character budget, in priority order.
struct Budget {
    lines: Vec<String>,
    used: usize,
    max: usize,
}

impl Budget {
    fn new(max: usize) -> Self {
        Self {
            lines: Vec::new(),
            used: 0,
            max,
        }
    }

    fn cost(&self, line: &str) -> usize {
        char_len(line) + usize::from(!self.lines.is_empty())
    }

    fn remaining(&self) -> usize {
        self.max.saturating_sub(self.used)
    }

    fn fits(&self, line: &str, reserve: usize) -> bool {
        self.used + self.cost(line) + reserve <= self.max
    }

    fn push(&mut self, line: String) -> bool {
        if !self.fits(&line, 0) {
            return false;
        }
        self.used += self.cost(&line);
        self.lines.push(line);
        true
    }

    fn finish(self) -> String {
        self.lines.join("\n")
    }
}

/// `- [label] title (due: ...) [tag]` within `max_chars`, shortening only the title: the
/// provenance tag and due time always survive.
fn format_open_item(hit: &MemoryHit, max_chars: usize) -> String {
    let label = kind_label(&hit.kind);
    let due = hit
        .due
        .as_deref()
        .map_or_else(String::new, |d| format!(" (due: {d})"));
    let tag = cite(hit);
    let fixed = char_len(label) + char_len(&due) + char_len(&tag) + 6; // "- [" "] " " "
    let room = max_chars.saturating_sub(fixed).max(MIN_TITLE_CHARS);
    format!(
        "- [{label}] {}{due} {tag}",
        truncate_chars(&collapse_ws(&hit.title), room)
    )
}

/// The open items linked to this person, soonest due first, with whether there may be more than
/// were read.
fn open_items(
    store: &ArcStore,
    roster: &FriendRoster,
    identity: &FriendIdentity,
) -> (Vec<MemoryHit>, bool) {
    let options = MemorySearchOptions {
        kinds: vec![KIND_CARES.to_string()],
        limit: MAX_MEMORY_LIMIT,
        now_ms: 0,
    };
    let keep = |hit: &MemoryHit| hit.open == Some(true) && roster.links(identity, hit);
    let mut items = store
        .recall_memory(None, &options, &keep)
        .unwrap_or_default();
    items.sort_by(|a, b| {
        a.due_at_ms
            .is_none()
            .cmp(&b.due_at_ms.is_none())
            .then_with(|| a.due_at_ms.cmp(&b.due_at_ms))
            .then_with(|| a.due.is_none().cmp(&b.due.is_none()))
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
    let maybe_more = items.len() >= MAX_MEMORY_LIMIT;
    (items, maybe_more)
}

/// The continuity block, at most `max_chars`, for a turn carrying `friend_id`: who they are and
/// the open items linked to them. `None` when no friend record or open item exists.
pub fn build_friend_context(
    bundle_root: &Path,
    arc_store: Option<&ArcStore>,
    friend_id: &str,
    max_chars: usize,
) -> Option<String> {
    let friend_id = friend_id.trim();
    if friend_id.is_empty() || friend_id.chars().any(char::is_control) || max_chars == 0 {
        return None;
    }
    let roster = FriendRoster::load(bundle_root);
    let identity = roster.identity_for_turn(friend_id);

    let (open, maybe_more) = arc_store
        .map(|store| open_items(store, &roster, &identity))
        .unwrap_or_default();
    let profile = identity.profile.as_ref();
    if profile.is_none() && open.is_empty() {
        return None;
    }

    let mut budget = Budget::new(max_chars);

    // 1. Who this is.
    let display = identity.name.as_ref().unwrap_or(&identity.id);
    let mut meta = Vec::new();
    if let Some(profile) = profile {
        if let Some(rel) = profile_text(profile, &["relationship", "role", "relation"]) {
            meta.push(format!("relationship: {rel}"));
        }
        if let Some(trust) = profile_text(profile, &["trustLevel", "trust", "trust_level"]) {
            meta.push(format!("trust: {trust}"));
        }
    }
    let mut header = format!("friend_context: {display} [friend:{}]", identity.id);
    if !meta.is_empty() {
        header.push_str(&format!(" ({})", meta.join(", ")));
    }
    let header = truncate_chars(&header, MAX_HEADER_CHARS.min(max_chars));
    budget.push(header);

    // 2. What is open with them, soonest due first.
    let more_line = |hidden: usize| {
        let plus = if maybe_more { "+" } else { "" };
        format!(
            "- {hidden}{plus} more open: recall_memory with friend `{}` and status `open` lists them",
            identity.id
        )
    };
    if !open.is_empty() {
        let total = open.len();
        let heading = format!(
            "open_items ({total}{}, soonest due first):",
            if maybe_more { "+" } else { "" }
        );
        if !budget.fits(&heading, 0) {
            return Some(budget.finish());
        }
        budget.push(heading);
        let mut shown = 0usize;
        for hit in open.iter().take(MAX_OPEN_ITEMS) {
            let hidden_after = total - shown - 1;
            let reserve = if hidden_after > 0 {
                char_len(&more_line(hidden_after)) + 1
            } else {
                0
            };
            let room = budget.remaining().saturating_sub(reserve + 1);
            let line = format_open_item(hit, MAX_ITEM_CHARS.min(room));
            if !budget.fits(&line, reserve) {
                break;
            }
            budget.push(line);
            shown += 1;
        }
        if shown < total {
            budget.push(more_line(total - shown));
        }
    }

    Some(budget.finish())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn friend(root: &Path, id: &str, body: Value) {
        write(root, &format!("friends/{id}.json"), &body.to_string());
    }

    #[test]
    fn friend_context_is_who_they_are_and_linked_open_items_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        friend(
            root,
            "friend-jordan",
            json!({
                "id": "friend-jordan",
                "name": "Jordan Rivera",
                "relationship": "creator",
                "trustLevel": "family",
                "preferences": ["no emojis", "direct concise updates"],
                "notes": {
                    "coffee": {"value": "double oat cortado", "savedAt": "2026-12-01T00:00:00Z"}
                }
            }),
        );
        write(
            root,
            "desk/_record/notes/friend-jordan.md",
            "- Old note from last year\n- Prefers morning check-ins before 9am\n- Working on Rust v2 harness\n",
        );

        let store = ArcStore::open_bundle(root).unwrap();
        let put = |kind: &str, id: &str, body: Value| {
            store.put_record(kind, id, &body).unwrap();
        };
        put(
            KIND_OBLIGATIONS,
            "obl-jordan-1",
            json!({
                "origin": {"friendId": "friend-jordan", "channel": "imessage", "key": "chat"},
                "content": "Send Jordan the flight confirmation",
                "status": "pending",
                "dueAt": "2026-12-12"
            }),
        );
        put(
            KIND_OBLIGATIONS,
            "obl-jordan-done",
            json!({"friendId": "friend-jordan", "title": "Completed task for Jordan", "status": "fulfilled"}),
        );
        put(
            KIND_CARES,
            "com-1",
            json!({"friendId": "friend-jordan", "title": "Ship FTS5 recall before Friday", "status": "active", "dueAt": "2026-12-12"}),
        );
        put(
            KIND_CARES,
            "care-1",
            json!({"person": "Jordan Rivera", "summary": "Keep evening notifications quiet"}),
        );
        put(
            KIND_OBLIGATIONS,
            "obl-text-only",
            json!({"title": "Mentions Jordan only in its text", "status": "pending"}),
        );
        put(
            KIND_EPISODES,
            "ep-1",
            json!({
                "timestamp": "2026-12-01T18:00:00Z",
                "summary": "Talked through the v2 cutover plan",
                "friendIds": ["friend-jordan"]
            }),
        );

        let ctx = build_friend_context(
            root,
            Some(&store),
            "friend-jordan",
            MAX_FRIEND_CONTEXT_CHARS,
        )
        .unwrap();
        assert!(char_len(&ctx) <= MAX_FRIEND_CONTEXT_CHARS, "{ctx}");
        assert!(
            ctx.starts_with(
                "friend_context: Jordan Rivera [friend:friend-jordan] (relationship: creator, trust: family)"
            ),
            "{ctx}"
        );
        for injected in [
            "no emojis",
            "double oat cortado",
            "Working on Rust v2 harness",
        ] {
            assert!(!ctx.contains(injected), "notes are not injected: {ctx}");
        }
        assert!(
            !ctx.contains("obl-jordan-1"),
            "promises are the now board's: {ctx}"
        );
        assert!(
            ctx.contains(
                "- [care] Ship FTS5 recall before Friday (due: 2026-12-12) [care:com-1 status=active]"
            ),
            "{ctx}"
        );
        assert!(
            ctx.contains("- [care] Keep evening notifications quiet [care:care-1 status=open]"),
            "{ctx}"
        );
        assert!(
            !ctx.contains("[episode:"),
            "episodes are not injected: {ctx}"
        );
        assert!(!ctx.contains("Completed task for Jordan"), "{ctx}");
        assert!(
            !ctx.contains("Mentions Jordan only in its text"),
            "free text never links a record: {ctx}"
        );

        // Soonest due first.
        let open_at = ctx.find("open_items (2, soonest due first):").unwrap();
        let due_at = ctx.find("[care:com-1").unwrap();
        assert!(
            open_at < due_at && due_at < ctx.find("[care:care-1").unwrap(),
            "{ctx}"
        );
    }

    #[test]
    fn identity_is_exact_and_shared_first_names_link_to_no_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        friend(
            root,
            "sam-lee",
            json!({
                "id": "sam-lee",
                "name": "Sam Lee",
                "externalIds": [{"provider": "imessage", "externalId": "+15551230001"}]
            }),
        );
        friend(
            root,
            "sam-park",
            json!({"id": "sam-park", "name": "Sam Park"}),
        );
        friend(root, "jo-kim", json!({"id": "jo-kim", "name": "Jo Kim"}));
        let roster = FriendRoster::load(root);

        let lee = roster.identity_for_turn("sam-lee");
        assert_eq!(lee.display_name(), "Sam Lee");
        let by_handle = roster.identity_for_turn("imessage:+1 (555) 123-0001");
        assert_eq!(by_handle.id, "sam-lee", "transport handles resolve exactly");
        let stranger = roster.identity_for_turn("Sam");
        assert!(
            stranger.profile.is_none(),
            "a name is never a turn identity"
        );

        assert!(roster.links_value(&lee, "Sam Lee"));
        assert!(roster.links_value(&lee, "sam-lee"));
        assert!(roster.links_value(&lee, "+15551230001"));
        assert!(
            !roster.links_value(&lee, "Sam"),
            "two friends answer to `Sam`"
        );
        let jo = roster.identity_for_turn("jo-kim");
        assert!(
            roster.links_value(&jo, "Jo"),
            "a first name one friend has links"
        );
        assert!(!roster.links_value(&jo, "Sam Lee"));

        assert_eq!(roster.resolve_reference("Sam Park").unwrap().id, "sam-park");
        assert_eq!(roster.resolve_reference("jo").unwrap().id, "jo-kim");
        let ambiguous = roster.resolve_reference("sam").err().unwrap();
        assert!(ambiguous.contains("`sam-lee` (Sam Lee)"), "{ambiguous}");
        assert!(ambiguous.contains("`sam-park` (Sam Park)"), "{ambiguous}");
        let unknown = roster.resolve_reference("Robin").err().unwrap();
        assert!(unknown.contains("no friend matches `Robin`"), "{unknown}");
        assert!(roster.resolve_reference("  ").is_err());
    }

    #[test]
    fn open_items_survive_verbose_notes_and_point_at_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        friend(
            root,
            "big",
            json!({
                "id": "big",
                "name": "Big Friend",
                "relationship": "family",
                "trustLevel": "family",
                "preferences": "no emojis ".repeat(500),
                "notes": "very long note ".repeat(500)
            }),
        );
        write(
            root,
            "desk/_record/notes/friend-big.md",
            &"- huge situated note entry\n".repeat(200),
        );
        let store = ArcStore::open_bundle(root).unwrap();
        for i in 0..20 {
            store
                .put_record(
                    KIND_CARES,
                    &format!("obl-{i:02}"),
                    &json!({
                        "friendId": "big",
                        "title": format!("Long obligation number {i} {}", "detail ".repeat(40)),
                        "status": "pending",
                        "dueAt": format!("2026-12-{:02}", 28 - i)
                    }),
                )
                .unwrap();
        }

        let ctx =
            build_friend_context(root, Some(&store), "big", MAX_FRIEND_CONTEXT_CHARS).unwrap();
        assert!(
            char_len(&ctx) <= MAX_FRIEND_CONTEXT_CHARS,
            "{}",
            char_len(&ctx)
        );
        assert!(ctx.contains("open_items (20, soonest due first):"), "{ctx}");
        assert!(
            ctx.contains("[care:obl-19 status=pending]"),
            "soonest due first: {ctx}"
        );
        assert!(
            ctx.contains("more open: recall_memory with friend `big`"),
            "{ctx}"
        );
        assert!(
            !ctx.contains("[care:obl-00 "),
            "latest due is the one cut: {ctx}"
        );

        let tiny = build_friend_context(root, Some(&store), "big", 300).unwrap();
        assert!(char_len(&tiny) <= 300, "{}", char_len(&tiny));
        assert!(tiny.contains("[care:obl-19 status=pending]"), "{tiny}");
        assert!(!tiny.contains("preferences:"), "{tiny}");
    }

    #[test]
    fn returns_none_when_nothing_exists_and_ignores_path_like_ids() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "desk/_record/notes/friend-..md",
            "- not a friend note\n",
        );
        assert!(build_friend_context(dir.path(), None, "unknown-id", 9).is_none());
        assert!(build_friend_context(dir.path(), None, "../etc/passwd", 9).is_none());
        assert!(build_friend_context(dir.path(), None, "   ", 9).is_none());
        assert!(build_friend_context(dir.path(), None, "x", 0).is_none());
    }

    #[test]
    fn cites_and_labels_round_trip() {
        assert_eq!(kind_from_label("obligation"), Some(KIND_OBLIGATIONS));
        assert_eq!(
            kind_from_label("inner-obligation"),
            Some(KIND_OBLIGATIONS_INNER)
        );
        assert_eq!(kind_from_label("cares"), Some(KIND_CARES));
        assert_eq!(kind_from_label("gossip"), None);
        let hit = MemoryHit {
            kind: KIND_OBLIGATIONS.into(),
            id: "o-1".into(),
            title: "t".into(),
            snippet: String::new(),
            updated_at_ms: 0,
            score: 0.0,
            status: Some("waiting for merge".into()),
            open: Some(true),
            due: None,
            due_at_ms: None,
            friend_ids: Vec::new(),
            people: Vec::new(),
            newer_entry: None,
        };
        assert_eq!(cite(&hit), "[obligation:o-1 status=waiting_for_merge]");
        let note = MemoryHit {
            kind: KIND_NOTES.into(),
            id: "friend-jordan.md".into(),
            status: None,
            open: None,
            ..hit
        };
        assert_eq!(cite(&note), "[note:friend-jordan.md]");
    }
}
