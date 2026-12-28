use ouro_arc::{
    ArcStore, KIND_CARES, KIND_DIARY, KIND_EPISODES, KIND_FRIENDS, KIND_HABITS, KIND_NOTES,
    KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS, MemorySearchOptions, SCHEMA_VERSION,
    bundle_db_path,
};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn bundled_sqlite_enables_fts5_and_migrates_memory_fts_table() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open_bundle(dir.path()).unwrap();
    assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
    assert!(
        store.fts5_available().unwrap(),
        "bundled rusqlite must compile with ENABLE_FTS5 and migrate memory_fts"
    );

    // Also verify upgrading an existing v2 database adds memory_fts cleanly.
    let dir_v2 = tempfile::tempdir().unwrap();
    let db_path = bundle_db_path(dir_v2.path());
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE jobs (job_id TEXT PRIMARY KEY);
             CREATE TABLE turn_attempts (inbound_key TEXT PRIMARY KEY);
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, transport, payload, received_at_ms);
             PRAGMA user_version = 2;",
        )
        .unwrap();
    }
    let upgraded = ArcStore::open(&db_path).unwrap();
    assert_eq!(upgraded.schema_version().unwrap(), SCHEMA_VERSION);
    assert!(upgraded.fts5_available().unwrap());
}

#[test]
fn incremental_sync_indexes_all_continuity_tables_and_bundle_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now_ms = 1_796_860_800_000u64; // 2026-12-10T00:00:00Z

    let store = ArcStore::open_bundle(root).unwrap();
    store
        .put_record(
            KIND_EPISODES,
            "ep-1",
            &json!({"title": "Kubecon deployment chat", "summary": "Discussed zero-downtime rollout"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-1",
            &json!({"title": "Send Ari boarding pass", "status": "open"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS_INNER,
            "inner-1",
            &json!({"title": "Audit cron latency metrics", "status": "open"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_CARES,
            "care-1",
            &json!({"title": "Protect morning focus blocks"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "com-1",
            &json!({"title": "Deliver weekly digest on Mondays"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS_INNER,
            "int-1",
            &json!({"title": "Keep responses crisp and grounded"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_PACKETS,
            "pkt-1",
            &json!({"title": "Q4 roadmap context packet", "notes": "Rust v2 parity"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_HABITS,
            "hab-1",
            &json!({"title": "Morning inbox triage", "cadence": "daily"}),
        )
        .unwrap();

    write(
        root,
        "desk/_record/diary/2026-12-09.md",
        "# Architecture Notes\nDeployed the new FTS5 recall engine smoothly.\n",
    );
    write(
        root,
        "desk/_record/notes/friend-ari.md",
        "- Ari prefers double oat cortado and zero emojis.\n",
    );
    write(
        root,
        "friends/ari.json",
        &json!({
            "id": "ari",
            "name": "Ari Mendelow",
            "relationship": "creator",
            "trustLevel": "family",
            "preferences": ["no emojis"],
            "notes": {"favorite_roaster": {"value": "Sey Coffee Brooklyn"}}
        })
        .to_string(),
    );

    // First sync inserts all 11 documents (8 SQLite kinds + diary + notes + friends).
    let r1 = store.sync_memory_index(Some(root), now_ms).unwrap();
    assert_eq!(r1.inserted, 11);
    assert_eq!(r1.updated, 0);
    assert_eq!(r1.unchanged, 0);
    assert_eq!(r1.removed, 0);

    // Second sync with zero modifications performs zero FTS rewrites.
    let r2 = store.sync_memory_index(Some(root), now_ms + 1_000).unwrap();
    assert_eq!(r2.inserted, 0);
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.unchanged, 11);
    assert_eq!(r2.removed, 0);

    // Updating one SQLite record and deleting one note updates/prunes incrementally.
    store
        .cas_update(
            KIND_OBLIGATIONS,
            "obl-1",
            1,
            &json!({"title": "Send Ari updated boarding pass and lounge voucher", "status": "open"}),
        )
        .unwrap();
    std::fs::remove_file(root.join("desk/_record/notes/friend-ari.md")).unwrap();

    let r3 = store.sync_memory_index(Some(root), now_ms + 2_000).unwrap();
    assert_eq!(r3.inserted, 0);
    assert_eq!(r3.updated, 1);
    assert_eq!(r3.unchanged, 9);
    assert_eq!(r3.removed, 1);

    // Porter stemming: searching `deploying` matches `Deployed` in diary!
    let stem_hits = store
        .search_memory(
            "deploying",
            &MemorySearchOptions {
                kinds: vec![KIND_DIARY.into()],
                limit: 5,
                now_ms,
            },
        )
        .unwrap();
    assert_eq!(stem_hits.len(), 1);
    assert_eq!(stem_hits[0].kind, KIND_DIARY);
    assert_eq!(stem_hits[0].id, "2026-12-09.md");

    // Friend JSON is searchable by nested note value!
    let friend_hits = store
        .search_memory(
            "Sey Coffee",
            &MemorySearchOptions {
                kinds: vec![KIND_FRIENDS.into()],
                limit: 5,
                now_ms,
            },
        )
        .unwrap();
    assert_eq!(friend_hits.len(), 1);
    assert_eq!(friend_hits[0].id, "ari");
    assert_eq!(friend_hits[0].title, "Ari Mendelow");

    // Removed note is no longer returned.
    let removed_hits = store
        .search_memory(
            "cortado",
            &MemorySearchOptions {
                kinds: vec![KIND_NOTES.into()],
                limit: 5,
                now_ms,
            },
        )
        .unwrap();
    assert!(removed_hits.is_empty());
}

#[test]
fn punctuation_safe_fallback_and_bm25_recency_ranking() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now_ms = 1_796_860_800_000u64; // 2026-12-10
    let store = ArcStore::open_bundle(root).unwrap();

    // Two diary entries with identical matching content, 1 year apart -> recent diary must win.
    write(
        root,
        "desk/_record/diary/2025-01-10.md",
        "# Espresso Journal\nDialed in washed Ethiopian espresso shot at 9 bars.\n",
    );
    write(
        root,
        "desk/_record/diary/2026-12-09.md",
        "# Espresso Journal\nDialed in washed Ethiopian espresso shot at 9 bars.\n",
    );
    // An obligation with punctuation-heavy text.
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-coffee",
            &json!({
                "title": "Order espresso beans for Ari",
                "notes": "Check rust-lang/cargo release too",
                "updatedAt": "2026-12-08T10:00:00Z"
            }),
        )
        .unwrap();

    store.sync_memory_index(Some(root), now_ms).unwrap();

    // Recency boost ranks 2026-12-09 strictly ahead of 2025-01-10 for identical BM25 text.
    let ranked = store
        .search_memory(
            "Ethiopian espresso",
            &MemorySearchOptions {
                kinds: vec![KIND_DIARY.into()],
                limit: 10,
                now_ms,
            },
        )
        .unwrap();
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].id, "2026-12-09.md");
    assert_eq!(ranked[1].id, "2025-01-10.md");
    assert!(ranked[0].score > ranked[1].score);

    // Punctuated natural-language query that would break raw FTS5 syntax gracefully falls back
    // to tokenized prefix/OR search and finds the obligation!
    let messy_queries = [
        "What's Ari's espresso-beans order? (urgent!)",
        r#"rust-lang/cargo "unclosed quote" NOT OR AND"#,
        "espresso: (9-bars) + ???",
    ];
    for q in messy_queries {
        let hits = store
            .search_memory(
                q,
                &MemorySearchOptions {
                    kinds: Vec::new(),
                    limit: 10,
                    now_ms,
                },
            )
            .unwrap();
        assert!(!hits.is_empty(), "expected fallback hit for query `{q}`");
    }

    // Pure punctuation returns empty cleanly without error.
    let empty = store
        .search_memory("!!! --- ???", &MemorySearchOptions::default())
        .unwrap();
    assert!(empty.is_empty());

    // Invalid kind returns clean typed error.
    let bad_kind = store.search_memory(
        "espresso",
        &MemorySearchOptions {
            kinds: vec!["nonexistent_kind".into()],
            limit: 5,
            now_ms,
        },
    );
    assert!(bad_kind.is_err());
}

#[test]
fn the_newest_entry_on_a_subject_leads_and_older_ones_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let now_ms = 1_798_000_000_000u64; // 2026-12-23
    let store = ArcStore::open_bundle(root).unwrap();
    for day in 10..=20 {
        write(
            root,
            &format!("desk/_record/diary/2026-12-{day}.md"),
            "Gatefold is waiting for review.\n",
        );
    }
    // A long day ranks low by BM25, its last word is the one that counts, and it is indexed whole.
    let long_day = format!(
        "Watching the Gatefold review.\n{}{} Gatefold is live.\n",
        "Nothing needed moving.\n".repeat(8_000),
        "Heartbeat. ".repeat(40),
    );
    write(root, "desk/_record/diary/2026-12-21.md", &long_day);
    // A note I still add to: the matching line is old, whatever the file's mtime says.
    write(
        root,
        "desk/_record/notes/friend-ari.md",
        "- 2026-12-01: Ari named Gatefold\n- 2026-12-02: Ari likes tea\n",
    );
    // A profile touched today is no news, and a name that isn't ASCII is no trouble.
    let profile = json!({"id": "ari", "name": "Ari", "notes": "Gatefold's creator", "updatedAt": "2026-12-23"});
    write(root, "friends/ari.json", &profile.to_string());
    write(root, "desk/_record/diary/friend-zoë.md", "2026-12-01 Zoë\n");
    store.sync_memory_index(Some(root), now_ms).unwrap();
    let search = |query: &str, limit| {
        let options = MemorySearchOptions {
            kinds: Vec::new(),
            limit,
            now_ms,
        };
        store.search_memory(query, &options).unwrap()
    };

    // The last word on the subject wins over an earlier line that matches more of the query.
    let review = search("gatefold review", 25);
    let live = review.iter().find(|h| h.id == "2026-12-21.md").unwrap();
    assert!(live.snippet.ends_with("Gatefold is live."), "{live:?}");

    let hits: Vec<_> = search("gatefold", 4)
        .into_iter()
        .filter(|h| h.kind != KIND_FRIENDS)
        .collect();
    assert!(hits.len() >= 3);
    assert_eq!(hits[0].id, "2026-12-21.md");
    assert!(hits[0].snippet.ends_with("Gatefold is live."), "{hits:?}");
    assert_eq!(hits[0].newer_entry, None);
    for older in &hits[1..] {
        assert_eq!(older.newer_entry.as_deref(), Some("2026-12-21"));
    }

    let all = search("gatefold", 25);
    let note = all.last().unwrap();
    assert_eq!(note.id, "friend-ari.md");
    assert_eq!(note.snippet, "- 2026-12-01: Ari named Gatefold");
    // A date filter judges the note by that line, not by the file's mtime.
    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: 25,
        now_ms,
    };
    let early = |hit: &ouro_arc::MemoryHit| hit.updated_at_ms < 1_796_200_000_000; // 2026-12-02
    let early = store.recall_memory(Some("gatefold"), &options, &early);
    assert_eq!(early.unwrap()[0].id, "friend-ari.md");

    // Entries that share only some of the words are not one subject.
    let loose = search("gatefold tea zebra", 25);
    assert!(loose.len() > 1 && loose.iter().all(|h| h.newer_entry.is_none()));
}

/// What a friend works on and cares about is found by its words, and lands on that friend.
#[test]
fn recall_finds_a_friend_by_what_they_work_on_and_care_about() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = ArcStore::open(&root.join("state/ouro.db")).unwrap();
    for (id, name) in [("bot-1", "Biscuit"), ("ari", "Ari")] {
        let record = json!({"id": id, "name": name}).to_string();
        write(root, &format!("friends/{id}.json"), &record);
    }
    // The first 32 hex digits of sha256("person:bot-1"), as @ouro.bot/friends names the file.
    let kept = "friends/_impressions/95cb07c28477e24aede2fe8ec07380a2.json";
    let of = |kind: &str, text: &str| json!({"kind": kind, "text": text, "lastConfirmedAt": "2026-12-20T10:00:00.000Z"});
    let world = [
        of("works_on", "moving the greenhouse sensors to solar"),
        of("matters", "quiet mornings"),
        of("trait", "grumpy on Mondays"),
        json!({"kind": "works_on", "text": "undated kiln"}),
    ];
    write(root, kept, &json!(world).to_string());
    store.sync_memory_index(Some(root), 1).unwrap();
    let find = |query: &str| {
        let options = MemorySearchOptions {
            kinds: vec![KIND_FRIENDS.into()],
            limit: 5,
            now_ms: 1,
        };
        store.search_memory(query, &options).unwrap()
    };
    let hits = find("greenhouse");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].id, "bot-1");
    let line = "works on (as of 2026-12-20): moving the greenhouse sensors to solar";
    assert!(hits[0].snippet.contains(line), "{hits:?}");
    assert_eq!(find("quiet mornings")[0].id, "bot-1");
    assert!(find("grumpy").is_empty() && find("kiln").is_empty());

    // One entry a line is read before the older file. This is what git makes of two copies when one
    // forgot the kiln and the other touched it: both lines, until friends next reads them.
    let lines = r#"[
{"id":"i-1","kind":"works_on","text":"rewiring the kiln","lastConfirmedAt":"2026-12-21T10:00:00.000Z"},
{"id":"i-2","kind":"matters","text":"the lighthouse walk","lastConfirmedAt":"2026-12-21T10:00:00.000Z"},
{"id":"i-1","forgotten":"2026-12-22T10:00:00.000Z"},
{"id":"end"}]
"#;
    write(root, &format!("{kept}l"), lines);
    store.sync_memory_index(Some(root), 2).unwrap();
    assert_eq!(find("lighthouse")[0].id, "bot-1");
    assert!(find("greenhouse").is_empty() && find("kiln").is_empty());

    // Told to forget it, the agent finds it no more; a file it can't read is no trouble.
    write(root, &format!("{kept}l"), "not json");
    store.sync_memory_index(Some(root), 3).unwrap();
    assert!(find("lighthouse").is_empty());
    assert_eq!(find("biscuit")[0].id, "bot-1");
}

/// Git keeps both records of a friend two copies changed, and a search finds what either noted.
#[test]
fn a_friend_two_copies_changed_is_found_by_what_either_noted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = ArcStore::open(&root.join("state/ouro.db")).unwrap();
    let merged = include_str!("../../ouro-core/tests/fixtures/merged-friend.jsonl");
    write(root, "friends/pat.json", merged);
    store.sync_memory_index(Some(root), 1).unwrap();
    for query in ["tea", "chess"] {
        let options = MemorySearchOptions {
            kinds: vec![KIND_FRIENDS.into()],
            limit: 5,
            now_ms: 1,
        };
        let hits = store.search_memory(query, &options).unwrap();
        assert_eq!(hits.len(), 1, "{query}: {hits:?}");
        assert_eq!(hits[0].id, "pat");
    }
}
