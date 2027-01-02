//! A report's reads share one deadline, including connections opened by nested reports.

use crate::{ArcError, Result};
use rusqlite::Connection;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 5 s: Copilot 2026-12-29, keeps status observational without pinning a busy WAL;
/// guess, synthetic cancellation verified.
pub const STATUS_READ_LIMIT: Duration = Duration::from_secs(5);

/// 1 s: Copilot 2026-12-30, below the 2 s `ouro-v2 status` waits for the daemon, or its partial answer
/// is lost and it is taken for a silent one; guess, not measured.
pub const DAEMON_STATUS_READ_LIMIT: Duration = Duration::from_secs(1);

struct Budget {
    limit: Duration,
    /// Set by the first read, so waiting for a slow daemon doesn't use up the database's time.
    until: OnceLock<Instant>,
    cancelled: Box<dyn Fn() -> bool + Send + Sync>,
    stopped: AtomicU8,
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Budget>>> = const { RefCell::new(None) };
}

/// Bounds synchronous status reads on this thread. Nested reports keep the earlier budget.
/// Connections used under this scope are dedicated readers, never runtime writers.
pub struct ReadBudget {
    previous: Option<Arc<Budget>>,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl ReadBudget {
    pub fn enter(limit: Duration, cancelled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let previous = CURRENT.with(|slot| {
            let mut slot = slot.borrow_mut();
            let previous = slot.clone();
            if slot.is_none() {
                *slot = Some(Arc::new(Budget {
                    limit,
                    until: OnceLock::new(),
                    cancelled: Box::new(cancelled),
                    stopped: AtomicU8::new(0),
                }));
            }
            previous
        });
        Self {
            previous,
            _thread: std::marker::PhantomData,
        }
    }

    /// Why this thread's reads stopped, once they have.
    pub fn stopped() -> Option<ArcError> {
        check().err()
    }

    pub(crate) fn active() -> bool {
        CURRENT.with(|slot| slot.borrow().is_some())
    }
}

impl Drop for ReadBudget {
    fn drop(&mut self) {
        CURRENT.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

impl Budget {
    fn begin(&self) -> Instant {
        *self.until.get_or_init(|| Instant::now() + self.limit)
    }

    fn reason(&self) -> Option<&'static str> {
        if (self.cancelled)() {
            self.stopped.store(1, Ordering::Relaxed);
        } else if self
            .until
            .get()
            .is_some_and(|until| Instant::now() >= *until)
        {
            let _ = self
                .stopped
                .compare_exchange(0, 2, Ordering::Relaxed, Ordering::Relaxed);
        }
        match self.stopped.load(Ordering::Relaxed) {
            1 => Some("the status caller exited"),
            2 => Some("the status read deadline expired"),
            _ => None,
        }
    }
}

struct Watcher {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn start(conn: &Connection, budget: Arc<Budget>) -> Result<Self> {
        Self::start_reporting(conn, budget, || {})
    }

    fn start_reporting(
        conn: &Connection,
        budget: Arc<Budget>,
        interrupted: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let interrupt = conn.get_interrupt_handle();
        let (stop, finished) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("status-read-deadline".into())
            .spawn(move || {
                // 10 ms: Copilot 2026-12-29, catches SQLite's single-instruction table
                // counts that skip progress hooks; guess, synthetic cancellation verified.
                while matches!(
                    finished.recv_timeout(Duration::from_millis(10)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    if budget.reason().is_some() {
                        interrupt.interrupt();
                        interrupted();
                    }
                }
            })
            .map_err(|error| ArcError::Invalid {
                what: "status read watchdog",
                detail: error.to_string(),
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take()
            && let Err(panic) = thread.join()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

pub(crate) fn configure(conn: &Connection) -> Result<()> {
    CURRENT.with(|slot| {
        let Some(budget) = slot.borrow().clone() else {
            return Ok(());
        };
        let until = budget.begin();
        check()?;
        conn.busy_timeout(
            crate::store::SQLITE_BUSY_TIMEOUT.min(until.saturating_duration_since(Instant::now())),
        )?;
        let watcher = Watcher::start(conn, budget.clone())?;
        // The connection owns the watchdog through this hook, including all error paths.
        // Engineering choice, 2026-12-29: 1,000 VM instructions avoids a clock read per instruction.
        conn.progress_handler(
            1_000,
            Some(move || {
                let _keep_alive = &watcher;
                budget.reason().is_some()
            }),
        )?;
        Ok(())
    })
}

pub(crate) fn check() -> Result<()> {
    CURRENT.with(
        |slot| match slot.borrow().as_ref().and_then(|budget| budget.reason()) {
            Some(reason) => Err(ArcError::ReadStopped { reason }),
            None => Ok(()),
        },
    )
}

pub(crate) fn explain(error: ArcError) -> ArcError {
    if matches!(&error, ArcError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
        if matches!(e.code, rusqlite::ErrorCode::OperationInterrupted | rusqlite::ErrorCode::DatabaseBusy))
        && let Err(stopped) = check()
    {
        return stopped;
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArcStore, QueryOptions, query_readonly_sql};

    #[test]
    fn status_watchdog_interrupts_a_statement_with_fewer_than_one_thousand_vm_steps() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE synthetic(n); INSERT INTO synthetic VALUES(1),(2),(3);")
            .unwrap();
        let steps = Arc::new(AtomicUsize::new(0));
        conn.progress_handler(
            1,
            Some({
                let steps = steps.clone();
                move || {
                    steps.fetch_add(1, Ordering::SeqCst);
                    false
                }
            }),
        )
        .unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM synthetic", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3);
        assert!(
            steps.load(Ordering::SeqCst) < 1_000,
            "optimized count never reaches the ordinary progress interval"
        );
        let running = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new(AtomicBool::new(false));
        let budget = Arc::new(Budget {
            limit: Duration::from_secs(2),
            until: OnceLock::new(),
            cancelled: Box::new({
                let running = running.clone();
                move || running.load(Ordering::SeqCst)
            }),
            stopped: AtomicU8::new(0),
        });
        let watcher = Watcher::start_reporting(&conn, budget, {
            let interrupted = interrupted.clone();
            move || interrupted.store(true, Ordering::SeqCst)
        })
        .unwrap();
        conn.progress_handler(
            1,
            Some(move || {
                running.store(true, Ordering::SeqCst);
                let start = Instant::now();
                while !interrupted.load(Ordering::SeqCst) {
                    assert!(start.elapsed() < Duration::from_secs(1));
                    std::thread::yield_now();
                }
                // Model a non-VM stall: the progress callback itself does not cancel.
                false
            }),
        )
        .unwrap();
        let error = conn
            .query_row("SELECT count(*) FROM synthetic", [], |r| r.get::<_, i64>(0))
            .unwrap_err();
        assert!(
            matches!(error, rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::OperationInterrupted)
        );
        drop(watcher);
    }

    #[test]
    fn status_time_starts_at_the_first_read_not_while_waiting_for_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("synthetic.db");
        drop(ArcStore::open(&db).unwrap());
        let read = || query_readonly_sql(&db, "SELECT 1", QueryOptions::default());
        let limit = Duration::from_millis(500);
        let _budget = ReadBudget::enter(limit, || false);
        std::thread::sleep(limit * 2);
        assert_eq!(read().unwrap().rows.len(), 1);
        std::thread::sleep(limit * 2);
        assert!(matches!(read(), Err(ArcError::ReadStopped { .. })));
    }

    #[test]
    fn status_query_deadline_is_not_a_busy_timeout_and_does_not_leak_to_later_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.db");
        let store = ArcStore::open(&path).unwrap();
        store
            .put_record("cares", "synthetic", &serde_json::json!({}))
            .unwrap();
        // Warm the ordinary pool first; status must not borrow this unbounded connection.
        assert_eq!(store.count("cares").unwrap(), 1);
        let sql = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<1000000)
                   SELECT sum(x) AS total FROM n";
        let start = Instant::now();
        let before = query_readonly_sql(&path, sql, QueryOptions::default()).unwrap();
        assert_eq!(before.rows[0]["total"], 500000500000_i64);
        eprintln!(
            "synthetic before: no query deadline, result=500000500000, elapsed={:?}",
            start.elapsed()
        );
        let start = Instant::now();
        {
            let _budget = ReadBudget::enter(Duration::from_millis(1), || false);
            let error = query_readonly_sql(&path, sql, QueryOptions::default()).unwrap_err();
            assert!(matches!(error, ArcError::ReadStopped { .. }), "{error}");
            assert!(error.to_string().contains("deadline expired"));
            // A nested report cannot reset an exhausted deadline.
            let _nested = ReadBudget::enter(Duration::from_secs(30), || false);
            assert!(matches!(
                store.count("cares"),
                Err(ArcError::ReadStopped { .. })
            ));
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(store.count("cares").unwrap(), 1);
        let _budget = ReadBudget::enter(Duration::from_secs(1), || false);
        let error = query_readonly_sql(
            &path,
            "SELECT * FROM absent_synthetic_table",
            QueryOptions::default(),
        )
        .unwrap_err();
        assert!(!matches!(error, ArcError::ReadStopped { .. }));
        assert!(error.to_string().contains("absent_synthetic_table"));
        eprintln!(
            "synthetic after: deadline reason visible, elapsed={:?}; healthy pooled read=1; genuine SQL error preserved",
            start.elapsed()
        );
    }
}
