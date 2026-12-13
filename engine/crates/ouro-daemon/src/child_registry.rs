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
//! record names the process that ran it (`boot`). So a record still saying `running` reads as
//! `interrupted` once no process holds its child: [`ChildRegistry::reconcile`] marks the ones a
//! stopped daemon left when the next daemon starts, and a lookup marks one this process lost.
//! No child looks like it is running forever.

use super::SUBAGENT_ARC_KIND;
use ouro_arc::{ArcStore, Record};
use ouro_core::{
    CancelToken, OsRng, SubagentResult, SubagentState, SubagentStatus, Usage, random_hex,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// How long a wait sleeps before it reads again the record of a child another process runs.
const ELSEWHERE_POLL: Duration = Duration::from_millis(100);

/// What a child reports when the process running it stopped before it reported.
const INTERRUPTED: &str = "interrupted: the sub-agent stopped before reporting a result, because \
     the process running it stopped. Spawn it again if its work is still needed.";

/// This process's id, saved in the record of every child it runs.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| random_hex(&OsRng, 8))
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

struct Child {
    /// The conversation that started it, the only one that sees it.
    session: String,
    cancel: CancelToken,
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
    pub(crate) fn start(&self, id: &str, session: &str, cancel: CancelToken, mut record: Value) {
        if let Some(fields) = record.as_object_mut() {
            fields.insert("parent_session".into(), json!(session));
            fields.insert("state".into(), json!("running"));
            fields.insert("boot".into(), json!(boot_id()));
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
                    record: record.clone(),
                    result: None,
                    saved: false,
                },
            );
        }
        // Saved only once it is held, so no lookup finds it running here and not held.
        self.save(id, &record);
    }

    /// Records a child's result: saves it, then wakes everyone waiting. The first result is
    /// final; a later one is ignored.
    pub(crate) fn finish(&self, id: &str, result: SubagentResult, finished_at_ms: u64) {
        let record = match self.lock().get(id) {
            Some(child) if child.result.is_none() => {
                finished(&child.record, &result, finished_at_ms)
            }
            _ => return,
        };
        let saved = self.save(id, &record);
        if let Some(child) = self.lock().get_mut(id)
            && child.result.is_none()
        {
            child.result = Some(result);
            child.saved = saved;
        }
        self.reported.notify_all();
    }

    /// Where child `id` stands for a caller in `session`. Another conversation's child is
    /// `Unknown`, like an id no one issued.
    pub(crate) fn state(&self, id: &str, session: &str) -> SubagentState {
        // Its own statement, so the lock is released before the store is read.
        let here = held(&self.lock(), id, session);
        here.unwrap_or_else(|| self.saved_state(id, session))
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
        // Not held here: only its record can say when it is done.
        loop {
            match (self.saved_state(id, session), remaining()) {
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
        matches!(self.saved_state(id, session), SubagentState::Finished(_))
    }

    /// Marks `interrupted` every saved child still `running` that this process does not run:
    /// the process that ran it stopped before it reported. Returns the ids it marked.
    pub(crate) fn reconcile(&self) -> Vec<String> {
        let Ok(records) = self.store.list(SUBAGENT_ARC_KIND) else {
            return Vec::new();
        };
        records
            .iter()
            .filter(|record| record.body["state"].as_str() == Some("running"))
            .filter(|record| self.interrupt_unheld(record))
            .map(|record| record.id.clone())
            .collect()
    }

    /// Where a child this process does not hold stands, by its saved record.
    fn saved_state(&self, id: &str, session: &str) -> SubagentState {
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
        if record.body["boot"].as_str() == Some(boot_id()) && self.interrupt_unheld(&record) {
            // Started here and no longer held: it ended without its result reaching the store.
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

/// A child's start record, finished with `result`.
fn finished(record: &Value, result: &SubagentResult, finished_at_ms: u64) -> Value {
    let mut done = record.clone();
    if let Some(fields) = done.as_object_mut() {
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
        registry.finish("sub-a", ended(SubagentStatus::Completed, "first"), 5);
        registry.finish("sub-a", ended(SubagentStatus::Interrupted, "second"), 6);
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
}
