//! A step left for review is local to this daemon, never an approval or a synced instruction. Each
//! one gets a Family turn of its own, once, as a one-shot task that holds the request's id and none
//! of its words.

use crate::store::Tx;
use crate::util::sha256_hex;
use crate::{ArcError, ArcStore, KIND_SCHEDULED_TASKS, Result, ScheduledTask};
use ouro_core::Trust;
use ouro_core::family_review::ReviewTurn;
use ouro_core::policy::{ApprovalCheckpoint, ApprovalDisposition};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, Deserialize)]
pub struct FamilyRequest {
    pub session: String,
    pub trust: Trust,
    pub step: String,
    pub why: String,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_session: Option<TargetSession>,
    /// The engine left it, because what was said in `session` could badly hurt somebody. Nobody
    /// in that chat is shown it, not even that it is there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub danger: bool,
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
    /// When `waiting` is a question the owner was asked.
    pub owner_asked_at_ms: Option<u64>,
    /// What a danger waited for before the turn that is due or running now.
    pub last_wait: Option<String>,
}

/// A question the owner was asked about a request and hasn't answered.
pub struct Unanswered {
    pub id: String,
    pub question: String,
    pub asked_at_ms: u64,
}

/// An undecided request, without its lower-trust words.
pub struct PendingFamilyRequest {
    pub id: String,
    pub at_ms: u64,
    pub waiting: Option<String>,
    /// Whether `waiting` is a question the owner was asked.
    pub owner_asked: bool,
    /// Where the turn started for it stands, as far as its task shows.
    pub turn: ReviewTurn,
}

const TASK_PREFIX: &str = "family-request-";

/// The one-shot task whose turn reviews request `id`.
pub fn family_review_task(id: &str) -> String {
    format!("{TASK_PREFIX}{id}")
}

/// The request that `session`, or a session it started, was made to review.
fn reviewed_in(session: &str) -> Option<&str> {
    let id = session
        .strip_prefix("scheduled:")?
        .strip_prefix(TASK_PREFIX)?;
    let end = id.find(|c: char| !c.is_ascii_hexdigit());
    Some(&id[..end.unwrap_or(id.len())])
}

/// Whether the review in `session` may take no further gated step: another session settled its
/// request or gave it a reason to wait, or the request is another machine's.
pub(crate) fn review_is_over(tx: &Tx<'_>, session: &str) -> Result<bool> {
    let Some(id) = reviewed_in(session) else {
        return Ok(false);
    };
    Ok(tx.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = 'family_request:' || ?1
             AND (json_extract(body, '$.review_over') = 1 OR json_extract(body, '$.machine') <>
                 (SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'machine')))",
        [id],
        |r| r.get(0),
    )?)
}

/// Retires what the reviews that are over still ask a yes for, so no answer can run it. A call
/// that already started keeps its approval, unless this copy of the database only holds a record
/// of it (`copied`).
pub(crate) fn retire_reviews_over(tx: &Tx<'_>, copied: bool) -> Result<()> {
    let mut stmt = tx.conn().prepare(
        "SELECT id, body FROM approvals WHERE session_id GLOB 'scheduled:' || ?1 || '*'",
    )?;
    let rows = stmt.query_map([TASK_PREFIX], |r| Ok((r.get(0)?, r.get(1)?)))?;
    for (id, body) in rows.collect::<rusqlite::Result<Vec<(String, String)>>>()? {
        let cp: ApprovalCheckpoint =
            serde_json::from_str(&body).map_err(|e| ArcError::CorruptRow {
                table: "approvals".into(),
                id: id.clone(),
                detail: e.to_string(),
            })?;
        let how = match cp.stage.is_pending() {
            true => ApprovalDisposition::Cancelled,
            false if copied => ApprovalDisposition::InterruptedUnknown,
            false => continue,
        };
        if review_is_over(tx, &cp.session_id)? {
            crate::runtime::retire_in(tx, &id, how)?;
        }
    }
    Ok(())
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

/// Request `id` was just settled or given a reason to wait. A review that hasn't begun never
/// does, and one that another session overtook loses the yes it waits for.
fn end_review(tx: &Tx<'_>, id: &str) -> Result<()> {
    cancel_unstarted_review(tx, id)?;
    retire_reviews_over(tx, false)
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

// Every limit here: the author of #6567, 2027-01-02. A guess, not measured.
/// How many turns a danger gets while none of them records anything.
const DANGER_TURNS: u32 = 3;
/// How long after a turn was started the next one may be.
const DANGER_AGAIN_MS: u64 = 2 * 60 * 1000;
/// How often a danger nobody has taken is looked at again. After that it stays on the Family board,
/// so that one everybody forgot doesn't start turns for ever.
const DANGER_LOOKS: u32 = 20;

impl ArcStore {
    /// Whether scheduled task `id` is the review of a request left on this machine.
    pub fn reviews_family_request(&self, id: &str) -> bool {
        id.starts_with(TASK_PREFIX)
            && self
                .read_transaction(|tx| reviews_request(tx, id))
                .unwrap_or(true)
    }

    /// Whether `session` reviews a request that another session settled or gave a reason to wait, or
    /// that is another machine's, so nothing more of it should go out.
    pub fn family_review_is_over(&self, session: &str) -> Result<bool> {
        self.read_transaction(|tx| review_is_over(tx, session))
    }

    /// Whether `session` reviews a request that needs no further turn of it: something was
    /// recorded for it, by any session, or it is another machine's.
    pub fn family_review_is_settled(&self, session: &str) -> Result<bool> {
        let Some(id) = reviewed_in(session) else {
            return Ok(false);
        };
        self.read_transaction(|tx| {
            let recorded = tx.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM runtime_blobs WHERE key = 'family_request:' || ?1
                     AND (json_type(body, '$.decision') IS NOT NULL
                         OR json_type(body, '$.waiting') IS NOT NULL))",
                [id],
                |r| r.get(0),
            )?;
            Ok(recorded || review_is_over(tx, session)?)
        })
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
                     json_extract(b.body, '$.machine'), json_extract(t.body, '$.last_run_ms'),
                     json_extract(b.body, '$.waiting_machine'),
                     json_extract(b.body, '$.owner_asked_at_ms')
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
                let waiting: Option<String> = r.get(2)?;
                let held_on: Option<String> = r.get(8)?;
                let away = elsewhere(left_on.as_deref()) || elsewhere(machine.as_deref());
                let held_here =
                    waiting.is_some() && held_on.is_some() && !elsewhere(held_on.as_deref());
                let turn = match status.as_deref() {
                    _ if away && !held_here => ReviewTurn::Elsewhere,
                    _ if started.is_none() => ReviewTurn::Ahead,
                    Some("active" | "running") => ReviewTurn::Ahead,
                    Some("cancelled") if last_run.is_none() => ReviewTurn::Cancelled,
                    _ => ReviewTurn::Ended,
                };
                Ok(PendingFamilyRequest {
                    id: r.get(0)?,
                    at_ms: r.get(1)?,
                    waiting,
                    owner_asked: r.get::<_, Option<u64>>(9)?.is_some(),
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
    ///
    /// `make` is told whether it is about a danger. A danger's turn is started again when it ended
    /// with nothing recorded, and at the time it said to look again.
    pub fn start_family_reviews(
        &self,
        now_ms: u64,
        make: impl Fn(&str, bool) -> ScheduledTask,
    ) -> Result<usize> {
        const UNSTARTED: &str = "SELECT substr(key, length('family_request:') + 1),
                 json_extract(body, '$.machine'), json_extract(body, '$.request.danger') IS 1
             FROM runtime_blobs WHERE key GLOB 'family_request:*'
                 AND json_type(body, '$.decision') IS NULL AND json_type(body, '$.waiting') IS NULL
                 AND json_type(body, '$.review_started_at_ms') IS NULL
             ORDER BY json_extract(body, '$.request.at_ms'), key";
        // A turn that ended with nothing recorded told nobody, as far as anybody knows. One that
        // waits was told to somebody who hasn't answered. Another session's reason to wait cancels
        // a turn that hasn't begun, and its time counts all the same.
        const AGAIN: &str = "UPDATE runtime_blobs AS b
             SET body = json_set(
                     json_remove(body, '$.review_started_at_ms', '$.waiting', '$.waiting_machine',
                         '$.again_at_ms', '$.review_over'),
                     '$.last_wait', coalesce(json_extract(body, '$.waiting'),
                         json_extract(body, '$.last_wait')),
                     '$.review_turns', iif(json_type(body, '$.waiting') IS NULL,
                         coalesce(json_extract(body, '$.review_turns'), 1) + 1, 1),
                     '$.looks', coalesce(json_extract(body, '$.looks'), 0)
                         + (json_type(body, '$.waiting') IS NOT NULL)),
                 generation = generation + 1
             WHERE key GLOB 'family_request:*' AND json_extract(body, '$.request.danger') = 1
                 AND json_type(body, '$.decision') IS NULL
                 AND json_extract(body, '$.machine') IS
                     (SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'machine')
                 AND EXISTS (SELECT 1 FROM scheduled_tasks t
                     WHERE t.id = ?1 || substr(b.key, length('family_request:') + 1)
                         AND json_extract(t.body, '$.status') NOT IN ('active', 'running')
                         AND iif(json_type(b.body, '$.waiting') IS NULL,
                             json_extract(t.body, '$.status') <> 'cancelled'
                                 AND json_extract(b.body, '$.review_started_at_ms') <= ?2
                                 AND coalesce(json_extract(b.body, '$.review_turns'), 1) < ?3,
                             json_extract(b.body, '$.again_at_ms') <= ?4
                                 AND coalesce(json_extract(b.body, '$.looks'), 0) < ?5))";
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
        self.lock_conn().execute(
            AGAIN,
            params![
                TASK_PREFIX,
                now_ms.saturating_sub(DANGER_AGAIN_MS),
                DANGER_TURNS,
                now_ms,
                DANGER_LOOKS
            ],
        )?;
        let elsewhere = self.elsewhere();
        let unstarted = |tx: &Tx<'_>| -> Result<Vec<(String, bool)>> {
            let mut stmt = tx.conn().prepare(UNSTARTED)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let rows = rows.collect::<rusqlite::Result<Vec<(String, Option<String>, bool)>>>()?;
            let here = rows
                .into_iter()
                .filter(|(_, m, _)| !elsewhere(m.as_deref()));
            Ok(here.map(|(id, _, danger)| (id, danger)).collect())
        };
        let mut started = 0;
        for (id, danger) in self.read_transaction(unstarted)? {
            let task = make(&id, danger);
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
                    match tx.get_record(KIND_SCHEDULED_TASKS, &task.id)? {
                        None => tx.put_local_task(&task, None)?,
                        Some(mut ended) => {
                            ended.body["status"] = json!("active");
                            ended.body["enabled"] = json!(true);
                            ended.body["next_run_ms"] = json!(now_ms);
                            tx.cas_update(
                                KIND_SCHEDULED_TASKS,
                                &task.id,
                                ended.generation,
                                &ended.body,
                            )?
                        }
                    };
                }
                Ok(marked)
            })?;
        }
        Ok(started)
    }

    /// Says in `session` why an undecided request stays pending. `false` when it is already
    /// decided. `owner_asked_at_ms` is given when the reason is a question the owner was asked, and
    /// `again_at_ms` for a danger, whose turn starts again then.
    pub fn hold_family_request(
        &self,
        id: &str,
        reason: &str,
        owner_asked_at_ms: Option<u64>,
        again_at_ms: Option<u64>,
        session: &str,
    ) -> Result<bool> {
        let overtaken = reviewed_in(session) != Some(id);
        self.transaction(|tx| {
            let held = tx.conn().execute(
                "UPDATE runtime_blobs SET body = json_set(body, '$.waiting', ?2,
                     '$.owner_asked_at_ms', ?4, '$.waiting_machine',
                     (SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'machine'),
                     '$.again_at_ms', ?5,
                     '$.review_over', ?3 OR coalesce(json_extract(body, '$.review_over'), 0)),
                     generation = generation + 1
                 WHERE key = 'family_request:' || ?1 AND json_type(body, '$.decision') IS NULL",
                params![id, reason, overtaken, owner_asked_at_ms, again_at_ms],
            )? == 1;
            if held {
                end_review(tx, id)?;
            }
            Ok(held)
        })
    }

    /// The questions from this machine the owner hasn't answered, each brought up with one of their
    /// messages only. `messages` are the keys of those the turn answers, its own first, so that a
    /// turn that starts over, or answers later what an earlier one couldn't, is given the same ones.
    pub fn bring_up_unanswered(&self, messages: &[&str]) -> Result<Vec<Unanswered>> {
        let all = serde_json::to_string(messages)?;
        self.transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "UPDATE runtime_blobs SET body = json_set(body, '$.brought_up_in', ?1),
                     generation = generation + 1
                 WHERE key GLOB 'family_request:*' AND json_type(body, '$.decision') IS NULL
                     AND json_extract(body, '$.owner_asked_at_ms') IS NOT NULL
                     AND coalesce(json_extract(body, '$.brought_up_in'), ?1) IN
                         (SELECT value FROM json_each(?2))
                     AND json_extract(body, '$.waiting_machine') IS
                         (SELECT json_extract(body, '$') FROM runtime_blobs WHERE key = 'machine')
                 RETURNING substr(key, length('family_request:') + 1),
                     json_extract(body, '$.waiting'), json_extract(body, '$.owner_asked_at_ms')",
            )?;
            let rows = stmt.query_map(params![messages.first(), all], |r| {
                Ok(Unanswered {
                    id: r.get(0)?,
                    question: r.get(1)?,
                    asked_at_ms: r.get(2)?,
                })
            })?;
            let mut asked = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            asked.sort_by(|a, b| (a.asked_at_ms, &a.id).cmp(&(b.asked_at_ms, &b.id)));
            Ok(asked)
        })
    }

    /// The dangers found at `since_ms` or later, oldest first.
    pub fn dangers_since(&self, since_ms: u64) -> Result<Vec<FamilyReview>> {
        self.read_transaction(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT body FROM runtime_blobs WHERE key GLOB 'family_request:*'
                     AND json_extract(body, '$.request.danger') = 1
                     AND json_extract(body, '$.request.at_ms') >= ?1
                 ORDER BY json_extract(body, '$.request.at_ms'), key",
            )?;
            let bodies = stmt.query_map([since_ms], |r| r.get::<_, String>(0))?;
            let mut found = Vec::new();
            for body in bodies {
                found.push(serde_json::from_str(&body?)?);
            }
            Ok(found)
        })
    }

    /// Whether task `id` is the turn a danger started.
    pub fn is_about_danger(&self, id: &str) -> bool {
        let request = id.strip_prefix(TASK_PREFIX);
        let found = request.and_then(|id| self.family_request(id).ok().flatten());
        found.is_some_and(|found| found.request.danger)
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
        let overtaken = reviewed_in(session) != Some(id);
        self.transaction(|tx| {
            let decided = tx.conn().execute(
                "UPDATE runtime_blobs SET body = json_set(body, '$.decision', json(?2),
                     '$.decided_by', ?3, '$.decided_at_ms', ?4,
                     '$.review_over', ?5 OR coalesce(json_extract(body, '$.review_over'), 0)),
                     generation = generation + 1
                 WHERE key = 'family_request:' || ?1 AND json_type(body, '$.decision') IS NULL",
                params![id, decision, session, at_ms, overtaken],
            )? == 1;
            if decided {
                end_review(tx, id)?;
            }
            Ok(decided)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_core::policy::ApprovalStore;

    fn leave(arc: &ArcStore, step: &str) -> String {
        arc.leave_family_request(&FamilyRequest {
            session: "cli".into(),
            trust: Trust::Own,
            step: step.into(),
            why: "It repeats".into(),
            evidence: "The log".into(),
            target_session: None,
            danger: false,
            at_ms: 1,
        })
        .unwrap()
    }

    fn start(arc: &ArcStore) -> usize {
        arc.start_family_reviews(2, |id, _| {
            let task = family_review_task(id);
            arc.wake_task(task, "Review".into(), "Review".into(), "family", 2)
        })
        .unwrap()
    }

    fn turn(arc: &ArcStore) -> ReviewTurn {
        arc.pending_family_requests().unwrap()[0].turn
    }

    fn copy(first: &ArcStore, to: &std::path::Path) -> ArcStore {
        let into = to.to_str().unwrap();
        first.lock_conn().execute("VACUUM INTO ?1", [into]).unwrap();
        ArcStore::open(to).unwrap()
    }

    /// What the review of `id` asks for when it comes to a call that needs a yes.
    fn question(id: &str) -> ApprovalCheckpoint {
        let call = ouro_core::ToolCall {
            id: "call-1".into(),
            name: "send_money".into(),
            input: serde_json::json!({}),
        };
        let session = format!("scheduled:{}", family_review_task(id));
        let rng = ouro_core::OsRng;
        ApprovalCheckpoint::new(&rng, "bundle", &session, &call, 2, 1000, 0, vec![])
    }

    fn asked(arc: &ArcStore) -> usize {
        arc.list_approvals(None).unwrap().len()
    }

    #[test]
    fn a_question_goes_once_another_session_ends_its_request_and_none_comes_after() {
        for (by, holds) in [("cli", false), ("cli", true), ("own", false), ("own", true)] {
            let dir = tempfile::tempdir().unwrap();
            let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
            let (id, other) = (leave(&arc, "Pay the bill"), leave(&arc, "Pay the rent"));
            start(&arc);
            let cp = question(&id);
            arc.put(&cp).unwrap();
            arc.put(&question(&other)).unwrap();
            let own = cp.session_id.as_str();
            let session = if by == "own" { own } else { by };
            let ended = match holds {
                true => arc.hold_family_request(&id, "Robin has it", None, None, session),
                false => arc.decide_family_request(&id, &FamilyDecision::Done, session, 3),
            };
            assert!(ended.unwrap());
            assert!(arc.family_review_is_settled(own).unwrap());
            let left = if by == "own" { 2 } else { 1 };
            assert_eq!(asked(&arc), left, "{by} {holds}");
            // The review may still be running when the other session ends its request.
            assert_eq!(arc.put(&question(&id)).is_ok(), by == "own");
            if by == "cli" {
                let how = arc.approval_disposition(&cp.id).unwrap();
                assert_eq!(how, Some(ApprovalDisposition::Cancelled));
                // The review saying the same afterwards doesn't bring its question back.
                arc.hold_family_request(&id, "Mine", None, None, own)
                    .unwrap();
                assert!(arc.put(&question(&id)).is_err());
            }
        }
    }

    #[test]
    fn a_copy_made_after_a_review_began_takes_no_part_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = ArcStore::open(&dir.path().join("first.db")).unwrap();
        first.set_machine("first").unwrap();
        let id = leave(&first, "Pay the bill");
        start(&first);
        let run = first
            .claim_due_scheduled_task(3, "tick", false, &[])
            .unwrap();
        let run = run.unwrap();
        first.put(&question(&id)).unwrap();
        for stage in ["asking", "ended", "held"] {
            if stage == "ended" {
                let (task, claim) = (&run.task.id, &run.claim_token);
                first
                    .complete_scheduled_task(task, claim, "completed")
                    .unwrap();
                assert_eq!(turn(&first), ReviewTurn::Ended);
            }
            if stage == "held" {
                first
                    .hold_family_request(&id, "Robin has it", None, None, "cli")
                    .unwrap();
            }
            let second = copy(&first, &dir.path().join(format!("{stage}.db")));
            second.set_machine("second").unwrap();
            assert_eq!(turn(&second), ReviewTurn::Elsewhere, "{stage}");
            assert_eq!((asked(&second), start(&second)), (0, 0), "{stage}");
            assert!(second.put(&question(&id)).is_err());
            assert!(
                second
                    .family_review_is_settled(&question(&id).session_id)
                    .unwrap()
            );
            second
                .hold_family_request(&id, "Asking there", None, None, "cli")
                .unwrap();
            assert_ne!(turn(&second), ReviewTurn::Elsewhere, "its own reason shows");
            let done = second.decide_family_request(&id, &FamilyDecision::Done, "cli", 4);
            assert!(done.unwrap(), "{stage}");
            assert_eq!(asked(&first), usize::from(stage != "held"), "{stage}");
        }
    }

    #[test]
    fn a_copy_that_cannot_say_where_it_came_from_reviews_nothing_it_held() {
        let dir = tempfile::tempdir().unwrap();
        let arc = ArcStore::open(&dir.path().join("arc.db")).unwrap();
        let id = leave(&arc, "Pay the bill");
        start(&arc);
        arc.put(&question(&id)).unwrap();
        let log = dir
            .path()
            .join("another-home/twin.ouro/state/jobs/job-1/out.log");
        arc.register_job(&crate::NewJob {
            job_id: "job-1".into(),
            pid: 1,
            pgid: None,
            start_time_ns: 0,
            start_unix_us: None,
            command: "true".into(),
            sandbox_profile: "none".into(),
            log_path: log.to_string_lossy().into_owned(),
            source: crate::Source::default(),
        })
        .unwrap();
        leave(&arc, "Pay the rent");
        arc.set_machine("second").unwrap();
        assert_eq!((asked(&arc), start(&arc)), (0, 0));
        assert!(
            arc.claim_due_scheduled_task(3, "tick", false, &[])
                .unwrap()
                .is_none()
        );
        let pending = arc.pending_family_requests().unwrap();
        assert!(pending.iter().all(|r| r.turn == ReviewTurn::Elsewhere));
        assert_eq!(pending.len(), 2);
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
            let second = copy(&first, &dir.path().join("second.db"));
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
