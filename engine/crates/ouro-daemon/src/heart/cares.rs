//! What the agent cares about used to be records in the `cares` table that no tool could write or
//! close. It is now the agent's own page, `cares.md`, and this moves what is left into it.

use ouro_arc::{ArcStore, KIND_CARES, Record, lifecycle_open};
use serde_json::{Value, json};
use std::io::{ErrorKind, Write};
use std::path::Path;

/// The page, and what a record's `movedTo` says once it is there.
const PAGE: &str = "cares.md";

/// Adds each `cares` record to `cares.md` under `root` as a line, then closes the record with
/// `movedTo`. It stays in the store, so importing the v1 files again doesn't bring back what the
/// agent has cut from the page since. Says how many moved, and why any did not: a page that can't
/// be read or written, or a record that changed meanwhile, waits for the next time.
pub(super) fn move_to_page(arc: &ArcStore, root: &Path, now: &str) -> (usize, Option<String>) {
    let mut records = match arc.list(KIND_CARES) {
        Ok(records) => records,
        Err(e) => return (0, Some(e.to_string())),
    };
    records.retain(|r| r.body["movedTo"] != PAGE);
    if let Err(e) = append(&root.join(PAGE), &records) {
        return (0, Some(e));
    }
    let (mut moved, mut error) = (0, None);
    for record in &records {
        let mut body = record.body.clone();
        if !body.is_object() {
            body = json!({ "was": body });
        }
        body["movedTo"] = json!(PAGE);
        body["closedAt"] = json!(now);
        match arc.cas_update(KIND_CARES, &record.id, record.generation, &body) {
            Ok(_) => moved += 1,
            Err(e) => error = Some(e.to_string()),
        }
    }
    (moved, error)
}

/// Adds a line to the page at `path` for each of `records` that has none there yet.
fn append(path: &Path, records: &[Record]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    let root = path
        .parent()
        .ok_or("the care page has no parent directory")?;
    let bodies = serde_json::to_string(&records.iter().map(|r| &r.body).collect::<Vec<_>>())
        .map_err(|e| e.to_string())?;
    ouro_arc::with_hidden_history(&root.join("state"), &bodies, |hidden| {
        let bodies: Vec<Value> = serde_json::from_str(hidden).map_err(|e| e.to_string())?;
        let failed = |e: std::io::Error| format!("{}: {e}", path.display());
        let page = match std::fs::read_to_string(path) {
            Ok(page) => page,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(failed(e)),
        };
        let mut new = String::new();
        for body in bodies {
            let line = line(&body);
            if !page.lines().chain(new.lines()).any(|l| l == line) {
                new.push_str(&line);
                new.push('\n');
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        let gap = match page.as_str() {
            "" => "",
            p if p.ends_with('\n') => "\n",
            _ => "\n\n",
        };
        // Appended, so that a line the agent is writing at this moment isn't lost.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| {
                file.write_all(format!("{gap}From my old care records:\n{new}").as_bytes())?;
                file.sync_all()
            })
            .map_err(failed)
    })
    .map_err(|e| e.to_string())?
}

/// One care as a line of the page: what it is and why, how it stands, when to look again and who
/// it is about.
fn line(body: &Value) -> String {
    let text = |key: &str| said(&body[key]);
    let Some(what) = ["label", "title", "summary", "content"]
        .into_iter()
        .find_map(text)
    else {
        return format!("- {body}");
    };
    let mut line = format!("- {what}");
    if let Some(why) = text("why") {
        line.push_str(&format!(": {why}"));
    }
    let mut also = Vec::new();
    if lifecycle_open(KIND_CARES, body) == Some(false) {
        also.push(match text("resolvedAt") {
            Some(at) => format!("settled {at}"),
            None => text("status").unwrap_or_else(|| "settled".into()),
        });
    }
    for (key, name) in [
        ("currentRisk", "risk"),
        ("nextCheckAt", "look again"),
        ("dueAt", "due"),
        ("person", "about"),
        ("friendId", "about"),
        ("relatedFriendIds", "about"),
    ] {
        also.extend(text(key).map(|value| format!("{name}: {value}")));
    }
    if !also.is_empty() {
        line.push_str(&format!(" ({})", also.join("; ")));
    }
    line
}

/// The words in `value` on one line, or `None` when it has none.
fn said(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.split_whitespace().collect::<Vec<_>>().join(" "),
        Value::Array(items) => items.iter().filter_map(said).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    };
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::heart::obligations::{Swept, sweep};
    use ouro_arc::import_v1_arc;

    /// 2026-12-19T12:00:00Z.
    const NOW: u64 = 1_797_681_600_000;

    #[test]
    fn chat_custody_filters_care_records_collected_before_saving() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let secret = format!(
            "phrase\"{}\nend",
            ouro_core::random_hex(&ouro_core::OsRng, 12)
        );
        arc.put_record(KIND_CARES, "synthetic", &json!({"label":secret}))
            .unwrap();
        let collected = arc.list(KIND_CARES).unwrap();
        arc.keep_chat_secret("chat-secrets/synthetic", &secret)
            .unwrap();
        let page = dir.path().join(PAGE);
        append(&page, &collected).unwrap();
        let projected = secret.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            !std::fs::read_to_string(page).unwrap().contains(&projected),
            "a stale care projection restored the original"
        );
    }

    #[test]
    fn old_cares_move_into_the_page_once() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("cares.md");
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        let put = |id: &str, body: Value| arc.put_record(KIND_CARES, id, &body).unwrap();
        put(
            "care-1",
            json!({"label": "Sam's knee", "why": "the surgery\nwas hard", "status": "active",
                   "currentRisk": null, "nextCheckAt": "2026-12-20", "relatedFriendIds": ["friend-sam"]}),
        );
        put(
            "care-2",
            json!({"label": "The site", "status": "resolved", "resolvedAt": "2026-06-01"}),
        );
        put("care-3", json!({"mood": "curious"}));
        put("care-4", json!({"label": "Already here"}));
        let mine = "---\nown_beat_every: 2\n---\n- Already here\n- The garden";
        std::fs::write(&page, mine).unwrap();

        let swept = sweep(&arc, dir.path(), NOW);
        assert_eq!((swept.cares_moved, &swept.cares_error), (4, &None));
        let read = || std::fs::read_to_string(&page).unwrap();
        assert_eq!(
            read(),
            [
                mine,
                "",
                "From my old care records:",
                "- Sam's knee: the surgery was hard (look again: 2026-12-20; about: friend-sam)",
                "- The site (settled 2026-06-01)",
                r#"- {"mood":"curious"}"#,
                "",
            ]
            .join("\n")
        );
        for record in arc.list(KIND_CARES).unwrap() {
            assert_eq!(lifecycle_open(KIND_CARES, &record.body), Some(false));
        }
        assert_eq!(sweep(&arc, dir.path(), NOW), Swept::default());
    }

    #[test]
    fn a_care_cut_from_the_page_stays_cut_when_v1_is_imported_again() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join(PAGE);
        std::fs::create_dir_all(dir.path().join("arc/cares")).unwrap();
        let care = json!({"id": "care-1", "label": "The site", "status": "dormant"});
        std::fs::write(dir.path().join("arc/cares/care-1.json"), care.to_string()).unwrap();
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        import_v1_arc(dir.path(), &arc).unwrap();
        assert_eq!(sweep(&arc, dir.path(), NOW).cares_moved, 1);
        let moved = std::fs::read_to_string(&page).unwrap();
        assert_eq!(moved, "From my old care records:\n- The site (dormant)\n");

        std::fs::write(&page, "- The garden\n").unwrap();
        import_v1_arc(dir.path(), &arc).unwrap();
        assert_eq!(sweep(&arc, dir.path(), NOW), Swept::default());
        assert_eq!(std::fs::read_to_string(&page).unwrap(), "- The garden\n");
    }

    #[test]
    fn a_page_that_cannot_be_read_keeps_the_records_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("cares.md");
        let arc = ArcStore::open_bundle(dir.path()).unwrap();
        arc.put_record(KIND_CARES, "care-1", &json!({"label": "Sam's knee"}))
            .unwrap();
        std::fs::write(&page, b"\xff\xfe").unwrap();
        let swept = sweep(&arc, dir.path(), NOW);
        assert!(swept.cares_error.unwrap().contains("cares.md"));
        let kept = &arc.list(KIND_CARES).unwrap()[0].body;
        assert_eq!(lifecycle_open(KIND_CARES, kept), Some(true));
        assert_eq!(std::fs::read(&page).unwrap(), b"\xff\xfe");
    }
}
