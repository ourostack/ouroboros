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
             CREATE TABLE inbound_journal (seq INTEGER PRIMARY KEY, idempotency_key, transport, payload, received_at_ms);
             CREATE TABLE side_effect_journal (attempted_at_ms, resolved_at_ms);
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
                ..MemorySearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(stem_hits.len(), 1, "{stem_hits:?}");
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
                ..MemorySearchOptions::default()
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
                ..MemorySearchOptions::default()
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
                ..MemorySearchOptions::default()
            },
        )
        .unwrap();
    assert_eq!(ranked.len(), 2, "{ranked:?}");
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
                    ..MemorySearchOptions::default()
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
            ..MemorySearchOptions::default()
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
            ..MemorySearchOptions::default()
        };
        store.search_memory(query, &options).unwrap()
    };

    // Nor does it take the place a model must leave for the newest entry.
    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: 1,
        now_ms,
        ..MemorySearchOptions::default()
    };
    let found = store
        .recall_candidates("gatefold", &[], None, &options, &|_| true)
        .unwrap();
    assert_eq!(found.hits[0].kind, KIND_FRIENDS);
    assert_eq!(found.hits[found.newest.unwrap()].id, "2026-12-21.md");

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
    // The oldest entry comes last of those with the word, before the lines that are only close.
    let note = all.iter().rfind(|hit| hit.found_as.is_none()).unwrap();
    assert_eq!(note.id, "friend-ari.md");
    assert_eq!(note.snippet, "- 2026-12-01: Ari named Gatefold");
    // A date filter judges the note by that line, not by the file's mtime.
    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: 25,
        now_ms,
        ..MemorySearchOptions::default()
    };
    let early = |hit: &ouro_arc::MemoryHit| hit.updated_at_ms < 1_796_200_000_000; // 2026-12-02
    let early = store.look_up(Some("gatefold"), &options, &early);
    assert_eq!(early.unwrap()[0].id, "friend-ari.md");

    // Entries that share only some of the words are not one subject.
    let loose = search("gatefold tea zebra", 25);
    assert!(loose.len() > 1 && loose.iter().all(|h| h.newer_entry.is_none()));
}

/// A diary with `day`'s lines among others, and what a search of it shows, best first.
fn recalled(day: &str, lines: &str, query: &str, also: &[&str]) -> Vec<ouro_arc::MemoryHit> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for other in 1..=9 {
        write(
            root,
            &format!("desk/_record/diary/2026-05-0{other}.md"),
            "Bought 14 eggs.\nWatered the beans.\nThe bus was late again, so the shop had shut.\nTomas rang about the van.\nSwept the yard.\n",
        );
    }
    write(root, &format!("desk/_record/diary/{day}.md"), lines);
    let now_ms = 1_781_006_400_000; // 2026-06-09T12:00:00Z
    let store = ArcStore::open_bundle(root).unwrap();
    store.sync_memory_index(Some(root), now_ms).unwrap();
    let options = MemorySearchOptions {
        kinds: Vec::new(),
        limit: 3,
        now_ms,
        ..MemorySearchOptions::default()
    };
    let also: Vec<String> = also.iter().map(|word| word.to_string()).collect();
    store
        .look_up_worded(Some(query), &also, &options, &|_| true)
        .unwrap()
}

#[test]
fn a_search_says_when_it_left_something_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for day in 1..=6 {
        write(
            root,
            &format!("desk/_record/diary/2026-05-0{day}.md"),
            &format!("The dog came back.\nShe is allergic to food number {day}.\n"),
        );
    }
    write(root, "desk/_record/diary/2026-04-01.md", "Album one.\n");
    write(root, "desk/_record/diary/2026-04-02.md", "Album two.\n");
    let now_ms = 1_781_006_400_000; // 2026-06-09T12:00:00Z
    let store = ArcStore::open_bundle(root).unwrap();
    store.sync_memory_index(Some(root), now_ms).unwrap();
    let search = |query: &str, limit| {
        let options = MemorySearchOptions {
            kinds: Vec::new(),
            limit,
            now_ms,
            ..MemorySearchOptions::default()
        };
        store
            .recall_closest(query, &[], &options, &|_| true)
            .unwrap()
    };
    // Six days, and warnings take the places left over.
    let ten = search("dog", 10);
    assert_eq!((ten.hits.len(), ten.more), (10, true), "{:?}", ten.hits);
    let all = search("dog", 12);
    assert_eq!((all.hits.len(), all.more), (12, false), "{:?}", all.hits);
    // The start of a word counts too.
    assert!(search("alb", 1).more);
    assert!(!search("alb", 2).more);
}

#[test]
fn a_date_written_another_way_is_found() {
    for (day, line, query) in [
        ("2026-06-02", "Pip's exam is on the 14th.", "14 June"),
        ("2026-06-02", "Exam moved to 14/06, same hall.", "June 14"),
        ("2026-06-08", "The exam is on Sunday.", "14 June"),
        ("2026-06-08", "On Sunday Pip fell.", "7 June"),
        ("2026-06-02", "El examen es el 14 de junio.", "14 June"),
        ("2026-06-02", "המבחן ב-14 ביוני.", "14 June"),
    ] {
        let hits = recalled(day, &format!("Mended the gate.\n{line}\n"), query, &[]);
        assert!(hits[0].snippet.ends_with(line), "{query}: {hits:?}");
        assert_eq!(hits[0].found_as, Some(ouro_arc::FoundAs::Close));
    }
}

#[test]
fn a_line_that_says_him_is_found_by_the_name() {
    let lines = "Oren came by the workshop.\nBringing him the spare key on Friday.\n";
    for query in ["Oren key", "Oren"] {
        let hits = recalled("2026-06-02", lines, query, &[]);
        let together = "Oren came by the workshop. / Bringing him the spare key on Friday.";
        assert!(
            hits.iter().any(|h| h.snippet == together),
            "{query}: {hits:?}"
        );
    }
}

#[test]
fn a_warning_about_somebody_comes_with_them() {
    let lines = "Oren wants his birthday lunch at noon.\nOren booked lunch for six.\nOren paid for lunch.\nOren is allergic to walnuts.\nOren's lunch is in the garden.\n";
    let hits = recalled("2026-06-02", lines, "Oren lunch", &[]);
    let warning = hits.iter().find(|hit| hit.snippet.contains("walnuts"));
    assert_eq!(warning.unwrap().found_as, Some(ouro_arc::FoundAs::Warning));
}

#[test]
fn a_long_warning_shows_what_it_warns_of() {
    let line = format!(
        "Oren lunch: {} He is allergic to walnuts.\n",
        "soup, bread, ".repeat(60)
    );
    let hits = recalled("2026-06-02", &line, "Oren lunch", &[]);
    assert!(hits[0].snippet.contains("allergic to walnuts"), "{hits:?}");
}

#[test]
fn an_ordinary_line_is_no_warning() {
    let lines =
        "Marta trae la cena.\nEl perro tiene miedo a los truenos.\nMarta canta en el coro.\n";
    let hits = recalled("2026-06-02", lines, "Marta", &[]);
    let warning = |hit: &ouro_arc::MemoryHit| hit.found_as == Some(ouro_arc::FoundAs::Warning);
    assert!(!hits.iter().any(warning), "{hits:?}");
}

#[test]
fn every_line_that_has_the_words_can_be_shown() {
    let lines = "Boiler fixed by Tomas, two hundred.\nBoiler man left his hat.\n";
    let hits = recalled("2026-06-02", lines, "boiler fixed", &[]);
    assert!(
        hits.iter().any(|h| h.snippet.contains("two hundred")),
        "{hits:?}"
    );
    let stemmed = recalled(
        "2026-06-02",
        "Oren connected the pump.\n",
        "connection",
        &[],
    );
    assert!(stemmed[0].snippet.contains("connected the pump"));
}

#[test]
fn a_warning_in_spanish_or_hebrew_comes_with_them_too() {
    for (lines, query, warning) in [
        (
            "Marta trae la cena.\nMarta es alérgica al marisco.\n",
            "Marta cena",
            "marisco",
        ),
        (
            "דנה מביאה ארוחת ערב.\nדנה אלרגית לבוטנים.\n",
            "דנה ארוחת",
            "לבוטנים",
        ),
    ] {
        let hits = recalled("2026-06-02", lines, query, &[]);
        let found = hits.iter().find(|hit| hit.snippet.contains(warning));
        assert_eq!(found.unwrap().found_as, Some(ouro_arc::FoundAs::Warning));
    }
}

#[test]
fn words_offered_beside_the_query_find_what_was_written_in_others() {
    let lines = "Mended the gate.\nHer inhaler lives in the blue rucksack.\n";
    let found = |also: &[&str]| {
        recalled("2026-06-02", lines, "Noa asthma", also)
            .iter()
            .any(|hit| hit.snippet.contains("inhaler"))
    };
    assert!(!found(&[]));
    assert!(found(&["puffer", "inhaler"]));
}

#[test]
fn the_same_words_still_find_what_they_found() {
    let lines = "Oren's boiler is fixed.\nOren is allergic to walnuts.\n";
    let hits = recalled("2026-06-02", lines, "boiler fixed", &["heating", "yard"]);
    assert!(hits[0].snippet.ends_with("Oren's boiler is fixed."));
    assert_eq!(hits[0].found_as, None);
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
            ..MemorySearchOptions::default()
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
            ..MemorySearchOptions::default()
        };
        let hits = store.search_memory(query, &options).unwrap();
        assert_eq!(hits.len(), 1, "{query}: {hits:?}");
        assert_eq!(hits[0].id, "pat");
    }
}

// Made up: these open nothing.
const PASSPHRASE: &str = "zebra quartz 77-kelp";
const PIECES: &[&str] = &["zeb", "bra", "qua", "rtz", "77", "kel", "elp"];

fn knows_the_passphrase() -> ouro_core::redact::SecretRedactor {
    let redactor = ouro_core::redact::SecretRedactor::new();
    redactor.add_vault_value(PASSPHRASE);
    redactor
}

/// `length` characters of short words, which no cut leaves out.
fn words(length: usize) -> String {
    let at = |n| {
        if n % 5 == 4 && n + 1 < length {
            ' '
        } else {
            'x'
        }
    };
    (0..length).map(at).collect()
}

/// Every text a hit shows.
fn texts(hit: &ouro_arc::MemoryHit) -> Vec<&String> {
    let one = [&hit.title, &hit.snippet];
    let links = hit.friend_ids.iter().chain(&hit.people);
    let some = hit.status.iter().chain(&hit.due);
    one.into_iter().chain(some).chain(links).collect()
}

/// Each text is cut in every place a secret has, and the secret is saved only after the search.
#[test]
fn no_cut_shows_part_of_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    let redactor = knows_the_passphrase();
    // A long word is shown as `[...]`, so what is shown around it is not in the text as it stands.
    let long = "y".repeat(200) + " ";
    for (at, (spaced, long)) in [
        (PASSPHRASE, ""),
        ("zebra\n   quartz\t77-kelp", ""),
        (PASSPHRASE, long.as_str()),
    ]
    .iter()
    .enumerate()
    {
        let mut cut_inside = 0;
        for early in 0..=PASSPHRASE.len() + 4 {
            // A text that is cut at `limit` with `early` characters of the secret before it.
            let cut = |limit: usize| {
                let before = words(limit - early - 6 * usize::from(!long.is_empty()));
                format!("{long}{before} {spaced} and more")
            };
            let id = format!("cut-{at}-{early}");
            let body = json!({
                "title": cut(180),
                "status": cut(120),
                "dueAt": cut(64),
                "friendId": cut(120),
                "person": cut(120),
                "zz": format!("lantern {} and more", cut(290)),
            });
            store.put_record(KIND_OBLIGATIONS, &id, &body).unwrap();
            store.sync_memory_index(None, 0).unwrap();
            for query in [Some("lantern"), Some("lantern absent words"), None] {
                let only = |hit: &ouro_arc::MemoryHit| hit.id == id;
                let options = MemorySearchOptions::default();
                let mut hits = store.look_up(query, &options, &only).unwrap();
                assert_eq!(hits.len(), 1, "{query:?}");
                let raw = hits[0].clone();
                ouro_arc::hide_secrets(&mut hits, &redactor);
                assert_eq!((&hits[0].id, hits[0].open), (&raw.id, raw.open));
                assert_eq!(texts(&hits[0]).len(), texts(&raw).len());
                cut_inside += texts(&raw)
                    .iter()
                    .filter(|t| t.contains("zebra") && !t.contains("77-kelp"))
                    .filter(|t| long.is_empty() || t.contains("[...]"))
                    .count();
                for text in texts(&hits[0]) {
                    let text = text.replace("[REDACTED:vault]", "*");
                    let shown = PIECES.iter().find(|piece| text.contains(**piece));
                    assert_eq!(shown, None, "{query:?} {early}: {text}");
                }
            }
        }
        assert!(cut_inside >= 6, "{at}: {cut_inside}");
    }
}

#[test]
fn a_secret_wrapped_over_a_notes_lines_is_hidden_and_the_rest_reads_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("desk/_record/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("attic.md"),
        "# The zebra quartz\n77-kelp attic\n\
         - 2026-12-01: the lantern code is zebra\n  quartz 77-kelp, Jordan says\n\
         - 2026-12-02: Sam is the lantern bearer\n\
         umbrellas stay by the lantern [REDACTED:vault]\n",
    )
    .unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    store.sync_memory_index(Some(dir.path()), 0).unwrap();
    let options = MemorySearchOptions::default();
    let recalled = |query: &str| store.search_memory(query, &options).unwrap();
    let hidden = |query: &str| {
        let mut hits = recalled(query);
        ouro_arc::hide_secrets(&mut hits, &knows_the_passphrase());
        hits
    };

    for query in [
        "lantern code",
        "Jordan says",
        "umbrellas lantern",
        "REDACTED vault",
    ] {
        let (raw, hits) = (recalled(query), hidden(query));
        assert_eq!(raw.len(), hits.len());
        assert!(!hits.is_empty(), "{query}");
        for (raw, hit) in raw.iter().zip(&hits) {
            assert_eq!(hit.title, "The [REDACTED:vault]");
            assert_eq!(hit.updated_at_ms, raw.updated_at_ms);
            for piece in PIECES {
                assert!(!hit.snippet.contains(piece), "{query}: {}", hit.snippet);
            }
            if !PIECES.iter().any(|piece| raw.snippet.contains(piece)) {
                assert_eq!(hit.snippet, raw.snippet);
            }
        }
    }
    let code = hidden("lantern code");
    let line = "- 2026-12-01: the lantern code is [REDACTED:vault]";
    assert!(code.iter().any(|hit| hit.snippet == line), "{code:?}");

    // Nothing changes for whoever has no such secret.
    let mut hits = recalled("lantern code");
    ouro_arc::hide_secrets(&mut hits, &ouro_core::redact::SecretRedactor::new());
    for (hit, raw) in hits.iter().zip(recalled("lantern code")) {
        assert_eq!((&hit.title, &hit.snippet), (&raw.title, &raw.snippet));
    }
}

/// What a listing or search shows of the bundle in `root`, before and after its secrets are hidden.
fn before_and_after(
    root: &Path,
    kind: &str,
    query: Option<&str>,
    redactor: &ouro_core::redact::SecretRedactor,
) -> (ouro_arc::MemoryHit, ouro_arc::MemoryHit) {
    let store = ArcStore::open(&root.join("ouro.db")).unwrap();
    store.sync_memory_index(Some(root), 0).unwrap();
    let options = MemorySearchOptions {
        kinds: vec![kind.into()],
        ..MemorySearchOptions::default()
    };
    let mut hits = store.look_up(query, &options, &|_| true).unwrap();
    let raw = hits[0].clone();
    ouro_arc::hide_secrets(&mut hits, redactor);
    (raw, hits.swap_remove(0))
}

#[test]
fn no_cut_of_a_notes_text_shows_part_of_a_secret() {
    let key = format!("aws_secret_access_key =\n{}", "Zq7".repeat(13) + "Z");
    let redactor = knows_the_passphrase();
    redactor.add_vault_value("kettle-77");
    for (secret, query) in [
        (PASSPHRASE, None),
        (PASSPHRASE, Some("lantern")),
        // One that only shows once the lines are joined, and one that only shows on its line.
        (key.as_str(), None),
        ("Bearer\nAuthorization=Bearer Zq7Zq7Zq7Zq7Zq7", None),
        // A token over a line's end that starts with a saved secret.
        ("Bearer\nkettle-77.Zq7Zq7Zq7Zq7Zq7", None),
    ] {
        let (mut shown, mut cut_inside) = (0, 0);
        for length in (225..320).step_by(3) {
            let dir = tempfile::tempdir().unwrap();
            let text = format!("lantern {} {secret} and more\n", words(length));
            write(dir.path(), "desk/_record/notes/attic.md", &text);
            let (raw, hit) = before_and_after(dir.path(), KIND_NOTES, query, &redactor);
            let shows = |text| raw.snippet.contains(text);
            shown += usize::from(shows("zebra") || shows("Zq7"));
            cut_inside += usize::from(shows("zebra") && !shows("77-kelp"));
            for piece in PIECES.iter().chain(&["Zq7", "q7Z"]) {
                assert!(!hit.snippet.contains(piece), "{length}: {}", hit.snippet);
            }
        }
        assert!(shown > 0, "{secret} {query:?}");
        // The others are one word, which is shown whole or not at all.
        assert_eq!(cut_inside > 0, secret == PASSPHRASE, "{secret} {query:?}");
    }
}

#[test]
fn a_title_shows_no_part_of_a_secret() {
    let redactor = knows_the_passphrase();
    redactor.add_vault_value("#Kelp-quartz-77");
    redactor.add_vault_value("copper #kettle 31-moss");
    redactor.add_vault_value("Jordan-kettle-77");
    let long = format!("{} {PASSPHRASE}", words(165));
    let titled = |file: &str, text: &str| {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), file, text);
        let kind = match file.starts_with("friends/") {
            true => KIND_FRIENDS,
            false => KIND_NOTES,
        };
        // A word that only the title has makes the title the snippet.
        if file.contains("lantern") {
            let hit = before_and_after(dir.path(), kind, Some("lantern"), &redactor).1;
            let shown = PIECES.iter().find(|piece| hit.snippet.contains(**piece));
            assert_eq!(shown, None, "{}", hit.snippet);
        }
        before_and_after(dir.path(), kind, None, &redactor).1.title
    };
    let note = |text: &str| titled("desk/_record/notes/attic.md", text);
    assert_eq!(note("#Kelp-quartz-77\nlantern"), "[REDACTED:vault]");
    assert_eq!(note("copper\n#kettle 31-moss\nhi"), "[REDACTED:vault]");
    assert_eq!(note("# Attic\n#Kelp-quartz-77"), "Attic");
    assert_eq!(note("no heading: zebra quartz 77-kelp"), "attic");
    let file = titled(&format!("desk/_record/notes/{long}.md"), "lantern");
    assert_eq!(file, format!("{} [REDACTED:vault]...", words(165)));
    let (link, before) = ("y".repeat(100), words(160));
    let title = note(&format!("# {link} {before} {PASSPHRASE}"));
    assert_eq!(title, format!("[...] {before} [REDACTED:vault]..."));
    let named = format!("lantern {} {PASSPHRASE}", words(157));
    let file = titled(&format!("desk/_record/notes/{named}.md"), "the door sticks");
    let shown = format!("lantern {} [REDACTED:vault]...", words(157));
    assert_eq!(file, shown);
    // What a title says can be in a secret elsewhere.
    assert_eq!(note("# Kelp\n#Kelp-quartz-77"), "Kelp");
    let file = titled("desk/_record/notes/quartz.md", PASSPHRASE);
    assert_eq!(file, "quartz");
    for (name, title) in [
        (named.as_str(), shown.as_str()),
        ("zebra quartz 77-kelp\nJordan", "[REDACTED:vault] Jordan"),
        ("Jordan", "Jordan"),
    ] {
        let friend = json!({"id": "f-1", "name": name, "notes": "Jordan-kettle-77"}).to_string();
        assert_eq!(titled("friends/f-1.json", &friend), title);
    }
}

/// A name is cut again with its secret masked, and can come out shorter than it was.
/// The `、` ends a word without a space, and unlike a quote it can be in a Windows file name.
#[test]
fn a_name_that_is_cut_elsewhere_once_masked_shows_no_part_of_a_secret() {
    let shown = |file: &str, text: &str, secrets: &[&str]| {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &format!("desk/_record/notes/{file}.md"), text);
        let redactor = ouro_core::redact::SecretRedactor::new();
        secrets.iter().for_each(|s| redactor.add_vault_value(s));
        before_and_after(dir.path(), KIND_NOTES, None, &redactor).1
    };
    let piece = |letter: &str| letter.repeat(32);
    let (a, b, c, d) = (piece("a"), piece("b"), piece("c"), piece("d"));
    let secret = format!("{a}、{b}、{c}、tailpiece{d}");
    let file = format!("{secret} {} vaulttoy", "y".repeat(90));
    let hit = shown(&file, "tailpiece", &[&secret, "vaulttoy"]);
    assert!(!hit.title.contains("aaa"), "{}", hit.title);

    let secret = format!(
        "{}{}",
        format!("{}、", "a".repeat(40)).repeat(4),
        "b".repeat(20)
    );
    let hit = shown(&secret, "the door sticks", &[&secret]);
    assert!(!hit.title.contains("aaa"), "{}", hit.title);
}

/// The dots on the first line were written there; on the second they stand for a long word.
#[test]
fn a_line_that_reads_like_a_cut_one_does_not_show_its_secret() {
    let dir = tempfile::tempdir().unwrap();
    let (long, rest) = ("y".repeat(200), " xxxx".repeat(25));
    let line = |middle: &str| format!("lantern zebra {middle} quartz{rest}\n");
    let text = line("[...]") + &line(&long);
    write(dir.path(), "desk/_record/notes/attic.md", &text);
    let redactor = ouro_core::redact::SecretRedactor::new();
    redactor.add_vault_value(&format!("zebra {long} quartz"));
    let (raw, hit) = before_and_after(dir.path(), KIND_NOTES, Some("lantern"), &redactor);
    assert!(
        raw.snippet.contains("zebra [...] quartz"),
        "{}",
        raw.snippet
    );
    for piece in ["zebra", "quartz"] {
        assert!(!hit.snippet.contains(piece), "{}", hit.snippet);
    }
}

/// Joined into one line, the scheme's name hides the header's instead of the token.
#[test]
fn a_records_fields_hide_a_token_that_only_shows_on_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    let text = "lantern Bearer\nAuthorization=Bearer Zq7Zq7Zq7Zq7Zq7";
    let body = json!({"title": text, "status": text, "person": text});
    store.put_record(KIND_OBLIGATIONS, "lamp", &body).unwrap();
    store.sync_memory_index(None, 0).unwrap();
    for query in [Some("lantern"), None] {
        let options = MemorySearchOptions::default();
        let mut hits = store.look_up(query, &options, &|_| true).unwrap();
        assert!(texts(&hits[0]).iter().any(|text| text.contains("Zq7")));
        ouro_arc::hide_secrets(&mut hits, &knows_the_passphrase());
        for text in texts(&hits[0]) {
            assert!(!text.contains("Zq7"), "{text}");
        }
    }
}

#[test]
fn a_key_found_without_its_label_is_hidden() {
    let key = "Zq7".repeat(13) + "Z";
    let redactor = ouro_core::redact::SecretRedactor::new();
    for label in [
        "aws_secret_access_key =",
        "aws_secret_access_key = \"",
        "aws_secret_access_key = '",
        "aws_secret_access_key = ' \" ",
        "aws_secret_access_key = \"\n",
        "aws_secret_access_key = \"\n \t",
        "aws_secret_access_key = \"\n\"",
        "\"aws_secret_access_key\": \"",
        "aws_secret_access_key",
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "desk/_record/notes/attic.md",
            &format!("# Attic\n{label}\n{key}\nlantern stays here\n"),
        );
        let (raw, hit) = before_and_after(dir.path(), KIND_NOTES, Some("Zq7"), &redactor);
        assert!(raw.snippet.contains(&key), "{raw:?}");
        assert!(!hit.snippet.contains("Zq7"), "{label}: {hit:?}");
        assert!(hit.snippet.contains("[REDACTED:aws]"), "{label}: {hit:?}");
        let (raw, hit) = before_and_after(dir.path(), KIND_NOTES, Some("lantern"), &redactor);
        assert_eq!(texts(&raw), texts(&hit));
    }
}

#[test]
fn a_saved_secret_with_literal_left_out_marks_is_hidden() {
    for secret in [
        "[...] zebra quartz",
        "zebra [...] quartz",
        "zebra quartz [...]",
    ] {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "desk/_record/notes/attic.md",
            &format!("# Attic\nlantern {secret} stays here\n"),
        );
        let redactor = ouro_core::redact::SecretRedactor::new();
        redactor.add_vault_value(secret);
        for query in [Some("lantern"), None] {
            let (raw, hit) = before_and_after(dir.path(), KIND_NOTES, query, &redactor);
            assert!(raw.snippet.contains(secret), "{raw:?}");
            assert!(!hit.snippet.contains("zebra"), "{hit:?}");
            assert!(!hit.snippet.contains("quartz"), "{hit:?}");
            assert!(!hit.snippet.contains("[...]"), "{hit:?}");
            assert!(hit.snippet.contains("[REDACTED:vault]"), "{hit:?}");
        }
    }
}

#[test]
fn a_saved_secret_used_as_a_long_record_id_is_hidden_before_the_title_is_cut() {
    let id = format!("zebra {} quartz", "kelp ".repeat(40));
    let redactor = ouro_core::redact::SecretRedactor::new();
    redactor.add_vault_value(&id);
    redactor.add_vault_value("inert-vaulttoy");
    for value in ["ordinary", "inert-vaulttoy"] {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
        store
            .put_record(
                KIND_OBLIGATIONS,
                &id,
                &json!({"zz": format!("lantern {value}")}),
            )
            .unwrap();
        store.sync_memory_index(None, 0).unwrap();
        for query in [Some("lantern"), Some("zebra"), None] {
            let mut hits = store
                .look_up(query, &MemorySearchOptions::default(), &|_| true)
                .unwrap();
            assert_eq!(hits.len(), 1);
            let raw = hits[0].clone();
            assert!(raw.title.contains("zebra"), "{raw:?}");
            ouro_arc::hide_secrets(&mut hits, &redactor);
            assert_eq!(hits[0].id, id);
            assert_eq!(hits[0].score, raw.score);
            for text in texts(&hits[0]) {
                assert!(!text.contains("zebra"), "{value} {query:?}: {text}");
                assert!(!text.contains("kelp"), "{value} {query:?}: {text}");
                assert!(!text.contains("quartz"), "{value} {query:?}: {text}");
            }
        }
    }
}

#[test]
fn hiding_secrets_keeps_the_same_ranked_filtered_records_and_benign_text() {
    let dir = tempfile::tempdir().unwrap();
    let store = ArcStore::open(&dir.path().join("ouro.db")).unwrap();
    for (id, title, status) in [
        ("ordinary", "lantern [...] ordinary", "pending"),
        ("label", "lantern label:\nordinary", "pending"),
        ("secret", "lantern zebra [...] quartz", "pending"),
        ("closed", "lantern zebra [...] quartz", "done"),
    ] {
        store
            .put_record(
                KIND_OBLIGATIONS,
                id,
                &json!({"title": title, "status": status}),
            )
            .unwrap();
    }
    store.sync_memory_index(None, 0).unwrap();
    let redactor = ouro_core::redact::SecretRedactor::new();
    redactor.add_vault_value("zebra [...] quartz");
    let options = MemorySearchOptions::default();
    let mut hits = store
        .look_up(Some("lantern"), &options, &|hit| hit.open == Some(true))
        .unwrap();
    let raw = hits.clone();
    assert_eq!(hits.len(), 3);
    ouro_arc::hide_secrets(&mut hits, &redactor);
    for (raw, hit) in raw.iter().zip(&hits) {
        assert_eq!(
            (&raw.kind, &raw.id, raw.score, raw.updated_at_ms, raw.open),
            (&hit.kind, &hit.id, hit.score, hit.updated_at_ms, hit.open)
        );
        if hit.id != "secret" {
            assert_eq!(
                serde_json::to_value(raw).unwrap(),
                serde_json::to_value(hit).unwrap()
            );
        }
    }
}
