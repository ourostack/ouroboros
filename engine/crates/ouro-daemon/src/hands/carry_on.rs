//! A look that takes a while goes on in a thread of its own while its caller goes on with other
//! work. The same look asked for again joins the one that runs, or gets its answer. A session
//! told that one still runs is woken by a job watch
//! ([`crate::heart::monitors::watch_look`]) and asks again. Looks are kept in memory: after a
//! restart, asking again starts one afresh.

use ouro_core::{CancelToken, Clock, OsRng, random_hex};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long an answer is kept for whoever was told to come back for it.
/// 10 min: Claude 12-28, a woken turn asks within seconds, and an older answer is out of date;
/// judgment
pub(crate) const KEPT: Duration = Duration::from_secs(600);
/// How often a caller looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(100);
/// How the job of a look's watch is named, which tells it from a real job's.
const JOB: &str = "look-";

pub(crate) type Answer = Result<String, String>;

struct Look {
    id: String,
    asked: String,
    began: Instant,
    ended: Option<(Instant, Answer)>,
    /// The sessions that wait for its answer, each until it has it.
    waits: HashSet<String>,
    /// Those who had its answer: sessions, and other Macs' asks.
    gave: HashSet<String>,
}

static LOOKS: Mutex<Vec<Look>> = Mutex::new(Vec::new());
static ENDED: Condvar = Condvar::new();

fn looks() -> MutexGuard<'static, Vec<Look>> {
    LOOKS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) enum Looked {
    /// Its answer, and how long ago it was found.
    Done(Answer, Duration),
    /// It still runs.
    Runs { job: String, so_far: Duration },
    /// The caller was told to stop. The look goes on.
    Stopped,
}

/// Who asks for a look.
#[derive(Clone, Copy)]
pub(crate) enum Asker<'a> {
    /// A session here, which has the answer once it is given.
    Session(&'a str),
    /// One question of another Mac. Its answer can get lost on the way, so it is given as often
    /// as it is asked for. A failure is given once: what caused it may be gone by the next ask.
    /// The second is the id of this one ask, which tells the answers to one question apart.
    Far(&'a str, &'a str),
}

/// What `look` finds, or that it still runs after `wait`, on the wall or by `clock`. `asked` says
/// what is looked for: the same words from anyone are the same look.
pub(crate) fn look(
    asked: &str,
    asker: Asker,
    (clock, wait): (&dyn Clock, Duration),
    cancel: &CancelToken,
    look: impl FnOnce() -> Answer + Send + 'static,
) -> Looked {
    let (from, began) = (clock.now_ms(), Instant::now());
    let (Asker::Session(session) | Asker::Far(session, _)) = asker;
    let (Asker::Session(ask) | Asker::Far(_, ask)) = asker;
    let mut all = looks();
    all.retain(|l| l.ended.as_ref().is_none_or(|(at, _)| at.elapsed() < KEPT));
    // An answer is only for those who wait for it: anyone else wants what is true now.
    let same = |l: &&Look| l.asked == asked && (l.ended.is_none() || l.waits.contains(session));
    let job = match all.iter().find(same) {
        Some(running) => running.id.clone(),
        None => {
            let job = format!("{JOB}{}", random_hex(&OsRng, 8));
            all.push(Look {
                id: job.clone(),
                asked: asked.into(),
                began,
                ended: None,
                waits: HashSet::new(),
                gave: HashSet::new(),
            });
            let id = job.clone();
            let started = std::thread::Builder::new().spawn(move || {
                let answer = catch_unwind(AssertUnwindSafe(look))
                    .unwrap_or_else(|_| Err("it broke off with a bug in Ouro".into()));
                if let Some(this) = looks().iter_mut().find(|l| l.id == id) {
                    this.ended = Some((Instant::now(), answer));
                }
                ENDED.notify_all();
            });
            // Left in the list, it would seem to run for good.
            if let Err(e) = started {
                all.retain(|l| l.id != job);
                let why = format!("this computer couldn't start it ({e}); ask again");
                return Looked::Done(Err(why), Duration::ZERO);
            }
            job
        }
    };
    loop {
        // One that ended is kept far longer than a caller takes to look again.
        let Some(this) = all.iter_mut().find(|l| l.id == job) else {
            return Looked::Done(Err("its answer was lost; ask again".into()), Duration::ZERO);
        };
        if let Some((at, answer)) = &this.ended {
            let done = Looked::Done(answer.clone(), at.elapsed());
            this.gave.insert(ask.into());
            match asker {
                Asker::Far(..) if answer.is_ok() => this.waits.insert(session.into()),
                _ => this.waits.remove(session),
            };
            return done;
        }
        if cancel.is_cancelled() {
            this.waits.insert(session.into());
            return Looked::Stopped;
        }
        let by_clock = Duration::from_millis(clock.now_ms().saturating_sub(from));
        if began.elapsed().max(by_clock) >= wait {
            this.waits.insert(session.into());
            let so_far = this.began.elapsed();
            return Looked::Runs { job, so_far };
        }
        all = ENDED
            .wait_timeout(all, LOOK)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// The answer another Mac's `ask` was given, while it is kept. This never starts a look.
pub(crate) fn given_to(ask: &str) -> Option<Answer> {
    let all = looks();
    let its = |l: &&Look| l.gave.contains(ask);
    let (at, answer) = all.iter().rev().find(its)?.ended.as_ref()?;
    (at.elapsed() < KEPT).then(|| answer.clone())
}

/// Keeps the answer to `asked` that `session` was just given, for when it asks again.
pub(crate) fn keep_for(asked: &str, session: &str) {
    let mut all = looks();
    let its = |l: &&mut Look| l.asked == asked && l.gave.contains(session);
    if let Some(this) = all.iter_mut().rev().find(its) {
        this.waits.insert(session.into());
    }
}

/// Keeps the answer of the look `job` for `woken` too, the session a watch wakes for it.
pub(crate) fn wakes(job: &str, woken: String) {
    if let Some(this) = looks().iter_mut().find(|l| l.id == job) {
        this.waits.insert(woken);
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
        Some(l) if !l.waits.contains(session) => Behind::Told,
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
            Asker::Session("s"),
            (&SystemClock, long),
            &CancelToken::new(),
            || panic!("on purpose"),
        );
        assert!(matches!(broke, Looked::Done(Err(why), _) if why.contains("bug in Ouro")));
        assert_eq!(behind("look-of-before", "s"), Some(Behind::AskAgain));
        assert_eq!(behind("job-1", "s"), None);
    }

    #[test]
    fn another_macs_question_gets_its_answer_again_but_looks_again_after_a_failure() {
        let ask = |id: &str, answer: Answer| {
            let within = (&SystemClock as &dyn Clock, Duration::from_secs(60));
            let far = Asker::Far("one", id);
            match look("far", far, within, &CancelToken::new(), || answer) {
                Looked::Done(answer, _) => answer,
                _ => panic!("it still runs"),
            }
        };
        assert_eq!(ask("a", Err("no access".into())), Err("no access".into()));
        assert_eq!(ask("b", Ok("found".into())), Ok("found".into()));
        assert_eq!(ask("c", Ok("anew".into())), Ok("found".into()));
        // Each ask is known by the very answer it had.
        assert_eq!(given_to("a"), Some(Err("no access".into())));
        assert_eq!(given_to("b"), Some(Ok("found".into())));
        assert_eq!(given_to("c"), given_to("b"));
        assert_eq!(given_to("one"), None);
    }

    #[test]
    fn a_caller_told_to_stop_stops_at_once() {
        let stop = CancelToken::new();
        stop.cancel();
        let (end, ends) = std::sync::mpsc::channel::<()>();
        let long = Duration::from_secs(60);
        let stopped = look(
            "stops",
            Asker::Session("s"),
            (&SystemClock, long),
            &stop,
            move || {
                let _ = ends.recv();
                Ok(String::new())
            },
        );
        assert!(matches!(stopped, Looked::Stopped));
        drop(end);
        // Its answer is kept, though it came while nobody asked.
        while looks()
            .iter()
            .any(|l| l.asked == "stops" && l.ended.is_none())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let go = CancelToken::new();
        let again = look(
            "stops",
            Asker::Session("s"),
            (&SystemClock, long),
            &go,
            || Err("a second look".into()),
        );
        assert!(matches!(again, Looked::Done(Ok(_), _)));
    }
}
