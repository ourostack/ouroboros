//! A step left for review is local to this daemon, never an approval or a synced instruction. Each
//! one gets a Family turn of its own, once, as a one-shot task that holds the request's id and none
//! of its words.

use crate::store::Tx;
use crate::util::sha256_hex;
use crate::{ArcStore, KIND_SCHEDULED_TASKS, Result, ScheduledTask};
use ouro_core::Trust;
use ouro_core::family_review::ReviewTurn;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct FamilyRequest {
    pub session: String,
    pub trust: Trust,
    pub step: String,
    pub why: String,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_session: Option<TargetSession>,
    pub at_ms: u64,
}

/// What the requester reported, separate from the session and time of the request itself.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSession {
    pub title: Option<String>,
    pub session_id: Option<String>,
    pub machine: Option<String>,
    pub last_activity: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FamilyDecision {
    Done,
    Declined { reason: String },
}

#[derive(Deserialize)]
pub struct FamilyReview {
    pub request: FamilyRequest,
    pub decision: Option<FamilyDecision>,
    /// Why Family left it pending: who has it, or what it waits for.
    pub waiting: Option<String>,
}

/// An undecided request, without its lower-trust words.
pub struct PendingFamilyRequest {
    pub id: String,
    pub at_ms: u64,
    pub waiting: Option<String>,
    /// Where the turn started for it stands, as far as its task shows.
    pub turn: ReviewTurn,
}

const TASK_PREFIX: &str = "family-request-";

/// The one-shot task whose turn reviews request `id`.
pub fn family_review_task(id: &str) -> String {
    format!("{TASK_PREFIX}{id}")
}

/// Whether task `id` reviews a request held in this store. Only this machine has the request, so
/// only this machine can run the task.
pub(crate) fn reviews_request(tx: &Tx<'_>, id: &str) -> Result<bool> {
    let Some(request) = id.strip_prefix(TASK_PREFIX) else {
        return Ok(false);
    };
    Ok(tx.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = 'family_request:' || ?1)",
        [request],
        |r| r.get(0),
    )?)
}

/// Stops a review that hasn't begun. One already running ends by itself.
fn cancel_unstarted_review(tx: &Tx<'_>, id: &str) -> Result<()> {
    let task = family_review_task(id);
    if let Some(rec) = tx.get_record(KIND_SCHEDULED_TASKS, &task)?
        && rec.body["status"] == "active"
    {
        crate::schedule::cancel_task(tx, &task)?;
    }
    Ok(())
}

impl ArcStore {
    /// Whether scheduled task `id` is the review of a request left on this machine.
    pub fn reviews_family_request(&self, id: &str) -> bool {
        id.starts_with(TASK_PREFIX)
            && self
                .read_transaction(|tx| reviews_request(tx, id))
                .unwrap_or(true)
    }

    /// Retain the original evidence and any decision even if the caller retries after a restart.
    pub fn leave_family_request(&self, request: &FamilyRequest) -> Result<String> {
        let id = sha256_hex(&serde_json::to_vec(&(
            &request.session,
            request.trust,
            &request.step,
        ))?);
        self.lock_conn().execute(
            "INSERT INTO runtime_blobs (key, body)
             VALUES ('family_request:' || ?1, json_object('request', json(?2), 'machine',
                 (SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'machine')))
             ON CONFLICT(key) DO NOTHING",
            params![id, serde_json::to_string(request)?],
        )?;
        Ok(id)
    }

    /// Oldest first. Only opaque ids go on the board. Read the lower-trust text separately, by id.
    pub fn pending_family_requests(&self) -> Result<Vec<PendingFamilyRequest>> {
        let elsewhere = self.elsewhere();
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT substr(b.key, length('family_request:') + 1),
                     json_extract(b.body, '$.request.at_ms'), json_extract(b.body, '$.waiting'),
                     json_extract(b.body, '$.review_started_at_ms'),
                     json_extract(t.body, '$.status'), json_extract(t.body, '$.machine_id'),
                     json_extract(b.body, '$.machine'), json_extract(t.body, '$.last_run_ms')
                 FROM runtime_blobs b LEFT JOIN scheduled_tasks t
                     ON t.id = ?1 || substr(b.key, length('family_request:') + 1)
                 WHERE b.key GLOB 'family_request:*' AND json_type(b.body, '$.decision') IS NULL
                 ORDER BY 2, 1",
            )?;
            let rows = stmt.query_map([TASK_PREFIX], |r| {
                let started: Option<u64> = r.get(3)?;
                let status: Option<String> = r.get(4)?;
                let machine: Option<String> = r.get(5)?;
                let left_on: Option<String> = r.get(6)?;
                let last_run: Option<u64> = r.get(7)?;
                let turn = match status.as_deref() {
                    _ if started.is_none() && elsewhere(left_on.as_deref()) => {
                        ReviewTurn::Elsewhere
                    }
                    _ if started.is_none() => ReviewTurn::Ahead,
                    Some("active" | "running") if elsewhere(machine.as_deref()) => {
                        ReviewTurn::Elsewhere
                    }
                    Some("active" | "running") => ReviewTurn::Ahead,
                    Some("cancelled") if last_run.is_none() => ReviewTurn::Cancelled,
                    _ => ReviewTurn::Ended,
                };
                Ok(PendingFamilyRequest {
                    id: r.get(0)?,
                    at_ms: r.get(1)?,
                    waiting: r.get(2)?,
                    turn,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Saves the task `make` builds for each request that never had one, with the mark that it has,
    /// so a crash or a retry can't give a request a second turn. A copy of this database on another
    /// machine starts none for what was left here. A turn that failed after its request was settled
    /// or given a reason to wait isn't tried again. Answers how many it saved.
    pub fn start_family_reviews(
        &self,
        now_ms: u64,
        make: impl Fn(&str) -> ScheduledTask,
    ) -> Result<usize> {
        const UNSTARTED: &str = "SELECT substr(key, length('family_request:') + 1),
                 json_extract(body, '$.machine')
             FROM runtime_blobs WHERE key GLOB 'family_request:*'
                 AND json_type(body, '$.decision') IS NULL AND json_type(body, '$.waiting') IS NULL
                 AND json_type(body, '$.review_started_at_ms') IS NULL
             ORDER BY json_extract(body, '$.request.at_ms'), key";
        const OVER: &str = "SELECT substr(b.key, length('family_request:') + 1)
             FROM scheduled_tasks t JOIN runtime_blobs b
                 ON b.key = 'family_request:' || substr(t.id, length(?1) + 1)
             WHERE t.id GLOB ?1 || '*' AND json_extract(t.body, '$.status') = 'active'
                 AND (json_type(b.body, '$.decision') IS NOT NULL
                     OR json_type(b.body, '$.waiting') IS NOT NULL)";
        let over = self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(OVER)?;
            let ids = stmt.query_map([TASK_PREFIX], |r| r.get::<_, String>(0))?;
            Ok(ids.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        for id in over {
            self.transaction(|tx| cancel_unstarted_review(tx, &id))?;
        }
        let elsewhere = self.elsewhere();
        let unstarted = |tx: &Tx<'_>| -> Result<Vec<String>> {
            let mut stmt = tx.conn().prepare(UNSTARTED)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let rows = rows.collect::<rusqlite::Result<Vec<(String, Option<String>)>>>()?;
            let here = rows.into_iter().filter(|(_, m)| !elsewhere(m.as_deref()));
            Ok(here.map(|(id, _)| id).collect())
        };
        let mut started = 0;
        for id in self.read_transaction(unstarted)? {
            let task = make(&id);
            started += self.transaction(|tx| {
                let marked = tx.conn().execute(
                    "UPDATE runtime_blobs SET body = json_set(body, '$.review_started_at_ms', ?2),
                         generation = generation + 1
                     WHERE key = 'family_request:' || ?1
                         AND json_type(body, '$.decision') IS NULL
                         AND json_type(body, '$.waiting') IS NULL
                         AND json_type(body, '$.review_started_at_ms') IS NULL",
                    params![id, now_ms],
                )?;
                if marked == 1 {
                    tx.put_local_task(&task, None)?;
                }
                Ok(marked)
            })?;
        }
        Ok(started)
    }

    /// Says why an undecided request stays pending. `false` when it is already decided.
    pub fn hold_family_request(&self, id: &str, reason: &str) -> Result<bool> {
        self.transaction(|tx| {
            let held = tx.conn().execute(
                "UPDATE runtime_blobs SET body = json_set(body, '$.waiting', ?2),
                     generation = generation + 1
                 WHERE key = 'family_request:' || ?1 AND json_type(body, '$.decision') IS NULL",
                params![id, reason],
            )? == 1;
            if held {
                cancel_unstarted_review(tx, id)?;
            }
            Ok(held)
        })
    }

    pub fn family_request(&self, id: &str) -> Result<Option<FamilyReview>> {
        let body: Option<String> = self
            .lock_conn()
            .query_row(
                "SELECT body FROM runtime_blobs WHERE key = 'family_request:' || ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(body.as_deref().map(serde_json::from_str).transpose()?)
    }

    /// Only the first decision stands, even when two Family turns review the same step at once.
    pub fn decide_family_request(
        &self,
        id: &str,
        decision: &FamilyDecision,
        session: &str,
        at_ms: u64,
    ) -> Result<bool> {
        let decision = serde_json::to_string(decision)?;
        self.transaction(|tx| {
            let decided = tx.conn().execute(
                "UPDATE runtime_blobs SET body = json_set(body, '$.decision', json(?2),
                     '$.decided_by', ?3, '$.decided_at_ms', ?4), generation = generation + 1
                 WHERE key = 'family_request:' || ?1 AND json_type(body, '$.decision') IS NULL",
                params![id, decision, session, at_ms],
            )? == 1;
            if decided {
                cancel_unstarted_review(tx, id)?;
            }
            Ok(decided)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leave(arc: &ArcStore, step: &str) -> String {
        arc.leave_family_request(&FamilyRequest {
            session: "cli".into(),
            trust: Trust::Own,
            step: step.into(),
            why: "It repeats".into(),
            evidence: "The log".into(),
            target_session: None,
            at_ms: 1,
        })
        .unwrap()
    }

    fn start(arc: &ArcStore) -> usize {
        arc.start_family_reviews(2, |id| {
            let task = family_review_task(id);
            arc.wake_task(task, "Review".into(), "Review".into(), "family", 2)
        })
        .unwrap()
    }

    fn turn(arc: &ArcStore) -> ReviewTurn {
        arc.pending_family_requests().unwrap()[0].turn
    }

    #[test]
    fn a_started_review_stays_with_the_machine_that_started_it() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        arc.set_machine("first").unwrap();
        let id = leave(&arc, "Check the alert");
        assert_eq!((start(&arc), start(&arc)), (1, 0));
        assert_eq!(turn(&arc), ReviewTurn::Ahead);
        arc.set_machine("second").unwrap();
        let claim = || arc.claim_due_scheduled_task(3, "tick", false, &[]).unwrap();
        assert!(claim().is_none());
        assert_eq!(turn(&arc), ReviewTurn::Elsewhere);
        arc.set_machine("first").unwrap();
        assert_eq!(claim().unwrap().task.id, family_review_task(&id));
    }

    #[test]
    fn a_copied_request_starts_its_review_only_where_it_was_left() {
        for left_by_an_old_build in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let first = ArcStore::open(&dir.path().join("first.db")).unwrap();
            first.set_machine("first").unwrap();
            leave(&first, "Check the alert");
            if left_by_an_old_build {
                let forget = "UPDATE runtime_blobs SET body = json_remove(body, '$.machine')
                     WHERE key GLOB 'family_request:*'";
                first.lock_conn().execute(forget, []).unwrap();
            }
            let copy = dir.path().join("second.db");
            let into = copy.to_str().unwrap();
            first.lock_conn().execute("VACUUM INTO ?1", [into]).unwrap();
            let second = ArcStore::open(&copy).unwrap();
            second.set_machine("second").unwrap();
            assert_eq!(start(&second), 0);
            assert_eq!(turn(&second), ReviewTurn::Elsewhere);
            assert_eq!((start(&first), start(&first)), (1, 0));
            leave(&second, "Check the printer");
            assert_eq!((start(&second), start(&second)), (1, 0));
        }
    }

    #[test]
    fn a_review_cancelled_before_it_ran_is_not_one_that_ended() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let id = leave(&arc, "Check the alert");
        start(&arc);
        arc.cancel_scheduled_task(&family_review_task(&id)).unwrap();
        assert_eq!(turn(&arc), ReviewTurn::Cancelled);
        assert_eq!(start(&arc), 0);
    }
}
