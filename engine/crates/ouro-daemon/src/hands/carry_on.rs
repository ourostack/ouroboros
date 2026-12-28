//! A look that takes a while goes on in a thread of its own while its caller goes on with other
//! work. The same look asked for again joins the one that runs, or gets its answer. A session
//! told that one still runs is woken by a job watch
//! ([`crate::heart::monitors::watch_look`]) and asks again. Looks are kept in memory: after a
//! restart, asking again starts one afresh.

use ouro_core::{CancelToken, Clock, OsRng, random_hex};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long an answer is kept for whoever was told to come back for it.
/// 10 min: Claude 12-28, a woken turn asks within seconds, and an older answer is out of date;
/// judgment
const KEPT: Duration = Duration::from_secs(600);
/// How often a caller looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(100);
/// How the job of a look's watch is named, which tells it from a real job's.
const JOB: &str = "look-";

type Answer = Result<String, String>;

struct Look {
    id: String,
    asked: String,
    began: Instant,
    ended: Option<(Instant, Answer)>,
    /// The sessions told that it still runs, until they have the answer, each with the session of
    /// the watch that wakes for it.
    told: HashMap<String, Option<String>>,
}

impl Look {
    /// The session told that this still runs which `session` is, or was woken for.
    fn waits(&self, session: &str) -> Option<String> {
        let mut told = self.told.iter();
        told.find(|(told, woken)| *told == session || woken.as_deref() == Some(session))
            .map(|(told, _)| told.clone())
    }
}

static LOOKS: Mutex<Vec<Look>> = Mutex::new(Vec::new());
static ENDED: Condvar = Condvar::new();

fn looks() -> MutexGuard<'static, Vec<Look>> {
    LOOKS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) enum Looked {
    Done(Answer),
    /// It still runs. `first` when `session` hadn't been told so before.
    Runs {
        job: String,
        first: bool,
        so_far: Duration,
    },
    /// The caller was told to stop. The look goes on.
    Stopped,
}

/// What `look` finds, or that it still runs after `wait`, on the wall or by `clock`. `asked` says
/// what is looked for: the same words from anyone are the same look.
pub(crate) fn look(
    asked: &str,
    session: &str,
    (clock, wait): (&dyn Clock, Duration),
    cancel: &CancelToken,
    look: impl FnOnce() -> Answer + Send + 'static,
) -> Looked {
    let (from, began) = (clock.now_ms(), Instant::now());
    let mut all = looks();
    all.retain(|l| l.ended.as_ref().is_none_or(|(at, _)| at.elapsed() < KEPT));
    // An answer is only for those who wait for it: anyone else wants what is true now.
    let same = |l: &&Look| l.asked == asked && (l.ended.is_none() || l.waits(session).is_some());
    let job = match all.iter().find(same) {
        Some(running) => running.id.clone(),
        None => {
            let job = format!("{JOB}{}", random_hex(&OsRng, 8));
            all.push(Look {
                id: job.clone(),
                asked: asked.into(),
                began,
                ended: None,
                told: HashMap::new(),
            });
            let id = job.clone();
            std::thread::spawn(move || {
                let answer = catch_unwind(AssertUnwindSafe(look))
                    .unwrap_or_else(|_| Err("it broke off with a bug in Ouro".into()));
                if let Some(this) = looks().iter_mut().find(|l| l.id == id) {
                    this.ended = Some((Instant::now(), answer));
                }
                ENDED.notify_all();
            });
            job
        }
    };
    loop {
        // One that ended is kept far longer than a caller takes to look again.
        let Some(this) = all.iter_mut().find(|l| l.id == job) else {
            return Looked::Done(Err("its answer was lost; ask again".into()));
        };
        if let Some((_, answer)) = &this.ended {
            let answer = answer.clone();
            if let Some(told) = this.waits(session) {
                this.told.remove(&told);
            }
            return Looked::Done(answer);
        }
        if cancel.is_cancelled() {
            return Looked::Stopped;
        }
        let by_clock = Duration::from_millis(clock.now_ms().saturating_sub(from));
        if began.elapsed().max(by_clock) >= wait {
            let first = this.waits(session).is_none();
            if first {
                this.told.insert(session.into(), None);
            }
            return Looked::Runs {
                first,
                so_far: this.began.elapsed(),
                job,
            };
        }
        all = ENDED
            .wait_timeout(all, LOOK)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// Lets `woken`, the session a watch wakes for `session`, take the answer of the look `job`.
pub(crate) fn wakes(job: &str, session: &str, woken: String) {
    if let Some(this) = looks().iter_mut().find(|l| l.id == job) {
        this.told.insert(session.into(), Some(woken));
    }
}

/// How the look behind a watch is, for the session it wakes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Behind {
    Runs,
    /// Its answer waits, or a restart lost it and asking again starts it afresh.
    AskAgain,
    /// The session already has its answer.
    Told,
}

/// How the look with this `job` id is for `session`; `None` when it is a real job's id.
pub(crate) fn behind(job: &str, session: &str) -> Option<Behind> {
    job.strip_prefix(JOB)?;
    Some(match looks().iter().find(|l| l.id == job) {
        Some(l) if l.ended.is_none() => Behind::Runs,
        Some(l) if !l.told.contains_key(session) => Behind::Told,
        _ => Behind::AskAgain,
    })
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;
    use ouro_core::SystemClock;

    #[test]
    fn a_look_that_breaks_says_so_and_one_a_restart_lost_is_to_be_asked_again() {
        let long = Duration::from_secs(60);
        let broke = look(
            "breaks",
            "s",
            (&SystemClock, long),
            &CancelToken::new(),
            || panic!("on purpose"),
        );
        assert!(matches!(broke, Looked::Done(Err(why)) if why.contains("bug in Ouro")));
        assert_eq!(behind("look-of-before", "s"), Some(Behind::AskAgain));
        assert_eq!(behind("job-1", "s"), None);
    }

    #[test]
    fn a_caller_told_to_stop_stops_at_once() {
        let stop = CancelToken::new();
        stop.cancel();
        let (end, ends) = std::sync::mpsc::channel::<()>();
        let long = Duration::from_secs(60);
        let stopped = look("stops", "s", (&SystemClock, long), &stop, move || {
            let _ = ends.recv();
            Ok(String::new())
        });
        assert!(matches!(stopped, Looked::Stopped));
        drop(end);
    }
}
