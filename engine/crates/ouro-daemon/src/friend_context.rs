//! Auto-surfaced per-friend relationship, preference, and open obligation context.
//!
//! Appended inside `PromptInput.volatile_context` (the uncached trailing `SystemBlock::plain`)
//! whenever an inbound turn carries `friend_id`, keeping Breakpoint 1 prompt caching intact
//! while guaranteeing the total injected context stays strictly `<= 1,200` characters.

use ouro_arc::{
    ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, Record,
};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Hard upper bound (in Unicode scalar values) on auto-surfaced per-friend context.
pub const MAX_FRIEND_CONTEXT_CHARS: usize = 1_200;

const MAX_PROFILE_CHARS: usize = 140;
const MAX_PREFERENCES_CHARS: usize = 240;
const MAX_NOTES_CHARS: usize = 280;
const MAX_RECENT_NOTES_CHARS: usize = 260;
const MAX_OPEN_ITEM_CHARS: usize = 110;
const MAX_OPEN_ITEMS: usize = 6;

const TERMINAL_STATUSES: &[&str] = &[
    "done",
    "completed",
    "complete",
    "closed",
    "resolved",
    "cancelled",
    "canceled",
    "fulfilled",
    "archived",
    "dropped",
    "dismissed",
    "expired",
];

fn is_safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('.')
        && !s.contains(['/', '\\', ':', '\0'])
        && !s.contains("..")
        && !s.chars().any(char::is_control)
}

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

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn flatten_compact_value(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::Null => {}
        Value::Bool(b) => out.push(if *b { "true" } else { "false" }.to_string()),
        Value::Number(n) => out.push(n.to_string()),
        Value::String(s) => {
            let clean = collapse_ws(s);
            if !clean.is_empty() {
                out.push(clean);
            }
        }
        Value::Array(items) => {
            for item in items {
                flatten_compact_value(item, out);
            }
        }
        Value::Object(map) => {
            // Unwrap `{ value, savedAt }` structured friend note entries concisely.
            if let Some(inner) = map
                .get("value")
                .or_else(|| map.get("text"))
                .or_else(|| map.get("note"))
                && map.len() <= 4
                && map.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "value" | "text" | "note" | "savedAt" | "saved_at" | "source" | "updatedAt"
                    )
                })
            {
                flatten_compact_value(inner, out);
                return;
            }
            for (k, v) in map {
                let mut sub = Vec::new();
                flatten_compact_value(v, &mut sub);
                if !sub.is_empty() {
                    out.push(format!("{k}: {}", sub.join(", ")));
                }
            }
        }
    }
}

fn extract_compact_field(val: &Value) -> Option<String> {
    let mut parts = Vec::new();
    flatten_compact_value(val, &mut parts);
    let joined = parts.join("; ");
    let clean = collapse_ws(&joined);
    (!clean.is_empty()).then_some(clean)
}

fn load_friend_json(bundle_root: &Path, friend_id: &str) -> Option<Value> {
    let friends_dir = bundle_root.join("friends");
    if !friends_dir.is_dir() {
        return None;
    }

    // 1. Direct `<bundle>/friends/<friend_id>.json` fast path.
    if is_safe_segment(friend_id) {
        let direct = friends_dir.join(format!("{friend_id}.json"));
        if direct.is_file()
            && let Ok(text) = std::fs::read_to_string(&direct)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
            && val.is_object()
        {
            return Some(val);
        }
    }

    // 2. Fallback scan by matching `record["id"]` across `<bundle>/friends/*.json`.
    let Ok(rd) = std::fs::read_dir(&friends_dir) else {
        return None;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut ci_match: Option<Value> = None;
    for entry in entries {
        let path = entry.path();
        if !path.is_file()
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_none_or(|e| !e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(rec_id) = val.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if rec_id == friend_id {
            return Some(val);
        }
        if ci_match.is_none() && rec_id.eq_ignore_ascii_case(friend_id) {
            ci_match = Some(val);
        }
    }
    ci_match
}

fn read_friend_notes_tail(
    bundle_root: &Path,
    friend_id: &str,
    resolved_name: Option<&str>,
) -> Option<String> {
    let notes_dir = bundle_root.join("desk").join("_record").join("notes");
    if !notes_dir.is_dir() {
        return None;
    }

    let mut candidate_names: Vec<String> = Vec::new();
    let mut push_name = |name: String| {
        if is_safe_segment(&name) && !candidate_names.contains(&name) {
            candidate_names.push(name);
        }
    };

    if is_safe_segment(friend_id) {
        push_name(format!("friend-{friend_id}.md"));
        if let Some(stripped) = friend_id
            .strip_prefix("friend-")
            .or_else(|| friend_id.strip_prefix("FRIEND-"))
            && !stripped.is_empty()
        {
            push_name(format!("{friend_id}.md"));
            push_name(format!("friend-{stripped}.md"));
        }
    }
    if let Some(name) = resolved_name.map(str::trim).filter(|s| !s.is_empty()) {
        let full_slug = slugify(name);
        if !full_slug.is_empty() {
            push_name(format!("friend-{full_slug}.md"));
        }
        if let Some(first) = name.split_whitespace().next() {
            let first_slug = slugify(first);
            if first_slug.len() >= 2 {
                push_name(format!("friend-{first_slug}.md"));
            }
        }
    }

    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut tail_lines: Vec<String> = Vec::new();
    for fname in candidate_names {
        let path = notes_dir.join(&fname);
        if !path.is_file() || !seen_paths.insert(path.clone()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for raw_line in text.lines() {
            let line = collapse_ws(raw_line.trim_start_matches(['-', '*', '#']).trim());
            if !line.is_empty() {
                tail_lines.push(line);
            }
        }
    }

    if tail_lines.is_empty() {
        return None;
    }

    // Walk from the newest lines at the end until the recent-notes budget is full, then restore
    // chronological order so the agent sees the most recent context clearly.
    let mut selected: Vec<String> = Vec::new();
    let mut used = 0usize;
    for line in tail_lines.into_iter().rev() {
        let piece = truncate_chars(&line, MAX_RECENT_NOTES_CHARS);
        let piece_len = piece.chars().count();
        let sep = if selected.is_empty() { 0 } else { 3 }; // " | "
        if used + sep + piece_len > MAX_RECENT_NOTES_CHARS {
            if selected.is_empty() {
                selected.push(truncate_chars(&piece, MAX_RECENT_NOTES_CHARS));
            }
            break;
        }
        used += sep + piece_len;
        selected.push(piece);
    }
    selected.reverse();
    Some(selected.join(" | "))
}

fn contains_word_ci(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(needle_lower) {
        let idx = start + rel;
        let end = idx + needle_lower.len();
        let before_ok = haystack_lower[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = haystack_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        let step = haystack_lower[idx..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

fn is_open_status(body: &Value) -> bool {
    let Some(status) = body
        .get("status")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return true;
    };
    !TERMINAL_STATUSES.contains(&status.as_str())
}

fn record_references_friend(
    rec: &Record,
    friend_id_lower: &str,
    full_name_lower: Option<&str>,
    first_name_lower: Option<&str>,
) -> bool {
    // Check explicit friend/person metadata fields first.
    if let Some(obj) = rec.body.as_object() {
        for key in [
            "friendId",
            "friend_id",
            "friend",
            "person",
            "who",
            "for",
            "target",
            "counterparty",
            "owner",
        ] {
            if let Some(v) = obj.get(key) {
                let s = v.to_string().to_ascii_lowercase();
                if (!friend_id_lower.is_empty() && contains_word_ci(&s, friend_id_lower))
                    || full_name_lower.is_some_and(|n| contains_word_ci(&s, n))
                    || first_name_lower.is_some_and(|n| contains_word_ci(&s, n))
                {
                    return true;
                }
            }
        }
    }

    let haystack = format!("{} {}", rec.id, rec.body).to_ascii_lowercase();
    if !friend_id_lower.is_empty() && contains_word_ci(&haystack, friend_id_lower) {
        return true;
    }
    if full_name_lower.is_some_and(|n| contains_word_ci(&haystack, n)) {
        return true;
    }
    if first_name_lower.is_some_and(|n| contains_word_ci(&haystack, n)) {
        return true;
    }
    false
}

fn format_open_item(label: &str, rec: &Record) -> String {
    let title = rec
        .body
        .get("title")
        .or_else(|| rec.body.get("summary"))
        .or_else(|| rec.body.get("description"))
        .or_else(|| rec.body.get("content"))
        .and_then(Value::as_str)
        .map(collapse_ws)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rec.id.clone());
    let due = rec
        .body
        .get("dueAt")
        .or_else(|| rec.body.get("due_at"))
        .or_else(|| rec.body.get("due"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let suffix = match due {
        Some(d) => format!(" (due: {d})"),
        None => String::new(),
    };
    truncate_chars(&format!("[{label}] {title}{suffix}"), MAX_OPEN_ITEM_CHARS)
}

fn collect_open_friend_items(
    arc_store: &ArcStore,
    friend_id: &str,
    resolved_name: Option<&str>,
) -> Vec<String> {
    let friend_id_lower = friend_id.trim().to_ascii_lowercase();
    let full_name_lower = resolved_name
        .map(str::trim)
        .filter(|s| s.chars().count() >= 2)
        .map(str::to_ascii_lowercase);
    let first_name_lower = full_name_lower.as_deref().and_then(|full| {
        let first = full.split_whitespace().next()?;
        (first.chars().count() >= 3 && first != full).then(|| first.to_string())
    });

    let sources = [
        (KIND_OBLIGATIONS, "obligation"),
        (KIND_COMMITMENTS, "commitment"),
        (KIND_CARES, "care"),
        (KIND_OBLIGATIONS_INNER, "inner-obligation"),
    ];

    let mut items = Vec::new();
    for (kind, label) in sources {
        let Ok(records) = arc_store.list(kind) else {
            continue;
        };
        for rec in records {
            if !is_open_status(&rec.body) {
                continue;
            }
            if record_references_friend(
                &rec,
                &friend_id_lower,
                full_name_lower.as_deref(),
                first_name_lower.as_deref(),
            ) {
                items.push(format_open_item(label, &rec));
                if items.len() >= MAX_OPEN_ITEMS {
                    return items;
                }
            }
        }
    }
    items
}

/// Builds a concise, strictly bounded (`<= 1,200` chars) relationship & obligation context
/// block for an inbound turn carrying `friend_id`.
///
/// Returns `None` when no friend record, friend note, or matching open continuity item exists.
pub fn build_friend_context(
    bundle_root: &Path,
    arc_store: Option<&ArcStore>,
    friend_id: &str,
    sender_name: Option<&str>,
) -> Option<String> {
    let friend_id = friend_id.trim();
    if friend_id.is_empty() || friend_id.chars().any(char::is_control) {
        return None;
    }

    let friend_json = load_friend_json(bundle_root, friend_id);

    let json_name = friend_json
        .as_ref()
        .and_then(|v| v.get("name"))
        .and_then(Value::as_str)
        .map(collapse_ws)
        .filter(|s| !s.is_empty());
    let fallback_name = sender_name.map(collapse_ws).filter(|s| !s.is_empty());
    let resolved_name = json_name.clone().or(fallback_name);

    let relationship = friend_json.as_ref().and_then(|v| {
        v.get("relationship")
            .or_else(|| v.get("role"))
            .or_else(|| v.get("relation"))
            .and_then(Value::as_str)
            .map(collapse_ws)
            .filter(|s| !s.is_empty())
    });
    let trust_level = friend_json.as_ref().and_then(|v| {
        v.get("trustLevel")
            .or_else(|| v.get("trust"))
            .or_else(|| v.get("trust_level"))
            .and_then(Value::as_str)
            .map(collapse_ws)
            .filter(|s| !s.is_empty())
    });
    let preferences = friend_json
        .as_ref()
        .and_then(|v| v.get("preferences"))
        .and_then(extract_compact_field)
        .map(|s| truncate_chars(&s, MAX_PREFERENCES_CHARS));
    let notes = friend_json.as_ref().and_then(|v| {
        let mut parts = Vec::new();
        for key in ["notes", "about", "summary"] {
            if let Some(field) = v.get(key).and_then(extract_compact_field) {
                parts.push(field);
            }
        }
        let joined = parts.join("; ");
        (!joined.is_empty()).then(|| truncate_chars(&joined, MAX_NOTES_CHARS))
    });

    let recent_notes = read_friend_notes_tail(bundle_root, friend_id, resolved_name.as_deref());
    let open_items = arc_store
        .map(|s| collect_open_friend_items(s, friend_id, resolved_name.as_deref()))
        .unwrap_or_default();

    let has_profile_details = friend_json.is_some();
    if !has_profile_details && recent_notes.is_none() && open_items.is_empty() {
        return None;
    }

    let mut lines: Vec<String> = vec!["friend_context:".to_string()];

    if has_profile_details {
        let mut meta = Vec::new();
        if let Some(rel) = relationship {
            meta.push(format!("relationship: {rel}"));
        }
        if let Some(trust) = trust_level {
            meta.push(format!("trust: {trust}"));
        }
        let display = resolved_name.as_deref().unwrap_or(friend_id);
        let profile_line = if meta.is_empty() {
            format!("profile: {display}")
        } else {
            format!("profile: {display} ({})", meta.join(", "))
        };
        lines.push(truncate_chars(&profile_line, MAX_PROFILE_CHARS));
    }

    if let Some(pref) = preferences {
        lines.push(format!("preferences: {pref}"));
    }
    if let Some(note_text) = notes {
        lines.push(format!("notes: {note_text}"));
    }
    if let Some(recent) = recent_notes {
        lines.push(format!("recent_notes: {recent}"));
    }

    // Append open obligations/commitments/cares within the strict 1,200-char total budget.
    if !open_items.is_empty() {
        let mut current = lines.join("\n");
        let header = "\nopen_items:";
        if current.chars().count() + header.chars().count() + 10 <= MAX_FRIEND_CONTEXT_CHARS {
            current.push_str(header);
            for item in open_items {
                let line = format!("\n- {item}");
                if current.chars().count() + line.chars().count() > MAX_FRIEND_CONTEXT_CHARS {
                    break;
                }
                current.push_str(&line);
            }
            return Some(truncate_chars(&current, MAX_FRIEND_CONTEXT_CHARS));
        }
    }

    Some(truncate_chars(&lines.join("\n"), MAX_FRIEND_CONTEXT_CHARS))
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

    #[test]
    fn builds_friend_context_from_json_notes_tail_and_open_arc_items() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "friends/friend-ari.json",
            &json!({
                "id": "friend-ari",
                "name": "Ari Mendelow",
                "relationship": "creator",
                "trustLevel": "family",
                "preferences": ["no emojis", "direct concise updates"],
                "notes": {
                    "coffee": {"value": "double oat cortado", "savedAt": "2026-12-01T00:00:00Z"}
                }
            })
            .to_string(),
        );
        write(
            root,
            "desk/_record/notes/friend-ari.md",
            "- Old note from last year\n- Prefers morning check-ins before 9am\n- Working on Rust v2 harness\n",
        );

        let store = ArcStore::open_bundle(root).unwrap();
        store
            .put_record(
                KIND_OBLIGATIONS,
                "obl-ari-1",
                &json!({
                    "title": "Send Ari the flight confirmation",
                    "status": "open",
                    "dueAt": "2026-12-12"
                }),
            )
            .unwrap();
        store
            .put_record(
                KIND_OBLIGATIONS,
                "obl-ari-done",
                &json!({
                    "title": "Completed task for Ari",
                    "status": "completed"
                }),
            )
            .unwrap();
        store
            .put_record(
                KIND_COMMITMENTS,
                "com-1",
                &json!({
                    "friendId": "friend-ari",
                    "title": "Ship FTS5 recall before Friday",
                    "status": "active"
                }),
            )
            .unwrap();
        store
            .put_record(
                KIND_CARES,
                "care-1",
                &json!({
                    "person": "Ari Mendelow",
                    "summary": "Keep evening notifications quiet"
                }),
            )
            .unwrap();
        store
            .put_record(
                KIND_OBLIGATIONS,
                "obl-other",
                &json!({
                    "title": "Unrelated obligation for Bob",
                    "status": "open"
                }),
            )
            .unwrap();

        let ctx = build_friend_context(root, Some(&store), "friend-ari", Some("Ari")).unwrap();
        assert!(
            ctx.chars().count() <= MAX_FRIEND_CONTEXT_CHARS,
            "len={}",
            ctx.chars().count()
        );
        assert!(ctx.contains("Ari Mendelow"), "{ctx}");
        assert!(ctx.contains("relationship: creator"), "{ctx}");
        assert!(ctx.contains("trust: family"), "{ctx}");
        assert!(ctx.contains("no emojis"), "{ctx}");
        assert!(ctx.contains("double oat cortado"), "{ctx}");
        assert!(ctx.contains("Working on Rust v2 harness"), "{ctx}");
        assert!(
            ctx.contains("[obligation] Send Ari the flight confirmation (due: 2026-12-12)"),
            "{ctx}"
        );
        assert!(
            ctx.contains("[commitment] Ship FTS5 recall before Friday"),
            "{ctx}"
        );
        assert!(
            ctx.contains("[care] Keep evening notifications quiet"),
            "{ctx}"
        );
        assert!(!ctx.contains("Completed task for Ari"), "{ctx}");
        assert!(!ctx.contains("Unrelated obligation for Bob"), "{ctx}");
    }

    #[test]
    fn strictly_bounds_huge_friend_context_to_1200_chars() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "friends/big.json",
            &json!({
                "id": "big",
                "name": "Big Friend",
                "relationship": "family",
                "trustLevel": "family",
                "preferences": "no emojis ".repeat(500),
                "notes": "very long note ".repeat(500)
            })
            .to_string(),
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
                    KIND_OBLIGATIONS,
                    &format!("obl-{i:02}"),
                    &json!({
                        "friendId": "big",
                        "title": format!("Long obligation number {i} {}", "detail ".repeat(40)),
                        "status": "open"
                    }),
                )
                .unwrap();
        }

        let ctx = build_friend_context(root, Some(&store), "big", Some("Big Friend")).unwrap();
        assert!(
            ctx.chars().count() <= MAX_FRIEND_CONTEXT_CHARS,
            "expected <= {MAX_FRIEND_CONTEXT_CHARS}, got {}",
            ctx.chars().count()
        );
        assert!(ctx.contains("preferences:"), "{ctx}");
        assert!(ctx.contains("open_items:"), "{ctx}");
    }

    #[test]
    fn returns_none_when_nothing_exists_and_rejects_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert!(build_friend_context(dir.path(), None, "unknown-id", Some("Nobody")).is_none());
        assert!(build_friend_context(dir.path(), None, "../etc/passwd", None).is_none());
        assert!(build_friend_context(dir.path(), None, "   ", None).is_none());
    }
}
