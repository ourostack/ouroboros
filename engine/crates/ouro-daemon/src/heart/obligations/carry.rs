//! Carry on only work somebody demonstrably began. The existing scheduler runs each wake;
//! its deterministic id and occurrence let the agent's copies share it like any other task.

use super::{ASKED, step_refs, title};
use crate::Daemon;
use crate::heart::{hand_off, monitors};
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, KIND_SCHEDULED_TASKS, ScheduledTask};
use ouro_core::Trust;
use ouro_core::telemetry::TelemetrySink;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const KIND: &str = "promise_carries";
const PREFIX: &str = "promise-carry-";
// #4112's author, 2026-12-25: three unchanged rounds before a fresh strand, then Family,
// then an issue. A starting guess, not a measured threshold.
const FRESH_AFTER: u32 = 3;
const FAMILY_AFTER: u32 = FRESH_AFTER + 1;
const STOP_AFTER: u32 = FAMILY_AFTER + 1;
static PUBLICATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Publish and receive whole lifecycle transitions, not an intermediate approval transfer.
pub(crate) fn publication_lock() -> ouro_arc::Result<std::sync::MutexGuard<'static, ()>> {
    PUBLICATION.lock().map_err(|_| ouro_arc::ArcError::Invalid {
        what: "promise continuation",
        detail: "Continuation reconciliation stopped unexpectedly. Agent-runnable: restart the daemon and reconcile original approval checkpoints before continuing.".into(),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Carry {
    ask: String,
    step: usize,
    round: u32,
    unchanged: u32,
    evidence: BTreeMap<String, u32>,
    #[serde(default)]
    ended: BTreeSet<u32>,
    task: Option<String>,
    #[serde(default)]
    proof: Begun,
    #[serde(default)]
    approvals: BTreeMap<String, ApprovalWait>,
    #[serde(default)]
    resolved: BTreeSet<String>,
    #[serde(default)]
    closed: bool,
    /// Orientation for tell-only work, never authority to begin another part.
    #[serde(default)]
    report: Option<Value>,
    /// A corrected outcome can owe a new report. A closure only settles its own
    /// revision and earlier ones, even when another copy still has the old outcome.
    report_version: u64,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    reminders: BTreeSet<String>,
    uncertain: bool,
    /// No issue or live wait is confirmed. This is a failure, never a successful escalation.
    stop_reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Begun {
    trust: Option<Trust>,
    sessions: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    refused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ApprovalWait {
    until: u64,
    guarded: bool,
}

impl Carry {
    fn recount(&mut self) {
        // An effect's earliest consumed occurrence survives stale and out-of-order delivery.
        let last_progress = self.evidence.values().copied().max().unwrap_or(0);
        self.unchanged = self
            .ended
            .iter()
            .filter(|round| **round > last_progress)
            .count() as u32;
    }

    fn close(&mut self) {
        *self = Self {
            ask: self.ask.clone(),
            step: self.step,
            report_version: self.report_version,
            closed: true,
            ..Default::default()
        };
    }

    fn merge(&mut self, other: &Self) {
        if self.step == 0 && self.report_version != other.report_version {
            if self.report_version < other.report_version {
                self.clone_from(other);
            }
            return;
        }
        if self.closed || other.closed {
            self.close();
            return;
        }
        self.reminders.extend(other.reminders.iter().cloned());
        self.uncertain |= other.uncertain;
        if other.round > self.round {
            self.round = other.round;
            self.task.clone_from(&other.task);
        }
        self.stop_reason = self.stop_reason.clone().max(other.stop_reason.clone());
        if self.stop_reason.is_some() {
            self.task = None;
        }
        if let Some(trust) = other.proof.trust {
            self.proof.trust = Some(self.proof.trust.map_or(trust, |known| known.min(trust)));
        }
        self.proof
            .sessions
            .extend(other.proof.sessions.iter().cloned());
        self.proof.refused |= other.proof.refused;
        if let Some(report) = &other.report
            && self.report.as_ref().is_none_or(|known| {
                let incoming = report.to_string();
                let current = known.to_string();
                incoming > current
            })
        {
            self.report = Some(report.clone());
        }
        self.ended.extend(&other.ended);
        for (effect, round) in &other.evidence {
            self.evidence
                .entry(effect.clone())
                .and_modify(|known| *known = (*known).min(*round))
                .or_insert(*round);
        }
        self.resolved.extend(other.resolved.iter().cloned());
        for (id, wait) in &other.approvals {
            self.approvals
                .entry(id.clone())
                .and_modify(|known| {
                    known.until = known.until.max(wait.until);
                    known.guarded |= wait.guarded;
                })
                .or_insert_with(|| wait.clone());
        }
        self.approvals.retain(|id, _| !self.resolved.contains(id));
        self.recount();
    }

    fn occurrence(&self, round: u32) -> String {
        let id = stem(&self.ask, self.step);
        if self.step == 0 && self.report_version != 0 {
            format!("{id}-{}.{round}", self.report_version)
        } else {
            format!("{id}-{round}")
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Shared {
    id: String,
    #[serde(serialize_with = "share_state")]
    state: Carry,
    pub(crate) task: Option<ScheduledTask>,
}

fn share_state<S: serde::Serializer>(state: &Carry, serializer: S) -> Result<S::Ok, S::Error> {
    if state.closed {
        let mut fact = serde_json::json!({
            "ask": state.ask, "step": state.step, "closed": true
        });
        if state.step == 0 {
            fact["report_version"] = serde_json::json!(state.report_version);
        }
        fact.serialize(serializer)
    } else {
        state.serialize(serializer)
    }
}

pub(crate) fn share(arc: &ArcStore) -> ouro_arc::Result<Vec<Value>> {
    let _publication = publication_lock()?;
    let mut contradictory = BTreeSet::new();
    let shared = arc.transaction(|tx| {
        let records = tx.list_records(KIND)?;
        let states: Vec<(String, u64, Carry)> = records
            .into_iter()
            .map(|record| {
                Ok((
                    record.id,
                    record.generation,
                    serde_json::from_value(record.body)?,
                ))
            })
            .collect::<ouro_arc::Result<_>>()?;
        let checkpoints = if states.iter().any(|(_, _, state)| !state.closed) {
            tx.list_approvals(None)?
        } else {
            Vec::new()
        };
        let unresolved = if states.iter().any(|(_, _, state)| !state.closed) {
            tx.unresolved_approval_outcomes()?
        } else {
            Vec::new()
        };
        let shared = states
            .into_iter()
            .map(|(id, generation, mut state)| {
                if !state.closed {
                    // A peer's note can arrive before the ask. Keep its proof locally until
                    // this copy can check it, without silencing the rest of this copy's note.
                    let ask = tx.get_record(KIND_OBLIGATIONS, &state.ask)?;
                    let coherent = if let Some(ask) = ask {
                        if state.step == 0 {
                            !report_ended(&ask.body) || report_version(&ask) < state.report_version
                        } else {
                            ask.body["status"] == ASKED
                                && ask.body["steps"]
                                    .get(state.step - 1)
                                    .is_some_and(|step| step["done"].is_null())
                        }
                    } else if state.step == 0 && state.uncertain {
                        // A send can precede the local ask. Its hold must reach the sender's peers.
                        true
                    } else {
                        return Ok(None);
                    };
                    if !coherent {
                        return Err(ouro_arc::ArcError::Invalid {
                            what: "promise continuation",
                            detail: format!(
                                "Continuation {id} needs its current promise outcome reconciled. \
                                 Agent-runnable: run `ouro-v2 doctor` and retry the existing \
                                 sweep before sharing; do not repeat finished work."
                            ),
                        });
                    }
                    let before = state.clone();
                    for checkpoint in &checkpoints {
                        if approval_session(&state, &id, &checkpoint.session_id)
                            || state.approvals.contains_key(&checkpoint.id)
                            || state.resolved.contains(&checkpoint.id)
                        {
                            state
                                .approvals
                                .insert(checkpoint.id.clone(), checkpoint_wait(checkpoint));
                        }
                    }
                    for (approval, session) in &unresolved {
                        if session
                            .as_ref()
                            .is_none_or(|session| approval_session(&state, &id, session))
                        {
                            state
                                .approvals
                                .entry(approval.clone())
                                .or_insert(ApprovalWait {
                                    until: 0,
                                    guarded: true,
                                });
                        }
                    }
                    let known: BTreeSet<_> = state
                        .approvals
                        .keys()
                        .chain(state.resolved.iter())
                        .cloned()
                        .collect();
                    for id in known {
                        let (checkpoint, disposition) =
                            tx.get_approval_checkpoint_and_disposition(&id)?;
                        match disposition {
                            Some(ouro_core::policy::ApprovalDisposition::InterruptedUnknown) => {
                                if state.resolved.contains(&id) {
                                    contradictory.insert(id.clone());
                                }
                                state
                                    .approvals
                                    .entry(id)
                                    .or_insert(ApprovalWait {
                                        until: checkpoint
                                            .as_ref()
                                            .map_or(0, |checkpoint| checkpoint.expires_at_ms),
                                        guarded: true,
                                    })
                                    .guarded = true;
                            }
                            Some(_) if checkpoint.is_none() => {
                                state.approvals.remove(&id);
                                state.resolved.insert(id);
                            }
                            _ if checkpoint.is_some() && state.resolved.contains(&id) => {
                                contradictory.insert(id);
                            }
                            _ => {}
                        }
                    }
                    if before != state {
                        save(tx, &id, Some(generation), &state)?;
                    }
                }
                let task = state
                    .task
                    .as_deref()
                    .map(|id| tx.get_record(KIND_SCHEDULED_TASKS, id))
                    .transpose()?
                    .flatten()
                    .map(|record| serde_json::from_value(record.body))
                    .transpose()?;
                Ok(Some(serde_json::to_value(Shared { id, state, task })?))
            })
            .collect::<ouro_arc::Result<Vec<_>>>()?;
        Ok(shared.into_iter().flatten().collect())
    })?;
    if !contradictory.is_empty() {
        return Err(ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail: format!(
                "Conflicting approval facts for {}. Agent-runnable: run `ouro-v2 approvals --json` \
                 and reconcile the original checkpoints and outside outcomes before sharing continuations.",
                contradictory.into_iter().collect::<Vec<_>>().join(", ")
            ),
        });
    }
    Ok(shared)
}

fn approval_session(state: &Carry, id: &str, session: &str) -> bool {
    state.proof.sessions.contains(session)
        || session.starts_with(&format!("scheduled:{id}-"))
        || (state.step == 0
            && state.report.as_ref().is_some_and(|body| {
                body["origin"]["key"].as_str() == Some(session)
                    || body["steps"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .any(|(i, _)| {
                            session.starts_with(&format!("scheduled:{}-", stem(&state.ask, i + 1)))
                        })
            }))
}

fn checkpoint_wait(checkpoint: &ouro_core::policy::ApprovalCheckpoint) -> ApprovalWait {
    use ouro_core::policy::ApprovalStage;
    let lease = match &checkpoint.stage {
        ApprovalStage::Pending => checkpoint
            .pending_hold
            .as_ref()
            .map(|hold| hold.lease_expires_at_ms),
        ApprovalStage::Executing {
            lease_expires_at_ms,
            ..
        }
        | ApprovalStage::Executed {
            lease_expires_at_ms,
            ..
        }
        | ApprovalStage::Expiring {
            lease_expires_at_ms,
            ..
        } => Some(*lease_expires_at_ms),
    };
    ApprovalWait {
        until: checkpoint.expires_at_ms.max(lease.unwrap_or(0)),
        guarded: lease.is_some(),
    }
}

pub(crate) fn read_shared(value: &Value) -> ouro_arc::Result<Shared> {
    let invalid = || {
        ouro_arc::ArcError::Invalid {
        what: "shared promise carry",
        detail: "Invalid continuation fact. Agent-runnable: run `ouro-v2 doctor` and reconcile the original promise; other peer tasks remain usable.".into(),
    }
    };
    let shared: Shared = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let state = &shared.state;
    let expected = state
        .round
        .checked_sub(1)
        .map(|round| state.occurrence(round));
    if state.ask.is_empty()
        || shared.id != stem(&state.ask, state.step)
        || (!state.closed
            && state.step > 0
            && (!matches!(state.proof.trust, Some(Trust::Own | Trust::Family))
                || state.proof.sessions.is_empty()))
        || state
            .ended
            .iter()
            .any(|round| *round == 0 || *round > state.round)
        || state
            .evidence
            .values()
            .any(|round| *round != 0 && !state.ended.contains(round))
        || (!state.closed
            && state.round > 0
            && state.task.is_none()
            && state.stop_reason.is_none()
            && !(state.step == 0 && state.ended.contains(&state.round)))
        || (!state.closed
            && state.step == 0
            && state
                .report
                .as_ref()
                .is_none_or(|report| !report_needed(report)))
        || (state.stop_reason.is_some() && state.task.is_some())
        || state.task.as_ref().is_some_and(|id| {
            Some(id) != expected.as_ref() || shared.task.as_ref().is_none_or(|task| task.id != *id)
        })
        || shared
            .task
            .as_ref()
            .is_some_and(|task| state.task.as_ref() != Some(&task.id))
    {
        return Err(invalid());
    }
    Ok(shared)
}

pub(crate) fn learn(arc: &ArcStore, shared: &Shared) -> ouro_arc::Result<bool> {
    let id = &shared.id;
    arc.transaction(|tx| {
        let previous = tx.get_record(KIND, id)?;
        let generation = previous.as_ref().map(|record| record.generation);
        let old: Option<Carry> = previous
            .map(|record| serde_json::from_value(record.body))
            .transpose()?;
        let mut next = old.clone().unwrap_or_else(|| shared.state.clone());
        next.merge(&shared.state);
        if old.as_ref() == Some(&next) {
            return Ok(false);
        }
        save(tx, id, generation, &next)?;
        Ok(true)
    })
}

impl Begun {
    fn add(&mut self, trust: Trust, session: String, refused: bool) {
        self.trust = Some(self.trust.map_or(trust, |old| old.min(trust)));
        self.sessions.insert(session);
        self.refused |= refused;
    }
}

/// A report or its receipt can reach a copy before its copy of the ask changes.
/// Keep the board's own audience and words; a peer can only change what is owed.
pub(crate) fn reconcile_board(
    arc: &ArcStore,
    board: &mut ouro_mind::now::NowBoard,
) -> ouro_arc::Result<()> {
    let mut reports = BTreeMap::new();
    for ask in arc.list(KIND_OBLIGATIONS)? {
        let id = &ask.id;
        let Some(friend) = ask.body["origin"]["friendId"].as_str() else {
            continue;
        };
        if !board.all_family && board.direct_friend.as_deref() != Some(friend) {
            continue;
        }
        let Some(record) = arc.get_record(KIND, &stem(id, 0))? else {
            continue;
        };
        let state: Carry = serde_json::from_value(record.body)?;
        if report_version(&ask) > state.report_version {
            continue;
        }
        if state.uncertain {
            board.uncertain_reports.insert(id.clone());
        }
        if (ask.body["status"] == "pending"
            || (report_ended(&ask.body) && state.report_version > report_version(&ask)))
            && !state.closed
            && let Some(report) = &state.report
        {
            board.untold.push(ouro_mind::now::Untold {
                id: id.clone(),
                friend_id: friend.into(),
                who: friend.into(),
                words: ask.body["words"]
                    .as_str()
                    .or_else(|| title(&ask.body))
                    .unwrap_or_default()
                    .into(),
                left: super::steps_left(report),
            });
        }
        reports.insert(id.clone(), state);
    }
    board
        .untold
        .retain(|u| reports.get(&u.id).is_none_or(|r| !r.closed));
    board.due.retain(|d| !reports.contains_key(&d.id));
    board.asked.retain(|ask| {
        let Some(state) = reports.get(&ask.id) else {
            return true;
        };
        if !state.closed
            && let Some(body) = &state.report
        {
            board.untold.push(ouro_mind::now::Untold {
                id: ask.id.clone(),
                friend_id: ask.friend_id.clone(),
                who: ask.who.clone(),
                words: ask.words.clone(),
                left: super::steps_left(body),
            });
        }
        false
    });
    Ok(())
}

/// One scan, with no model or network call. An unreadable source fails explicitly; it must
/// never make a live helper look absent.
pub(crate) fn scan(daemon: &Daemon) -> crate::Result<usize> {
    if daemon.is_paused() {
        return Ok(0);
    }
    let _publication = publication_lock()?;
    let arc = daemon.arc_store()?;
    let mut asks = arc.list(KIND_OBLIGATIONS)?;
    if asks.is_empty() {
        return Ok(0);
    }
    let tasks = arc.list_scheduled_tasks()?;
    let begun = if asks
        .iter()
        .any(|a| a.body["status"] == ASKED || report_needed(&a.body))
    {
        begun(&arc)?
    } else {
        BTreeMap::new()
    };
    for ask in &mut asks {
        if let Some(record) = arc.get_record(KIND, &stem(&ask.id, 0))? {
            let report: Carry =
                serde_json::from_value(record.body).map_err(ouro_arc::ArcError::from)?;
            if awaiting_outcome(&ask.body) || report_version(ask) < report.report_version {
                if report.closed {
                    ask.body["status"] = Value::String("moot".into());
                } else if let Some(body) = report.report {
                    ask.body = body;
                }
            }
        }
    }
    for ask in &asks {
        if remember_closures(&arc, ask)? {
            daemon.mark_snapshots_dirty();
        }
        if report_needed(&ask.body) && remember_report(&arc, ask, &begun)? {
            daemon.mark_snapshots_dirty();
        }
        if ask.body["status"] != ASKED {
            continue;
        }
        for (i, step) in ask.body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if !step["done"].is_null() {
                continue;
            }
            if let Some(work) = begun.get(&format!("{}#{}", ask.id, i + 1))
                && remember(&arc, ask, i + 1, work)?
            {
                daemon.mark_snapshots_dirty();
            }
        }
    }
    let mut changed = tidy(&arc, &tasks, &asks)?;
    if daemon.copies().is_some_and(|c| !c.observing()) {
        return Ok(changed);
    }
    let now = daemon.clock().now_ms();
    let mut stopped = Vec::new();
    let mut carry_part = |ask: &ouro_arc::Record, step, trust, sessions: &BTreeSet<String>| {
        let result = (|| {
            if awaiting_approval(daemon, &arc, ask, step, sessions, now)?
                || covered(daemon, &arc, &tasks, ask, step, now)?
            {
                return Ok(0);
            }
            carry(&arc, ask, step, trust, now)
        })();
        match result {
            Err(ouro_arc::ArcError::Invalid {
                what: "promise continuation",
                detail,
            }) => {
                stopped.push(detail);
                Ok(0)
            }
            result => result,
        }
    };
    for ask in asks {
        if report_needed(&ask.body) {
            changed += carry_part(&ask, 0, Trust::Own, &BTreeSet::new())?;
            continue;
        }
        if ask.body["status"] != ASKED {
            continue;
        }
        for (i, step) in ask.body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if !step["done"].is_null() {
                continue;
            }
            let key = format!("{}#{}", ask.id, i + 1);
            let Some(work) = begun.get(&key) else {
                continue;
            };
            let Some(trust) = work.trust else { continue };
            changed += carry_part(&ask, i + 1, trust, &work.sessions)?;
        }
    }
    if !stopped.is_empty() {
        return Err(ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail: stopped.join("\n"),
        }
        .into());
    }
    Ok(changed)
}

fn begun(arc: &ArcStore) -> ouro_arc::Result<BTreeMap<String, Begun>> {
    let mut begun = BTreeMap::<String, Begun>::new();
    // Journals stay on their machine. Share only the verified assignment, not its private brief.
    for record in arc.list(KIND)? {
        let state: Carry = serde_json::from_value(record.body)?;
        if !state.closed
            && state.step > 0
            && stem(&state.ask, state.step) == record.id
            && matches!(state.proof.trust, Some(Trust::Own | Trust::Family))
            && !state.proof.sessions.is_empty()
        {
            begun.insert(format!("{}#{}", state.ask, state.step), state.proof);
        }
    }
    // The executed request, not today's editable task prompt, proves what the helper took on.
    let past = arc.find_payload(
        "SELECT json_group_array(json_object(
            'stepped', json_extract(i.payload, '$.stepped'),
            'refused', f.value,
            'session', json_extract(i.payload, '$.session'),
            'trust', json_extract(i.payload, '$.trust'),
            'message', json_extract(i.payload, '$.message'),
            'assigned', json_extract(i.payload, '$.scheduled_steps')))
         FROM inbound_journal i JOIN turn_attempts t ON t.inbound_key = i.idempotency_key
         LEFT JOIN control_flags f ON f.name = 'turn-refused:' || t.inbound_key
             AND f.value = 1 AND t.status = 'completed'
         WHERE t.status != 'pending'
           AND ((json_extract(i.payload, '$.stepped') > 0
                 AND (instr(json_extract(i.payload, '$.message'), 'Promise-Step: ') > 0
                      OR json_array_length(i.payload, '$.scheduled_steps') > 0))
                OR (f.value = 1 AND json_extract(i.payload, '$.session') GLOB 'scheduled:handoff-*'))
           AND (instr(json_extract(i.payload, '$.session'), ':') = 0
             OR json_extract(i.payload, '$.session') GLOB 'scheduled:*')
           AND json_extract(i.payload, '$.session') NOT GLOB 'scheduled:promise-carry-*'
           AND json_extract(i.payload, '$.trust') IN ('own', 'family')",
        &[],
    )?;
    let turns = past
        .as_ref()
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    // One job can run several times. A refusal before the next tool still stops the
    // work it began earlier, but cannot establish a new assignment.
    let refused_jobs: BTreeSet<_> = turns
        .iter()
        .filter(|t| t["refused"] == 1)
        .filter_map(|t| t["session"].as_str())
        .filter(|s| s.starts_with("scheduled:handoff-"))
        .collect();
    for turn in turns {
        if turn["stepped"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let (Some(session), Some(brief), Some(trust)) = (
            turn["session"].as_str(),
            turn["message"].as_str(),
            turn["trust"].as_str().and_then(Trust::parse),
        ) else {
            continue;
        };
        let stopped = turn["refused"] == 1;
        let assignments = if let Some(assigned) = turn["assigned"].as_array() {
            assigned
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
        } else if let Some(task_id) = session.strip_prefix("scheduled:")
            && brief.starts_with("[Scheduled Task:")
        {
            // Older envelopes mixed watch output and the brief. Only a matching original
            // task at the end can establish which lines were assignments.
            let Some(task) = arc.get_scheduled_task(task_id)? else {
                continue;
            };
            if brief
                .strip_suffix(task.body.prompt.trim())
                .is_some_and(|prefix| prefix.ends_with("\n\n"))
            {
                for key in monitors::assigned_steps(arc, &task.body) {
                    begun
                        .entry(key)
                        .or_default()
                        .add(trust, session.into(), stopped);
                }
            }
            continue;
        } else {
            step_refs(brief).collect()
        };
        for key in assignments {
            begun
                .entry(key.into())
                .or_default()
                .add(trust, session.into(), stopped);
        }
    }
    for proof in begun.values_mut() {
        proof.refused |= proof
            .sessions
            .iter()
            .any(|session| refused_jobs.contains(session.as_str()));
    }
    Ok(begun)
}

fn save(
    tx: &ouro_arc::Tx<'_>,
    id: &str,
    generation: Option<u64>,
    state: &Carry,
) -> ouro_arc::Result<()> {
    let body = serde_json::to_value(state)?;
    if let Some(generation) = generation {
        tx.cas_update(KIND, id, generation, &body)?;
    } else {
        tx.put_record(KIND, id, &body)?;
    }
    Ok(())
}

fn remember(
    arc: &ArcStore,
    ask: &ouro_arc::Record,
    step: usize,
    proof: &Begun,
) -> ouro_arc::Result<bool> {
    let id = stem(&ask.id, step);
    arc.transaction(|tx| {
        let Some(current) = tx.get_record(KIND_OBLIGATIONS, &ask.id)? else {
            return Ok(false);
        };
        if current.generation != ask.generation {
            return Ok(false);
        }
        let previous = tx.get_record(KIND, &id)?;
        let generation = previous.as_ref().map(|r| r.generation);
        let mut state: Carry = previous
            .map(|r| serde_json::from_value(r.body))
            .transpose()?
            .unwrap_or_default();
        if state.closed {
            return Ok(false);
        }
        let before = state.proof.clone();
        if let Some(trust) = proof.trust {
            for session in &proof.sessions {
                state.proof.add(trust, session.clone(), proof.refused);
            }
        }
        if state.proof == before {
            return Ok(false);
        }
        state.ask.clone_from(&ask.id);
        state.step = step;
        save(tx, &id, generation, &state)?;
        Ok(true)
    })
}

fn remember_closures(arc: &ArcStore, ask: &ouro_arc::Record) -> ouro_arc::Result<bool> {
    arc.transaction(|tx| {
        let Some(current) = tx.get_record(KIND_OBLIGATIONS, &ask.id)? else {
            return Ok(false);
        };
        if current.generation != ask.generation {
            return Ok(false);
        }
        let mut ended: Vec<_> = ask.body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(_, step)| ask.body["status"] != ASKED || !step["done"].is_null())
            .map(|(i, _)| i + 1)
            .collect();
        if report_ended(&ask.body) {
            ended.push(0);
        }
        let mut changed = false;
        for step in ended {
            let id = stem(&ask.id, step);
            let previous = tx.get_record(KIND, &id)?;
            if step == 0
                && let Some(record) = &previous
            {
                let mut state: Carry = serde_json::from_value(record.body.clone())?;
                let version = report_version(&current);
                if version > state.report_version {
                    state.report_version = version;
                    state.close();
                    save(tx, &id, Some(record.generation), &state)?;
                    changed = true;
                }
            } else if previous.is_none() {
                let state = Carry {
                    ask: ask.id.clone(),
                    step,
                    closed: true,
                    report_version: if step == 0 {
                        report_version(&current)
                    } else {
                        0
                    },
                    ..Default::default()
                };
                save(tx, &id, None, &state)?;
                changed = true;
            }
        }
        Ok(changed)
    })
}

fn remember_report(
    arc: &ArcStore,
    ask: &ouro_arc::Record,
    begun: &BTreeMap<String, Begun>,
) -> ouro_arc::Result<bool> {
    let id = stem(&ask.id, 0);
    arc.transaction(|tx| {
        let Some(current) = tx.get_record(KIND_OBLIGATIONS, &ask.id)? else {
            return Ok(false);
        };
        if current.generation != ask.generation {
            return Ok(false);
        }
        let previous = tx.get_record(KIND, &id)?;
        let generation = previous.as_ref().map(|r| r.generation);
        let mut state: Carry = previous
            .map(|r| serde_json::from_value(r.body))
            .transpose()?
            .unwrap_or_default();
        let before = state.clone();
        if report_needed(&current.body) && report_version(&current) > state.report_version {
            if state.closed {
                state = Carry::default();
            } else if let Some(old) = state.task.take() {
                let task = tx.get_record(KIND_SCHEDULED_TASKS, &old)?.ok_or_else(|| ouro_arc::ArcError::Invalid {
                    what: "promise continuation",
                    detail: format!("Missing report {old}. Agent-runnable: sync the bundle and reconcile its outcome before reporting again."),
                })?;
                let progress = tx.scheduled_turn_progress(&old)?;
                if task.body["status"] == "running" && progress == Some((true, false)) {
                    return Ok(false);
                }
                state.proof.sessions.insert(format!("scheduled:{old}"));
                // A correction can arrive during the reporting turn, before the scheduler
                // saves its receipt. Only an unstarted queued report is free to replace.
                if matches!(task.body["status"].as_str(), Some("active" | "running" | "paused"))
                    && !matches!(progress, Some((_, true)))
                {
                    state.round = state.ended.last().copied().unwrap_or_default();
                } else {
                    state.ended.insert(state.round);
                    state.recount();
                }
            }
            state.report_version = report_version(&current);
            state.reminders.clear();
            state.uncertain = false;
            state.report = Some(ask.body.clone());
        }
        if state.closed {
            return Ok(false);
        }
        if state.report.is_none() {
            state.report = Some(ask.body.clone());
        }
        for (key, proof) in begun {
            if key.rsplit_once('#').is_some_and(|(id, _)| id == ask.id) {
                state.proof.sessions.extend(proof.sessions.iter().cloned());
            }
        }
        for record in tx.list_records(KIND)? {
            let part: Carry = serde_json::from_value(record.body)?;
            if part.ask != ask.id || part.step == 0 {
                continue;
            }
            state.proof.sessions.extend(part.proof.sessions);
            if let Some(task) = part.task {
                state.proof.sessions.insert(format!("scheduled:{task}"));
            }
            state.resolved.extend(part.resolved);
            for (id, wait) in part.approvals {
                state
                    .approvals
                    .entry(id)
                    .and_modify(|old| {
                        old.until = old.until.max(wait.until);
                        old.guarded |= wait.guarded;
                    })
                    .or_insert(wait);
            }
        }
        state.approvals.retain(|id, _| !state.resolved.contains(id));
        if before == state {
            return Ok(false);
        }
        state.ask.clone_from(&ask.id);
        state.step = 0;
        save(tx, &id, generation, &state)?;
        Ok(true)
    })
}

fn covered(
    daemon: &Daemon,
    arc: &ArcStore,
    tasks: &[ScheduledTask],
    ask: &ouro_arc::Record,
    step: usize,
    now: u64,
) -> ouro_arc::Result<bool> {
    let root = daemon.bundle().root();
    let row = if step > 0 {
        super::rows::Cards::default()
            .steps(root, &ask.body)
            .into_iter()
            .find(|part| part.number == step)
            .and_then(|part| part.row)
    } else {
        None
    };
    let paused_card = row.is_none()
        && ask.body["keptBy"]
            .as_str()
            .filter(|id| id.contains('/'))
            .and_then(|id| super::read_card(root, id).ok())
            .is_some_and(|(_, card)| super::card_field(&card, "status") == "paused");
    if paused_card || row.as_ref().is_some_and(|r| r.paused) {
        return Ok(true);
    }
    let over = row.as_ref().is_some_and(|row| {
        matches!(
            super::waits::Answers::read(root).of(row, now),
            Some(ouro_mind::now::RowWait::Over(_))
        )
    });
    let keys: BTreeSet<_> = if step == 0 {
        ask.body["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, _)| format!("{}#{}", ask.id, i + 1))
            .collect()
    } else {
        BTreeSet::from([format!("{}#{step}", ask.id)])
    };
    let state = arc
        .get_record(KIND, &stem(&ask.id, step))?
        .map(|record| serde_json::from_value::<Carry>(record.body))
        .transpose()?
        .unwrap_or_default();
    if state.uncertain || state.proof.refused {
        return Ok(true);
    }
    let mut sessions = state.proof.sessions;
    if step == 0
        && let Some(origin) = ask.body["origin"]["key"].as_str()
    {
        sessions.insert(origin.into());
    }
    if daemon
        .active_turns(None)
        .iter()
        .any(|turn| sessions.contains(&turn.session_id))
        || daemon
            .steering
            .own()
            .values()
            .any(|turn| turn.promise_steps.iter().any(|key| keys.contains(key)))
        || daemon.copies().is_some_and(|copies| {
            copies
                .handoffs()
                .iter()
                .any(|(_, key, at)| keys.contains(key) && (!over || at.is_none_or(|t| t <= now)))
                || sessions
                    .iter()
                    .any(|session| copies.session_running(session))
        })
    {
        return Ok(true);
    }
    if daemon.copies().is_some_and(|c| {
        c.watching().iter().any(|(_, w)| {
            (!over
                && !w.held
                && w.expires_at_ms.is_none_or(|at| now < at)
                && w.steps.iter().any(|key| keys.contains(key)))
                || w.resolving_steps.iter().any(|key| keys.contains(key))
        })
    }) {
        return Ok(true);
    }
    let kept_elsewhere = hand_off::kept_elsewhere(arc, tasks)?;
    for task in tasks {
        if task.id.starts_with(PREFIX)
            || kept_elsewhere.contains(&task.id)
            || (!state.reminders.contains(&task.id)
                && !monitors::assigned_steps(arc, task)
                    .iter()
                    .any(|key| keys.contains(key)))
        {
            continue;
        }
        // A job that has just ended has its reminder made next, which tells of it.
        let ends = matches!(task.status.as_str(), "completed" | "failed");
        if task_live(arc, task, now, false, over)? || (ends && hand_off::is_untold(arc, task)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn task_live(
    arc: &ArcStore,
    task: &ScheduledTask,
    now: u64,
    keep_remote: bool,
    wait_over: bool,
) -> ouro_arc::Result<bool> {
    // A deliberate pause is not permission to start a replacement.
    if task.status == ouro_arc::TASK_PAUSED {
        return Ok(true);
    }
    if task.status == "active" && task.next_run_ms.is_none() {
        return Ok(false);
    }
    let watch = arc
        .get_record(ouro_arc::KIND_JOB_MONITORS, &task.id)?
        .map(|r| serde_json::from_value::<ouro_arc::JobMonitor>(r.body))
        .transpose()?;
    if !keep_remote
        && watch
            .as_ref()
            .is_some_and(|w| monitors::kept_by(arc, task, w).is_some())
    {
        return Ok(false);
    }
    let resolving = watch
        .as_ref()
        .is_some_and(|monitor| monitors::resolving(task, monitor));
    if wait_over
        && !resolving
        && task.status != "running"
        && !crate::heart::hand_off::is_job(&task.id)
        && task.next_run_ms.is_none_or(|at| at > now)
    {
        return Ok(false);
    }
    Ok(
        (resolving || monitors::live_on_board(task, watch.as_ref(), false))
            && watch
                .as_ref()
                .is_none_or(|w| !w.done && monitors::deadline(w).is_none_or(|at| now < at)),
    )
}

fn stem(ask: &str, step: usize) -> String {
    format!(
        "{PREFIX}{:x}",
        Sha256::digest(format!("{ask}#{step}").as_bytes())
    )
}

fn report_needed(body: &Value) -> bool {
    body["status"] == "kept" && body["told"] == false
}

// `unknown` ends a promise even though the general record lifecycle can still call it open.
fn awaiting_outcome(body: &Value) -> bool {
    matches!(body["status"].as_str(), Some(ASKED | "pending"))
}

// Neither a machine's clock nor its local database generation orders peer outcomes.
fn report_version(ask: &ouro_arc::Record) -> u64 {
    ask.body["outcomeRevision"].as_u64().unwrap_or(0)
}

/// A peer can finish reporting a corrected outcome before the original ask syncs.
/// Its acknowledgement follows the version it actually learned, not its older local copy.
pub(crate) fn inherit_report_revision(
    arc: &ArcStore,
    id: &str,
    session: &str,
    body: &mut Value,
) -> ouro_arc::Result<Option<u64>> {
    if let Some(record) = arc.get_record(KIND, &stem(id, 0))? {
        let state: Carry = serde_json::from_value(record.body)?;
        let reporting = session.strip_prefix("scheduled:").filter(|task| {
            task.starts_with(&format!("{}-", record.id)) || task.starts_with("wake-handoff-")
        });
        let local = body["outcomeRevision"].as_u64().unwrap_or(0);
        if reporting.is_some_and(|task| {
            (state.task.as_deref() != Some(task) && !state.reminders.contains(task))
                || state.report_version < local
        }) {
            return Err(ouro_arc::ArcError::Invalid {
                what: "promise report",
                detail: "This report was superseded. Check the current result with `track_promise` before reporting it. Do not repeat the earlier send.".into(),
            });
        }
        if state.report_version > local || (awaiting_outcome(body) && state.report.is_some()) {
            body["outcomeRevision"] = Value::from(state.report_version);
        }
        return Ok(reporting.map(|_| state.report_version));
    }
    Ok(None)
}

/// A receipt settles the revision that sent it. It is not the next revision,
/// which another copy may already have created without hearing of this send.
pub(crate) fn acknowledge_report(body: &mut Value, sent: Option<u64>) {
    if let Some(revision) = sent
        && body["status"] == "kept"
        && body["told"].is_string()
    {
        body["outcomeRevision"] = Value::from(revision);
    }
}

/// Only a job explicitly assigned every step can report the whole outcome.
pub(crate) fn finished_reports(
    tx: &ouro_arc::Tx<'_>,
    brief: &str,
) -> ouro_arc::Result<BTreeMap<String, u64>> {
    let mut reports = BTreeMap::new();
    let named: BTreeSet<_> = step_refs(brief).collect();
    let asks: BTreeSet<_> = named
        .iter()
        .filter_map(|key| key.rsplit_once('#').map(|(id, _)| id))
        .collect();
    for id in asks {
        let Some(ask) = tx.get_record(KIND_OBLIGATIONS, id)? else {
            continue;
        };
        let steps = ask.body["steps"].as_array().map_or(0, Vec::len);
        if !report_needed(&ask.body)
            || steps == 0
            || !(1..=steps).all(|n| named.contains(format!("{id}#{n}").as_str()))
        {
            continue;
        }
        reports.insert(id.to_string(), report_version(&ask));
    }
    Ok(reports)
}

pub(crate) fn bind_reminder(
    tx: &ouro_arc::Tx<'_>,
    task: &ScheduledTask,
    reports: &BTreeMap<String, u64>,
) -> ouro_arc::Result<()> {
    if crate::heart::scheduler::resolve_task_trust(task).is_guest() {
        return Ok(());
    }
    for (id, version) in reports {
        let Some(ask) = tx.get_record(KIND_OBLIGATIONS, id)? else {
            continue;
        };
        if !report_needed(&ask.body) || report_version(&ask) != *version {
            continue;
        }
        let key = stem(id, 0);
        let record = tx.get_record(KIND, &key)?;
        let generation = record.as_ref().map(|r| r.generation);
        let mut state = record
            .map(|r| serde_json::from_value::<Carry>(r.body))
            .transpose()?
            .unwrap_or_else(|| Carry {
                ask: id.clone(),
                report_version: report_version(&ask),
                report: Some(ask.body.clone()),
                ..Default::default()
            });
        if !state.closed
            && state.report_version == report_version(&ask)
            && state.reminders.insert(task.id.clone())
        {
            save(tx, &key, generation, &state)?;
        }
    }
    Ok(())
}

/// A receipt or a superseding revision retires only the warning for the old result.
pub(crate) fn reported(arc: &ArcStore, reports: &BTreeMap<String, u64>) -> ouro_arc::Result<bool> {
    for (id, version) in reports {
        if let Some(ask) = arc.get_record(KIND_OBLIGATIONS, id)?
            && (report_version(&ask) > *version
                || (report_version(&ask) == *version
                    && ask.body["status"] == "kept"
                    && ask.body["told"].is_string()))
        {
            continue;
        }
        let Some(record) = arc.get_record(KIND, &stem(id, 0))? else {
            return Ok(false);
        };
        let state: Carry = serde_json::from_value(record.body)?;
        if state.report_version < *version || (state.report_version == *version && !state.closed) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn reminder_told(
    arc: &ArcStore,
    task: &ScheduledTask,
    chat: &str,
    told: Option<&str>,
) -> ouro_arc::Result<()> {
    let _publication = publication_lock()?;
    arc.transaction(|tx| settle_report(tx, task, chat, told))
}

pub(crate) fn settle_report(
    tx: &ouro_arc::Tx<'_>,
    task: &ScheduledTask,
    chat: &str,
    told: Option<&str>,
) -> ouro_arc::Result<()> {
    if !hand_off::is_ending(task) {
        return Ok(());
    }
    for record in tx.list_records(KIND)? {
        let mut state: Carry = serde_json::from_value(record.body)?;
        if state.uncertain
            || !state.reminders.contains(&task.id)
            || state
                .report
                .as_ref()
                .is_none_or(|body| body["origin"]["key"] != chat)
        {
            continue;
        }
        if let Some(told) = told {
            if let Some(ask) = tx.get_record(KIND_OBLIGATIONS, &state.ask)?
                && report_needed(&ask.body)
                && report_version(&ask) == state.report_version
                && ask.body["origin"]["key"] == chat
            {
                let mut body = ask.body;
                body["told"] = Value::from(told);
                tx.cas_update(KIND_OBLIGATIONS, &state.ask, ask.generation, &body)?;
            }
            state.close();
        } else {
            state.uncertain = true;
        }
        save(tx, &record.id, Some(record.generation), &state)?;
    }
    Ok(())
}

fn report_ended(body: &Value) -> bool {
    body["status"]
        .as_str()
        .is_some_and(|status| super::OUTCOMES.contains(&status))
        && !report_needed(body)
}

fn stop_detail(ask: &str) -> String {
    format!(
        "Promise {ask} still needs an issue with a review date or a real live wait. \
         Five follow-up turns ended without confirmed outside progress. No issue or \
         acceptance is confirmed. Agent-runnable: inspect the last result and file the \
         issue, or report its exact failure and unblocker. Do not retry the work."
    )
}

/// Keep only the delivery identity and its assignment. A failed bookkeeping write
/// must not turn a delivered message into an invitation to send it again.
pub(crate) fn record_delivery(arc: &ArcStore, session: &str, part: &str, receipt: &mut Value) {
    if receipt["delivered"] != true
        || !crate::Delivered::confirmed_receipt(receipt)
        || receipt["replayed"] == true
        || receipt["handed"] == true
    {
        return;
    }
    let Some((id, number)) = part.rsplit_once('#').and_then(|(id, n)| {
        n.parse::<usize>()
            .ok()
            .filter(|n| *n > 0 && !id.is_empty())
            .map(|n| (id, n))
    }) else {
        receipt["promise_error"] =
            Value::from("Message sent. Check the step id#number; do not resend.");
        return;
    };
    let (Some(sense), Some(chat), Some(message)) = (
        receipt["sense"].as_str(),
        receipt["conversation_id"].as_str(),
        receipt["message_id"].as_str().filter(|id| !id.is_empty()),
    ) else {
        receipt["promise_error"] = Value::from(
            "No delivery identifier was returned. Check the original message; do not resend.",
        );
        return;
    };
    let key = format!(
        "promise-delivery:{:x}",
        Sha256::digest(format!("{sense}\0{chat}\0{message}").as_bytes())
    );
    let binding = serde_json::json!({"owner":stem(id, number), "session":session});
    match arc
        .save_side_effect_payload(&key, &binding)
        .and_then(|()| arc.side_effect_payload(&key))
    {
        Ok(Some(saved)) if saved == binding => receipt["promise_step"] = Value::from(part),
        Ok(_) => {
            receipt["promise_error"] = Value::from(
                "Message sent. Its receipt already belongs to other work; do not resend.",
            )
        }
        Err(e) => {
            receipt["promise_error"] = Value::from(format!(
                "Message sent. Could not record its promise step: {e}. Do not resend."
            ))
        }
    }
}

/// A label never starts work. Only a confirmed delivery from an assigned helper
/// or this part's own scheduled turn can renew the budget.
fn evidence(arc: &ArcStore, step: usize, stem: &str) -> ouro_arc::Result<BTreeSet<String>> {
    if step == 0 {
        return Ok(BTreeSet::new());
    }
    let helpers = arc
        .get_record(KIND, stem)?
        .map(|r| serde_json::from_value::<Carry>(r.body))
        .transpose()?
        .map(|state| state.proof.sessions)
        .unwrap_or_default();
    let effects = arc.find_payload(
        "SELECT json_group_array(idempotency_key) FROM side_effect_payloads
         WHERE idempotency_key GLOB 'promise-delivery:*'
           AND json_extract(payload, '$.owner') = ?1
           AND (json_extract(payload, '$.session') IN (SELECT value FROM json_each(?2))
             OR instr(json_extract(payload, '$.session'), 'scheduled:' || ?1 || '-') = 1)",
        &[stem, &serde_json::to_string(&helpers)?],
    )?;
    Ok(serde_json::from_value(effects.unwrap_or_default())?)
}

fn carry(
    arc: &ArcStore,
    ask: &ouro_arc::Record,
    step: usize,
    trust: Trust,
    now: u64,
) -> ouro_arc::Result<usize> {
    let stem = stem(&ask.id, step);
    let evidence = evidence(arc, step, &stem)?;
    if let Some(record) = arc.get_record(KIND, &stem)? {
        let state: Carry = serde_json::from_value(record.body)?;
        if let Some(id) = state.task
            && let Some(task) = arc.get_scheduled_task(&id)?
            && matches!(task.body.status.as_str(), "active" | "running" | "watching")
            // A shared continuation may be watched on another copy. Its dated wake remains
            // live there; ownership alone is not a reason to cancel it here.
            && !task_live(arc, &task.body, now, true, false)?
        {
            arc.cancel_scheduled_task(&id)?;
        }
    }
    let changed = arc.transaction(|tx| {
        let Some(current) = tx.get_record(KIND_OBLIGATIONS, &ask.id)? else { return Ok(0) };
        if current.generation != ask.generation {
            return Ok(0);
        }
        let previous = tx.get_record(KIND, &stem)?;
        let generation = previous.as_ref().map(|r| r.generation);
        let mut state: Carry = previous.map(|r| serde_json::from_value(r.body)).transpose()?.unwrap_or_default();
        if state.closed {
            return Ok(0);
        }
        state.ask.clone_from(&ask.id);
        state.step = step;
        if let Some(id) = &state.task {
            let task = tx.get_record(KIND_SCHEDULED_TASKS, id)?.ok_or_else(|| {
                ouro_arc::ArcError::Invalid {
                    what: "promise continuation",
                    detail: format!(
                        "Continuation {id} is missing, not finished. Agent-runnable: sync the \
                         bundle and reconcile that occurrence before retrying; do not start \
                         a replacement round."
                    ),
                }
            })?;
            if matches!(task.body["status"].as_str(), Some("active" | "running" | "watching" | "paused")) {
                return Ok(0);
            }
            state.task = None;
            state.ended.insert(state.round);
        }
        for effect in &evidence {
            state.evidence.entry(effect.clone()).or_insert(state.round);
        }
        state.recount();
        if state.stop_reason.is_some() {
            return Ok(0);
        }
        if state.unchanged >= STOP_AFTER {
            state.stop_reason = Some(stop_detail(&ask.id));
            save(tx, &stem, generation, &state)?;
            return Ok(1);
        }
        let job = if step == 0 {
            "The work is finished, but nobody has been told. Only tell them the result, then \
             `track_promise` `close` again with the message id as `told`. This is not permission \
             to begin or repeat any work."
        } else {
            "The helper for this previously begun part ended, and no live wake or helper keeps it. \
             Carry on from the existing result; check what already happened before doing a step. \
             When delivering work with `send_message`, give its `promise_step` below. \
             If you wait, leave a real wake and a date to look again. A sent request for help isn't \
             an acceptance. Finish and tell them, or say what actually blocks it."
        };
        let handling = if state.unchanged >= FAMILY_AFTER {
            "The fresh strand made no outside progress. This is the fifth and last follow-up. \
             Ask another agent in your Family to handle this job, without granting new authority. \
             A sent message is not acceptance. File an issue with the evidence and an explicit \
             review date for anything unresolved, and leave an actual scheduled review. Tell the \
             asker its link. If either action fails, report its exact error and unblocker; do not \
             claim the issue or wake exists without its receipt. Do not repeat the underlying work."
        } else if state.unchanged >= FRESH_AFTER {
            "Three rounds changed nothing outside your notes. This new session is the fresh strand: \
             use the person's words and the evidence, not the previous strand's assumptions."
        } else {
            ""
        };
        let part = step.checked_sub(1).map(|i| &ask.body["steps"][i]);
        let marker = if step == 0 { String::new() } else { format!("\nPromise-Step: {}#{step}", ask.id) };
        let prompt = format!(
            "{job}\n{handling}\n\nAsk: {}\nTheir words:\n{}\nPart: {}\nOrigin: {}\n\
             Completed evidence: {}\nFinished result notes: {}\nUnchanged rounds: {}{marker}",
            serde_json::to_string(&ask.id)?,
            serde_json::to_string(ask.body["words"].as_str().or_else(|| title(&ask.body)).unwrap_or_default())?,
            serde_json::to_string(part.and_then(|s| s["step"].as_str()).unwrap_or("report the finished result"))?,
            ask.body["origin"], serde_json::to_string(&state.evidence)?,
            if step == 0 { serde_json::to_string(&serde_json::json!({
                "steps":ask.body["steps"], "result":ask.body["latestNote"]
            }))? } else { String::new() },
            state.unchanged,
        );
        let id = state.occurrence(state.round);
        // The occurrence is identical on every copy, even when they notice the loss at different
        // times. Each later round has its own id, so it too is a single ordinary scheduled run.
        let mut task = arc.wake_task(id.clone(), "Carry on a promise".into(), prompt, trust.as_str(), 0);
        task.machine_id = None;
        task.created_at_ms = Some(now);
        if tx.get_record(KIND_SCHEDULED_TASKS, &id)?.is_none() {
            tx.put_record(KIND_SCHEDULED_TASKS, &id, &serde_json::to_value(&task)?)?;
        }
        state.task = Some(id);
        state.round += 1;
        save(tx, &stem, generation, &state)?;
        Ok(1)
    })?;
    if let Some(record) = arc.get_record(KIND, &stem)?
        && let Some(reason) = record.body["stop_reason"].as_str()
    {
        if let Some(session) = ask.body["origin"]["key"].as_str() {
            arc.record_steer(&format!("{stem}:stopped"), session, reason, now)?;
        }
        return Err(ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail: reason.into(),
        });
    }
    Ok(changed)
}

fn awaiting_approval(
    daemon: &Daemon,
    arc: &ArcStore,
    ask: &ouro_arc::Record,
    step: usize,
    sessions: &BTreeSet<String>,
    now: u64,
) -> ouro_arc::Result<bool> {
    let id = stem(&ask.id, step);
    let (waiting, unknown, changed) = arc.transaction(|tx| {
        let previous = tx.get_record(KIND, &id)?;
        let generation = previous.as_ref().map(|r| r.generation);
        let mut state: Carry = previous
            .map(|r| serde_json::from_value(r.body))
            .transpose()?
            .unwrap_or_default();
        if state.closed {
            return Ok((false, BTreeSet::new(), false));
        }
        let before = state.clone();
        for (approval, session) in tx.unresolved_approval_outcomes()? {
            if session.as_ref().is_none_or(|session| {
                sessions.contains(session) || approval_session(&state, &id, session)
            }) {
                state.approvals.entry(approval).or_insert(ApprovalWait {
                    until: 0,
                    guarded: true,
                });
            }
        }
        let mut approvals = BTreeMap::new();
        let mut unknown = BTreeSet::new();
        let mut resolved = state.resolved.clone();
        let mut contradictory = BTreeSet::new();
        // Share wait facts, not checkpoints or authority. An expired execution lease does not
        // prove the outside action stopped: only original approval recovery can settle that.
        let known: BTreeSet<_> = state
            .approvals
            .keys()
            .chain(state.resolved.iter())
            .cloned()
            .collect();
        for id in &known {
            let (checkpoint, disposition) = tx.get_approval_checkpoint_and_disposition(id)?;
            let wait = state.approvals.get(id).cloned().unwrap_or(ApprovalWait {
                until: checkpoint
                    .as_ref()
                    .map_or(now, |checkpoint| checkpoint.expires_at_ms),
                guarded: true,
            });
            if checkpoint.is_some() && state.resolved.contains(id) {
                contradictory.insert(id.clone());
            }
            match disposition {
                Some(ouro_core::policy::ApprovalDisposition::InterruptedUnknown) => {
                    approvals.insert(
                        id.clone(),
                        ApprovalWait {
                            until: wait.until,
                            guarded: true,
                        },
                    );
                    unknown.insert(id.clone());
                    contradictory.insert(id.clone());
                }
                Some(_) if checkpoint.is_none() => {
                    resolved.insert(id.clone());
                }
                Some(_) => {
                    approvals.insert(id.clone(), wait);
                    contradictory.insert(id.clone());
                }
                None if state.resolved.contains(id) && checkpoint.is_none() => {}
                None if wait.guarded || now >= wait.until => {
                    approvals.insert(
                        id.clone(),
                        ApprovalWait {
                            until: wait.until,
                            guarded: true,
                        },
                    );
                    if now >= wait.until {
                        unknown.insert(id.clone());
                    }
                }
                None => {
                    approvals.insert(id.clone(), wait);
                }
            }
        }
        for checkpoint in tx.list_approvals(None)? {
            if sessions.contains(&checkpoint.session_id)
                || approval_session(&state, &id, &checkpoint.session_id)
                || (step == 0
                    && ask.body["origin"]["key"].as_str() == Some(checkpoint.session_id.as_str()))
                || state.approvals.contains_key(&checkpoint.id)
                || state.resolved.contains(&checkpoint.id)
            {
                use ouro_core::policy::ApprovalStage;
                let owner = match &checkpoint.stage {
                    ApprovalStage::Pending => checkpoint.pending_hold.as_ref().map(|h| {
                        (
                            h.owner_pid,
                            h.owner_host.as_str(),
                            h.claim_id.as_str(),
                            h.lease_expires_at_ms,
                        )
                    }),
                    ApprovalStage::Executing {
                        owner_pid,
                        owner_host,
                        claim_id,
                        lease_expires_at_ms,
                        ..
                    }
                    | ApprovalStage::Executed {
                        owner_pid,
                        owner_host,
                        claim_id,
                        lease_expires_at_ms,
                        ..
                    }
                    | ApprovalStage::Expiring {
                        owner_pid,
                        owner_host,
                        claim_id,
                        lease_expires_at_ms,
                        ..
                    } => Some((
                        *owner_pid,
                        owner_host.as_str(),
                        claim_id.as_str(),
                        *lease_expires_at_ms,
                    )),
                };
                let live = owner.is_some_and(|(pid, host, claim, lease)| {
                    ouro_core::turn::is_execution_owner_live(
                        pid,
                        host,
                        claim,
                        lease,
                        now,
                        ouro_core::turn::local_host_id(),
                        &ouro_core::turn::is_os_pid_alive,
                    )
                });
                if owner.is_some() {
                    let until = checkpoint
                        .expires_at_ms
                        .max(owner.map_or(0, |(_, _, _, lease)| lease));
                    approvals.insert(
                        checkpoint.id.clone(),
                        ApprovalWait {
                            until,
                            guarded: true,
                        },
                    );
                    if live {
                        unknown.remove(&checkpoint.id);
                    } else {
                        unknown.insert(checkpoint.id);
                    }
                } else if tx
                    .get_approval_checkpoint_and_disposition(&checkpoint.id)?
                    .1
                    == Some(ouro_core::policy::ApprovalDisposition::InterruptedUnknown)
                {
                    approvals.insert(
                        checkpoint.id.clone(),
                        ApprovalWait {
                            until: checkpoint.expires_at_ms,
                            guarded: true,
                        },
                    );
                    unknown.insert(checkpoint.id);
                } else {
                    unknown.remove(&checkpoint.id);
                    if now < checkpoint.expires_at_ms {
                        approvals.insert(
                            checkpoint.id,
                            ApprovalWait {
                                until: checkpoint.expires_at_ms,
                                guarded: false,
                            },
                        );
                    } else {
                        unknown.insert(checkpoint.id.clone());
                        approvals.insert(
                            checkpoint.id,
                            ApprovalWait {
                                until: checkpoint.expires_at_ms,
                                guarded: true,
                            },
                        );
                    }
                }
            }
        }
        let waiting = !approvals.is_empty();
        unknown.extend(contradictory);
        let changed = approvals != before.approvals || resolved != before.resolved;
        if changed {
            state.ask.clone_from(&ask.id);
            state.step = step;
            state.approvals = approvals;
            state.resolved = resolved;
            save(tx, &id, generation, &state)?;
        }
        Ok((waiting, unknown, changed))
    })?;
    if changed {
        daemon.mark_snapshots_dirty();
    }
    if !unknown.is_empty() {
        let detail = format!(
            "Approval outcome or owner unknown for {}. Agent-runnable: run \
             `ouro-v2 approvals --json` and reconcile the original approval checkpoint and \
             its outside outcome before continuing this promise. \
             Do not repeat the underlying action or request replacement approval.",
            unknown.into_iter().collect::<Vec<_>>().join(", ")
        );
        if let Some(session) = ask.body["origin"]["key"].as_str() {
            arc.record_steer(&format!("{id}:approval-unresolved"), session, &detail, now)?;
        }
        return Err(ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail,
        });
    }
    Ok(waiting)
}

pub(crate) fn is_carry(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// A copy can learn about an approval after it queued a follow-up.
pub(crate) fn ready(daemon: &Daemon, task: &ScheduledTask, now: u64) -> crate::Result<bool> {
    if !is_carry(&task.id) {
        return Ok(true);
    }
    let _publication = publication_lock()?;
    let arc = daemon.arc_store()?;
    let id = task
        .id
        .rsplit_once('-')
        .map(|(id, _)| id)
        .unwrap_or_default();
    let record = arc
        .get_record(KIND, id)?
        .ok_or_else(|| ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail: format!(
                "Missing continuation proof for {}. Agent-runnable: sync the bundle and inspect \
             the original promise before retrying; do not repeat unverified work.",
                task.id
            ),
        })?;
    let mut state: Carry = serde_json::from_value(record.body).map_err(ouro_arc::ArcError::from)?;
    if state.closed {
        return Ok(false);
    }
    let Some(ask) = arc.get_record(KIND_OBLIGATIONS, &state.ask)? else {
        return Ok(false);
    };
    state.recount();
    if state.stop_reason.is_some() || state.unchanged >= STOP_AFTER {
        let detail = state
            .stop_reason
            .clone()
            .unwrap_or_else(|| stop_detail(&state.ask));
        state.stop_reason = Some(detail.clone());
        state.task = None;
        arc.transaction(|tx| save(tx, id, Some(record.generation), &state))?;
        arc.cancel_scheduled_task(&task.id)?;
        daemon.mark_snapshots_dirty();
        if let Some(session) = ask.body["origin"]["key"].as_str() {
            arc.record_steer(&format!("{id}:stopped"), session, &detail, now)?;
        }
        return Err(ouro_arc::ArcError::Invalid {
            what: "promise continuation",
            detail,
        }
        .into());
    }
    if state.task.as_deref() != Some(task.id.as_str()) {
        return Ok(false);
    }
    let open = if state.step == 0 {
        state.report.is_some()
            && (!report_needed(&ask.body) || report_version(&ask) <= state.report_version)
            && (!report_ended(&ask.body) || report_version(&ask) < state.report_version)
    } else {
        ask.body["status"] == ASKED
            && ask.body["steps"]
                .get(state.step - 1)
                .is_some_and(|step| step["done"].is_null())
    };
    if !open || awaiting_approval(daemon, &arc, &ask, state.step, &state.proof.sessions, now)? {
        return Ok(false);
    }
    if covered(
        daemon,
        &arc,
        &arc.list_scheduled_tasks()?,
        &ask,
        state.step,
        now,
    )? {
        return Ok(false);
    }
    Ok(true)
}

/// Cancel only work explicitly assigned to finished parts. A shared task still serving an open
/// part stays, as does a task that merely mentions an ask in prose.
fn tidy(
    arc: &ArcStore,
    tasks: &[ScheduledTask],
    asks: &[ouro_arc::Record],
) -> ouro_arc::Result<usize> {
    let mut changed = 0;
    let mut retired = BTreeSet::new();
    let mut reports = BTreeMap::new();
    for record in arc.list(KIND)? {
        let mut state: Carry = serde_json::from_value(record.body)?;
        if state.step == 0 {
            reports.insert(record.id.clone(), state.task.clone());
        }
        let finished = state.closed
            || asks.iter().any(|ask| {
                ask.id == state.ask
                    && if state.step == 0 {
                        report_ended(&ask.body)
                    } else {
                        ask.body["status"] != ASKED
                            || ask.body["steps"]
                                .get(state.step - 1)
                                .is_some_and(|step| !step["done"].is_null())
                    }
            });
        if finished {
            retired.insert(record.id.clone());
            if !state.closed {
                state.close();
                arc.transaction(|tx| save(tx, &record.id, Some(record.generation), &state))?;
                changed += 1;
            }
        }
    }
    let done = |key: &str| {
        let Some((id, number)) = key.rsplit_once('#') else {
            return false;
        };
        if number
            .parse::<usize>()
            .is_ok_and(|number| retired.contains(&stem(id, number)))
        {
            return true;
        }
        let Some(ask) = asks.iter().find(|a| a.id == id) else {
            return false;
        };
        ask.body["status"] != ASKED
            || number
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| ask.body["steps"].get(i))
                .is_some_and(|s| !s["done"].is_null())
    };
    for task in tasks {
        if !matches!(
            task.status.as_str(),
            "active" | "running" | "watching" | "paused"
        ) {
            continue;
        }
        // A handed-off job that ticks its last step still has its result to give, and its reminder
        // quotes the brief that names the step. Cancelling either would lose the result.
        if hand_off::is_of_one(&task.id) {
            continue;
        }
        let keys = monitors::assigned_steps(arc, task);
        let ended_carry = is_carry(&task.id)
            && task.id.rsplit_once('-').is_some_and(|(id, _)| {
                retired.contains(id)
                    || reports
                        .get(id)
                        .is_some_and(|current| current.as_ref() != Some(&task.id))
            });
        if ended_carry || (!keys.is_empty() && keys.iter().all(|key| done(key))) {
            arc.cancel_scheduled_task(&task.id)?;
            changed += 1;
        }
    }
    Ok(changed)
}

impl Daemon {
    pub(crate) fn carry_promises(&self) {
        use ouro_core::telemetry::{Level, TelemetryEvent};
        match scan(self) {
            Ok(0) => {}
            Ok(count) => {
                self.mark_snapshots_dirty();
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "promises_carried",
                        Level::Info,
                        self.clock.now_ms(),
                    )
                    .attr("changes", count as u64),
                );
            }

            Err(error) => {
                self.mark_snapshots_dirty();
                self.sink.emit(
                    TelemetryEvent::new(
                        "daemon",
                        "promises_not_carried",
                        Level::Warn,
                        self.clock.now_ms(),
                    )
                    .attr("error", error.to_string()),
                );
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_arc::{HabitReceipt, InboundEvent, SideEffectAttempt};
    use ouro_core::{Clock, ManualClock};
    use serde_json::json;
    use std::sync::Arc;

    const NOW: u64 = 1_798_000_000_000;

    struct World {
        dir: tempfile::TempDir,
        daemon: Daemon,
        arc: ArcStore,
        clock: Arc<ManualClock>,
    }

    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("agent.json"),
                json!({
                    "name":"carry-proof",
                    "outward":{"provider":"synthetic","model":"synthetic"},
                    "inner":{"provider":"synthetic","model":"synthetic"}
                })
                .to_string(),
            )
            .unwrap();
            let clock = Arc::new(ManualClock::new(NOW));
            let daemon = Daemon::open(dir.path())
                .unwrap()
                .with_clock(clock.clone() as Arc<dyn Clock>);
            let arc = ArcStore::open_bundle(dir.path()).unwrap();
            arc.put_record(
                KIND_OBLIGATIONS,
                "proof",
                &json!({
                    "status":"asked", "words":"Bring the proofs and let me know.",
                    "origin":{"friendId":"synthetic-person", "key":"imessage:synthetic-chat"},
                    "steps":[{"step":"bring the proofs", "done":null}],
                    "createdAt":"2026-12-10T00:00:00Z"
                }),
            )
            .unwrap();
            Self {
                dir,
                daemon,
                arc,
                clock,
            }
        }

        fn began(&self, session: &str, trust: Trust) {
            self.began_with(session, trust, "Promise-Step: proof#1");
        }

        fn began_with(&self, session: &str, trust: Trust, message: &str) {
            let payload = json!({"session":session, "message":message, "trust":trust});
            self.arc
                .record_inbound(
                    &InboundEvent {
                        transport: "cli",
                        idempotency_key: session,
                        payload: &payload,
                    },
                    NOW,
                )
                .unwrap();
            self.arc.begin_turn(session, 3, NOW).unwrap();
            self.arc.note_turn_step(session).unwrap();
            self.arc.complete_turn(session).unwrap();
        }

        fn approval(&self, session: &str) -> ouro_core::policy::ApprovalCheckpoint {
            let mut checkpoint = ouro_core::policy::ApprovalCheckpoint::new(
                &ouro_core::SeqRng::default(),
                "carry-proof",
                session,
                &ouro_core::ToolCall {
                    id: "synthetic-call".into(),
                    name: "synthetic_action".into(),
                    input: json!({}),
                },
                NOW,
                1_000,
                0,
                vec![],
            );
            checkpoint.asker_trust = Trust::Own;
            checkpoint.min_approver_trust = Trust::Own;
            ouro_core::policy::ApprovalStore::put(&self.arc, &checkpoint).unwrap();
            checkpoint
        }

        fn take_from(&self, source: &Self) {
            for value in share(&source.arc).unwrap() {
                let shared = read_shared(&value).unwrap();
                if let Some(task) = &shared.task
                    && self.arc.get_scheduled_task(&task.id).unwrap().is_none()
                {
                    self.arc.create_scheduled_task(task).unwrap();
                }
                learn(&self.arc, &shared).unwrap();
            }
        }

        fn task(&self, id: &str, status: &str, at: Option<u64>) -> ScheduledTask {
            let mut task = self.arc.wake_task(
                id.into(),
                id.into(),
                "Promise-Step: proof#1".into(),
                "own",
                NOW,
            );
            task.status = status.into();
            task.next_run_ms = at;
            self.arc.create_scheduled_task(&task).unwrap();
            task
        }

        fn wakes(&self) -> Vec<ScheduledTask> {
            self.arc
                .list_scheduled_tasks()
                .unwrap()
                .into_iter()
                .filter(|t| t.id.starts_with(PREFIX))
                .collect()
        }

        fn end_wake(&self) {
            let task = self
                .wakes()
                .into_iter()
                .find(|t| t.status == "active")
                .unwrap();
            let record = self
                .arc
                .get_record(KIND_SCHEDULED_TASKS, &task.id)
                .unwrap()
                .unwrap();
            let mut body = record.body;
            body["status"] = json!("completed");
            body["enabled"] = json!(false);
            self.arc
                .cas_update(KIND_SCHEDULED_TASKS, &task.id, record.generation, &body)
                .unwrap();
        }
    }

    #[test]
    fn an_unknown_retired_before_any_observation_blocks_local_and_shared_replacement() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let task = w.wakes().into_iter().find(|task| task.enabled).unwrap();
        let checkpoint = w.approval(&format!("scheduled:{}", task.id));
        w.arc
            .retire_approval_with_disposition(
                &checkpoint.id,
                ouro_core::policy::ApprovalDisposition::InterruptedUnknown,
            )
            .unwrap();
        w.end_wake();
        assert!(
            scan(&w.daemon)
                .unwrap_err()
                .to_string()
                .contains(&checkpoint.id)
        );
        assert_eq!(w.wakes().len(), 1);
        let other = World::new();
        other.take_from(&w);
        assert!(
            scan(&other.daemon)
                .unwrap_err()
                .to_string()
                .contains(&checkpoint.id)
        );
        assert!(other.wakes().iter().all(|task| !task.enabled));
    }

    #[test]
    fn publication_refuses_a_terminal_task_ahead_of_its_canonical_completion() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        w.end_wake();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["steps"][0]["done"] = json!("Finished synthetic work.");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        assert!(
            share(&w.arc)
                .unwrap_err()
                .to_string()
                .contains("reconciled")
        );
        scan(&w.daemon).unwrap();
        assert!(
            share(&w.arc)
                .unwrap()
                .iter()
                .all(|value| value["state"]["closed"] == true)
        );
    }

    #[test]
    fn shared_progress_is_order_independent_and_cannot_replenish_a_consumed_budget() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        w.end_wake();
        scan(&w.daemon).unwrap();
        let record = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        let mut a: Carry = serde_json::from_value(record.body).unwrap();
        a.evidence.insert("delivered synthetic-x".into(), 1);
        a.recount();
        w.end_wake();
        scan(&w.daemon).unwrap();
        let record = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        let b: Carry = serde_json::from_value(record.body).unwrap();
        let mut c = a.clone();
        c.evidence.insert("delivered synthetic-y".into(), 1);
        c.recount();
        let mut ab = a.clone();
        ab.merge(&b);
        let mut ba = b.clone();
        ba.merge(&a);
        assert_eq!(ab, ba);
        let mut left = ab.clone();
        left.merge(&c);
        let mut right = b.clone();
        right.merge(&c);
        right.merge(&a);
        assert_eq!(left, right);
        let once = left.clone();
        left.merge(&once);
        assert_eq!(left, once);
        assert_eq!(left.unchanged, 1);
        let task = w
            .arc
            .get_scheduled_task(a.task.as_deref().unwrap())
            .unwrap()
            .unwrap()
            .body;
        learn(
            &w.arc,
            &Shared {
                id: stem("proof", 1),
                state: a.clone(),
                task: Some(task.clone()),
            },
        )
        .unwrap();
        w.end_wake();
        scan(&w.daemon).unwrap();
        for _ in 0..3 {
            let record = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
            let state: Carry = serde_json::from_value(record.body).unwrap();
            assert_eq!(state.unchanged, 2);
            learn(
                &w.arc,
                &Shared {
                    id: stem("proof", 1),
                    state: a.clone(),
                    task: Some(task.clone()),
                },
            )
            .unwrap();
            assert_eq!(scan(&w.daemon).unwrap(), 0);
        }
    }

    #[test]
    fn a_closed_part_cannot_be_revived_by_a_stale_peer_with_an_open_ask() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let stale = share(&w.arc).unwrap().pop().unwrap();
        let other = World::new();
        other.take_from(&w);
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("moot");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        other.take_from(&w);
        for _ in 0..3 {
            learn(&other.arc, &read_shared(&stale).unwrap()).unwrap();
            scan(&other.daemon).unwrap();
        }
        assert!(other.wakes().iter().all(|task| !task.enabled));
        let closed = other
            .arc
            .get_record(KIND, &stem("proof", 1))
            .unwrap()
            .unwrap();
        assert_eq!(closed.body["closed"], true);
        assert!(closed.body["task"].is_null());
        assert!(
            closed.body["proof"]["sessions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            other
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap()
                .body["status"],
            ASKED
        );
    }

    #[test]
    fn a_copy_that_never_learned_a_carry_still_publishes_its_closure() {
        for close_ask in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            scan(&w.daemon).unwrap();
            let other = World::new();
            assert!(other.arc.list(KIND).unwrap().is_empty());
            let ask = other
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            if close_ask {
                body["status"] = json!("moot");
            } else {
                body["steps"][0]["done"] = json!("Finished synthetic work.");
            }
            other
                .arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            scan(&other.daemon).unwrap();
            w.take_from(&other);
            drop(other);
            w.end_wake();
            let restarted = Daemon::open(w.dir.path())
                .unwrap()
                .with_clock(w.clock.clone() as Arc<dyn Clock>);
            scan(&restarted).unwrap();
            assert_eq!(w.wakes().len(), 1);
            assert!(w.wakes().iter().all(|task| !task.enabled));
            let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
            assert_eq!(state.body["closed"], true);
            assert_eq!(
                w.arc
                    .get_record(KIND_OBLIGATIONS, "proof")
                    .unwrap()
                    .unwrap()
                    .body["status"],
                ASKED
            );
        }
    }

    #[test]
    fn closed_work_shares_compact_facts_without_losing_old_closures() {
        let w = World::new();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("kept");
        body["told"] = json!("not needed");
        body["steps"] = json!(
            (0..178)
                .map(|i| json!({
                    "step":format!("synthetic part {i}"), "done":"Finished synthetic work."
                }))
                .collect::<Vec<_>>()
        );
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        let facts = share(&w.arc).unwrap();
        assert_eq!(facts.len(), 179);
        let full = w
            .arc
            .list(KIND)
            .unwrap()
            .into_iter()
            .map(|record| serde_json::json!({"id":record.id, "state":record.body, "task":null}))
            .collect::<Vec<_>>();
        let compact_bytes = serde_json::to_vec(&facts).unwrap().len();
        let full_bytes = serde_json::to_vec(&full).unwrap().len();
        assert!(compact_bytes < full_bytes);
        for value in &facts {
            let shared = read_shared(value).unwrap();
            assert!(shared.state.closed);
            assert_eq!(
                value["state"].as_object().unwrap().len(),
                if shared.state.step == 0 { 4 } else { 3 }
            );
        }
        eprintln!(
            "178 synthetic finished steps plus report closure: {compact_bytes} shared bytes instead of {full_bytes}; all 179 closure facts retained."
        );
        let other = World::new();
        other.take_from(&w);
        other.began("stale-helper", Trust::Own);
        scan(&other.daemon).unwrap();
        assert!(other.wakes().is_empty());
        assert_eq!(other.arc.list(KIND).unwrap().len(), 179);
    }

    #[test]
    fn a_running_helper_shares_only_a_verified_begun_assignment() {
        let w = World::new();
        let payload = json!({
            "session":"helper", "trust":"own",
            "message":"Private synthetic brief.\nPromise-Step: proof#1"
        });
        w.arc
            .record_inbound(
                &InboundEvent {
                    transport: "cli",
                    idempotency_key: "helper",
                    payload: &payload,
                },
                NOW,
            )
            .unwrap();
        w.arc.begin_turn("helper", 3, NOW).unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.arc.list(KIND).unwrap().is_empty());
        w.arc.note_turn_step("helper").unwrap();
        w.daemon.steering.own().insert(
            "helper".into(),
            crate::OwnTurn {
                inbound_key: Some("helper".into()),
                token: ouro_core::CancelToken::new(),
                transport: "cli".into(),
                attempt: None,
                started_ms: NOW,
                promise_steps: vec!["proof#1".into()],
            },
        );
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
        assert!(
            !serde_json::to_string(&share(&w.arc).unwrap())
                .unwrap()
                .contains("Private synthetic brief")
        );
        let other = World::new();
        other.take_from(&w);
        drop(w);
        assert_eq!(scan(&other.daemon).unwrap(), 1);
        assert_eq!(other.wakes().len(), 1);
        assert_eq!(scan(&other.daemon).unwrap(), 0);
    }

    #[test]
    fn an_ordinary_promise_shows_one_peer_report_until_the_person_is_told() {
        let source = World::new();
        let peer = World::new();
        for (world, finished) in [(&source, true), (&peer, false)] {
            let record = world
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = json!({
                "status":"pending", "content":"Send the proofs",
                "origin":{"friendId":"synthetic-person", "key":"imessage:synthetic-chat"}
            });
            if finished {
                body["status"] = json!("kept");
                body["told"] = json!(false);
            }
            world
                .arc
                .cas_update(KIND_OBLIGATIONS, "proof", record.generation, &body)
                .unwrap();
        }
        let mut req = crate::TurnRequest::new("cli:reader", "What is left?");
        req.trust = Trust::Family;
        let view = peer.daemon.view(&req, &peer.arc, &req.session);
        for told in [false, true] {
            if told {
                let mut record = source
                    .arc
                    .get_record(KIND_OBLIGATIONS, "proof")
                    .unwrap()
                    .unwrap();
                record.body["told"] = json!("synthetic-receipt");
                source
                    .arc
                    .cas_update(KIND_OBLIGATIONS, "proof", record.generation, &record.body)
                    .unwrap();
            }
            scan(&source.daemon).unwrap();
            peer.take_from(&source);
            scan(&peer.daemon).unwrap();
            for text in [
                view.board(NOW, None).render().unwrap_or_default(),
                view.every_promise(None, NOW).unwrap(),
                view.every_promise(Some("synthetic-person"), NOW).unwrap(),
            ] {
                assert_eq!(
                    text.matches("[proof]").count(),
                    usize::from(!told),
                    "{text}"
                );
                assert_eq!(text.contains("done, not told"), !told, "{text}");
                assert_eq!(text.contains("Send the proofs"), !told, "{text}");
            }
            assert!(
                !view
                    .every_promise(Some("someone-else"), NOW)
                    .unwrap()
                    .contains("[proof]")
            );
            assert_eq!(
                peer.wakes().iter().filter(|t| t.enabled).count(),
                usize::from(!told)
            );
        }
    }

    #[test]
    fn a_stale_open_ask_preserves_shared_tell_only_work_and_its_result() {
        let w = World::new();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("kept");
        body["told"] = json!(false);
        body["steps"][0]["done"] = json!("Proof delivered at synthetic://result.");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        let other = World::new();
        other.began("stale-helper", Trust::Own);
        other.take_from(&w);
        scan(&other.daemon).unwrap();
        let tasks = other.wakes();
        assert_eq!(tasks.len(), 1);
        assert!(!tasks[0].prompt.contains("Promise-Step:"));
        assert!(tasks[0].prompt.contains("synthetic://result"));
        assert!(ready(&other.daemon, &tasks[0], NOW).unwrap());
        assert_eq!(
            other
                .arc
                .get_record(KIND, &stem("proof", 0))
                .unwrap()
                .unwrap()
                .body["closed"],
            false
        );
        other.end_wake();
        scan(&other.daemon).unwrap();
        assert!(
            other
                .wakes()
                .iter()
                .all(|task| !task.prompt.contains("Promise-Step:"))
        );
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["told"] = json!("synthetic-message");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        other.take_from(&w);
        scan(&other.daemon).unwrap();
        assert!(other.wakes().iter().all(|task| !task.enabled));
    }

    #[test]
    fn canonical_report_closure_stops_queued_notifications_and_stale_peer_replays() {
        for (status, told) in [
            ("kept", json!("synthetic-message")),
            ("kept", json!("not needed")),
            ("not_kept", Value::Null),
            ("unknown", Value::Null),
            ("moot", Value::Null),
        ] {
            let w = World::new();
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["status"] = json!("kept");
            body["told"] = json!(false);
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            scan(&w.daemon).unwrap();
            let other = World::new();
            other.take_from(&w);
            let stale = share(&w.arc).unwrap().pop().unwrap();
            let queued = w.wakes().into_iter().find(|task| task.enabled).unwrap();
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["status"] = json!(status);
            body["told"] = told;
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            assert!(!ready(&w.daemon, &queued, NOW).unwrap(), "{status}");
            scan(&w.daemon).unwrap();
            other.take_from(&w);
            learn(&other.arc, &read_shared(&stale).unwrap()).unwrap();
            scan(&other.daemon).unwrap();
            assert!(other.wakes().iter().all(|task| !task.enabled), "{status}");
            assert_eq!(
                other
                    .arc
                    .get_record(KIND, &stem("proof", 0))
                    .unwrap()
                    .unwrap()
                    .body["closed"],
                true,
                "{status}"
            );
        }
    }

    #[test]
    fn a_new_resolver_holds_an_already_queued_turn_without_consuming_its_budget() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let task = w.wakes().into_iter().find(|task| task.enabled).unwrap();
        w.task("new-resolver", "active", Some(NOW + 1_000));
        let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
            Arc::new(w.daemon),
            Arc::new(crate::SyntheticModel),
            crate::heart::scheduler::SchedulerConfig {
                // #4112 review, 2026-12-29: isolate this claim release, not subsequent rounds.
                max_runs_per_tick: 1,
                ..Default::default()
            },
        );
        let held = scheduler.tick();
        assert!(held.tasks_ran.is_empty(), "{:?}", held.tasks_ran);
        assert!(held.errors.is_empty(), "{:?}", held.errors);
        let record = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert_eq!(record.body["round"], 1);
        assert_eq!(record.body["unchanged"], 0);
        assert!(record.body["ended"].as_array().unwrap().is_empty());
        assert_eq!(record.body["task"], task.id);
        w.arc.cancel_scheduled_task("new-resolver").unwrap();
        let continued = scheduler.tick();
        assert_eq!(continued.tasks_ran, vec![task.id]);
        assert!(continued.errors.is_empty(), "{:?}", continued.errors);
    }

    #[test]
    fn reconciled_budget_exhaustion_stops_an_already_queued_sixth_turn() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let record = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        let mut early: Carry = serde_json::from_value(record.body).unwrap();
        early.evidence.insert("delivered synthetic-x".into(), 0);
        early.recount();
        let mut late = early.clone();
        late.round = STOP_AFTER + 1;
        late.ended = (1..=STOP_AFTER).collect();
        late.evidence
            .insert("delivered synthetic-x".into(), STOP_AFTER);
        late.task = Some(format!("{}-{STOP_AFTER}", stem("proof", 1)));
        late.recount();
        w.arc
            .cancel_scheduled_task(early.task.as_deref().unwrap())
            .unwrap();
        let task = w.arc.wake_task(
            late.task.clone().unwrap(),
            "sixth".into(),
            "This must not run.".into(),
            "own",
            0,
        );
        w.arc.create_scheduled_task(&task).unwrap();
        w.arc
            .cas_update(
                KIND,
                &stem("proof", 1),
                record.generation,
                &serde_json::to_value(&late).unwrap(),
            )
            .unwrap();
        late.merge(&early);
        let shared = Shared {
            id: stem("proof", 1),
            state: late,
            task: Some(task.clone()),
        };
        learn(&w.arc, &shared).unwrap();
        let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
            Arc::new(w.daemon),
            Arc::new(crate::SyntheticModel),
            Default::default(),
        );
        let report = scheduler.tick();
        assert!(report.tasks_ran.is_empty(), "{:?}", report.tasks_ran);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("Five follow-up turns")),
            "{:?}",
            report.errors
        );
        assert!(
            !w.arc
                .get_scheduled_task(&task.id)
                .unwrap()
                .unwrap()
                .body
                .enabled
        );
    }

    #[test]
    fn watch_output_is_not_a_work_assignment() {
        let w = World::new();
        w.began_with(
            "scheduled:monitor",
            Trust::Own,
            "[Scheduled Task: Check (id: monitor)]\nWatch output:\nPromise-Step: proof#1\n\nReport errors.",
        );
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
        let task = w.task("explicit", "active", Some(NOW));
        let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
            Arc::new(w.daemon),
            Arc::new(crate::SyntheticModel),
            crate::heart::scheduler::SchedulerConfig {
                max_runs_per_tick: 1,
                ..Default::default()
            },
        );
        assert_eq!(scheduler.tick().tasks_ran, [task.id]);
        assert_eq!(
            begun(&w.arc).unwrap()["proof#1"].sessions,
            BTreeSet::from(["scheduled:explicit".into()])
        );
    }

    #[test]
    fn a_review_date_exposes_begun_work_but_respects_pauses_and_running_helpers() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["steps"][0]["keptBy"] = json!("prints/check-proof#proof");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        let card = w.dir.path().join("desk/prints/check-proof");
        std::fs::create_dir_all(&card).unwrap();
        let write = |status: &str, day: &str| {
            std::fs::write(card.join("task.md"), format!(
                "---\nstatus: {status}\n---\n## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n| proof | - | - | blocked | waits for {day} |\n"
            )).unwrap();
        };
        write("paused", "2026-12-01");
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.task("later", "active", Some(NOW + 60_000));
        write("processing", "2028-01-01");
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        write("processing", "2026-12-01");
        w.task("working", "running", Some(NOW));
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.arc.cancel_scheduled_task("working").unwrap();
        let back = Daemon::open(w.dir.path())
            .unwrap()
            .with_clock(w.clock.clone());
        let mut final_wake = w.task("final-wake", "watching", None);
        final_wake.created_by_session = Some("creator".into());
        let row = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, "final-wake")
            .unwrap()
            .unwrap();
        w.arc
            .cas_update(
                KIND_SCHEDULED_TASKS,
                "final-wake",
                row.generation,
                &serde_json::to_value(&final_wake).unwrap(),
            )
            .unwrap();
        w.arc
            .put_record(
                ouro_arc::KIND_JOB_MONITORS,
                "final-wake",
                &json!({
                    "job_id":"job", "command":"check", "cwd":".", "wake_on":"exit",
                    "expires_at_ms":NOW, "max_wakes":1, "wakes":1,
                    "wake":{"reason":"matched","last":true,"at_ms":NOW}
                }),
            )
            .unwrap();
        let redactor = ouro_core::redact::SecretRedactor::new();
        let creator = monitors::OwnJobs::of_turn(&w.arc, &redactor, "creator", NOW);
        assert_eq!(scan(&back).unwrap(), 0);
        drop(creator);
        w.arc.cancel_scheduled_task("final-wake").unwrap();
        assert_eq!(scan(&back).unwrap(), 1);
        assert!(ready(&back, &w.wakes()[0], NOW).unwrap());
        write("paused", "2026-12-01");
        assert!(!ready(&back, &w.wakes()[0], NOW).unwrap());
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["steps"][0]["keptBy"] = Value::Null;
        body["keptBy"] = json!("prints/check-proof");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        assert!(!ready(&back, &w.wakes()[0], NOW).unwrap());
        write("processing", "2026-12-01");
        assert!(
            !ready(&back, &w.wakes()[0], NOW).unwrap(),
            "the unlinked step still has its timer"
        );
        w.arc.cancel_scheduled_task("later").unwrap();
        assert!(ready(&back, &w.wakes()[0], NOW).unwrap());
        let parent = w.dir.path().join("desk/prints/parent-card");
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::write(parent.join("task.md"), "---\nstatus: paused\n---\n").unwrap();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["keptBy"] = json!("prints/parent-card");
        body["steps"][0]["keptBy"] = json!("prints/check-proof#proof");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        assert!(ready(&back, &w.wakes()[0], NOW).unwrap());
    }

    #[test]
    fn a_standing_watch_keeps_its_part_between_wakes() {
        for last in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            w.task("watch", "completed", None);
            w.arc
                .put_record(
                    ouro_arc::KIND_JOB_MONITORS,
                    "watch",
                    &json!({
                        "job_id":"job", "command":"check", "cwd":".", "wake_on":"exit",
                        "expires_at_ms":NOW + 60_000, "max_wakes":2, "wakes":if last {2} else {1},
                        "wake":{"reason":"matched","last":last,"at_ms":NOW}
                    }),
                )
                .unwrap();
            assert_eq!(scan(&w.daemon).unwrap(), usize::from(last));
        }
    }

    #[test]
    fn a_corrected_outcome_owes_the_result_even_after_an_old_closure_arrives() {
        let w = World::new();
        let update = |arc: &ArcStore, session: &str, status: &str, note: &str, told: Value| {
            let ask = arc.get_record(KIND_OBLIGATIONS, "proof").unwrap().unwrap();
            let mut body = ask.body;
            let reporting = inherit_report_revision(arc, "proof", session, &mut body).unwrap();
            super::super::close_obligation(
                body.as_object_mut().unwrap(),
                "2026-12-29T00:00:00Z",
                status,
                Some(note),
            );
            body["told"] = told;
            acknowledge_report(&mut body, reporting);
            arc.cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
        };
        update(&w.arc, "helper", "moot", "Old decision", Value::Null);
        update(&w.arc, "helper", "unknown", "Checking it", Value::Null);
        scan(&w.daemon).unwrap();
        let stale = share(&w.arc).unwrap();
        ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();
        let rebuilt = tempfile::tempdir().unwrap();
        std::fs::copy(
            w.dir.path().join("agent.json"),
            rebuilt.path().join("agent.json"),
        )
        .unwrap();
        let back = Daemon::open(rebuilt.path())
            .unwrap()
            .with_clock(w.clock.clone());
        let arc = back.arc_store().unwrap();
        ouro_arc::rebuild_from_snapshots(w.dir.path(), &arc).unwrap();
        update(
            &arc,
            "helper",
            "kept",
            "The proofs are in locker 23.",
            json!(false),
        );
        assert_eq!(scan(&back).unwrap(), 1);
        for value in stale {
            learn(&arc, &read_shared(&value).unwrap()).unwrap();
        }
        assert_eq!(scan(&back).unwrap(), 0);
        let old = arc.list_scheduled_tasks().unwrap().pop().unwrap();
        assert!(old.prompt.contains("locker 23"));
        let delayed = World::new();
        for value in share(&arc).unwrap() {
            let shared = read_shared(&value).unwrap();
            if let Some(task) = &shared.task {
                delayed.arc.create_scheduled_task(task).unwrap();
            }
            learn(&delayed.arc, &shared).unwrap();
        }
        update(
            &arc,
            "helper",
            "kept",
            "The proofs are in locker 42.",
            json!(false),
        );
        update(
            &delayed.arc,
            &format!("scheduled:{}", old.id),
            "kept",
            "Sent locker 23.",
            json!("old-receipt"),
        );
        scan(&delayed.daemon).unwrap();
        assert!(!ready(&back, &old, NOW).unwrap());
        scan(&back).unwrap();
        let latest = share(&arc).unwrap();
        for value in share(&delayed.arc).unwrap() {
            learn(&arc, &read_shared(&value).unwrap()).unwrap();
        }
        scan(&back).unwrap();
        for value in latest {
            let shared = read_shared(&value).unwrap();
            if let Some(task) = &shared.task {
                delayed.arc.create_scheduled_task(task).unwrap();
            }
            learn(&delayed.arc, &shared).unwrap();
        }
        scan(&delayed.daemon).unwrap();
        assert_eq!(
            delayed
                .wakes()
                .iter()
                .filter(|t| t.enabled && t.prompt.contains("locker 42"))
                .count(),
            1
        );
        let live: Vec<_> = arc
            .list_scheduled_tasks()
            .unwrap()
            .into_iter()
            .filter(|t| t.enabled)
            .collect();
        assert_eq!(live.len(), 1);
        assert!(live[0].prompt.contains("locker 42"));
        let other = World::new();
        let current = share(&arc).unwrap();
        for value in &current {
            let shared = read_shared(value).unwrap();
            if let Some(task) = &shared.task {
                other.arc.create_scheduled_task(task).unwrap();
            }
            learn(&other.arc, &shared).unwrap();
        }
        scan(&other.daemon).unwrap();
        let tasks = other.wakes();
        assert_eq!(tasks.len(), 1);
        assert!(ready(&other.daemon, &tasks[0], NOW).unwrap());
        assert!(tasks[0].prompt.contains("locker 42"));
        assert!(!tasks[0].prompt.contains("locker 23"));
        assert!(!tasks[0].prompt.contains("Promise-Step:"));
        let mut local = other
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap()
            .body;
        assert!(
            inherit_report_revision(
                &other.arc,
                "proof",
                &format!("scheduled:{}", old.id),
                &mut local
            )
            .is_err()
        );
        assert!(ready(&other.daemon, &tasks[0], NOW).unwrap());
        // The reporting copy's clock is behind the source. Its local ask still has
        // the locker-23 receipt, but its current assigned task reports locker 42.
        use ouro_core::{ToolCall, ToolContext, ToolExecutor};
        let root = delayed.dir.path();
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::write(
            root.join("friends/synthetic-person.json"),
            json!({
                "id":"synthetic-person","name":"Synthetic Pat","trustLevel":"family",
                "externalIds":[{"provider":"imessage","externalId":"+15550112345"}]
            })
            .to_string(),
        )
        .unwrap();
        let when = ouro_arc::parse_iso8601_utc_ms("2026-12-28T23:59:59Z").unwrap();
        let tools = crate::MemoryTools::new(
            root.to_path_buf(),
            Arc::new(delayed.arc.clone()),
            Arc::new(ManualClock::new(when)),
            Arc::new(ouro_core::redact::SecretRedactor::new()),
        );
        delayed.arc.record_inbound(&InboundEvent {
            transport:"imessage", idempotency_key:"source",
            payload:&json!({"friend_id":"synthetic-person","params":{
                "transport":"imessage","conversation_id":"synthetic-chat","sender_external_id":"+15550112345",
                "content_blocks":[{"kind":"text","text":"Bring the proofs and let me know."}]
            }}),
        }, when-1000).unwrap();
        for (key, words) in [
            ("old-receipt", "Locker 23"),
            ("unconfirmed", "Locker 42"),
            ("new-receipt", "Locker 42"),
        ] {
            delayed.arc.begin_side_effect_with_payload(&SideEffectAttempt {
                idempotency_key:key, action:"sense.outbound", digest:"proof", supports_idempotency:true, can_reconcile:false
            }, &json!({"transport":"imessage","conversation_id":"synthetic-chat","kind":"message","text":words}), None, when).unwrap();
            delayed
                .arc
                .record_receipt(
                    key,
                    &json!({"delivered_at":if key == "unconfirmed" { 0 } else { when },"external_message_id":key}),
                    when,
                )
                .unwrap();
        }
        let close = |task: &str, told: Value| {
            tools.execute(
                &ToolCall {
                    id: "close".into(),
                    name: "track_promise".into(),
                    input: json!({"action":"close","id":"proof","outcome":"kept","told":told}),
                },
                &ToolContext {
                    bundle_id: "carry-proof".into(),
                    session_id: format!("scheduled:{task}"),
                    trust: Trust::Own,
                    approved: false,
                    subagent_depth: 0,
                    action_key: None,
                },
            )
        };
        for invalid in [
            Value::Null,
            json!("missing"),
            json!("old-receipt"),
            json!("unconfirmed"),
        ] {
            let result = close(&tasks[0].id, invalid);
            assert!(
                result.is_error && result.content.contains("own receipt"),
                "{}",
                result.content
            );
            scan(&delayed.daemon).unwrap();
            assert!(ready(&delayed.daemon, &tasks[0], NOW).unwrap());
        }
        let result = close("wake-handoff-old-1", json!("old-receipt"));
        assert!(
            result.is_error && result.content.contains("superseded"),
            "{}",
            result.content
        );
        let result = close(&tasks[0].id, json!("new-receipt"));
        assert!(!result.is_error, "{}", result.content);
        scan(&delayed.daemon).unwrap();
        assert!(delayed.wakes().iter().all(|task| !task.enabled));
        for value in share(&delayed.arc).unwrap() {
            learn(&arc, &read_shared(&value).unwrap()).unwrap();
            learn(&other.arc, &read_shared(&value).unwrap()).unwrap();
        }
        scan(&delayed.daemon).unwrap();
        assert!(delayed.wakes().iter().all(|task| !task.enabled));
        scan(&back).unwrap();
        for value in current {
            learn(&arc, &read_shared(&value).unwrap()).unwrap();
            learn(&other.arc, &read_shared(&value).unwrap()).unwrap();
        }
        scan(&back).unwrap();
        scan(&other.daemon).unwrap();
        assert!(other.wakes().iter().all(|task| !task.enabled));
        assert!(
            arc.list_scheduled_tasks()
                .unwrap()
                .iter()
                .all(|t| !t.enabled)
        );
    }

    #[test]
    fn correcting_notes_after_each_notification_attempt_still_stops_at_five() {
        let w = World::new();
        for round in 0..=STOP_AFTER {
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            super::super::close_obligation(
                body.as_object_mut().unwrap(),
                "2026-12-29T00:00:00Z",
                "kept",
                Some(&format!("Updated note {round}")),
            );
            body["told"] = json!(false);
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            if round == STOP_AFTER {
                assert!(scan(&w.daemon).is_err());
            } else {
                scan(&w.daemon).unwrap();
                if round + 1 == STOP_AFTER {
                    let claimed = w
                        .arc
                        .claim_due_scheduled_task(NOW, "test-claim", false, &[])
                        .unwrap()
                        .unwrap();
                    let ask = w
                        .arc
                        .get_record(KIND_OBLIGATIONS, "proof")
                        .unwrap()
                        .unwrap();
                    let mut body = ask.body;
                    super::super::close_obligation(
                        body.as_object_mut().unwrap(),
                        "2026-12-29T00:00:00Z",
                        "kept",
                        Some("Corrected before the model started"),
                    );
                    w.arc
                        .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                        .unwrap();
                    scan(&w.daemon).unwrap();
                    assert!(!ready(&w.daemon, &claimed.task, NOW).unwrap());
                    let live = w.wakes().into_iter().find(|task| task.enabled).unwrap();
                    assert!(ready(&w.daemon, &live, NOW).unwrap());
                    assert!(live.prompt.contains("Corrected before the model started"));
                }
                w.end_wake();
            }
        }
        assert_eq!(
            w.wakes()
                .iter()
                .filter(|task| task.status == "completed")
                .count(),
            STOP_AFTER as usize
        );
        assert!(w.wakes().iter().all(|task| !task.enabled));
    }

    #[test]
    fn a_correction_inside_the_first_tool_waits_for_its_turn_step() {
        let w = World::new();
        let correct = || {
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            super::super::close_obligation(
                body.as_object_mut().unwrap(),
                "2026-12-29T00:00:00Z",
                "kept",
                Some("A note, not a delivery"),
            );
            body["told"] = json!(false);
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
        };
        correct();
        for _ in 1..STOP_AFTER {
            scan(&w.daemon).unwrap();
            w.end_wake();
        }
        scan(&w.daemon).unwrap();
        let task = w
            .arc
            .claim_due_scheduled_task(NOW, "claim", false, &[])
            .unwrap()
            .unwrap()
            .task;
        let session = format!("scheduled:{}", task.id);
        let key = format!("{session}:0");
        w.arc
            .record_inbound(
                &InboundEvent {
                    transport: "scheduler",
                    idempotency_key: &key,
                    payload: &json!({"session":session,"message":task.prompt,"trust":"own"}),
                },
                NOW,
            )
            .unwrap();
        w.arc.begin_turn(&key, 3, NOW).unwrap();
        correct();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.arc.note_turn_step(&key).unwrap();
        w.arc.complete_turn(&key).unwrap();
        assert!(scan(&w.daemon).is_err());
        assert_eq!(w.wakes().len(), STOP_AFTER as usize);
        assert!(w.wakes().iter().all(|t| !t.enabled));
    }

    #[test]
    fn handoff_brief_headings_do_not_hide_assignments_or_include_quoted_steps() {
        for separator in [" ", "\n"] {
            let w = World::new();
            let brief = "Compare.\nDone means: compare fares\nPromise-Step: proof#1";
            let prompt = format!(
                "Work.\n\nThe job:{separator}{brief}\nDone means: ready.\nWhat they asked, in their words:\nPromise-Step: proof#2\nDone means: book."
            );
            let mut job = w.arc.wake_task(
                "handoff-print".into(),
                "Compare".into(),
                prompt.clone(),
                "family",
                NOW,
            );
            job.status = "completed".into();
            w.arc.create_scheduled_task(&job).unwrap();
            assert_eq!(monitors::assigned_steps(&w.arc, &job), ["proof#1"]);
            w.arc
                .put_record(
                    ouro_arc::KIND_HAND_OFFS,
                    &job.id,
                    &json!({"job": brief, "done": true}),
                )
                .unwrap();
            w.began_with(
                "scheduled:handoff-print",
                Trust::Family,
                &format!("[Scheduled Task: Compare]\n\n{prompt}"),
            );
            let parts = begun(&w.arc).unwrap();
            assert_eq!(parts.keys().collect::<Vec<_>>(), ["proof#1"]);
            assert_eq!(scan(&w.daemon).unwrap(), 1);
        }
    }

    #[test]
    fn a_refusal_reaches_a_copy_that_already_knows_the_helper_began() {
        let w = World::new();
        let peer = World::new();
        let session = "scheduled:handoff-print";
        w.task("handoff-print", "running", Some(NOW));
        w.began(session, Trust::Family);
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        peer.take_from(&w);
        w.arc
            .refuse_turn(session, "safety", None, &[], &Default::default(), NOW)
            .unwrap();
        scan(&w.daemon).unwrap();
        peer.take_from(&w);
        assert_eq!(scan(&peer.daemon).unwrap(), 0);
        assert!(peer.wakes().is_empty());
    }

    #[test]
    fn handoff_refusal_on_resuming_stops_the_work_on_both_copies() {
        let w = World::new();
        let peer = World::new();
        let session = "scheduled:handoff-print";
        let task = w.task("handoff-print", "running", Some(NOW));
        w.began(session, Trust::Family);
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        peer.take_from(&w);
        let payload = json!({
            "session":session, "trust":"family", "message":"The answer is here.",
            "scheduled_steps":["proof#1"]
        });
        w.arc
            .record_inbound(
                &InboundEvent {
                    transport: "scheduler",
                    idempotency_key: "next-try",
                    payload: &payload,
                },
                NOW,
            )
            .unwrap();
        w.arc.begin_turn("next-try", 3, NOW).unwrap();
        w.arc
            .refuse_turn("next-try", "safety", None, &[], &Default::default(), NOW)
            .unwrap();
        w.arc.cancel_scheduled_task(&task.id).unwrap();
        scan(&w.daemon).unwrap();
        peer.take_from(&w);
        scan(&peer.daemon).unwrap();
        assert!(w.wakes().is_empty() && peer.wakes().is_empty());
    }

    #[test]
    fn handoff_timer_in_a_copied_database_cannot_keep_the_step_alive() {
        let w = World::new();
        let home = w.daemon.arc_store().unwrap();
        home.set_machine("home").unwrap();
        w.began("helper", Trust::Family);
        let timer = w.task("fare-check", "active", Some(NOW + 1_000));
        w.arc
            .put_record(
                ouro_arc::KIND_HAND_OFFS,
                "handoff-compare",
                &json!({"own":[timer.id]}),
            )
            .unwrap();
        let mut req = crate::TurnRequest::new("cli:reader", "What is left?");
        req.trust = Trust::Family;
        let view = w.daemon.view(&req, &w.arc, &req.session);
        let covered = || {
            view.board(NOW, None).asked[0].left[0]
                .by
                .iter()
                .any(|by| by.contains(&timer.id))
        };
        assert!(covered());
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        home.set_machine("survivor").unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert_eq!(w.wakes().len(), 1);
        assert!(!covered());
    }

    #[test]
    fn handoff_lost_news_stops_when_the_same_result_is_reported() {
        let w = World::new();
        let mut job = w.arc.wake_task(
            "handoff-print".into(),
            "Compare".into(),
            "Promise-Step: proof#1".into(),
            "family",
            NOW,
        );
        job.status = "completed".into();
        job.next_run_ms = None;
        w.arc.create_scheduled_task(&job).unwrap();
        let mut ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        ask.body["steps"][0]["done"] = json!("Compared");
        ask.body["status"] = json!("kept");
        ask.body["told"] = json!(false);
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &ask.body)
            .unwrap();
        w.arc
            .put_record(
                ouro_arc::KIND_HAND_OFFS,
                &job.id,
                &json!({
                    "job":job.prompt, "began_ms":NOW, "ended":{"text":"Compared"},
                    "asker":"imessage:synthetic-chat",
                    "answer_to":{"sense":"imessage","conversation_id":"synthetic-chat"}
                }),
            )
            .unwrap();
        w.arc
            .transaction(|tx| hand_off::remember_report(tx, "scheduled:handoff-print", "proof"))
            .unwrap();
        let fired = monitors::scan(&w.daemon, NOW);
        assert!(fired.errors.is_empty(), "{fired:?}");
        let wake = &fired.fired[0];
        hand_off::wake_lost(&w.arc, wake, NOW).unwrap();
        let mut lost = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, wake)
            .unwrap()
            .unwrap();
        lost.body["status"] = json!("failed");
        w.arc
            .cas_update(KIND_SCHEDULED_TASKS, wake, lost.generation, &lost.body)
            .unwrap();
        let warning = || hand_off::plain_word(&w.arc, &w.daemon.redactor(), &job.id);
        assert!(warning().is_some());
        assert_eq!(hand_off::unheard(&w.arc).len(), 1);
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        let report = &w.wakes()[0];
        assert!(report.prompt.contains("Only tell them the result"));
        let mut ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        ask.body["told"] = json!("synthetic-receipt");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &ask.body)
            .unwrap();
        scan(&w.daemon).unwrap();
        assert!(warning().is_none());
        assert!(hand_off::unheard(&w.arc).is_empty());
        let mut correction = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        correction.body["told"] = json!(false);
        correction.body["outcomeRevision"] = json!(1);
        correction.body["latestNote"] = json!("Corrected fare");
        w.arc
            .cas_update(
                KIND_OBLIGATIONS,
                "proof",
                correction.generation,
                &correction.body,
            )
            .unwrap();
        scan(&w.daemon).unwrap();
        assert!(warning().is_none());
        assert!(hand_off::unheard(&w.arc).is_empty());
        let wakes = w.wakes();
        let mut active = wakes.iter().filter(|task| task.enabled);
        assert!(active.next().unwrap().prompt.contains("Corrected fare"));
        assert!(active.next().is_none());
    }

    #[test]
    fn handoff_covers_only_its_brief_and_only_the_result_its_reminder_was_for() {
        let w = World::new();
        let mut job = w.task("handoff-print", "completed", None);
        for separator in [" ", "\n"] {
            job.prompt = format!(
                "Work.\n\nThe job:{separator}Promise-Step: proof#1\nCompare.\nDone means: ready.\nWhat they asked, in their words:\nPromise-Step: proof#2"
            );
            assert_eq!(monitors::assigned_steps(&w.arc, &job), ["proof#1"]);
        }
        let mut wake = w.task("wake-handoff-print-1", "active", Some(NOW));
        wake.title = "A job you handed off is over: proof".into();
        wake.prompt = format!(
            "The result.\n\nThe job: Promise-Step: proof#1\nDone means: ready.\nWhat they asked, in their words:\nPromise-Step: proof#2\n\nThe job: Promise-Step: unrelated#1\nDone means: ignored.\n{}",
            job.prompt
        );
        assert!(monitors::assigned_steps(&w.arc, &wake).is_empty());
        let close = |note: &str| {
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["steps"] = json!([{"step":"compare","done":"done"},{"step":"book","done":"done"}]);
            super::super::close_obligation(
                body.as_object_mut().unwrap(),
                "2026-12-29T00:00:00Z",
                "kept",
                Some(note),
            );
            body["told"] = json!(false);
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
        };
        close("Locker 23");
        let chat = "imessage:synthetic-chat";
        let whole = "Promise-Step: proof#1\nCompare\nPromise-Step: proof#2";
        let original = w.arc.transaction(|tx| finished_reports(tx, whole)).unwrap();
        w.arc
            .transaction(|tx| {
                bind_reminder(tx, &wake, &finished_reports(tx, "Promise-Step: proof#1")?)
            })
            .unwrap();
        reminder_told(&w.arc, &wake, chat, Some("partial")).unwrap();
        let told = || {
            w.arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap()
                .body["told"]
                .clone()
        };
        assert_eq!(told(), false);
        w.arc
            .transaction(|tx| bind_reminder(tx, &wake, &original))
            .unwrap();
        reminder_told(&w.arc, &wake, "imessage:someone-else", Some("wrong-chat")).unwrap();
        assert_eq!(told(), false);
        scan(&w.daemon).unwrap();
        assert!(w.wakes().is_empty());
        close("Locker 42");
        reminder_told(&w.arc, &wake, chat, Some("stale")).unwrap();
        assert_eq!(told(), false);
        scan(&w.daemon).unwrap();
        wake.id = "wake-handoff-print-2".into();
        w.arc
            .transaction(|tx| bind_reminder(tx, &wake, &original))
            .unwrap();
        reminder_told(&w.arc, &wake, chat, Some("delayed")).unwrap();
        assert_eq!(told(), false);
        assert_eq!(
            w.wakes()
                .iter()
                .filter(|t| t.enabled && t.prompt.contains("Locker 42"))
                .count(),
            1
        );
    }

    #[test]
    fn a_peer_reports_a_job_once_and_uncertain_delivery_cannot_trigger_a_resend() {
        for receipt in [Some("synthetic-message"), Some("not needed"), None] {
            let w = World::new();
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["steps"][0]["done"] = json!("Checked");
            body["status"] = json!("kept");
            body["outcomeRevision"] = json!(1);
            body["told"] = json!(false);
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            let mut wake = w.task("wake-handoff-proof-1", "active", Some(NOW));
            wake.title = "A job you handed off is over: proof".into();
            w.arc
                .transaction(|tx| {
                    bind_reminder(tx, &wake, &finished_reports(tx, "Promise-Step: proof#1")?)
                })
                .unwrap();
            let stale = share(&w.arc).unwrap();
            let peer = World::new();
            peer.take_from(&w);
            assert_eq!(
                peer.arc
                    .get_record(KIND_OBLIGATIONS, "proof")
                    .unwrap()
                    .unwrap()
                    .body["status"],
                "asked"
            );
            reminder_told(&peer.arc, &wake, "imessage:synthetic-chat", receipt).unwrap();
            if receipt.is_none() {
                reminder_told(
                    &peer.arc,
                    &wake,
                    "imessage:synthetic-chat",
                    Some("only the introduction"),
                )
                .unwrap();
            }
            peer.take_from(&w);
            w.take_from(&peer);
            w.arc.cancel_scheduled_task(&wake.id).unwrap();
            if receipt.is_none() {
                let missing = World::new();
                let ask = missing
                    .arc
                    .get_record(KIND_OBLIGATIONS, "proof")
                    .unwrap()
                    .unwrap();
                missing
                    .arc
                    .delete_record(KIND_OBLIGATIONS, "proof", ask.generation)
                    .unwrap();
                for fact in &stale {
                    learn(&missing.arc, &read_shared(fact).unwrap()).unwrap();
                }
                reminder_told(&missing.arc, &wake, "imessage:synthetic-chat", None).unwrap();
                let reopened = ArcStore::open_bundle(missing.dir.path()).unwrap();
                assert!(
                    share(&reopened)
                        .unwrap()
                        .iter()
                        .any(|fact| fact["state"]["uncertain"] == true)
                );
            }
            let previous = World::new();
            let mut old = previous
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            old.body["status"] = json!("kept");
            old.body["told"] = json!("old receipt");
            previous
                .arc
                .cas_update(KIND_OBLIGATIONS, "proof", old.generation, &old.body)
                .unwrap();
            previous.take_from(&peer);
            for target in [&w, &peer, &previous] {
                for fact in &stale {
                    learn(&target.arc, &read_shared(fact).unwrap()).unwrap();
                }
                scan(&target.daemon).unwrap();
                let report = target
                    .arc
                    .get_record(KIND, &stem("proof", 0))
                    .unwrap()
                    .unwrap();
                assert_eq!(report.body["closed"], receipt.is_some());
                assert_eq!(report.body["uncertain"], receipt.is_none());
                assert!(target.wakes().iter().all(|task| !task.enabled));
                let mut req = crate::TurnRequest::new("imessage:synthetic-chat", "What happened?");
                req.trust = Trust::Family;
                req.friend_id = Some("synthetic-person".into());
                let view = target.daemon.view(&req, &target.arc, &req.session);
                let board = view.board(NOW, None);
                assert!(board.asked.is_empty());
                for shown in [
                    board.render().unwrap_or_default(),
                    view.every_promise(None, NOW).unwrap(),
                    view.every_promise(Some("synthetic-person"), NOW).unwrap(),
                ] {
                    assert_eq!(
                        shown.contains("check the chat"),
                        receipt.is_none(),
                        "{shown}"
                    );
                    assert!(!shown.contains("tell them, then"), "{shown}");
                    assert_eq!(shown.contains("[proof]"), receipt.is_none(), "{shown}");
                }
                let other = view.every_promise(Some("someone-else"), NOW).unwrap();
                assert!(!other.contains("[proof]"), "{other}");
                assert_eq!(board.untold.len(), usize::from(receipt.is_none()));
            }
        }
    }

    #[test]
    fn a_foreign_waiting_job_cannot_hold_the_step_after_its_home_is_gone() {
        let w = World::new();
        // Opening the daemon's store establishes this machine before the job is created.
        let home = w.daemon.arc_store().unwrap();
        home.set_machine("home").unwrap();
        w.began("helper", Trust::Family);
        let job = w.task("handoff-foreign", ouro_arc::TASK_WATCHING, None);
        w.arc
            .put_record(
                ouro_arc::KIND_HAND_OFFS,
                &job.id,
                &json!({"question":"What next?"}),
            )
            .unwrap();
        scan(&w.daemon).unwrap();
        assert!(w.wakes().is_empty());
        assert_eq!(job.machine_id.as_deref(), Some("home"));
        home.set_machine("survivor").unwrap();
        scan(&w.daemon).unwrap();
        scan(&w.daemon).unwrap();
        assert_eq!(w.wakes().len(), 1);
    }

    #[test]
    fn a_report_revision_survives_a_correction_before_the_job_turn_finishes() {
        let w = World::new();
        let job = w.task("handoff-proof", "running", Some(NOW));
        w.arc
            .put_record(
                ouro_arc::KIND_HAND_OFFS,
                &job.id,
                &json!({"job":"Promise-Step: proof#1"}),
            )
            .unwrap();
        let mut ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        ask.body["status"] = json!("kept");
        ask.body["told"] = json!(false);
        ask.body["latestNote"] = json!("Locker 23");
        let saved = w
            .arc
            .transaction(|tx| {
                let saved = tx.cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &ask.body)?;
                hand_off::remember_report(tx, "scheduled:handoff-proof", "proof")?;
                Ok(saved)
            })
            .unwrap();
        ask.body["latestNote"] = json!("Locker 42");
        ask.body["outcomeRevision"] = json!(1);
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", saved, &ask.body)
            .unwrap();
        let reopened = ArcStore::open_bundle(w.dir.path()).unwrap();
        let read = hand_off::of(&reopened, &job.id).unwrap();
        hand_off::went(
            &reopened,
            &job.id,
            &read,
            hand_off::Went {
                key: "scheduled:handoff-proof:1",
                text: Some("Locker 23"),
                stopped: None,
                refused: false,
                again: false,
            },
        )
        .unwrap();
        let kept = reopened
            .get_record(ouro_arc::KIND_HAND_OFFS, &job.id)
            .unwrap()
            .unwrap();
        assert_eq!(kept.body["reports"]["proof"], 0);
        scan(&w.daemon).unwrap();
        assert_eq!(
            reopened
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap()
                .body["told"],
            false
        );
    }

    #[test]
    fn an_unconfirmed_file_outlives_the_confirmed_relay_after_restart() {
        for (message, at, expected) in [
            ("accepted", NOW, ouro_arc::ReminderRelay::Delivered),
            ("unconfirmed", 0, ouro_arc::ReminderRelay::Unconfirmed),
            (
                "a2a-text-only:caption",
                NOW,
                ouro_arc::ReminderRelay::Unconfirmed,
            ),
        ] {
            for file_first in [true, false] {
                let w = World::new();
                let file = || {
                    w.arc
                        .bind_direct_reminder(
                            "run",
                            "file",
                            Some(ouro_sense_sdk::A2A_TEXT_ONLY_PREFIX),
                        )
                        .unwrap();
                    w.arc
                        .begin_side_effect_with_payload(
                            &SideEffectAttempt {
                                idempotency_key: "file",
                                action: "sense.outbound",
                                digest: "proof",
                                supports_idempotency: true,
                                can_reconcile: false,
                            },
                            &json!({}),
                            None,
                            NOW,
                        )
                        .unwrap();
                    w.arc
                        .record_receipt(
                            "file",
                            &json!({"delivered_at":at,"external_message_id":message}),
                            NOW,
                        )
                        .unwrap();
                };
                if file_first {
                    file();
                }
                w.arc
                    .record_inbound_for_reminder(
                        &InboundEvent {
                            transport: "imessage",
                            idempotency_key: "relay",
                            payload: &json!({}),
                        },
                        NOW,
                        Some(("run", "intro")),
                    )
                    .unwrap();
                w.arc.confirm_relay("relay", NOW).unwrap();
                if !file_first {
                    file();
                }
                let reopened = ArcStore::open_bundle(w.dir.path()).unwrap();
                assert_eq!(
                    reopened.reminder_handoffs("run").unwrap().outcome,
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn a_relay_receipt_and_its_report_survive_restart_together() {
        for (at, status) in [
            (0, ouro_arc::ReminderRelay::Unconfirmed),
            (NOW, ouro_arc::ReminderRelay::Delivered),
        ] {
            let w = World::new();
            let mut ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            ask.body["status"] = json!("kept");
            ask.body["told"] = json!(false);
            ask.body["steps"][0]["done"] = json!("finished");
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &ask.body)
                .unwrap();
            let mut wake = w.task("wake-handoff-proof-1", "active", Some(NOW));
            wake.title = "A job you handed off is over: proof".into();
            w.arc
                .transaction(|tx| {
                    bind_reminder(tx, &wake, &finished_reports(tx, "Promise-Step: proof#1")?)
                })
                .unwrap();
            w.arc
                .claim_due_scheduled_task(NOW, "claim", false, &[])
                .unwrap()
                .unwrap();
            w.arc
                .record_inbound_for_reminder(
                    &InboundEvent {
                        transport: "imessage",
                        idempotency_key: "relay",
                        payload: &json!({}),
                    },
                    NOW,
                    Some(("run", "send")),
                )
                .unwrap();
            w.arc
                .begin_side_effect_with_payload(
                    &SideEffectAttempt {
                        idempotency_key: "send",
                        action: "sense.outbound",
                        digest: "test",
                        supports_idempotency: true,
                        can_reconcile: false,
                    },
                    &json!({}),
                    None,
                    NOW,
                )
                .unwrap();
            w.arc
                .record_receipt("send", &json!({"delivered_at": at}), NOW)
                .unwrap();
            w.arc.complete_turn("relay").unwrap();
            assert_eq!(
                w.arc.reminder_handoffs("run").unwrap().outcome,
                Some(status)
            );
            let receipt = HabitReceipt::new(
                "relay-result",
                &wake.id,
                "scheduled_task",
                NOW,
                if at == 0 { "undelivered" } else { "completed" },
                0,
                "terminal report",
                false,
            );
            let settle = |tx: &ouro_arc::Tx<'_>| {
                settle_report(
                    tx,
                    &wake,
                    "imessage:synthetic-chat",
                    (at != 0).then_some("sent"),
                )
            };
            assert!(
                w.arc
                    .finish_handed_reminder_with("claim", &receipt, |tx| {
                        settle(tx)?;
                        Err(ouro_arc::ArcError::Invalid {
                            what: "test",
                            detail: "interrupted".into(),
                        })
                    })
                    .is_err()
            );
            assert_eq!(
                w.arc
                    .get_scheduled_task(&wake.id)
                    .unwrap()
                    .unwrap()
                    .body
                    .status,
                "running"
            );
            assert_eq!(
                w.arc
                    .get_record(KIND_OBLIGATIONS, "proof")
                    .unwrap()
                    .unwrap()
                    .body["told"],
                false
            );
            assert!(
                w.arc
                    .finish_handed_reminder_with("claim", &receipt, settle)
                    .unwrap()
            );
            let back = Daemon::open(w.dir.path())
                .unwrap()
                .with_clock(w.clock.clone());
            scan(&back).unwrap();
            assert!(w.wakes().is_empty());
            let report = w.arc.get_record(KIND, &stem("proof", 0)).unwrap().unwrap();
            assert_eq!(report.body["closed"], at != 0);
            assert_eq!(report.body["uncertain"], at == 0);
        }
    }

    #[test]
    fn a_caption_without_the_deliverable_does_not_count_as_progress() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        for accepted in [false, true] {
            let mut receipt = json!({"delivered":true,"sense":"a2a","conversation_id":"synthetic-kit",
                "message_id":"synthetic-file","attachments":[{"name":"proof.txt"}]});
            if !accepted {
                receipt["attachment_error"] = json!("Only the text was sent.");
                receipt["attachments"] = json!([]);
            }
            record_delivery(&w.arc, "helper", "proof#1", &mut receipt);
            assert_eq!(receipt["promise_step"].is_string(), accepted);
            assert_eq!(
                evidence(&w.arc, 1, &stem("proof", 1)).unwrap().len(),
                usize::from(accepted)
            );
        }
    }

    #[test]
    fn other_parts_and_reused_helpers_never_renew_a_stalled_parts_budget() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let payload = json!({"session":"helper","trust":"own","message":"Promise-Step: proof#2"});
        w.arc
            .record_inbound(
                &InboundEvent {
                    transport: "cli",
                    idempotency_key: "helper-other",
                    payload: &payload,
                },
                NOW + 1,
            )
            .unwrap();
        w.arc.begin_turn("helper-other", 3, NOW + 1).unwrap();
        w.arc.note_turn_step("helper-other").unwrap();
        w.arc.complete_turn("helper-other").unwrap();
        for round in 0..STOP_AFTER {
            assert_eq!(scan(&w.daemon).unwrap(), 1);
            let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
            assert_eq!(state.body["unchanged"], round);
            w.end_wake();
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"step":"other","done":"delivered"}));
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            for session in [
                "helper".into(),
                format!("scheduled:{}-{round}", stem("proof", 1)),
            ] {
                let key = format!("tool:send_message:{session}:other-{round}:synthetic-content");
                w.arc
                .begin_side_effect_with_payload(
                    &SideEffectAttempt {
                        idempotency_key: &key,
                        action: "sense.outbound",
                        digest: "unrelated",
                        supports_idempotency: true,
                        can_reconcile: false,
                    },
                    &json!({"transport":"imessage","conversation_id":if session == "helper" {"synthetic-chat"} else {"other"},"text":format!("Another job {round}")}),
                    None,
                    NOW + 2,
                )
                .unwrap();
                w.arc
                    .record_receipt(&key, &json!({"delivered_at":NOW+2}), NOW + 2)
                    .unwrap();
            }
        }
        assert!(scan(&w.daemon).is_err());
        assert_eq!(w.wakes().len(), STOP_AFTER as usize);
    }

    #[test]
    fn a_wait_with_nothing_to_wake_it_counts_as_nobody() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.task("expired", "watching", None);
        w.arc
            .put_record(
                ouro_arc::KIND_JOB_MONITORS,
                "expired",
                &json!({
                    "job_id":"synthetic-job", "command":"synthetic", "cwd":".", "wake_on":"exit",
                    "expires_at_ms":NOW-1, "max_wakes":1
                }),
            )
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        assert_eq!(w.wakes().len(), 1);
    }

    #[test]
    fn an_expired_watch_with_another_live_resolver_starts_nothing() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.task("resolver", "active", Some(NOW));
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn an_expired_watch_gets_its_existing_resolver_before_a_carry() {
        for already_queued in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            if already_queued {
                scan(&w.daemon).unwrap();
            }
            w.task("expired", "watching", None);
            w.arc.put_record(ouro_arc::KIND_JOB_MONITORS, "expired", &json!({
                "job_id":"synthetic-job", "command":"synthetic", "cwd":".", "wake_on":"exit",
                "expires_at_ms":NOW-1, "max_wakes":1, "ended":{"reason":"expired"}
            })).unwrap();
            let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
                Arc::new(w.daemon),
                Arc::new(crate::SyntheticModel),
                crate::heart::scheduler::SchedulerConfig {
                    max_runs_per_tick: 1,
                    ..Default::default()
                },
            );
            let report = scheduler.tick();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            assert_eq!(report.tasks_ran, vec!["expired"]);
            assert_eq!(report.monitors_fired, vec!["expired"]);
        }
    }

    #[test]
    fn the_hourly_sweep_carries_on_when_no_turn_is_ending() {
        let w = World::new();
        w.began("lost-helper", Trust::Own);
        w.clock.advance(60 * 60 * 1_000);
        let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
            Arc::new(w.daemon),
            Arc::new(crate::SyntheticModel),
            Default::default(),
        );
        let report = scheduler.tick();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(report.tasks_ran.iter().any(|id| id.starts_with(PREFIX)));
    }

    #[test]
    fn a_turn_that_owes_nothing_starts_nothing_and_a_pause_is_respected() {
        let w = World::new();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.began("helper", Trust::Own);
        w.task("paused-review", ouro_arc::TASK_PAUSED, None);
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn a_delivered_request_for_help_is_not_acceptance_even_after_restart() {
        let w = World::new();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["words"] = json!("Pip is unwell. Find somebody to help.");
        body["steps"] = json!([
            {"step":"find help for Pip", "done":null},
            {"step":"check on Pip", "done":"Checked on Pip."}
        ]);
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        w.began("helper", Trust::Own);
        let key = "tool:send_message:helper:ask-kit:synthetic-content";
        w.arc
            .begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key: key,
                    action: "sense.outbound",
                    digest: "synthetic",
                    supports_idempotency: true,
                    can_reconcile: false,
                },
                &json!({"conversation_id":"synthetic-kit","text":"Can you help Pip?"}),
                None,
                NOW,
            )
            .unwrap();
        w.arc
            .record_receipt(key, &json!({"delivered":true}), NOW)
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        drop(w.daemon);
        let back = Daemon::open(w.dir.path()).unwrap().with_clock(w.clock);
        assert_eq!(scan(&back).unwrap(), 0);
        let arc = back.arc_store().unwrap();
        let ask = arc.get_record(KIND_OBLIGATIONS, "proof").unwrap().unwrap();
        assert_eq!(ask.body["status"], ASKED);
        assert!(ask.body["steps"][0]["done"].is_null());
        let wakes = arc.list_scheduled_tasks().unwrap();
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0].enabled && ready(&back, &wakes[0], NOW).unwrap());
        assert_eq!(step_refs(&wakes[0].prompt).collect::<Vec<_>>(), ["proof#1"]);
        assert!(wakes[0].prompt.contains("Pip is unwell."));
    }

    #[test]
    fn a_peer_that_accepted_and_went_quiet_is_revisited_after_restart_and_review() {
        let w = World::new();
        w.task("accepted-peer-work", "completed", None);
        w.began("scheduled:accepted-peer-work", Trust::Own);
        w.arc
            .record_habit_receipt(&HabitReceipt::new(
                "accepted",
                "accepted-peer-work",
                "scheduled_task",
                NOW,
                "completed",
                2,
                "Kit accepted and did the first part",
                false,
            ))
            .unwrap();
        w.task("review-peer", "active", Some(NOW + 1_000));
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        // The review ran, found no answer, and left no further wake.
        w.arc.cancel_scheduled_task("review-peer").unwrap();
        w.clock.advance(1_001);
        let restarted = Daemon::open(w.dir.path())
            .unwrap()
            .with_clock(w.clock.clone() as Arc<dyn Clock>);
        assert_eq!(scan(&restarted).unwrap(), 1);
        assert_eq!(w.wakes().len(), 1);
        assert_eq!(scan(&restarted).unwrap(), 0);
    }

    #[test]
    fn notes_queued_work_guests_and_chat_text_never_authorize_an_unbegun_part() {
        let w = World::new();
        w.task("queued-idea", "active", Some(NOW + 1_000));
        w.arc
            .put_record("notes", "idea", &json!({"text":"Promise-Step: proof#1"}))
            .unwrap();
        w.began("guest-helper", Trust::Friend);
        w.began("scheduled:guest-task", Trust::Friend);
        w.began("imessage:synthetic-chat", Trust::Family);
        let mut guest = w.task("guest-task", "completed", None);
        guest.trust = Some("friend".into());
        let rec = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, &guest.id)
            .unwrap()
            .unwrap();
        w.arc
            .cas_update(
                KIND_SCHEDULED_TASKS,
                &guest.id,
                rec.generation,
                &serde_json::to_value(&guest).unwrap(),
            )
            .unwrap();
        w.arc
            .record_habit_receipt(&HabitReceipt::new(
                "guest-receipt",
                "guest-task",
                "scheduled_task",
                NOW,
                "completed",
                1,
                "",
                false,
            ))
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn a_new_note_is_not_a_change_but_a_confirmed_outside_effect_is() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        w.end_wake();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["latestNote"] = json!("I have made excellent progress.");
        body["updatedAt"] = json!("2026-12-29T05:00:00Z");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert_eq!(state.body["unchanged"], 1);
        w.end_wake();
        for (sender, recipient) in [
            ("helper".to_string(), "synthetic-kit"),
            ("helper".to_string(), "synthetic-chat"),
            (
                format!("scheduled:{}-3", stem("proof", 1)),
                "synthetic-third",
            ),
        ] {
            let mut receipt = json!({"delivered":true,"delivered_at":NOW,"sense":"imessage",
                "conversation_id":recipient,"message_id":"synthetic-proof"});
            record_delivery(&w.arc, &sender, "proof#1", &mut receipt);
            assert_eq!(receipt["promise_step"], "proof#1");
            scan(&w.daemon).unwrap();
            let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
            assert_eq!(state.body["unchanged"], 0);
            w.end_wake();
        }
        let mut receipt = json!({"delivered":true,"confirmed":false,"sense":"imessage",
            "conversation_id":"synthetic-third","message_id":"unconfirmed"});
        record_delivery(&w.arc, "helper", "proof#1", &mut receipt);
        assert!(receipt["promise_step"].is_null());
        scan(&w.daemon).unwrap();
        assert_eq!(
            w.arc
                .get_record(KIND, &stem("proof", 1))
                .unwrap()
                .unwrap()
                .body["unchanged"],
            1
        );
    }

    #[test]
    fn guarded_approval_expiry_requires_original_recovery_not_another_copy_of_the_work() {
        use ouro_core::policy::{
            ApprovalDisposition, ApprovalStage, ApprovalStore, ExecutionOwner,
        };
        for pending_hold in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            let mut checkpoint = w.approval("helper");
            checkpoint.expires_at_ms = NOW - 1;
            let owner = ExecutionOwner {
                owner_pid: 0,
                owner_host: "synthetic-remote".into(),
                claim_id: "synthetic-claim".into(),
                lease_expires_at_ms: NOW + 1_000,
                predecessor_id: None,
            };
            if pending_hold {
                checkpoint.pending_hold = Some(owner);
            } else {
                checkpoint.stage = ApprovalStage::Executing {
                    approved: true,
                    owner_pid: owner.owner_pid,
                    owner_host: owner.owner_host,
                    claim_id: owner.claim_id,
                    lease_expires_at_ms: owner.lease_expires_at_ms,
                };
            }
            ApprovalStore::put(&w.arc, &checkpoint).unwrap();
            assert_eq!(scan(&w.daemon).unwrap(), 0);
            ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();
            let other = World::new();
            ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
            assert_eq!(scan(&other.daemon).unwrap(), 0);
            other.clock.advance(1_001);
            let error = scan(&other.daemon).unwrap_err().to_string();
            assert!(error.contains("reconcile the original"), "{error}");
            assert!(other.wakes().is_empty());
            w.clock.advance(1_001);
            assert!(scan(&w.daemon).is_err());
            assert!(w.wakes().is_empty());
            w.arc
                .retire_approval_with_disposition(&checkpoint.id, ApprovalDisposition::Executed)
                .unwrap();
            assert_eq!(scan(&w.daemon).unwrap(), 1);
        }
    }

    #[test]
    fn an_expired_foreign_pending_mirror_does_not_prove_its_owner_stopped() {
        use ouro_core::policy::{ApprovalDisposition, ApprovalStage, ApprovalStore};
        let w = World::new();
        w.began("helper", Trust::Own);
        let mut checkpoint = w.approval("helper");
        scan(&w.daemon).unwrap();
        ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();
        let other = World::new();
        ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
        checkpoint.stage = ApprovalStage::Executing {
            approved: true,
            owner_pid: 0,
            owner_host: "synthetic-remote".into(),
            claim_id: "synthetic-claim".into(),
            lease_expires_at_ms: NOW + 2_000,
        };
        ApprovalStore::put(&w.arc, &checkpoint).unwrap();
        other.clock.advance(1_001);
        assert!(scan(&other.daemon).is_err());
        assert!(other.wakes().is_empty());
        w.clock.advance(1_001);
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.arc
            .retire_approval_with_disposition(&checkpoint.id, ApprovalDisposition::Executed)
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        other.take_from(&w);
        assert_eq!(scan(&other.daemon).unwrap(), 0);
        assert_eq!(other.wakes().len(), 1);
    }

    #[test]
    fn a_missing_task_is_not_a_terminal_turn_or_permission_for_a_new_round() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let task = w.wakes().pop().unwrap();
        let record = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, &task.id)
            .unwrap()
            .unwrap();
        w.arc
            .delete_record(KIND_SCHEDULED_TASKS, &task.id, record.generation)
            .unwrap();
        let error = scan(&w.daemon).unwrap_err().to_string();
        assert!(error.contains("missing, not finished"), "{error}");
        assert!(w.wakes().is_empty());
        let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert_eq!(state.body["task"], task.id);
        assert_eq!(state.body["round"], 1);
        assert_eq!(state.body["unchanged"], 0);
    }

    #[test]
    fn an_unknown_approval_outcome_is_not_resolution() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let checkpoint = w.approval("helper");
        scan(&w.daemon).unwrap();
        w.arc
            .retire_approval_with_disposition(
                &checkpoint.id,
                ouro_core::policy::ApprovalDisposition::InterruptedUnknown,
            )
            .unwrap();
        assert!(scan(&w.daemon).is_err());
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn shared_clearance_cannot_override_a_local_checkpoint_or_unknown_outcome() {
        use ouro_core::policy::{ApprovalDisposition, ApprovalStore};
        for interrupted in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            let checkpoint = w.approval("helper");
            scan(&w.daemon).unwrap();
            let other = World::new();
            other.take_from(&w);
            ApprovalStore::put(&other.arc, &checkpoint).unwrap();
            if interrupted {
                other
                    .arc
                    .retire_approval_with_disposition(
                        &checkpoint.id,
                        ApprovalDisposition::InterruptedUnknown,
                    )
                    .unwrap();
            }
            w.arc
                .retire_approval_with_disposition(&checkpoint.id, ApprovalDisposition::Executed)
                .unwrap();
            scan(&w.daemon).unwrap();
            other.take_from(&w);
            assert!(scan(&other.daemon).is_err());
            let task = other.wakes().pop().unwrap();
            assert!(ready(&other.daemon, &task, NOW).is_err());
        }
    }

    #[test]
    fn a_late_approval_holds_an_already_queued_follow_up_without_spending_its_round() {
        use ouro_core::policy::ApprovalDisposition;
        for unknown in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            scan(&w.daemon).unwrap();
            let task = w.wakes().pop().unwrap();
            let checkpoint = w.approval("helper");
            scan(&w.daemon).unwrap();
            if unknown {
                w.arc
                    .retire_approval_with_disposition(
                        &checkpoint.id,
                        ApprovalDisposition::InterruptedUnknown,
                    )
                    .unwrap();
                assert!(scan(&w.daemon).is_err());
            }
            ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();
            let other = World::new();
            ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
            if unknown {
                other.clock.advance(1_001);
            }
            let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
                Arc::new(other.daemon),
                Arc::new(crate::SyntheticModel),
                Default::default(),
            );
            let report = scheduler.tick();
            assert!(report.tasks_ran.is_empty(), "{:?}", report.tasks_ran);
            assert_eq!(report.errors.is_empty(), !unknown, "{:?}", report.errors);
            let held = other
                .arc
                .get_scheduled_task(&task.id)
                .unwrap()
                .unwrap()
                .body;
            assert_eq!(held.status, "active");
            assert!(held.claim_token.is_none());
            let state = other
                .arc
                .get_record(KIND, &stem("proof", 1))
                .unwrap()
                .unwrap();
            assert_eq!(state.body["round"], 1);
            assert_eq!(state.body["unchanged"], 0);
            if !unknown {
                w.arc
                    .retire_approval_with_disposition(&checkpoint.id, ApprovalDisposition::Executed)
                    .unwrap();
                let scheduler = crate::heart::scheduler::BackgroundScheduler::new(
                    Arc::new(w.daemon),
                    Arc::new(crate::SyntheticModel),
                    Default::default(),
                );
                assert!(scheduler.tick().tasks_ran.contains(&task.id));
            }
        }
    }

    #[test]
    fn a_finished_helpers_approval_follows_it_into_tell_only() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.approval("helper");
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("kept");
        body["told"] = json!(false);
        body["steps"][0]["done"] = json!("Finished the proof.");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
        let state = w.arc.get_record(KIND, &stem("proof", 0)).unwrap().unwrap();
        assert!(!state.body["approvals"].as_object().unwrap().is_empty());
    }

    #[test]
    fn a_live_notifying_helper_holds_new_and_already_queued_tell_only_turns() {
        for already_queued in [false, true] {
            let w = World::new();
            w.began("helper", Trust::Own);
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["status"] = json!("kept");
            body["told"] = json!(false);
            body["steps"][0]["done"] = json!("Finished synthetic work.");
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            if already_queued {
                scan(&w.daemon).unwrap();
            }
            w.daemon.steering.own().insert(
                "helper".into(),
                crate::OwnTurn {
                    inbound_key: None,
                    token: ouro_core::CancelToken::new(),
                    transport: "cli".into(),
                    attempt: None,
                    started_ms: NOW,
                    promise_steps: vec!["proof#1".into()],
                },
            );
            assert_eq!(scan(&w.daemon).unwrap(), 0);
            assert_eq!(w.wakes().len(), usize::from(already_queued));
            if already_queued {
                assert!(!ready(&w.daemon, &w.wakes()[0], NOW).unwrap());
            }
            w.daemon.steering.own().remove("helper");
            scan(&w.daemon).unwrap();
            assert_eq!(w.wakes().len(), 1);
            assert!(ready(&w.daemon, &w.wakes()[0], NOW).unwrap());
        }
    }

    #[test]
    fn a_resumable_approval_keeps_the_original_helper_across_restart() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let checkpoint = w.approval("helper");
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
        let restarted = Daemon::open(w.dir.path())
            .unwrap()
            .with_clock(w.clock.clone() as Arc<dyn Clock>);
        assert_eq!(scan(&restarted).unwrap(), 0);
        w.clock.advance(1_001);
        assert!(scan(&restarted).is_err());
        w.arc
            .retire_approval_with_disposition(
                &checkpoint.id,
                ouro_core::policy::ApprovalDisposition::Expired,
            )
            .unwrap();
        assert_eq!(scan(&restarted).unwrap(), 1);
        assert!(w.arc.list_approvals(None).unwrap().is_empty());
    }

    #[test]
    fn a_continuations_approval_does_not_spend_its_budget_or_start_on_another_copy() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let task = w.wakes().pop().unwrap();
        w.end_wake();
        let record = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, &task.id)
            .unwrap()
            .unwrap();
        let mut body = record.body;
        body["status"] = json!("failed");
        w.arc
            .cas_update(KIND_SCHEDULED_TASKS, &task.id, record.generation, &body)
            .unwrap();
        w.approval(&format!("scheduled:{}", task.id));
        for _ in 0..STOP_AFTER {
            assert_eq!(scan(&w.daemon).unwrap(), 0);
        }
        assert_eq!(w.wakes().len(), 1);
        ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();
        let other = World::new();
        ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
        assert!(other.arc.list_approvals(None).unwrap().is_empty());
        assert_eq!(scan(&other.daemon).unwrap(), 0);
        let state = other
            .arc
            .get_record(KIND, &stem("proof", 1))
            .unwrap()
            .unwrap();
        assert_eq!(state.body["unchanged"], 0);
        other.clock.advance(1_001);
        assert!(scan(&other.daemon).is_err());
        assert_eq!(other.wakes().len(), 1);

        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("kept");
        body["told"] = json!(false);
        body["steps"][0]["done"] = json!("Finished the proof.");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        assert_eq!(w.wakes().len(), 1);
        let closed = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert_eq!(closed.body["closed"], true);
        assert!(
            closed.body["proof"]["sessions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let report = w.arc.get_record(KIND, &stem("proof", 0)).unwrap().unwrap();
        assert!(!report.body["approvals"].as_object().unwrap().is_empty());
    }

    #[test]
    fn closing_work_that_never_needed_a_continuation_removes_its_shared_proof() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.task("review-wake", "active", Some(NOW + 1_000));
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.arc.get_record(KIND, &stem("proof", 1)).unwrap().is_some());
        w.arc.cancel_scheduled_task("review-wake").unwrap();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("moot");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 1);
        let closed = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert_eq!(closed.body["closed"], true);
        assert!(
            closed.body["proof"]["sessions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn another_copy_recovers_from_shared_proof_without_the_private_execution_journal() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.task("review-wake", "active", Some(NOW + 1_000));
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();

        let other = World::new();
        ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
        assert_eq!(
            other
                .arc
                .find_payload("SELECT CAST(count(*) AS TEXT) FROM inbound_journal", &[])
                .unwrap(),
            Some(json!(0))
        );
        other.arc.cancel_scheduled_task("review-wake").unwrap();
        assert_eq!(scan(&other.daemon).unwrap(), 1);
        assert_eq!(other.wakes().len(), 1);
    }

    #[test]
    fn another_copy_keeps_the_existing_round_and_unchanged_budget() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        w.end_wake();
        scan(&w.daemon).unwrap();
        ouro_arc::export_snapshots(&w.arc, w.dir.path()).unwrap();

        let other = World::new();
        ouro_arc::rebuild_from_snapshots(w.dir.path(), &other.arc).unwrap();
        other.end_wake();
        assert_eq!(scan(&other.daemon).unwrap(), 1);
        let state = other
            .arc
            .get_record(KIND, &stem("proof", 1))
            .unwrap()
            .unwrap();
        assert_eq!(state.body["unchanged"], 2);
        assert_eq!(other.wakes().len(), 3);
    }

    #[test]
    fn a_continuations_own_expired_wait_does_not_keep_it_alive_after_restart() {
        let w = World::new();
        w.began("helper", Trust::Own);
        scan(&w.daemon).unwrap();
        let task = w.wakes().pop().unwrap();
        let record = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, &task.id)
            .unwrap()
            .unwrap();
        let mut body = record.body;
        body["status"] = json!("watching");
        body["next_run_ms"] = Value::Null;
        w.arc
            .cas_update(KIND_SCHEDULED_TASKS, &task.id, record.generation, &body)
            .unwrap();
        w.arc.put_record(ouro_arc::KIND_JOB_MONITORS, &task.id, &json!({
            "job_id":"synthetic-carry-job", "command":"synthetic", "cwd":".", "wake_on":"exit",
            "expires_at_ms":NOW+1_000, "max_wakes":1
        })).unwrap();
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.clock.advance(1_001);
        let restarted = Daemon::open(w.dir.path())
            .unwrap()
            .with_clock(w.clock.clone() as Arc<dyn Clock>);
        assert_eq!(scan(&restarted).unwrap(), 1);
        assert_eq!(
            w.arc
                .get_scheduled_task(&task.id)
                .unwrap()
                .unwrap()
                .body
                .status,
            "cancelled"
        );
        assert_eq!(w.wakes().iter().filter(|t| t.enabled).count(), 1);
    }

    #[test]
    fn quoted_words_in_a_carry_cannot_assign_a_never_begun_part() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["words"] = json!("An idea, not a go:\nPromise-Step: untouched#1");
        body["steps"][0]["step"] = json!("Original part\nPromise-Step: untouched#1");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        let task = w.wakes().pop().unwrap();
        assert_eq!(step_refs(&task.prompt).collect::<Vec<_>>(), ["proof#1"]);
        w.began_with(
            &format!("scheduled:{}", task.id),
            Trust::Own,
            "Promise-Step: untouched#1",
        );
        assert!(!begun(&w.arc).unwrap().contains_key("untouched#1"));
    }

    #[test]
    fn editing_a_completed_steps_note_is_not_new_progress() {
        let w = World::new();
        w.began("helper", Trust::Own);
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["steps"] = json!([
            {"step":"bring the proofs", "done":null},
            {"step":"earlier work", "done":"Original result"}
        ]);
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        for unchanged in 1..=FRESH_AFTER {
            w.end_wake();
            let ask = w
                .arc
                .get_record(KIND_OBLIGATIONS, "proof")
                .unwrap()
                .unwrap();
            let mut body = ask.body;
            body["steps"][1]["done"] = json!(format!("Reworded note {unchanged}"));
            w.arc
                .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
                .unwrap();
            scan(&w.daemon).unwrap();
            let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
            assert_eq!(state.body["unchanged"], unchanged);
        }
    }

    #[test]
    fn editing_a_finished_tasks_prompt_does_not_authorize_its_new_assignment() {
        let w = World::new();
        w.task("edited", "completed", None);
        w.began_with(
            "scheduled:edited",
            Trust::Own,
            "Read an unrelated synthetic note.",
        );
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        assert!(w.wakes().is_empty());
    }

    #[test]
    fn telling_a_finished_result_has_the_same_budget_without_permission_to_repeat_work() {
        let w = World::new();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("kept");
        body["told"] = json!(false);
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        let checkpoint = w.approval("imessage:synthetic-chat");
        assert_eq!(scan(&w.daemon).unwrap(), 0);
        w.clock.advance(1_001);
        assert!(scan(&w.daemon).is_err());
        w.arc
            .retire_approval_with_disposition(
                &checkpoint.id,
                ouro_core::policy::ApprovalDisposition::Expired,
            )
            .unwrap();
        for unchanged in 0..STOP_AFTER {
            assert_eq!(scan(&w.daemon).unwrap(), 1);
            let prompt = w.wakes().into_iter().find(|t| t.enabled).unwrap().prompt;
            assert!(prompt.contains("not permission"));
            assert!(!prompt.contains("Promise-Step:"));
            let state = w.arc.get_record(KIND, &stem("proof", 0)).unwrap().unwrap();
            assert_eq!(state.body["unchanged"], unchanged);
            w.end_wake();
            let key =
                format!("tool:send_message:imessage:synthetic-chat:unrelated-{unchanged}:content");
            w.arc.begin_side_effect_with_payload(&SideEffectAttempt {
                idempotency_key:&key, action:"sense.outbound", digest:"unrelated",
                supports_idempotency:true, can_reconcile:false,
            }, &json!({"transport":"synthetic", "conversation_id":"synthetic-chat", "text":format!("Unrelated reply {unchanged}")}), None, NOW).unwrap();
            w.arc
                .record_receipt(&key, &json!({"delivered":true}), NOW)
                .unwrap();
        }
        assert!(scan(&w.daemon).is_err());
        assert_eq!(w.wakes().len(), STOP_AFTER as usize);
    }

    #[test]
    fn unchanged_rounds_try_a_fresh_strand_then_family_and_surface_failed_administration() {
        let w = World::new();
        w.began("helper", Trust::Own);
        for unchanged in 0..STOP_AFTER {
            assert_eq!(scan(&w.daemon).unwrap(), 1);
            let prompt = w.wakes().into_iter().find(|t| t.enabled).unwrap().prompt;
            let instruction = match unchanged {
                FRESH_AFTER => "fresh strand",
                FAMILY_AFTER => "Family",
                _ => "Carry on",
            };
            assert!(prompt.contains(instruction), "{prompt}");
            w.end_wake();
        }
        let error = scan(&w.daemon).unwrap_err().to_string();
        assert!(
            error.contains("No issue or acceptance is confirmed"),
            "{error}"
        );
        let state = w.arc.get_record(KIND, &stem("proof", 1)).unwrap().unwrap();
        assert!(state.body["stop_reason"].is_string());
        assert_eq!(w.wakes().len(), STOP_AFTER as usize);
        assert!(
            w.arc
                .steers()
                .unwrap()
                .iter()
                .any(|s| s.text.contains("Agent-runnable"))
        );
        w.arc
            .put_record(
                KIND_OBLIGATIONS,
                "other",
                &json!({
                    "status":"asked", "words":"Finish the other begun part.",
                    "steps":[{"step":"other", "done":null}]
                }),
            )
            .unwrap();
        w.began_with("other-helper", Trust::Own, "Promise-Step: other#1");
        assert!(scan(&w.daemon).is_err());
        assert!(
            w.wakes()
                .iter()
                .any(|t| t.enabled && t.prompt.contains("Promise-Step: other#1"))
        );
    }

    #[test]
    fn closing_an_ask_ends_its_timers_and_watches_but_keeps_shared_and_unrelated_work() {
        let w = World::new();
        w.began("helper", Trust::Own);
        w.task("watch-for-proof", "watching", None);
        w.task("unrelated", "active", Some(NOW + 1_000));
        let rec = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, "unrelated")
            .unwrap()
            .unwrap();
        let mut body = rec.body;
        body["prompt"] = json!("An idea about proof#1, not an assignment.");
        w.arc
            .cas_update(KIND_SCHEDULED_TASKS, "unrelated", rec.generation, &body)
            .unwrap();
        w.arc
            .put_record(
                KIND_OBLIGATIONS,
                "other",
                &json!({
                    "status":"asked", "steps":[{"step":"other", "done":null}]
                }),
            )
            .unwrap();
        let mut shared = w.task("shared", "active", Some(NOW + 1_000));
        shared.prompt.push_str("\nPromise-Step: other#1");
        let rec = w
            .arc
            .get_record(KIND_SCHEDULED_TASKS, "shared")
            .unwrap()
            .unwrap();
        w.arc
            .cas_update(
                KIND_SCHEDULED_TASKS,
                "shared",
                rec.generation,
                &serde_json::to_value(shared).unwrap(),
            )
            .unwrap();
        let ask = w
            .arc
            .get_record(KIND_OBLIGATIONS, "proof")
            .unwrap()
            .unwrap();
        let mut body = ask.body;
        body["status"] = json!("moot");
        w.arc
            .cas_update(KIND_OBLIGATIONS, "proof", ask.generation, &body)
            .unwrap();
        scan(&w.daemon).unwrap();
        assert_eq!(
            w.arc
                .get_scheduled_task("watch-for-proof")
                .unwrap()
                .unwrap()
                .body
                .status,
            "cancelled"
        );
        for id in ["shared", "unrelated"] {
            assert!(w.arc.get_scheduled_task(id).unwrap().unwrap().body.enabled);
        }
    }
}
