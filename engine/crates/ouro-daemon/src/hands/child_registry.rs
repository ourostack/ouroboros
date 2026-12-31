//! The sub-agents of one bundle, shared by every turn this process runs.
//!
//! Each turn builds its own `DaemonSubagentSpawner`, and every spawner for a bundle holds the
//! bundle's one [`ChildRegistry`], so a later turn can check on, wait for or cancel a child an
//! earlier turn started. The registry holds each child this process runs, with its cancel token
//! and, once the child reports, its result, and it wakes everyone waiting the moment the child
//! reports. `state/ouro.db` keeps every child's record (kind `subagents`), so a result outlives
//! the turn and the process. A child belongs to the conversation that started it: another
//! conversation gets no answer for its id.
//!
//! A child is running here exactly while the registry holds it without a result, and each
//! record names the process that runs it: `boot`, `owner_pid` and `owner_start`, the start
//! token that tells that process from a later one given the same pid. So a record still saying
//! `running` reads as `interrupted` once no process holds its child, and only then:
//! Checkpointed children stay running for the next daemon to claim and resume from their saved
//! steps. [`ChildRegistry::reconcile`] marks older children without checkpoints when another
//! daemon or the CLI opens the bundle, and a lookup marks one whose process is gone. A child another live
//! process runs, such as a sibling daemon on the same bundle, stays `running` until its own
//! record says otherwise. When this platform cannot tell whether a process lives, a child that
//! names its process is left running rather than guessed dead. A record from before owners were
//! named is judged by `boot` alone: interrupted on reconcile, running on lookup. No child looks
//! like it is running forever, and no live one looks interrupted.

use super::SUBAGENT_ARC_KIND;
use ouro_arc::{ArcStore, Record};
use ouro_core::{
    CancelToken, OsRng, SubagentResult, SubagentState, SubagentStatus, Usage, random_hex,
};
use ouro_sandbox::{ProcInfo, inspect_process};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long a wait sleeps before it reads again the record of a child another process runs.
const ELSEWHERE_POLL: Duration = Duration::from_millis(100);

/// How often a wait on a child another process runs checks that process still lives.
const OWNER_POLL: Duration = Duration::from_secs(1);

/// What a child reports when the process running it stopped before it reported.
const INTERRUPTED: &str = "interrupted: the sub-agent stopped before reporting a result, because \
     the process running it stopped. Spawn it again if its work is still needed.";

/// This process's id, saved in the record of every child it runs.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| random_hex(&OsRng, 8))
}

/// This process as the process table shows it, or `None` when this platform cannot inspect
/// processes, so no other process can be judged dead either. A look that fails is tried again.
fn own_process() -> Option<&'static ProcInfo> {
    static OWN: OnceLock<ProcInfo> = OnceLock::new();
    if OWN.get().is_none() {
        let _ = OWN.set(inspect_process(std::process::id()).ok()??);
    }
    OWN.get()
}

/// A process's start token as records keep it: 53 bits, so any JSON reader reads it exactly;
/// 0 when it is unknown (Windows does not report one).
fn start_token(info: &ProcInfo) -> u64 {
    info.start_token & ((1 << 53) - 1)
}

/// This process, as the record of work it runs names it: its `boot` id, `owner_pid` and
/// `owner_start`.
pub(crate) fn owner() -> Value {
    json!({
        "boot": boot_id(),
        "owner_pid": std::process::id(),
        "owner_start": own_process().map_or(0, start_token),
    })
}

/// Whether another process ran the work that names `owner` and is gone for certain. Work that
/// names no owner is from before owners were saved, so from an earlier run.
pub(crate) fn owner_stopped(owner: &Value) -> bool {
    owner["boot"].as_str() != Some(boot_id()) && owner_gone(owner, true)
}

/// Whether the process that ran a `running` child is gone for certain, so no result will ever
/// come for it: this process when it no longer holds it ([`ChildRegistry::interrupt_unheld`]
/// still checks), a pid no live process has, or a pid a later process now has. `legacy` is the
/// answer for a record that names no owner process.
fn owner_gone(body: &Value, legacy: bool) -> bool {
    if body["boot"].as_str() == Some(boot_id()) {
        return true;
    }
    let Some(pid) = body["owner_pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return legacy;
    };
    if own_process().is_none() {
        return false;
    }
    if pid == std::process::id() {
        // This process has the pid now, so the one that ran the child has stopped.
        return true;
    }
    match inspect_process(pid) {
        Err(_) => false,
        Ok(None) => true,
        Ok(Some(info)) if info.zombie => true,
        Ok(Some(info)) => {
            let saved = body["owner_start"].as_u64().unwrap_or(0);
            let live = start_token(&info);
            saved != 0 && live != 0 && saved != live
        }
    }
}

/// A result for a child that ended without running to a reply of its own.
pub(crate) fn ended(status: SubagentStatus, summary: impl Into<String>) -> SubagentResult {
    SubagentResult {
        status,
        summary: summary.into(),
        artifacts: Vec::new(),
        evidence_refs: Vec::new(),
        usage: Usage::default(),
    }
}

/// How long a run has stood still, judged from its cancel token's beats at each look.
#[derive(Default)]
pub(crate) struct IdleMeter {
    beats: u64,
    seen_ms: u64,
    pub(crate) progress_ms: u64,
    idle_ms: u64,
}

impl IdleMeter {
    /// The most idle time one look adds, so a Mac that slept does not wake to find its runs idle.
    const MAX_STEP_MS: u64 = 60_000;

    pub(crate) fn new(now_ms: u64) -> Self {
        Self {
            seen_ms: now_ms,
            progress_ms: now_ms,
            ..Self::default()
        }
    }

    /// Takes a look and answers how long the run has stood still.
    pub(crate) fn observe(&mut self, beats: u64, now_ms: u64) -> u64 {
        if beats == self.beats {
            let since = now_ms.saturating_sub(self.seen_ms);
            self.idle_ms += since.min(Self::MAX_STEP_MS);
        } else {
            self.beats = beats;
            self.progress_ms = now_ms;
            self.idle_ms = 0;
        }
        self.seen_ms = now_ms;
        self.idle_ms
    }
}

struct Child {
    /// The conversation that started it, the only one that sees it.
    session: String,
    cancel: CancelToken,
    /// Set at the first look.
    idle: Option<IdleMeter>,
    /// Its record as saved when it started.
    record: Value,
    result: Option<SubagentResult>,
    /// Whether `result` is saved too, so the entry can go and the store answer for it.
    saved: bool,
}

/// One bundle's sub-agents: the ones this process runs, and the records of all of them.
pub(crate) struct ChildRegistry {
    store: ArcStore,
    children: Mutex<HashMap<String, Child>>,
    reported: Condvar,
}

/// Each bundle's registry, by the canonical path of its database. Held weakly: a registry, with
/// its store connection, lasts while a turn's spawner or a running child uses it.
fn registries() -> MutexGuard<'static, HashMap<PathBuf, Weak<ChildRegistry>>> {
    static REGISTRIES: OnceLock<Mutex<HashMap<PathBuf, Weak<ChildRegistry>>>> = OnceLock::new();
    REGISTRIES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

impl ChildRegistry {
    /// The registry of `store`'s bundle, the same one for every caller in this process.
    pub(crate) fn for_store(store: &ArcStore) -> Arc<Self> {
        let key =
            std::fs::canonicalize(store.path()).unwrap_or_else(|_| store.path().to_path_buf());
        let mut all = registries();
        if let Some(live) = all.get(&key).and_then(Weak::upgrade) {
            return live;
        }
        all.retain(|_, held| held.strong_count() > 0);
        let fresh = Arc::new(Self {
            store: store.clone(),
            children: Mutex::default(),
            reported: Condvar::new(),
        });
        all.insert(key, Arc::downgrade(&fresh));
        fresh
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Child>> {
        self.children.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds a new child of `session` as running, then saves its record, before its thread
    /// starts. `record` says what the child is; this adds whose it is and where it stands.
    #[cfg(test)]
    pub(crate) fn start(&self, id: &str, session: &str, cancel: CancelToken, mut record: Value) {
        if let Some(fields) = record.as_object_mut() {
            fields.insert("parent_session".into(), json!(session));
            fields.insert("state".into(), json!("running"));
            fields.extend(owner().as_object().cloned().unwrap_or_default());
        }
        {
            let mut children = self.lock();
            // A child whose result is saved is answered from the store from now on.
            children.retain(|_, child| !(child.saved && child.result.is_some()));
            children.insert(
                id.to_string(),
                Child {
                    session: session.to_string(),
                    cancel,
                    idle: None,
                    record: record.clone(),
                    result: None,
                    saved: false,
                },
            );
        }
        // Saved only once it is held, so no lookup finds it running here and not held.
        self.save(id, &record);
    }

    /// Saves the opening contract before publishing a new child to its caller.
    pub(crate) fn start_checked(
        &self,
        id: &str,
        session: &str,
        cancel: CancelToken,
        mut record: Value,
    ) -> Result<(), String> {
        record["parent_session"] = json!(session);
        record["state"] = json!("running");
        if let Some(fields) = record.as_object_mut() {
            fields.extend(owner().as_object().cloned().unwrap_or_default());
        }
        let mut children = self.lock();
        self.store
            .put_record(SUBAGENT_ARC_KIND, id, &record)
            .map_err(|e| e.to_string())?;
        children.retain(|_, child| !(child.saved && child.result.is_some()));
        children.insert(
            id.into(),
            Child {
                session: session.into(),
                cancel,
                idle: None,
                record,
                result: None,
                saved: false,
            },
        );
        Ok(())
    }

    pub(crate) fn recoverable(&self, session: Option<&str>) -> Result<Vec<Record>, String> {
        Ok(self
            .store
            .list(SUBAGENT_ARC_KIND)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| r.body["state"] == "running" && r.body.get("checkpoint").is_some())
            .filter(|r| saved_result(&r.body).is_none())
            .filter(|r| session.is_none_or(|s| r.body["parent_session"] == s))
            .filter(|r| owner_gone(&r.body, true))
            .collect())
    }

    pub(crate) fn in_doubt(&self) -> Result<bool, String> {
        let children = self.lock();
        Ok(self
            .store
            .list(SUBAGENT_ARC_KIND)
            .map_err(|e| e.to_string())?
            .iter()
            .any(|r| {
                r.body["state"] == "running"
                    && r.body.get("checkpoint").is_some()
                    && saved_result(&r.body).is_none()
                    && !children.contains_key(&r.id)
            }))
    }

    /// Only one process can take a stopped owner's child. Hold it before releasing this lock.
    pub(crate) fn claim(&self, record: &Record, cancel: CancelToken) -> Result<bool, String> {
        if saved_result(&record.body).is_some() {
            return Ok(false);
        }
        let session = record.body["parent_session"]
            .as_str()
            .ok_or("the child has no parent conversation")?;
        let mut children = self.lock();
        if children.contains_key(&record.id) {
            return Ok(false);
        }
        let mut body = record.body.clone();
        if let Some(fields) = body.as_object_mut() {
            fields.extend(owner().as_object().cloned().unwrap_or_default());
        }
        match self
            .store
            .cas_update(SUBAGENT_ARC_KIND, &record.id, record.generation, &body)
        {
            Err(ouro_arc::ArcError::Conflict { .. }) => return Ok(false),
            Err(error) => return Err(error.to_string()),
            Ok(_) => {}
        }
        children.insert(
            record.id.clone(),
            Child {
                session: session.into(),
                cancel,
                idle: None,
                record: body,
                result: None,
                saved: false,
            },
        );
        Ok(true)
    }

    /// A failed checkpoint stops the turn before its next tool can run.
    pub(crate) fn checkpoint(&self, id: &str, checkpoint: &Value) -> Result<(), String> {
        let mut children = self.lock();
        let child = children.get_mut(id).ok_or("the child is no longer held")?;
        if child.result.is_some() {
            return Err("the child has already ended".into());
        }
        let mut body = child.record.clone();
        body["checkpoint"] = checkpoint.clone();
        self.store
            .transaction(|tx| {
                let saved = tx.get_record(SUBAGENT_ARC_KIND, id)?.ok_or_else(|| {
                    ouro_arc::ArcError::Invalid {
                        what: "child checkpoint",
                        detail: "the child's record is missing".into(),
                    }
                })?;
                if saved.body["boot"] != body["boot"]
                    || saved.body["state"] != "running"
                    || saved_result(&saved.body).is_some()
                {
                    return Err(ouro_arc::ArcError::Invalid {
                        what: "child checkpoint",
                        detail: "the child's record has another owner or has ended".into(),
                    });
                }
                tx.cas_update(SUBAGENT_ARC_KIND, id, saved.generation, &body)
            })
            .map_err(|e| e.to_string())?;
        child.record = body;
        Ok(())
    }

    /// Records a child's result: saves it, then wakes everyone waiting. The first result is
    /// final; a later one is ignored.
    pub(crate) fn finish(
        &self,
        id: &str,
        result: SubagentResult,
        finished_at_ms: u64,
    ) -> Result<(), String> {
        let mut children = self.lock();
        let Some(child) = children.get_mut(id).filter(|child| child.result.is_none()) else {
            return Ok(());
        };
        // The result is authoritative even if the following state update fails.
        let saved = self.store.transaction(|tx| {
            let saved = tx.get_record(SUBAGENT_ARC_KIND, id)?.ok_or_else(|| {
                ouro_arc::ArcError::Invalid {
                    what: "child result",
                    detail: "the child's record is missing".into(),
                }
            })?;
            if saved_result(&saved.body).is_some() {
                return Ok((saved.body, saved.generation, false));
            }
            if saved.body["state"] != "running"
                || ["boot", "owner_pid", "owner_start", "parent_session"]
                    .iter()
                    .any(|field| saved.body[*field] != child.record[*field])
            {
                return Err(ouro_arc::ArcError::Invalid {
                    what: "child result",
                    detail: "the child's record has another owner or has ended".into(),
                });
            }
            let mut body = saved.body;
            body["result"] = json!(result);
            body["finished_at_ms"] = json!(finished_at_ms);
            let generation = tx.cas_update(SUBAGENT_ARC_KIND, id, saved.generation, &body)?;
            Ok((body, generation, true))
        });
        let outcome = match saved {
            Ok((body, generation, mark_finished)) => {
                child.result = saved_result(&body);
                child.record = body.clone();
                child.saved = true;
                if mark_finished {
                    let mut finished = body;
                    finished["state"] = json!("finished");
                    self.store
                        .cas_update(SUBAGENT_ARC_KIND, id, generation, &finished)
                        .map(|_| child.record = finished)
                        .map_err(|error| {
                            format!("the child's terminal result is durable, but its final state could not be saved: {error}. Repair the bundle state storage.")
                        })
                } else {
                    Ok(())
                }
            }
            Err(error) => {
                let error = format!(
                    "the child's result could not be saved: {error}. Repair the bundle state storage before resuming its last durable step."
                );
                child.cancel.cancel();
                child.result = Some(ended(SubagentStatus::Failed, &error));
                Err(error)
            }
        };
        drop(children);
        self.reported.notify_all();
        outcome
    }

    /// Where child `id` stands for a caller in `session`. Another conversation's child is
    /// `Unknown`, like an id no one issued.
    pub(crate) fn state(&self, id: &str, session: &str) -> SubagentState {
        // Its own statement, so the lock is released before the store is read.
        let here = held(&self.lock(), id, session);
        here.unwrap_or_else(|| self.saved_state(id, session, true))
    }

    /// Blocks until child `id` reports or `timeout` passes (`None` waits as long as it takes),
    /// then says where it stands. A child this process runs wakes the wait the moment it
    /// reports; finished and unknown children answer at once.
    pub(crate) fn wait(&self, id: &str, session: &str, timeout: Option<Duration>) -> SubagentState {
        let deadline = timeout.and_then(|t| Instant::now().checked_add(t));
        let remaining = || deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let mut children = self.lock();
        loop {
            match held(&children, id, session) {
                Some(SubagentState::Running) => {}
                Some(state) => return state,
                None => break,
            }
            children = match remaining() {
                Some(left) if left.is_zero() => return SubagentState::Running,
                Some(left) => {
                    self.reported
                        .wait_timeout(children, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .reported
                    .wait(children)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
        drop(children);
        // Not held here: only its record, or its process stopping, can say when it is done.
        let mut judged: Option<Instant> = None;
        loop {
            let judge = judged.is_none_or(|at| at.elapsed() >= OWNER_POLL);
            if judge {
                judged = Some(Instant::now());
            }
            match (self.saved_state(id, session, judge), remaining()) {
                (SubagentState::Running, Some(left)) if left.is_zero() => {
                    return SubagentState::Running;
                }
                (SubagentState::Running, left) => {
                    std::thread::sleep(left.map_or(ELSEWHERE_POLL, |l| l.min(ELSEWHERE_POLL)));
                }
                (state, _) => return state,
            }
        }
    }

    /// How often child `id` of `session` has shown progress here.
    pub(crate) fn beats(&self, id: &str, session: &str) -> u64 {
        let children = self.lock();
        let child = children.get(id).filter(|c| c.session == session);
        child.map_or(0, |c| c.cancel.beats())
    }

    /// Stops each child that made no tool call or model step for `limit` minutes and reports it
    /// at once, since what it hangs on may not notice the stop. A call that named a longer limit
    /// of its own has until then. Returns their ids.
    pub(crate) fn stop_idle_checked(
        &self,
        limit: u64,
        now_ms: u64,
    ) -> Vec<(String, Result<(), String>)> {
        let mut idle = Vec::new();
        for (id, child) in self.lock().iter_mut() {
            let meter = child.idle.get_or_insert_with(|| IdleMeter::new(now_ms));
            let at = child.cancel.progress();
            let still = Duration::from_millis(meter.observe(at.beats, now_ms));
            let limit = Duration::from_secs(limit.saturating_mul(60)).max(at.limit);
            if child.result.is_none() && still >= limit {
                child.cancel.cancel();
                idle.push((id.clone(), still.as_secs() / 60));
            }
        }
        let stopped = idle.into_iter().map(|(id, minutes)| {
            let why = format!(
                "stood still: it made no tool call or model step for {minutes} minutes, so it was stopped"
            );
            let saved = self.finish(&id, ended(SubagentStatus::Cancelled, why), now_ms);
            (id, saved)
        });
        stopped.collect()
    }

    #[cfg(test)]
    fn stop_idle(&self, limit: u64, now_ms: u64) -> Vec<String> {
        self.stop_idle_checked(limit, now_ms)
            .into_iter()
            .map(|(id, result)| {
                result.unwrap();
                id
            })
            .collect()
    }

    /// Cancels child `id` of `session` if it is still running here. True when the id names a
    /// child of that conversation that has finished or that this process can stop.
    pub(crate) fn cancel(&self, id: &str, session: &str) -> bool {
        {
            let children = self.lock();
            if let Some(child) = children.get(id) {
                if child.session != session {
                    return false;
                }
                if child.result.is_none() {
                    child.cancel.cancel();
                }
                return true;
            }
        }
        matches!(
            self.saved_state(id, session, true),
            SubagentState::Finished(_)
        )
    }

    /// Marks `interrupted` every legacy child still `running` whose process is gone: it stopped
    /// before the child reported. A child this process or another live one runs is left as it
    /// is, and so is one whose process this platform cannot judge. Returns the ids it marked.
    pub(crate) fn reconcile(&self) -> Vec<String> {
        let Ok(records) = self.store.list(SUBAGENT_ARC_KIND) else {
            return Vec::new();
        };
        records
            .iter()
            .filter(|record| record.body["state"].as_str() == Some("running"))
            .filter(|record| saved_result(&record.body).is_none())
            .filter(|record| record.body.get("checkpoint").is_none())
            .filter(|record| owner_gone(&record.body, true))
            .filter(|record| self.interrupt_unheld(record))
            .map(|record| record.id.clone())
            .collect()
    }

    /// Where a child this process does not hold stands, by its saved record. `judge_owner`
    /// also checks that the process running it still lives; without it only a child this
    /// process started and lost reads as interrupted.
    fn saved_state(&self, id: &str, session: &str, judge_owner: bool) -> SubagentState {
        let Ok(Some(record)) = self.store.get_record(SUBAGENT_ARC_KIND, id) else {
            return SubagentState::Unknown;
        };
        if record.body["parent_session"].as_str() != Some(session) {
            return SubagentState::Unknown;
        }
        if let Some(result) = saved_result(&record.body) {
            return SubagentState::Finished(result);
        }
        if record.body["state"].as_str() != Some("running") {
            // An `interrupted` record saved before results were saved with it.
            return SubagentState::Finished(ended(SubagentStatus::Interrupted, INTERRUPTED));
        }
        let gone = if judge_owner {
            owner_gone(&record.body, false)
        } else {
            record.body["boot"].as_str() == Some(boot_id())
        };
        if gone && record.body.get("checkpoint").is_none() && self.interrupt_unheld(&record) {
            // No process holds it any more: it ended without its result reaching the store.
            return SubagentState::Finished(ended(SubagentStatus::Interrupted, INTERRUPTED));
        }
        // Another process runs it, or it changed since it was read: look again later.
        SubagentState::Running
    }

    /// Marks a saved `running` child `interrupted`, unless this process holds it or its record
    /// changed since it was read. True when it marked it.
    fn interrupt_unheld(&self, record: &Record) -> bool {
        if self.lock().contains_key(&record.id) {
            return false;
        }
        let mut marked = record.body.clone();
        if let Some(fields) = marked.as_object_mut() {
            fields.insert("state".into(), json!("interrupted"));
            fields.insert(
                "result".into(),
                json!(ended(SubagentStatus::Interrupted, INTERRUPTED)),
            );
        }
        self.store
            .cas_update(SUBAGENT_ARC_KIND, &record.id, record.generation, &marked)
            .is_ok()
    }

    /// Writes `body` as child `id`'s record, over whatever it held. True when it is saved.
    #[cfg(test)]
    fn save(&self, id: &str, body: &Value) -> bool {
        self.store
            .transaction(|tx| match tx.get_record(SUBAGENT_ARC_KIND, id)? {
                Some(existing) => tx.cas_update(SUBAGENT_ARC_KIND, id, existing.generation, body),
                None => tx.put_record(SUBAGENT_ARC_KIND, id, body),
            })
            .is_ok()
    }
}

/// Where a child held here stands for a caller in `session`; `None` when it is not held here.
fn held(children: &HashMap<String, Child>, id: &str, session: &str) -> Option<SubagentState> {
    let child = children.get(id)?;
    Some(if child.session != session {
        SubagentState::Unknown
    } else {
        match &child.result {
            Some(result) => SubagentState::Finished(result.clone()),
            None => SubagentState::Running,
        }
    })
}

fn saved_result(body: &Value) -> Option<SubagentResult> {
    body.get("result")
        .and_then(|result| serde_json::from_value(result.clone()).ok())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn store(dir: &std::path::Path) -> ArcStore {
        ArcStore::open_bundle(dir).unwrap()
    }

    #[test]
    fn two_recoverers_claim_one_child_and_keep_its_latest_step_with_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store
            .put_record(
                SUBAGENT_ARC_KIND,
                "sub-recover",
                &json!({
                    "parent_session": "s", "state": "running", "checkpoint": {"history":[]},
                    "boot": "stopped-test-owner", "owner_pid": std::process::id(),
                }),
            )
            .unwrap();
        let record = store
            .get_record(SUBAGENT_ARC_KIND, "sub-recover")
            .unwrap()
            .unwrap();
        let first = ChildRegistry::for_store(&store);
        let second = Arc::new(ChildRegistry {
            store: ArcStore::open_bundle(dir.path()).unwrap(),
            children: Mutex::default(),
            reported: Condvar::new(),
        });
        assert!(first.in_doubt().unwrap());
        assert!(first.reconcile().is_empty());
        assert_eq!(first.state("sub-recover", "s"), SubagentState::Running);
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                first.claim(&record, CancelToken::new()).unwrap()
            });
            let b = scope.spawn(|| {
                barrier.wait();
                second.claim(&record, CancelToken::new()).unwrap()
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a, b, "exactly one recoverer owns the child");
        let winner = if a { &first } else { &second };
        assert!(!winner.in_doubt().unwrap());
        let checkpoint = json!({"history": ["the effect finished"]});
        winner.checkpoint("sub-recover", &checkpoint).unwrap();
        winner
            .finish(
                "sub-recover",
                ended(SubagentStatus::Completed, "finished once"),
                5,
            )
            .unwrap();
        assert!(winner.checkpoint("sub-recover", &json!({})).is_err());
        let saved = store
            .get_record(SUBAGENT_ARC_KIND, "sub-recover")
            .unwrap()
            .unwrap();
        assert_eq!(saved.body["checkpoint"], checkpoint);
        assert_eq!(saved.body["result"]["summary"], "finished once");
        assert_eq!(
            winner.state("sub-recover", "someone-else"),
            SubagentState::Unknown
        );
    }

    #[test]
    fn a_failed_opening_checkpoint_never_replaces_the_child_already_there() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ChildRegistry::for_store(&store(dir.path()));
        registry
            .start_checked("sub-one", "s", CancelToken::new(), json!({"checkpoint":{}}))
            .unwrap();
        assert!(
            registry
                .start_checked("sub-one", "other", CancelToken::new(), json!({}))
                .is_err()
        );
        assert_eq!(registry.state("sub-one", "s"), SubagentState::Running);
        assert_eq!(registry.state("sub-one", "other"), SubagentState::Unknown);
        assert!(registry.checkpoint("sub-missing", &json!({})).is_err());
    }

    #[test]
    fn a_failed_final_state_write_leaves_a_durable_terminal_result_not_a_resumable_child() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        registry
            .start_checked(
                "sub-final",
                "s",
                CancelToken::new(),
                json!({"checkpoint":{}}),
            )
            .unwrap();
        let connection = rusqlite::Connection::open(store.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_final_state BEFORE UPDATE OF body ON arc_records
             WHEN NEW.kind = 'subagents' AND json_extract(NEW.body, '$.state') = 'finished'
             BEGIN SELECT RAISE(ABORT, 'synthetic final state failure'); END;",
            )
            .unwrap();
        let result = ended(SubagentStatus::Cancelled, "cancelled durably");
        let error = registry.finish("sub-final", result.clone(), 5).unwrap_err();
        assert!(error.contains("terminal result is durable"));
        assert_eq!(
            registry.wait("sub-final", "s", None),
            SubagentState::Finished(result.clone())
        );
        drop(registry);
        let reopened = ChildRegistry::for_store(&store);
        assert_eq!(
            reopened.wait("sub-final", "s", None),
            SubagentState::Finished(result)
        );
        assert!(reopened.recoverable(None).unwrap().is_empty());
        assert!(!reopened.in_doubt().unwrap());
        assert!(reopened.reconcile().is_empty());
    }

    #[test]
    fn a_result_that_cannot_be_saved_is_reported_as_a_storage_failure_not_success() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        registry
            .start_checked(
                "sub-unsaved",
                "s",
                CancelToken::new(),
                json!({"checkpoint":{}}),
            )
            .unwrap();
        let connection = rusqlite::Connection::open(store.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_result BEFORE UPDATE OF body ON arc_records
             WHEN NEW.kind = 'subagents'
             BEGIN SELECT RAISE(ABORT, 'synthetic result failure'); END;",
            )
            .unwrap();
        assert!(
            registry
                .finish(
                    "sub-unsaved",
                    ended(SubagentStatus::Completed, "not durable"),
                    5
                )
                .is_err()
        );
        let SubagentState::Finished(result) = registry.wait("sub-unsaved", "s", None) else {
            panic!("the failed write must end the wait explicitly");
        };
        assert_eq!(result.status, SubagentStatus::Failed);
        assert!(result.summary.contains("synthetic result failure"));
        assert!(result.summary.contains("last durable step"));
        assert!(
            store
                .get_record(SUBAGENT_ARC_KIND, "sub-unsaved")
                .unwrap()
                .unwrap()
                .body
                .get("result")
                .is_none()
        );
    }

    #[test]
    fn a_losing_finisher_cannot_replace_another_owner_or_its_terminal_result() {
        for terminal in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            let registry = ChildRegistry::for_store(&store);
            registry
                .start_checked(
                    "sub-owned",
                    "s",
                    CancelToken::new(),
                    json!({"checkpoint":{}}),
                )
                .unwrap();
            let saved = store
                .get_record(SUBAGENT_ARC_KIND, "sub-owned")
                .unwrap()
                .unwrap();
            let mut replacement = saved.body;
            replacement["boot"] = json!("replacement-owner");
            replacement["checkpoint"] = json!({"history":["another owner's step"]});
            if terminal {
                replacement["result"] = json!(ended(
                    SubagentStatus::Cancelled,
                    "another owner's final result"
                ));
                replacement["state"] = json!("finished");
            }
            store
                .cas_update(
                    SUBAGENT_ARC_KIND,
                    "sub-owned",
                    saved.generation,
                    &replacement,
                )
                .unwrap();
            assert!(registry.checkpoint("sub-owned", &json!({})).is_err());
            let finished = registry.finish(
                "sub-owned",
                ended(SubagentStatus::Completed, "stale result"),
                5,
            );
            assert_eq!(finished.is_ok(), terminal);
            assert_eq!(
                store
                    .get_record(SUBAGENT_ARC_KIND, "sub-owned")
                    .unwrap()
                    .unwrap()
                    .body,
                replacement
            );
            if terminal {
                let SubagentState::Finished(result) = registry.wait("sub-owned", "s", None) else {
                    panic!("terminal");
                };
                assert_eq!(result.status, SubagentStatus::Cancelled);
                assert_eq!(result.summary, "another owner's final result");
            }
        }
    }

    fn put(store: &ArcStore, id: &str, body: Value) {
        store.put_record(SUBAGENT_ARC_KIND, id, &body).unwrap();
    }

    #[test]
    fn every_store_of_a_bundle_shares_one_registry() {
        let dir = tempfile::tempdir().unwrap();
        let first = ChildRegistry::for_store(&store(dir.path()));
        let second = ChildRegistry::for_store(&store(dir.path()));
        assert!(Arc::ptr_eq(&first, &second));
        let other = tempfile::tempdir().unwrap();
        assert!(!Arc::ptr_eq(
            &first,
            &ChildRegistry::for_store(&store(other.path()))
        ));
    }

    #[test]
    fn a_child_that_stands_still_is_stopped_and_one_that_works_is_not() {
        const MINUTE: u64 = 60_000;
        let dir = tempfile::tempdir().unwrap();
        let registry = ChildRegistry::for_store(&store(dir.path()));
        let (stuck, busy) = (CancelToken::new(), CancelToken::new());
        registry.start("sub-stuck", "s", stuck.clone(), json!({"id": "sub-stuck"}));
        registry.start("sub-busy", "s", busy.clone(), json!({"id": "sub-busy"}));
        assert!(registry.stop_idle(15, 0).is_empty());
        // A night asleep is one look, not a night of standing still.
        busy.beat();
        assert!(registry.stop_idle(15, 600 * MINUTE).is_empty());
        for minute in 601..614 {
            busy.beat();
            assert!(registry.stop_idle(15, minute * MINUTE).is_empty());
        }
        busy.beat();
        assert_eq!(registry.stop_idle(15, 614 * MINUTE), ["sub-stuck"]);
        assert!(stuck.is_cancelled() && !busy.is_cancelled());
        assert_eq!(registry.state("sub-busy", "s"), SubagentState::Running);
        let SubagentState::Finished(result) = registry.state("sub-stuck", "s") else {
            panic!("its parent hears at once, even if the call it hangs on never returns");
        };
        assert_eq!(result.status, SubagentStatus::Cancelled);
        assert!(result.summary.starts_with("stood still"), "{result:?}");

        // A call that may say nothing for an hour has its hour.
        let slow = CancelToken::new();
        registry.start("sub-slow", "s", slow.clone(), json!({"id": "sub-slow"}));
        let _hour = slow.within(Duration::from_secs(3600), ouro_core::Alive::Command);
        let stopped = |minute| {
            registry
                .stop_idle(15, minute * MINUTE)
                .contains(&"sub-slow".into())
        };
        assert_eq!((615..700).find(|minute| stopped(*minute)), Some(675));
        assert!(
            registry
                .stop_idle(15, 700 * MINUTE)
                .iter()
                .all(|id| id != "sub-stuck")
        );
    }

    #[test]
    fn a_child_has_its_whole_limit_from_the_first_look_whoever_looks() {
        const MINUTE: u64 = 60_000;
        // The first look comes before or after the first minute, and once or twice each minute.
        for (first, looks) in [(0, 1), (0, 2), (1, 1), (1, 2)] {
            let dir = tempfile::tempdir().unwrap();
            let registry = ChildRegistry::for_store(&store(dir.path()));
            let child = CancelToken::new();
            registry.start("sub-1", "s", child.clone(), json!({"id": "sub-1"}));
            for minute in first..first + 15 {
                for _ in 0..looks {
                    assert!(registry.stop_idle(15, minute * MINUTE).is_empty());
                }
            }
            assert!(!child.is_cancelled(), "first look at minute {first}");
            assert_eq!(registry.stop_idle(15, (first + 15) * MINUTE), ["sub-1"]);
            assert!(child.is_cancelled());
        }
    }

    #[test]
    fn a_child_this_process_started_and_lost_reads_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        put(
            &store,
            "sub-lost",
            json!({"id": "sub-lost", "parent_session": "s", "state": "running", "boot": boot_id()}),
        );
        let SubagentState::Finished(result) = registry.state("sub-lost", "s") else {
            panic!("a child no one holds is not running");
        };
        assert_eq!(result.status, SubagentStatus::Interrupted);
        let saved = store
            .get_record(SUBAGENT_ARC_KIND, "sub-lost")
            .unwrap()
            .unwrap();
        assert_eq!(saved.body["state"], "interrupted");
        assert_eq!(saved.body["result"]["status"], "interrupted");
    }

    #[test]
    fn a_child_another_process_runs_reads_running_until_its_record_says_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        put(
            &store,
            "sub-elsewhere",
            json!({"id": "sub-elsewhere", "parent_session": "s", "state": "running", "boot": "another-process"}),
        );
        assert_eq!(registry.state("sub-elsewhere", "s"), SubagentState::Running);
        let started = Instant::now();
        assert_eq!(
            registry.wait("sub-elsewhere", "s", Some(Duration::from_millis(30))),
            SubagentState::Running
        );
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(!registry.cancel("sub-elsewhere", "s"));

        let current = store
            .get_record(SUBAGENT_ARC_KIND, "sub-elsewhere")
            .unwrap()
            .unwrap();
        let mut done = current.body.clone();
        done["state"] = json!("finished");
        done["result"] = json!(ended(SubagentStatus::Completed, "done elsewhere"));
        store
            .cas_update(
                SUBAGENT_ARC_KIND,
                "sub-elsewhere",
                current.generation,
                &done,
            )
            .unwrap();
        let SubagentState::Finished(result) =
            registry.wait("sub-elsewhere", "s", Some(Duration::from_secs(10)))
        else {
            panic!("the saved result ends the wait");
        };
        assert_eq!(result.summary, "done elsewhere");
        assert!(registry.cancel("sub-elsewhere", "s"));
    }

    #[test]
    fn a_wait_on_a_child_held_here_ends_on_its_report_not_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        // Held here with no record at all, so only the report itself can end the wait.
        registry.lock().insert(
            "sub-mem".into(),
            Child {
                session: "s".into(),
                cancel: CancelToken::new(),
                idle: None,
                record: json!({"id": "sub-mem"}),
                result: None,
                saved: false,
            },
        );
        let waiter = {
            let registry = Arc::clone(&registry);
            std::thread::spawn(move || registry.wait("sub-mem", "s", Some(Duration::from_secs(60))))
        };
        std::thread::sleep(Duration::from_millis(20));
        if let Some(child) = registry.lock().get_mut("sub-mem") {
            child.result = Some(ended(SubagentStatus::Completed, "reported"));
        }
        registry.reported.notify_all();
        let SubagentState::Finished(result) = waiter.join().unwrap() else {
            panic!("the report ends the wait");
        };
        assert_eq!(result.summary, "reported");
        assert!(
            store
                .get_record(SUBAGENT_ARC_KIND, "sub-mem")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_first_result_is_final_and_a_saved_one_is_pruned_on_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        registry.start("sub-a", "s", CancelToken::new(), json!({"id": "sub-a"}));
        registry
            .finish("sub-a", ended(SubagentStatus::Completed, "first"), 5)
            .unwrap();
        registry
            .finish("sub-a", ended(SubagentStatus::Interrupted, "second"), 6)
            .unwrap();
        let SubagentState::Finished(result) = registry.state("sub-a", "s") else {
            panic!("finished");
        };
        assert_eq!(result.summary, "first");

        registry.start("sub-b", "s", CancelToken::new(), json!({"id": "sub-b"}));
        assert!(!registry.lock().contains_key("sub-a"));
        let SubagentState::Finished(result) = registry.state("sub-a", "s") else {
            panic!("the store answers for a pruned child");
        };
        assert_eq!(result.summary, "first");
        let saved = store
            .get_record(SUBAGENT_ARC_KIND, "sub-a")
            .unwrap()
            .unwrap();
        assert_eq!(saved.body["state"], "finished");
        assert_eq!(saved.body["finished_at_ms"], 5);
        assert_eq!(saved.body["parent_session"], "s");
    }

    /// Re-entered by the owner-process tests: a process that lives until it is sent a line.
    #[test]
    #[ignore = "child-process helper; run by the owner-process tests"]
    fn hold_until_told_to_end() {
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    /// Another live process, for a record to name as its owner.
    struct Other(std::process::Child);

    impl Other {
        fn start() -> Self {
            // The helper's name as the test harness lists it: this module's path without the
            // crate name, so the name follows the module wherever it moves.
            let module = module_path!()
                .split_once("::")
                .map_or(module_path!(), |(_, path)| path);
            let helper = format!("{module}::hold_until_told_to_end");
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", &helper, "--test-threads=1"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        /// Ends it and waits until it is gone.
        fn stop(&mut self) {
            // Closing its input may not end it: on macOS another test's process can hold the pipe open.
            let mut input = self.0.stdin.take().unwrap();
            std::io::Write::write_all(&mut input, b"\n").unwrap();
            self.0.wait().unwrap();
        }
    }

    impl Drop for Other {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn running(id: &str, boot: &str, owner: Option<(u32, u64)>) -> Value {
        let mut body = json!({"id": id, "parent_session": "s", "state": "running", "boot": boot});
        if let Some((pid, start)) = owner {
            body["owner_pid"] = json!(pid);
            body["owner_start"] = json!(start);
        }
        body
    }

    fn saved_state_of(store: &ArcStore, id: &str) -> Value {
        store
            .get_record(SUBAGENT_ARC_KIND, id)
            .unwrap()
            .unwrap()
            .body["state"]
            .clone()
    }

    #[test]
    fn a_started_child_names_this_process_as_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        registry.start("sub-own", "s", CancelToken::new(), json!({"id": "sub-own"}));
        let saved = store
            .get_record(SUBAGENT_ARC_KIND, "sub-own")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(saved["owner_pid"], std::process::id());
        let own = own_process().expect("this process can inspect itself");
        assert_eq!(saved["owner_start"], start_token(own));
        assert!(saved["owner_start"].as_u64().unwrap() < 1 << 53);
    }

    #[test]
    fn a_child_a_live_process_runs_stays_running_until_that_process_stops() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        let mut other = Other::start();
        let info = inspect_process(other.pid()).unwrap();
        let info = info.expect("the other process is alive");
        put(
            &store,
            "sub-sibling",
            running(
                "sub-sibling",
                "a-sibling-daemon",
                Some((other.pid(), start_token(&info))),
            ),
        );

        assert!(
            registry.reconcile().is_empty(),
            "a live owner keeps its child"
        );
        assert_eq!(registry.state("sub-sibling", "s"), SubagentState::Running);
        assert_eq!(
            registry.wait("sub-sibling", "s", Some(Duration::from_millis(30))),
            SubagentState::Running
        );
        assert_eq!(saved_state_of(&store, "sub-sibling"), "running");

        other.stop();
        let SubagentState::Finished(result) = registry.state("sub-sibling", "s") else {
            panic!("a child whose process stopped is not running");
        };
        assert_eq!(result.status, SubagentStatus::Interrupted);
        assert_eq!(saved_state_of(&store, "sub-sibling"), "interrupted");
    }

    #[test]
    fn a_child_whose_owner_pid_a_later_process_has_reads_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let registry = ChildRegistry::for_store(&store);
        let other = Other::start();
        let live = start_token(&inspect_process(other.pid()).unwrap().unwrap());
        // The pid is alive, but it started at another time: a later process has it.
        let earlier = if live == 1 { 2 } else { 1 };
        put(
            &store,
            "sub-reused",
            running(
                "sub-reused",
                "an-earlier-process",
                Some((other.pid(), earlier)),
            ),
        );
        // This very process has the pid a record names, and it never ran that child.
        put(
            &store,
            "sub-mine-before",
            running(
                "sub-mine-before",
                "an-earlier-process",
                Some((std::process::id(), 7)),
            ),
        );
        // From before records named their process: judged by `boot` alone.
        put(
            &store,
            "sub-legacy",
            running("sub-legacy", "an-earlier-process", None),
        );

        let mut marked = registry.reconcile();
        marked.sort();
        if live == 0 {
            // No start token on this platform: a live pid is taken to be the same process.
            assert_eq!(marked, vec!["sub-legacy", "sub-mine-before"]);
            assert_eq!(saved_state_of(&store, "sub-reused"), "running");
        } else {
            assert_eq!(marked, vec!["sub-legacy", "sub-mine-before", "sub-reused"]);
        }
        assert_eq!(saved_state_of(&store, "sub-mine-before"), "interrupted");
    }

    #[test]
    fn owner_gone_is_false_for_a_live_owner_and_true_for_one_that_stopped() {
        let mut other = Other::start();
        let info = inspect_process(other.pid()).unwrap().unwrap();
        let body = running(
            "sub-x",
            "elsewhere",
            Some((other.pid(), start_token(&info))),
        );
        assert!(!owner_gone(&body, true));
        assert!(!owner_gone(&body, false));
        other.stop();
        assert!(owner_gone(&body, false));
        // A record naming no process: the caller's answer.
        let legacy = running("sub-y", "elsewhere", None);
        assert!(owner_gone(&legacy, true));
        assert!(!owner_gone(&legacy, false));
        // This process's own children: gone once not held, which the caller checks.
        assert!(owner_gone(&running("sub-z", boot_id(), None), false));
    }
}
