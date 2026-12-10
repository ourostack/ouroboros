#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{
    ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_DIARY, KIND_EPISODES, KIND_FRIENDS, KIND_HABITS,
    KIND_INTENTIONS, KIND_NOTES, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, KIND_PACKETS,
    MemorySearchOptions, SCHEMA_VERSION, bundle_db_path,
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
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA user_version = 2;")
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
            KIND_COMMITMENTS,
            "com-1",
            &json!({"title": "Deliver weekly digest on Mondays"}),
        )
        .unwrap();
    store
        .put_record(
            KIND_INTENTIONS,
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
