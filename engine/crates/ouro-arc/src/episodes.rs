//! Episodes: what happened, in v1's `EpisodeRecord` shape, each memory stored once.
//!
//! v1 writes `arc/episodes/<id>.json` as `{id, timestamp, kind, summary, whyItMattered,
//! relatedEntities, salience, meta?}`. [`EpisodeRecord`] is that shape plus `friendIds` (which
//! recall links friends on), and it keeps every field it does not know, so both engines read each
//! other's episodes and rewriting one never drops what another writer added.
//!
//! An episode that reflection distilled records where it came from in `meta`: the session, the
//! turns it covers (numbered as in the session) and a fingerprint of their content
//! ([`EpisodeOrigin`]). [`ArcStore::remember_episode`] stores such an episode only when no episode
//! already holds that content or any of those turns, checking and writing in one transaction, so
//! running reflection again, or twice at once, never stores the same memory twice.

use crate::error::{ArcError, Result};
use crate::schedule::parse_iso8601_utc_ms;
use crate::store::{ArcStore, KIND_EPISODES, Record};
use crate::util::{from_i64, to_i64, validate_id};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// v1's episode kinds (`EpisodeKind`).
pub const EPISODE_KINDS: [&str; 6] = [
    "obligation_shift",
    "coding_milestone",
    "bridge_event",
    "care_event",
    "tempo_shift",
    "turning_point",
];

/// v1's salience levels, least first.
pub const SALIENCE_LEVELS: [&str; 4] = ["low", "medium", "high", "critical"];

/// One episode as v1 and v2 both store it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeRecord {
    #[serde(default)]
    pub id: String,
    /// When it happened, ISO-8601 UTC (`2026-12-10T15:04:00Z`). v1 sorts episodes by it.
    #[serde(default)]
    pub timestamp: String,
    /// One of [`EPISODE_KINDS`].
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub why_it_mattered: String,
    /// Who and what it involved: friend ids where known, otherwise names as written.
    #[serde(default)]
    pub related_entities: Vec<String>,
    /// One of [`SALIENCE_LEVELS`].
    #[serde(default)]
    pub salience: String,
    /// Friends it involved, by exact friend id: what recall and friend context link on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub friend_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub meta: Map<String, Value>,
    /// Fields this build does not know, kept as written.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Where a reflected episode came from, as its `meta` records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeOrigin {
    /// `meta.sessionId`.
    pub session_id: String,
    /// `meta.span.firstTurn`: the first turn covered, numbered as in the session.
    pub first_turn: u64,
    /// `meta.span.lastTurn`: the last turn covered, inclusive.
    pub last_turn: u64,
    /// `meta.fingerprint`: SHA-256 (hex) of the covered messages' content.
    pub fingerprint: String,
}

impl EpisodeOrigin {
    /// Whether this episode covers any turn in `first..=last`.
    pub fn overlaps(&self, first: u64, last: u64) -> bool {
        self.first_turn <= last && first <= self.last_turn
    }
}

impl EpisodeRecord {
    /// `meta.sessionId`, when set. Reflected episodes and hand-recorded ones both carry it.
    pub fn session_id(&self) -> Option<&str> {
        self.meta
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    /// The reflection origin, when `meta` carries a complete and consistent one.
    pub fn origin(&self) -> Option<EpisodeOrigin> {
        let span = self.meta.get("span")?.as_object()?;
        let first_turn = span.get("firstTurn")?.as_u64()?;
        let last_turn = span.get("lastTurn")?.as_u64()?;
        let fingerprint = self
            .meta
            .get("fingerprint")?
            .as_str()
            .filter(|f| !f.is_empty())?;
        (first_turn <= last_turn).then(|| EpisodeOrigin {
            session_id: self.session_id().unwrap_or_default().to_string(),
            first_turn,
            last_turn,
            fingerprint: fingerprint.to_string(),
        })
    }

    /// Writes `origin` into `meta` (`sessionId`, `span.firstTurn`, `span.lastTurn`,
    /// `fingerprint`), keeping every other key, the span's own timestamps included.
    pub fn set_origin(&mut self, origin: &EpisodeOrigin) {
        self.meta
            .insert("sessionId".into(), Value::from(origin.session_id.clone()));
        let span = self.meta.entry("span").or_insert(Value::Null);
        let mut fields = match span.take() {
            Value::Object(fields) => fields,
            _ => Map::new(),
        };
        fields.insert("firstTurn".into(), Value::from(origin.first_turn));
        fields.insert("lastTurn".into(), Value::from(origin.last_turn));
        *span = Value::Object(fields);
        self.meta.insert(
            "fingerprint".into(),
            Value::from(origin.fingerprint.clone()),
        );
    }
}

/// Why [`ArcStore::remember_episode`] stored nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateReason {
    /// An episode with this id is already stored.
    SameId,
    /// A stored episode has the same content fingerprint.
    SameContent,
    /// A stored episode of the same session already covers one of these turns.
    OverlappingTurns,
}

/// What [`ArcStore::remember_episode`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberOutcome {
    /// Stored as a new episode at generation 1.
    Stored { id: String },
    /// Nothing stored: `existing_id` already holds this memory.
    Duplicate {
        existing_id: String,
        reason: DuplicateReason,
    },
}

fn invalid(detail: String) -> ArcError {
    ArcError::Invalid {
        what: "reflected episode",
        detail,
    }
}

/// The origin of an episode `remember_episode` may store, or why it may not.
fn reflected_origin(episode: &EpisodeRecord) -> Result<EpisodeOrigin> {
    validate_id("episode id", &episode.id)?;
    let origin = episode.origin().ok_or_else(|| {
        invalid(format!(
            "`{}` has no complete meta.span and meta.fingerprint; remember_episode keeps \
             reflected episodes, and put_record keeps hand-written ones",
            episode.id
        ))
    })?;
    if origin.session_id.is_empty() {
        return Err(invalid(format!("`{}` has no meta.sessionId", episode.id)));
    }
    if !EPISODE_KINDS.contains(&episode.kind.as_str()) {
        return Err(invalid(format!(
            "kind `{}` is not one of {}",
            episode.kind,
            EPISODE_KINDS.join(", ")
        )));
    }
    if !SALIENCE_LEVELS.contains(&episode.salience.as_str()) {
        return Err(invalid(format!(
            "salience `{}` is not one of {}",
            episode.salience,
            SALIENCE_LEVELS.join(", ")
        )));
    }
    if episode.summary.trim().is_empty() {
        return Err(invalid(format!("`{}` has an empty summary", episode.id)));
    }
    parse_iso8601_utc_ms(&episode.timestamp)?;
    Ok(origin)
}

fn parse_episode(id: String, generation: i64, body: &str) -> Result<Record<EpisodeRecord>> {
    let mut episode: EpisodeRecord =
        serde_json::from_str(body).map_err(|e| ArcError::CorruptRow {
            table: "episodes".into(),
            id: id.clone(),
            detail: e.to_string(),
        })?;
    if episode.id.is_empty() {
        episode.id = id.clone();
    }
    Ok(Record {
        generation: from_i64(generation, "episodes", &id, "generation")?,
        id,
        body: episode,
    })
}

impl ArcStore {
    /// Stores a reflected episode unless an episode already holds it: one with the same id, one
    /// with the same content fingerprint, or one from the same session covering any of the same
    /// turns. The checks and the write run in one transaction, so two reflections racing over
    /// the same turns store one episode between them.
    ///
    /// Fails fast, storing nothing, when the episode is not a complete reflected episode: no
    /// `meta.sessionId`, `meta.span` or `meta.fingerprint`, a kind or salience v1 does not know,
    /// an empty summary or a timestamp that is not ISO-8601.
    pub fn remember_episode(&self, episode: &EpisodeRecord) -> Result<RememberOutcome> {
        let origin = reflected_origin(episode)?;
        let first = to_i64(origin.first_turn, "episode first turn")?;
        let last = to_i64(origin.last_turn, "episode last turn")?;
        let body = serde_json::to_value(episode)?;
        self.transaction(|tx| {
            let duplicate =
                |existing_id: String, reason: DuplicateReason| -> Result<RememberOutcome> {
                    Ok(RememberOutcome::Duplicate {
                        existing_id,
                        reason,
                    })
                };
            if tx.get_record(KIND_EPISODES, &episode.id)?.is_some() {
                return duplicate(episode.id.clone(), DuplicateReason::SameId);
            }
            let same_content: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT id FROM episodes \
                     WHERE json_extract(body, '$.meta.fingerprint') = ?1 ORDER BY id LIMIT 1",
                    params![origin.fingerprint],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(existing_id) = same_content {
                return duplicate(existing_id, DuplicateReason::SameContent);
            }
            let overlapping: Option<String> = tx
                .conn()
                .query_row(
                    "SELECT id FROM episodes \
                     WHERE json_extract(body, '$.meta.sessionId') = ?1 \
                       AND json_extract(body, '$.meta.span.firstTurn') <= ?3 \
                       AND json_extract(body, '$.meta.span.lastTurn') >= ?2 \
                     ORDER BY id LIMIT 1",
                    params![origin.session_id, first, last],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(existing_id) = overlapping {
                return duplicate(existing_id, DuplicateReason::OverlappingTurns);
            }
            tx.put_record(KIND_EPISODES, &episode.id, &body)?;
            Ok(RememberOutcome::Stored {
                id: episode.id.clone(),
            })
        })
    }

    /// Every episode whose `meta.sessionId` is `session_id`, reflected or recorded by hand: in
    /// turn order (hand-recorded ones, which cover no turns, first), then by id. Reflection
    /// reads these to skip turns the session's episodes already cover.
    pub fn session_episodes(&self, session_id: &str) -> Result<Vec<Record<EpisodeRecord>>> {
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT id, generation, body FROM episodes \
                 WHERE json_extract(body, '$.meta.sessionId') = ?1 \
                 ORDER BY json_extract(body, '$.meta.span.firstTurn'), id",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|(id, generation, body)| parse_episode(id, generation, &body))
                .collect()
        })
    }

    /// The `limit` newest episodes by `timestamp`, newest first (ties by id, descending).
    pub fn recent_episodes(&self, limit: usize) -> Result<Vec<Record<EpisodeRecord>>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT id, generation, body FROM episodes \
                 ORDER BY json_extract(body, '$.timestamp') DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|(id, generation, body)| parse_episode(id, generation, &body))
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, ArcStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open(&dir.path().join("state").join("ouro.db")).unwrap();
        (dir, store)
    }

    fn reflected(
        id: &str,
        session: &str,
        first: u64,
        last: u64,
        fingerprint: &str,
    ) -> EpisodeRecord {
        let mut episode = EpisodeRecord {
            id: id.into(),
            timestamp: "2026-12-10T15:04:00Z".into(),
            kind: "turning_point".into(),
            summary: format!("summary of {id}"),
            why_it_mattered: "it mattered".into(),
            related_entities: vec!["friend-sam".into()],
            salience: "medium".into(),
            friend_ids: vec!["friend-sam".into()],
            ..EpisodeRecord::default()
        };
        episode.meta.insert("source".into(), json!("reflection"));
        episode.set_origin(&EpisodeOrigin {
            session_id: session.into(),
            first_turn: first,
            last_turn: last,
            fingerprint: fingerprint.into(),
        });
        episode
    }

    #[test]
    fn v1_episodes_round_trip_with_unknown_fields_kept() {
        let v1 = json!({
            "id": "ep-1765000000000-ab12cd34",
            "timestamp": "2026-12-01T09:00:00.000Z",
            "kind": "care_event",
            "summary": "Checked in after the move",
            "whyItMattered": "a promise kept",
            "relatedEntities": ["friend-sam"],
            "salience": "high",
            "meta": {"source": "v1", "nested": {"a": 1}},
            "futureField": {"kept": true}
        });
        let episode: EpisodeRecord = serde_json::from_value(v1.clone()).unwrap();
        assert_eq!(episode.kind, "care_event");
        assert_eq!(episode.why_it_mattered, "a promise kept");
        assert_eq!(
            episode.extra.get("futureField"),
            Some(&json!({"kept": true}))
        );
        assert_eq!(serde_json::to_value(&episode).unwrap(), v1);
        assert_eq!(episode.origin(), None);
        assert_eq!(episode.session_id(), None);

        // The eval fixture's minimal shape reads too.
        let minimal: EpisodeRecord =
            serde_json::from_value(json!({"id": "ep-001", "summary": "s"})).unwrap();
        assert_eq!(minimal.summary, "s");
        assert!(minimal.related_entities.is_empty());
    }

    #[test]
    fn a_remembered_episode_is_recalled_with_its_friend() {
        let (_dir, store) = store();
        let mut episode = reflected("ep-1", "s-1", 1, 2, "fp-1");
        episode.summary = "Planned the kayak trip with Sam".into();
        store.remember_episode(&episode).unwrap();
        let now = parse_iso8601_utc_ms("2026-12-11T00:00:00Z").unwrap();
        store.sync_memory_index(None, now).unwrap();
        let options = crate::MemorySearchOptions {
            kinds: vec![KIND_EPISODES.into()],
            limit: 5,
            now_ms: now,
        };
        let with_sam = |hit: &crate::MemoryHit| hit.friend_ids.iter().any(|f| f == "friend-sam");
        // Ranked by its words, or listed newest first: either way it is Sam's.
        for query in [Some("kayak trip"), None] {
            let hits = store.recall_memory(query, &options, &with_sam).unwrap();
            assert_eq!(hits.len(), 1, "{query:?}");
            assert_eq!(hits[0].id, "ep-1");
            assert_eq!(hits[0].title, "Planned the kayak trip with Sam");
            assert_eq!(hits[0].people, ["friend-sam"]);
        }
    }

    #[test]
    fn set_origin_keeps_other_meta_and_span_timestamps() {
        let mut episode = EpisodeRecord::default();
        episode.meta.insert(
            "span".into(),
            json!({"startedAt": "2026-12-10T15:00:00Z", "endedAt": "2026-12-10T15:04:00Z"}),
        );
        episode
            .meta
            .insert("reflection".into(), json!({"extractor": "deterministic"}));
        let origin = EpisodeOrigin {
            session_id: "s-1".into(),
            first_turn: 4,
            last_turn: 9,
            fingerprint: "f".repeat(64),
        };
        episode.set_origin(&origin);
        assert_eq!(episode.origin(), Some(origin.clone()));
        assert_eq!(
            episode.meta["span"]["startedAt"],
            json!("2026-12-10T15:00:00Z")
        );
        assert_eq!(
            episode.meta["reflection"]["extractor"],
            json!("deterministic")
        );
        assert!(origin.overlaps(9, 12) && origin.overlaps(0, 4) && !origin.overlaps(10, 12));

        // A span that is not an object is replaced; a reversed span is no origin at all.
        episode.meta.insert("span".into(), json!("garbage"));
        episode.set_origin(&origin);
        assert_eq!(episode.origin(), Some(origin));
        episode
            .meta
            .insert("span".into(), json!({"firstTurn": 5, "lastTurn": 2}));
        assert_eq!(episode.origin(), None);
    }

    #[test]
    fn remember_stores_once_by_id_content_and_turns() {
        let (_dir, store) = store();
        let first = reflected("ep-a", "s-1", 0, 9, "fp-a");
        assert_eq!(
            store.remember_episode(&first).unwrap(),
            RememberOutcome::Stored { id: "ep-a".into() }
        );
        let duplicate = |existing: &str, reason| RememberOutcome::Duplicate {
            existing_id: existing.into(),
            reason,
        };
        // The same episode again.
        assert_eq!(
            store.remember_episode(&first).unwrap(),
            duplicate("ep-a", DuplicateReason::SameId)
        );
        // The same content under another id and other turns (a re-numbered session).
        assert_eq!(
            store
                .remember_episode(&reflected("ep-b", "s-1", 40, 49, "fp-a"))
                .unwrap(),
            duplicate("ep-a", DuplicateReason::SameContent)
        );
        // Other content over turns the session's episode already covers.
        assert_eq!(
            store
                .remember_episode(&reflected("ep-c", "s-1", 9, 12, "fp-c"))
                .unwrap(),
            duplicate("ep-a", DuplicateReason::OverlappingTurns)
        );
        // The next turns of the same session, and the same turns of another session, are new.
        for (id, session, a, b) in [("ep-d", "s-1", 10, 12), ("ep-e", "s-2", 0, 9)] {
            assert_eq!(
                store
                    .remember_episode(&reflected(id, session, a, b, &format!("fp-{id}")))
                    .unwrap(),
                RememberOutcome::Stored { id: id.into() }
            );
        }
        assert_eq!(store.list(KIND_EPISODES).unwrap().len(), 3);
    }

    #[test]
    fn remember_refuses_incomplete_or_unknown_shapes_and_stores_nothing() {
        let (_dir, store) = store();
        let good = reflected("ep-a", "s-1", 0, 3, "fp-a");
        let mut cases: Vec<(EpisodeRecord, &str)> = Vec::new();
        let mut no_origin = good.clone();
        no_origin.meta.remove("fingerprint");
        cases.push((no_origin, "meta.fingerprint"));
        let mut no_session = good.clone();
        no_session.meta.remove("sessionId");
        cases.push((no_session, "meta.sessionId"));
        let mut kind = good.clone();
        kind.kind = "milestone".into();
        cases.push((kind, "kind `milestone`"));
        let mut salience = good.clone();
        salience.salience = "huge".into();
        cases.push((salience, "salience `huge`"));
        let mut summary = good.clone();
        summary.summary = "  ".into();
        cases.push((summary, "empty summary"));
        let mut timestamp = good.clone();
        timestamp.timestamp = "yesterday".into();
        cases.push((timestamp, "ISO-8601"));
        let mut id = good.clone();
        id.id = "../escape".into();
        cases.push((id, "episode id"));
        for (episode, needle) in cases {
            let err = store.remember_episode(&episode).unwrap_err().to_string();
            assert!(err.contains(needle), "{err} should mention {needle}");
        }
        assert!(store.list(KIND_EPISODES).unwrap().is_empty());
    }

    #[test]
    fn session_and_recent_listings_are_ordered_and_bounded() {
        let (_dir, store) = store();
        let mut later = reflected("ep-later", "s-1", 10, 19, "fp-2");
        later.timestamp = "2026-12-11T08:00:00Z".into();
        store.remember_episode(&later).unwrap();
        store
            .remember_episode(&reflected("ep-earlier", "s-1", 0, 9, "fp-1"))
            .unwrap();
        store
            .remember_episode(&reflected("ep-other", "s-2", 0, 9, "fp-3"))
            .unwrap();
        // A hand-recorded episode of the same session covers no turns and blocks none.
        store
            .put_record(
                KIND_EPISODES,
                "ep-hand",
                &json!({"id": "ep-hand", "timestamp": "2026-12-09T08:00:00Z",
                        "summary": "recorded by hand", "meta": {"sessionId": "s-1"}}),
            )
            .unwrap();

        let ids = |records: Vec<Record<EpisodeRecord>>| {
            records.into_iter().map(|r| r.id).collect::<Vec<_>>()
        };
        assert_eq!(
            ids(store.session_episodes("s-1").unwrap()),
            ["ep-hand", "ep-earlier", "ep-later"]
        );
        assert!(store.session_episodes("s-none").unwrap().is_empty());
        assert_eq!(
            ids(store.recent_episodes(2).unwrap()),
            ["ep-later", "ep-other"]
        );
        assert_eq!(store.recent_episodes(10).unwrap().len(), 4);

        // A body missing its id takes the row's id; a body of the wrong shape is reported.
        store
            .put_record(
                KIND_EPISODES,
                "ep-noid",
                &json!({"summary": "x", "meta": {"sessionId": "s-3"}}),
            )
            .unwrap();
        assert_eq!(store.session_episodes("s-3").unwrap()[0].body.id, "ep-noid");
        store
            .put_record(
                KIND_EPISODES,
                "ep-bad",
                &json!({"summary": 7, "meta": {"sessionId": "s-4"}}),
            )
            .unwrap();
        assert!(matches!(
            store.session_episodes("s-4").unwrap_err(),
            ArcError::CorruptRow { .. }
        ));
    }

    #[test]
    fn a_damaged_episodes_table_fails_loudly_and_stores_nothing() {
        let (_dir, store) = store();
        let raw = |sql: &str| {
            store
                .transaction(|tx| Ok(tx.conn().execute_batch(sql)?))
                .unwrap();
        };
        // A row whose generation is not a number cannot be read back.
        raw("INSERT INTO episodes (id, body, generation) \
             VALUES ('ep-x', '{\"meta\":{\"sessionId\":\"s-1\"}}', 'two')");
        assert!(store.session_episodes("s-1").is_err());
        assert!(store.recent_episodes(5).is_err());

        // A body that is not JSON (written past the table's check) stops a new episode.
        raw("PRAGMA ignore_check_constraints = ON; \
             UPDATE episodes SET body = 'not json', generation = 1 WHERE id = 'ep-x'; \
             PRAGMA ignore_check_constraints = OFF;");
        let episode = reflected("ep-new", "s-1", 1, 2, "fp-new");
        assert!(store.remember_episode(&episode).is_err());
        assert!(store.get_record(KIND_EPISODES, "ep-new").unwrap().is_none());

        // No table at all: reading says so.
        raw("DROP TABLE episodes");
        assert!(store.session_episodes("s-1").is_err());
        assert!(store.recent_episodes(5).is_err());
    }
}
