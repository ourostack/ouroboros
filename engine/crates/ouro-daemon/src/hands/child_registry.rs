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
//! [`ChildRegistry::reconcile`] marks the ones a stopped daemon left when another daemon or the
//! CLI opens the bundle, and a lookup marks one whose process is gone. A child another live
//! process runs, such as a sibling daemon on the same bundle, stays `running` until its own
//! record says otherwise. When this platform cannot tell whether a process lives, a child that
//! names its process is left running rather than guessed dead. A record from before owners were
//! named is judged by `boot` alone: interrupted on reconcile, running on lookup. No child looks
//! like it is running forever, and no live one looks interrupted.
//!
//! A child that saved its steps ([`ChildRegistry::save_steps`]) is never marked so: the next daemon
//! takes it over as it starts and goes on with it under the same id.

use super::{SUBAGENT_ARC_KIND, child_calls};
use ouro_arc::{ArcStore, MadeFor, Record, Source, Tx};

use ouro_core::{
    CancelToken, OsRng, SubagentResult, SubagentState, SubagentStatus, ToolContext, Usage,
    random_hex,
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
    info.saved_token() & ((1 << 53) - 1)
}

/// This process, as the record of work it runs names it: its `boot` id, `owner_pid` and
/// `owner_start`.
pub(crate) fn owner() -> Value {
    json!({
        "boot": boot_id(),
        "owner_pid": std::process::id(),
        "owner_start": own_process().map_or(0, start_token),
        "owner_start_us": own_process().and_then(|p| p.start_unix_us),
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
    owner_gone_with(body, legacy, inspect_process)
}

fn owner_gone_with(
    body: &Value,
    legacy: bool,
    inspect: impl Fn(u32) -> std::io::Result<Option<ProcInfo>>,
) -> bool {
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
    match inspect(pid) {
        Err(_) => false,
        Ok(None) => true,
        Ok(Some(info)) if info.zombie => true,
        Ok(Some(info)) => {
            let saved = body["owner_start"].as_u64().unwrap_or(0);
            // An earlier version's owner on a Mac: one that started clearly after the child did
            // can't have started it. When a turn's message arrived says nothing, so isn't asked.
            info.matches_start(saved, body["owner_start_us"].as_u64(), (1 << 53) - 1)
                .or_else(|| {
                    let started_ms = body["started_at_ms"].as_u64()?;
                    info.matches_written(started_ms.saturating_mul(1_000))
                })
                == Some(false)
        }
    }
}

/// The result of a child whose process stopped before it reported.
fn cut_off(record: &Record) -> SubagentResult {
    let told = child_calls::told(&record.id, &record.body);
    ended(SubagentStatus::Interrupted, told)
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
    /// Where it was started from, kept beside its record and never in it.
    source: Source,
    result: Option<SubagentResult>,
    /// Whether `result` is saved too, so the entry can go and the store answer for it.
    saved: bool,
}

impl Child {
    fn new(session: &str, cancel: CancelToken, record: Value, source: Source) -> Self {
        Self {
            session: session.into(),
            cancel,
            idle: None,
            record,
            source,
            result: None,
            saved: false,
        }
    }
}

/// A child that a process which is gone left in the middle, held by this one now.
pub(crate) struct Left {
    pub id: String,
    /// The conversation that started it.
    pub session: String,
    pub cancel: CancelToken,
    /// What [`ChildRegistry::save_steps`] saved last.
    pub steps: Value,
    /// The results of the calls that had ended in the step it was cut off in.
    pub kept: Vec<Value>,
}

/// The record kinds of a running child's steps, and of the results of the step it is in. Each has
/// the child's id, and goes once the child has ended.
const STEPS: &str = "subagent_steps";
const ENDED_CALLS: &str = "subagent_ended_calls";

/// Whether child `id` runs, and in this process.
fn owned(tx: &Tx<'_>, id: &str) -> ouro_arc::Result<bool> {
    let record = tx.get_record(SUBAGENT_ARC_KIND, id)?;
    Ok(record.is_some_and(|r| r.body["state"] == "running" && r.body["boot"] == boot_id()))
}

fn put(tx: &Tx<'_>, kind: &str, id: &str, body: &Value) -> ouro_arc::Result<()> {
    match tx.get_record(kind, id)? {
        Some(before) => tx.cas_update(kind, id, before.generation, body),
        None => tx.put_record(kind, id, body),
    }
    .map(drop)
}

fn drop_record(tx: &Tx<'_>, kind: &str, id: &str) -> ouro_arc::Result<()> {
    match tx.get_record(kind, id)? {
        Some(before) => tx.delete_record(kind, id, before.generation),
        None => Ok(()),
    }
}

fn forget(tx: &Tx<'_>, id: &str) -> ouro_arc::Result<()> {
    drop_record(tx, STEPS, id)?;
    drop_record(tx, ENDED_CALLS, id)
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

    /// Where a child that `parent` starts now is from.
    pub(crate) fn source(&self, parent: &ToolContext, now_ms: u64) -> Source {
        self.store.tool_source(parent, now_ms)
    }

    /// Holds a new child of `session` as running, then saves its record, before its thread
    /// starts. `record` says what the child is; this adds whose it is and where it stands.
    pub(crate) fn start(
        &self,
        id: &str,
        session: &str,
        cancel: CancelToken,
        mut record: Value,
        source: Source,
    ) {
        if let Some(fields) = record.as_object_mut() {
            fields.insert("parent_session".into(), json!(session));
            fields.insert("state".into(), json!("running"));
            fields.insert("calls".into(), json!({"total": 0, "latest": []}));
            fields.extend(owner().as_object().cloned().unwrap_or_default());
        }
        {
            let mut children = self.lock();
            // A child whose result is saved is answered from the store from now on.
            children.retain(|_, child| !(child.saved && child.result.is_some()));
            let child = Child::new(session, cancel, record.clone(), source.clone());
            children.insert(id.into(), child);
        }
        // Saved only once it is held, so no lookup finds it running here and not held.
        self.save(id, &record, &source);
    }

    /// Saves how far child `id` got, for the next daemon ([`Self::take_over`]), with all that
    /// [`Self::keep_result`] kept for it until now. `whole` says that it ends in a whole step, and
    /// not in calls it is about to make: one of those may be what stops the daemon, so they are no
    /// step further. False when it could not be saved, or the child isn't this process's to save
    /// any more.
    pub(crate) fn save_steps(&self, id: &str, steps: Value, whole: bool) -> bool {
        let mut body = json!({ "steps": steps });
        let saved = self.store.transaction(|tx| {
            if !owned(tx, id)? {
                return Ok(false);
            }
            if !whole && let Some(before) = tx.get_record(STEPS, id)? {
                body["tries"] = before.body["tries"].clone();
            }
            put(tx, STEPS, id, &body)?;
            // Some providers use an id again in the next step, which must not find these.
            drop_record(tx, ENDED_CALLS, id)?;
            Ok(true)
        });
        saved.unwrap_or(false)
    }

    /// Keeps the result of a call of child `id` that ended while its step goes on.
    pub(crate) fn keep_result(&self, id: &str, result: Value) -> bool {
        let saved = self.store.transaction(|tx| {
            if !owned(tx, id)? {
                return Ok(false);
            }
            let kept = tx.get_record(ENDED_CALLS, id)?;
            let mut body = kept.map_or_else(|| json!({"results": []}), |kept| kept.body);
            if let Some(results) = body["results"].as_array_mut() {
                results.push(result);
            }
            put(tx, ENDED_CALLS, id, &body)?;
            Ok(true)
        });
        saved.unwrap_or(false)
    }

    /// This process ends on purpose, for a restart. That says nothing against the children it runs,
    /// so none of them counts it ([`Self::take_over`]).
    pub(crate) fn let_go(&self) {
        let held: Vec<String> = self.lock().keys().cloned().collect();
        for id in held {
            self.let_go_of(&id);
        }
    }

    /// [`Self::let_go`] for child `id` alone.
    pub(crate) fn let_go_of(&self, id: &str) {
        let _ = self.store.transaction(|tx| {
            let Some(mut steps) = tx
                .get_record(STEPS, id)?
                .filter(|_| owned(tx, id).unwrap_or(false))
            else {
                return Ok(());
            };
            steps.body["tries"] = json!(0);
            put(tx, STEPS, id, &steps.body)
        });
    }

    /// Whether a daemon that is gone left children that can go on and none has taken over yet.
    pub(crate) fn any_left(&self) -> bool {
        let running = self.running();
        let held = self.lock();
        let left = |r: &Record| !held.contains_key(&r.id) && self.has_steps(&r.id);
        running.iter().any(left)
    }

    /// Whether the process that ran child `id` is gone for certain, with steps to go on from.
    pub(crate) fn is_left(&self, id: &str) -> bool {
        let record = self.store.get_record(SUBAGENT_ARC_KIND, id).ok().flatten();
        let gone = |r: Record| r.body["state"] == "running" && owner_gone(&r.body, false);
        !self.lock().contains_key(id) && record.is_some_and(gone) && self.has_steps(id)
    }

    fn running(&self) -> Vec<Record> {
        let mut records = self.store.list(SUBAGENT_ARC_KIND).unwrap_or_default();
        records.retain(|r| r.body["state"] == "running" && saved_result(&r.body).is_none());
        records
    }

    fn has_steps(&self, id: &str) -> bool {
        // One that can't be looked at now may have them.
        !matches!(self.store.get_record(STEPS, id), Ok(None))
    }

    /// Takes over each child that a process which is gone left in the middle, with what it saved.
    /// Of two processes that try, one gets it. One that was taken over `most` times in a row
    /// without getting a step further may be what stops the daemon, so it is given up. `over`
    /// hears of each that can't go on, and why. A child's record keeps when each took it over and
    /// how many steps it had taken by then, also once it is over.
    pub(crate) fn take_over(
        &self,
        most: u64,
        now_ms: u64,
        mut over: impl FnMut(&str, &str),
    ) -> Vec<Left> {
        let mut left = Vec::new();
        for record in self.running() {
            let Some(session) = record.body["parent_session"].as_str() else {
                continue;
            };
            if !owner_gone(&record.body, true) || self.lock().contains_key(&record.id) {
                continue;
            }
            if record.body["cancelled"] == true {
                self.end_unheld(&record, ended(SubagentStatus::Cancelled, "cancelled"));
                continue;
            }
            let (id, cancel) = (record.id.clone(), CancelToken::new());
            let mut body = record.body.clone();
            if let Some(fields) = body.as_object_mut() {
                fields.extend(owner().as_object().cloned().unwrap_or_default());
            }
            let mut children = self.lock();
            let taken = self.store.transaction(|tx| {
                let Some(steps) = tx.get_record(STEPS, &id)? else {
                    return Ok(Err("it saved no steps to go on from"));
                };
                let mut steps = steps.body;
                let tries = steps["tries"].as_u64().unwrap_or(0) + 1;
                if tries > most {
                    return Ok(Err("it got no further each time it was taken over"));
                }
                steps["tries"] = json!(tries);
                put(tx, STEPS, &id, &steps)?;
                let taken = json!({
                    "at_ms": now_ms,
                    "after_steps": steps["steps"]["used"]["steps"],
                });
                match body["taken_over"].as_array_mut() {
                    Some(before) => before.push(taken),
                    None => body["taken_over"] = json!([taken]),
                }
                tx.cas_update(SUBAGENT_ARC_KIND, &id, record.generation, &body)?;
                let kept = tx.get_record(ENDED_CALLS, &id)?;
                let kept = kept.and_then(|kept| kept.body["results"].as_array().cloned());
                Ok(Ok((steps["steps"].take(), kept.unwrap_or_default())))
            });
            match taken {
                Ok(Ok((steps, kept))) => {
                    let source = self.store.record_source(SUBAGENT_ARC_KIND, &id);
                    let source = source.unwrap_or_default();
                    let child = Child::new(session, cancel.clone(), body, source);
                    children.insert(id.clone(), child);
                    let session = session.to_string();
                    left.push(Left {
                        id,
                        session,
                        cancel,
                        steps,
                        kept,
                    });
                }
                Ok(Err(why)) => {
                    drop(children);
                    if self.interrupt_unheld(&record) {
                        over(&id, why);
                    }
                }
                // Another process was quicker, or it can't be read now: the next look finds it.
                Err(_) => {}
            }
        }
        self.forget_strays();
        left
    }

    /// Drops what an older version left when it ended a child, since that knows of no steps.
    fn forget_strays(&self) {
        for kind in [STEPS, ENDED_CALLS] {
            for left in self.store.list(kind).unwrap_or_default() {
                let _ = self.store.transaction(|tx| {
                    let child = tx.get_record(SUBAGENT_ARC_KIND, &left.id)?;
                    if child.is_none_or(|child| child.body["state"] != "running") {
                        drop_record(tx, kind, &left.id)?;
                    }
                    Ok(())
                });
            }
        }
    }

    /// What the parent of child `id` is told when it can't go on.
    pub(crate) fn cannot_go_on(&self, id: &str) -> SubagentResult {
        let record = self.store.get_record(SUBAGENT_ARC_KIND, id).ok().flatten();
        let body = record.map(|record| record.body).unwrap_or_default();
        ended(SubagentStatus::Interrupted, child_calls::told(id, &body))
    }

    /// Saves what child `id` has done so far (see [`child_calls`]), unless it has reported. False
    /// when it could not be saved.
    pub(crate) fn note_calls(&self, id: &str, calls: &Value) -> bool {
        let saved = self.store.transaction(|tx| {
            let Some(mut record) = tx.get_record(SUBAGENT_ARC_KIND, id)? else {
                return Ok(());
            };
            if record.body["state"].as_str() != Some("running") {
                return Ok(());
            }
            record.body["calls"] = calls.clone();
            tx.cas_update(SUBAGENT_ARC_KIND, id, record.generation, &record.body)?;
            Ok(())
        });
        saved.is_ok()
    }

    /// Records a child's result: saves it, then wakes everyone waiting. The first result is
    /// final; a later one is ignored.
    pub(crate) fn finish(&self, id: &str, result: SubagentResult, finished_at_ms: u64) {
        let (record, source) = match self.lock().get(id) {
            Some(child) if child.result.is_none() => (
                finished(&child.record, &result, finished_at_ms),
                child.source.clone(),
            ),
            _ => return,
        };
        let saved = self.save(id, &record, &source);
        if let Some(child) = self.lock().get_mut(id)
            && child.result.is_none()
        {
            child.result = Some(result);
            child.saved = saved;
        }
        self.reported.notify_all();
    }

    /// Who child `id` was started for, when its turn knew.
    pub(crate) fn made_for(&self, id: &str) -> Option<MadeFor> {
        let held = self.lock().get(id).map(|child| child.record.clone());
        let saved = || Some(self.store.get_record(SUBAGENT_ARC_KIND, id).ok()??.body);
        let record = held.or_else(saved)?;
        serde_json::from_value(record["made_for"].clone()).ok()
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
    pub(crate) fn stop_idle(&self, limit: u64, now_ms: u64) -> Vec<String> {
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
            self.finish(&id, ended(SubagentStatus::Cancelled, why), now_ms);
            id
        });
        stopped.collect()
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
                    // It can take a while to end, and the next daemon mustn't go on with it.
                    let _ = self.store.transaction(|tx| {
                        let Some(mut record) = tx.get_record(SUBAGENT_ARC_KIND, id)? else {
                            return Ok(());
                        };
                        record.body["cancelled"] = json!(true);
                        put(tx, SUBAGENT_ARC_KIND, id, &record.body)
                    });
                }
                return true;
            }
        }
        matches!(
            self.saved_state(id, session, true),
            SubagentState::Finished(_)
        )
    }

    /// Marks `interrupted` every saved child still `running` whose process is gone and that left no
    /// steps to go on from: it stopped before the child reported. A child this process or another live one runs is left as it
    /// is, and so is one whose process this platform cannot judge. Returns the ids it marked.
    pub(crate) fn reconcile(&self) -> Vec<String> {
        let Ok(records) = self.store.list(SUBAGENT_ARC_KIND) else {
            return Vec::new();
        };
        records
            .iter()
            .filter(|record| record.body["state"].as_str() == Some("running"))
            .filter(|record| owner_gone(&record.body, true) && !self.has_steps(&record.id))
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
            return SubagentState::Finished(cut_off(&record));
        }
        let gone = if judge_owner {
            owner_gone(&record.body, false)
        } else {
            record.body["boot"].as_str() == Some(boot_id())
        };
        // One with steps goes on in the next daemon ([`Self::take_over`]).
        if gone && !self.has_steps(id) && self.interrupt_unheld(&record) {
            // No process holds it any more: it ended without its result reaching the store.
            return SubagentState::Finished(cut_off(&record));
        }
        // Another process runs it, or it changed since it was read: look again later.
        SubagentState::Running
    }

    /// Marks a saved `running` child `interrupted`, unless this process holds it or its record
    /// changed since it was read. True when it marked it.
    fn interrupt_unheld(&self, record: &Record) -> bool {
        self.end_unheld(record, cut_off(record))
    }

    fn end_unheld(&self, record: &Record, result: SubagentResult) -> bool {
        if self.lock().contains_key(&record.id) {
            return false;
        }
        let mut marked = record.body.clone();
        if let Some(fields) = marked.as_object_mut() {
            let state = match result.status {
                SubagentStatus::Interrupted => "interrupted",
                _ => "finished",
            };
            fields.insert("state".into(), json!(state));
            fields.insert("result".into(), json!(result));
        }
        let marked = self.store.transaction(|tx| {
            tx.cas_update(SUBAGENT_ARC_KIND, &record.id, record.generation, &marked)?;
            forget(tx, &record.id)
        });
        marked.is_ok()
    }

    /// Writes `body` as child `id`'s record, over whatever it held. True when it is saved.
    fn save(&self, id: &str, body: &Value, source: &Source) -> bool {
        self.store
            .transaction(|tx| {
                match tx.get_record(SUBAGENT_ARC_KIND, id)? {
                    Some(saved) => tx.cas_update(SUBAGENT_ARC_KIND, id, saved.generation, body),
                    None => tx.put_record_from(SUBAGENT_ARC_KIND, id, body, source),
                }?;
                if body["state"] != "running" {
                    forget(tx, id)?;
                }
                Ok(())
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

/// A child's start record, finished with `result`.
fn finished(record: &Value, result: &SubagentResult, finished_at_ms: u64) -> Value {
    let mut done = record.clone();
    if let Some(fields) = done.as_object_mut() {
        // As it started: only the record of a child cut off by a restart says what it called.
        fields.remove("calls");
        fields.insert("state".into(), json!("finished"));
        fields.insert("finished_at_ms".into(), json!(finished_at_ms));
        fields.insert("result".into(), json!(result));
    }
    done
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

    fn put(store: &ArcStore, id: &str, body: Value) {
        store.put_record(SUBAGENT_ARC_KIND, id, &body).unwrap();
    }

    /// A child of `registry` whose owner is gone once more.
    fn orphan(store: &ArcStore, id: &str) {
        let mut record = store.get_record(SUBAGENT_ARC_KIND, id).unwrap().unwrap();
        record.body["boot"] = json!("gone");
        record.body["owner_pid"] = json!(999_999_999);
        let (generation, body) = (record.generation, &record.body);
        store
            .cas_update(SUBAGENT_ARC_KIND, id, generation, body)
            .unwrap();
    }

    #[test]
    fn a_child_is_taken_over_with_its_last_results_and_not_for_ever() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        // Each daemon has a registry of its own.
        let daemon = || ChildRegistry {
            store: store.clone(),
            children: Mutex::default(),
            reported: Condvar::new(),
        };
        let first = daemon();
        let room = Source::session("teams:room", Some(41));
        first.start("sub-1", "s", CancelToken::new(), json!({}), room.clone());
        assert!(first.save_steps("sub-1", json!({"at": 1}), false));
        assert!(first.keep_result("sub-1", json!("of step 1")));
        orphan(&store, "sub-1");
        assert!(
            !first.keep_result("sub-1", json!("late")),
            "it isn't its any more"
        );

        let second = daemon();
        let left = second.take_over(3, 7, |_, _| {});
        assert_eq!((left.len(), &left[0].kept), (1, &vec![json!("of step 1")]));
        let held = second.lock()["sub-1"].source.clone();
        assert_eq!(held, room, "a restart doesn't lose whose it is");
        // The next step's calls may have the same ids.
        assert!(second.save_steps("sub-1", json!({"at": 2}), false));
        orphan(&store, "sub-1");
        let third = daemon();
        let left = third.take_over(3, 7, |_, _| {});
        assert_eq!((&left[0].steps["at"], left[0].kept.len()), (&json!(2), 0));
        // Restarts on purpose don't count, and neither do those before a whole step.
        third.let_go();
        orphan(&store, "sub-1");
        for tried in 1..=3 {
            let next = daemon();
            assert_eq!(next.take_over(3, 7, |_, _| {}).len(), 1, "{tried}");
            next.save_steps("sub-1", json!({"at": 2}), false);
            orphan(&store, "sub-1");
        }
        let mut over = Vec::new();
        let note = |id: &str, why: &str| over.push((id.to_string(), why.to_string()));
        assert!(daemon().take_over(3, 7, note).is_empty());
        assert!(over.len() == 1 && over[0].0 == "sub-1" && over[0].1.contains("no further"));
        assert_eq!(saved_state_of(&store, "sub-1"), "interrupted");
        let record = store.get_record(SUBAGENT_ARC_KIND, "sub-1").unwrap();
        let taken = record.unwrap().body["taken_over"].clone();
        assert_eq!(taken.as_array().unwrap().len(), 5, "{taken}");
        assert_eq!(taken[4]["at_ms"], 7);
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
        registry.start(
            "sub-stuck",
            "s",
            stuck.clone(),
            json!({"id": "sub-stuck"}),
            Source::default(),
        );
        registry.start(
            "sub-busy",
            "s",
            busy.clone(),
            json!({"id": "sub-busy"}),
            Source::default(),
        );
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
        registry.start(
            "sub-slow",
            "s",
            slow.clone(),
            json!({"id": "sub-slow"}),
            Source::default(),
        );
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
            registry.start(
                "sub-1",
                "s",
                child.clone(),
                json!({"id": "sub-1"}),
                Source::default(),
            );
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
                source: Source::default(),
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
        registry.start(
            "sub-a",
            "s",
            CancelToken::new(),
            json!({"id": "sub-a"}),
            Source::default(),
        );
        registry.finish("sub-a", ended(SubagentStatus::Completed, "first"), 5);
        registry.finish("sub-a", ended(SubagentStatus::Interrupted, "second"), 6);
        let SubagentState::Finished(result) = registry.state("sub-a", "s") else {
            panic!("finished");
        };
        assert_eq!(result.summary, "first");

        registry.start(
            "sub-b",
            "s",
            CancelToken::new(),
            json!({"id": "sub-b"}),
            Source::default(),
        );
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
            #[cfg(target_os = "macos")]
            if start != 0 {
                body["owner_start_us"] = json!(start);
            }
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
        registry.start(
            "sub-own",
            "s",
            CancelToken::new(),
            json!({"id": "sub-own"}),
            Source::default(),
        );
        let saved = store
            .get_record(SUBAGENT_ARC_KIND, "sub-own")
            .unwrap()
            .unwrap()
            .body;
        assert_eq!(saved["owner_pid"], std::process::id());
        let own = own_process().expect("this process can inspect itself");
        assert_eq!(saved["owner_start"], start_token(own));
        assert_eq!(saved["owner_start_us"], json!(own.start_unix_us));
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
        let process = inspect_process(other.pid()).unwrap().unwrap();
        let live = process
            .start_unix_us
            .unwrap_or_else(|| start_token(&process));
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

    #[test]
    fn process_identity_native_child_and_turn_owners_survive_restart() {
        let process = ProcInfo {
            start_token: 42,
            start_unix_us: Some(1_798_500_000_000_000),
            zombie: false,
        };
        let mut body = running("sub-native", "another-boot", Some((2_000_000_000, 42)));
        body["owner_start_us"] = json!(process.start_unix_us);
        assert!(!owner_gone_with(&body, true, |_| Ok(Some(process.clone()))));
        body["owner_start_us"] = json!(1);
        assert!(owner_gone_with(&body, true, |_| Ok(Some(process.clone()))));
        assert!(!owner_gone_with(&body, true, |_| Err(
            std::io::ErrorKind::PermissionDenied.into()
        )));
        assert!(owner_gone_with(&body, true, |_| Ok(None)));
        assert!(owner_gone_with(&body, true, |_| Ok(Some(ProcInfo {
            zombie: true,
            ..process.clone()
        }))));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn process_identity_an_owner_that_started_clearly_after_its_child_is_another() {
        let process = ProcInfo {
            start_token: 42,
            start_unix_us: Some(1_798_500_000_000_000),
            zombie: false,
        };
        // Two minutes before, a millisecond before, then with and after it.
        for (time, gone) in [
            (1_798_499_880_000u64, true),
            (1_798_499_999_999, false),
            (1_798_500_000_000, false),
            (1_798_600_000_000, false),
        ] {
            let mut body = running("sub-legacy", "another-boot", Some((2_000_000_000, 43)));
            body.as_object_mut().unwrap().remove("owner_start_us");
            body["started_at_ms"] = json!(time);
            for legacy in [true, false] {
                let look = |_| Ok(Some(process.clone()));
                assert_eq!(owner_gone_with(&body, legacy, look), gone, "{time}");
                // A turn has only the time its message arrived.
                let mut turn = body.clone();
                turn.as_object_mut().unwrap().remove("started_at_ms");
                turn["received_at_ms"] = json!(time);
                assert!(!owner_gone_with(&turn, legacy, look), "{time}");
            }
        }
    }
}
