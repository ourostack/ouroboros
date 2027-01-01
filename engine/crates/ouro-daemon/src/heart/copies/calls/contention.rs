//! Synthetic local remotes only: exercise the same reads and writes as a waiting turn.

#![allow(clippy::unwrap_used)]

use super::*;
use ouro_core::{ManualClock, telemetry::NullSink};
use std::process::Command;
use std::sync::Barrier;

/// How long a held fetch or push may take. Only a run that has gone wrong gets this far.
// 120 s: Claude 12-31, #5672. Leaving one call took 12.5 s on a busy Windows runner; the rest is a guess at
// what a slower one needs.
const HELD_LIMIT: Duration = Duration::from_secs(120);

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

struct Remote {
    copy: Copies,
    dir: tempfile::TempDir,
}

impl Remote {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("calls-contention-attempt-1-")
            .tempdir()
            .unwrap();
        git(dir.path(), &["init", "-q", "--bare", "remote.git"]);
        // Every call, answer and note is a commit of the empty tree, and a machine calls only one whose note it
        // has read there, so a real remote has that tree before the first call. Without it, writers that
        // arrive together each try to add it, and on Windows git refuses the push of one that loses (#5660).
        git(dir.path(), &["--git-dir=remote.git", "mktree"]);
        let bundle = dir.path().join("synthetic.ouro");
        std::fs::create_dir(&bundle).unwrap();
        git(&bundle, &["init", "-q"]);
        git(&bundle, &["config", "user.email", "synthetic@ouro.local"]);
        git(
            &bundle,
            &[
                "remote",
                "add",
                "origin",
                dir.path().join("remote.git").to_str().unwrap(),
            ],
        );
        std::fs::create_dir(bundle.join("state")).unwrap();
        make_key(&bundle).unwrap();
        let mut copy = Copies::new(
            Place {
                bundle: bundle.clone(),
                remote: "origin".into(),
                machine: "here".into(),
                name: "here".into(),
                host: String::new(),
                vault: None,
            },
            ArcStore::open(&bundle.join("state/sends.db")).unwrap(),
            Arc::new(ManualClock::new(20)),
            Box::new(Here::default),
            Arc::new(NullSink),
        );
        copy.git_limit = HELD_LIMIT;
        Self { dir, copy }
    }

    fn call(&self, n: usize) -> Call {
        Call {
            id: format!("synthetic-{n}"),
            tool: For::SendMessage,
            to: "there".into(),
            to_name: "there".into(),
            from: "here".into(),
            session: abroad("cli:synthetic"),
            trust: Trust::Family,
            input: json!({"sense":"teams","conversation_id":"synthetic","text":"synthetic"}),
            key: format!("key-{n}"),
            reminder: None,
            answers: None,
            at_ms: 20,
            left_ms: 20,
        }
    }

    fn answer(&self, call: &Call, text: &str) {
        self.reply(call, call.left_ms, Ok(text.into()));
    }

    fn reply(&self, call: &Call, left_ms: u64, said: Result<String, NoReceipt>) {
        self.copy
            .leave(
                &format!("{ANSWERS}{}/{}", call.from, call.id),
                &Answer {
                    id: call.id.clone(),
                    left_ms,
                    said,
                },
                None,
            )
            .unwrap();
    }

    fn slow(&self) {
        let log = self.dir.path().join("fetches");
        let log = log.to_string_lossy().replace('\\', "/");
        git(
            &self.copy.place.bundle,
            &[
                "config",
                "remote.origin.uploadpack",
                &format!("printf 'fetch\\n' >> '{log}'; sleep 3; git-upload-pack"),
            ],
        );
    }

    fn fetching(&self) {
        self.started("fetches");
    }

    /// Keeps every fetch or push at the remote until the `Held` is dropped, and notes each one that
    /// gets there.
    fn hold(&self, helper: &str, kind: &str) -> Held {
        let path = |name: &str| {
            self.dir
                .path()
                .join(name)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let (log, open) = (path(kind), path("open"));
        git(
            &self.copy.place.bundle,
            &[
                "config",
                &format!("remote.origin.{}", helper.replace('-', "")),
                &format!(
                    "printf 'here\\n' >> '{log}'; while [ -e '{log}' ] && [ ! -e '{open}' ]; do sleep 0.1; done; git-{helper}"
                ),
            ],
        );
        Held(self.dir.path().join("open"))
    }

    fn hold_fetches(&self) -> Held {
        self.hold("upload-pack", "fetches")
    }

    fn hold_pushes(&self) -> Held {
        self.hold("receive-pack", "pushes")
    }

    fn at_the_remote(&self, kind: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join(kind)).map_or(0, |log| log.lines().count())
    }

    /// How many callers share the read now at the remote.
    fn readers(&self) -> usize {
        // Never waits: a read that kept this lock would keep the test from failing too.
        let reading = self.copy.calls.reading.try_lock();
        reading.map_or(0, |reading| {
            reading
                .as_ref()
                .map_or(0, |read| Arc::strong_count(read) - 1)
        })
    }

    fn shared_by(&self, callers: usize) {
        let began = Instant::now();
        while self.readers() < callers {
            assert!(
                began.elapsed() < HELD_LIMIT,
                "{} of {callers} callers share the read",
                self.readers()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn started(&self, kind: &str) {
        let began = Instant::now();
        while !self.dir.path().join(kind).exists() {
            assert!(began.elapsed() < HELD_LIMIT);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Lets the held fetches or pushes go when dropped. Made inside the test's thread scope, so a failed
/// check frees the threads the scope is about to wait for.
struct Held(PathBuf);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

#[test]
fn answer_reads_are_isolated_and_replace_changed_or_deleted_refs() {
    let remote = Remote::new();
    let other = Remote::new();
    let call = remote.call(0);
    other.answer(&call, "other remote");
    remote
        .copy
        .leave(
            &format!("{ANSWERS}elsewhere/{}", call.id),
            &Answer {
                id: call.id.clone(),
                left_ms: call.left_ms,
                said: Ok("other machine".into()),
            },
            None,
        )
        .unwrap();
    assert_eq!(remote.copy.answer_to(&call), None);
    remote.answer(&call, "here");
    assert_eq!(remote.copy.answer_to(&call), Some(Ok("here".into())));
    assert_eq!(other.copy.answer_to(&call), Some(Ok("other remote".into())));
    let failure = NoReceipt {
        why: "synthetic refusal".into(),
        never_sent: true,
        answered: Vec::new(),
    };
    remote.reply(&call, call.left_ms - 1, Err(failure.clone()));
    assert_eq!(remote.copy.answer_to(&call), None);
    remote.reply(&call, call.left_ms, Err(failure.clone()));
    assert_eq!(remote.copy.answer_to(&call), Some(Err(failure)));
    // A success from the original try remains the receipt for a retried call.
    remote.reply(&call, call.left_ms - 1, Ok("original receipt".into()));
    assert_eq!(
        remote.copy.answer_to(&call),
        Some(Ok("original receipt".into()))
    );
    assert!(
        remote
            .copy
            .take_back(&format!("{ANSWERS}{}/{}", call.from, call.id))
    );
    assert_eq!(remote.copy.answer_to(&call), None);
}

#[test]
fn failed_answer_reads_do_not_return_stale_success_and_can_recover() {
    let remote = Remote::new();
    let call = remote.call(0);
    remote.answer(&call, "first");
    assert_eq!(remote.copy.answer_to(&call), Some(Ok("first".into())));
    git(
        &remote.copy.place.bundle,
        &["config", "remote.origin.uploadpack", "false"],
    );
    remote.answer(&call, "after recovery");
    assert_eq!(remote.copy.answer_to(&call), None);
    git(
        &remote.copy.place.bundle,
        &["config", "remote.origin.uploadpack", "git-upload-pack"],
    );
    assert_eq!(
        remote.copy.answer_to(&call),
        Some(Ok("after recovery".into()))
    );
    git(
        &remote.copy.place.bundle,
        &["config", "remote.origin.receivepack", "false"],
    );
    assert!(remote.copy.leave_call(&call).is_err());
}

#[test]
fn concurrent_writers_preserve_every_call_and_answer_once() {
    let remote = Remote::new();
    std::thread::scope(|scope| {
        for n in 0..8 {
            let remote = &remote;
            scope.spawn(move || {
                let call = remote.call(n);
                remote.copy.leave_call(&call).unwrap();
                remote.answer(&call, &call.id);
            });
        }
    });
    let calls = remote
        .copy
        .fetch::<Call>(&format!("{CALLS}there/"))
        .unwrap();
    let answers = remote
        .copy
        .fetch::<Answer>(&format!("{ANSWERS}here/"))
        .unwrap();
    // Writers that push the same object at once can have a push refused on Windows, so none may share one.
    let repo = remote.dir.path().join("remote.git");
    let refs = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["for-each-ref", "--format=%(objectname)"])
        .output()
        .unwrap();
    let refs = String::from_utf8(refs.stdout).unwrap();
    assert_eq!(
        refs.lines().count(),
        3 * 8,
        "a call, its marker and its answer each"
    );
    assert_eq!(refs.lines().collect::<HashSet<_>>().len(), 3 * 8, "{refs}");
    let expected: HashSet<_> = (0..8).map(|n| remote.call(n).id).collect();
    assert_eq!(calls.len(), 8);
    assert_eq!(answers.len(), 8);
    assert_eq!(
        calls.into_iter().map(|c| c.id).collect::<HashSet<_>>(),
        expected
    );
    assert_eq!(
        answers
            .into_iter()
            .map(|a| {
                assert_eq!(a.said, Ok(a.id.clone()));
                a.id
            })
            .collect::<HashSet<_>>(),
        expected
    );
}

#[test]
fn a_slow_remote_does_not_hold_up_another_copys_read() {
    let slow = Remote::new();
    let fast = Remote::new();
    let call = slow.call(0);
    slow.answer(&call, "slow");
    fast.answer(&call, "fast");
    std::thread::scope(|scope| {
        let held = slow.hold_fetches();
        let reader = scope.spawn(|| slow.copy.answer_to(&call));
        slow.fetching();
        assert_eq!(fast.copy.answer_to(&call), Some(Ok("fast".into())));
        assert!(
            !reader.is_finished(),
            "the read waited for the other copy's"
        );
        drop(held);
        assert_eq!(reader.join().unwrap(), Some(Ok("slow".into())));
    });
}

#[test]
fn stopping_calls_bounds_the_remote_read_for_every_waiter() {
    let remote = Remote::new();
    let call = remote.call(0);
    remote.answer(&call, "synthetic");
    remote.slow();
    let barrier = Barrier::new(9);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    remote.copy.answer_to(&call)
                })
            })
            .collect();
        barrier.wait();
        remote.fetching();
        let began = Instant::now();
        remote.copy.stop_calls();
        for reader in readers {
            assert_eq!(reader.join().unwrap(), None);
        }
        assert!(began.elapsed() < GIT_LIMIT);
    });
}

#[test]
fn cancelling_either_reader_does_not_cancel_the_other_readers_answer() {
    for cancel_first in [false, true] {
        let remote = Remote::new();
        let call = remote.call(0);
        remote.answer(&call, "synthetic");
        let first = CancelToken::new();
        let second = CancelToken::new();
        std::thread::scope(|scope| {
            let held = remote.hold_fetches();
            let one = scope.spawn(|| remote.copy.answer_to_until(&call, &first));
            remote.fetching();
            let (sent, received) = std::sync::mpsc::channel();
            let copy = &remote.copy;
            let borrowed_call = &call;
            let other = second.clone();
            let two = scope.spawn(move || {
                sent.send(copy.answer_to_until(borrowed_call, &other))
                    .unwrap();
            });
            remote.shared_by(2);
            if cancel_first {
                first.cancel();
                drop(held);
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
                assert_eq!(
                    received.recv_timeout(GIT_LIMIT).unwrap(),
                    Some(Ok("synthetic".into()))
                );
            } else {
                second.cancel();
                assert_eq!(received.recv_timeout(HELD_LIMIT).unwrap(), None);
                assert_eq!(
                    remote.readers(),
                    1,
                    "the cancelled caller waited for the read, or ended it"
                );
                drop(held);
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
            }
            two.join().unwrap();
        });
        assert_eq!(remote.at_the_remote("fetches"), 1);
    }
}

#[test]
fn eight_waiting_calls_share_one_read_and_do_not_hold_up_writes() {
    let remote = Remote::new();
    let calls: Vec<_> = (0..8).map(|n| remote.call(n)).collect();
    for call in &calls {
        remote.answer(call, &call.id);
    }
    let barrier = Barrier::new(9);
    std::thread::scope(|scope| {
        let held = remote.hold_fetches();
        let readers: Vec<_> = calls
            .iter()
            .map(|call| {
                let copy = &remote.copy;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    assert_eq!(copy.answer_to(call), Some(Ok(call.id.clone())));
                })
            })
            .collect();
        barrier.wait();
        remote.fetching();
        let new = remote.call(8);
        remote.copy.leave_call(&new).unwrap();
        remote.answer(&new, "new reply");
        assert!(
            readers.iter().all(|reader| !reader.is_finished()),
            "leaving a call and reply waited for the fetch"
        );
        remote.shared_by(readers.len());
        drop(held);
    });
    assert_eq!(
        remote.at_the_remote("fetches"),
        1,
        "one read must serve the cohort"
    );
    let new = remote.call(8);
    assert_eq!(remote.copy.answer_to(&new), Some(Ok("new reply".into())));
    let found = remote
        .copy
        .fetch::<Call>(&format!("{CALLS}{}/", new.to))
        .unwrap();
    assert_eq!(found, [new]);
}

/// The pushes are held, so what is checked is who waits for whom and not how fast the computer is.
#[test]
fn slow_pushes_do_not_serialize_writers_or_hold_up_a_read() {
    const WRITERS: usize = 8;
    let remote = Remote::new();
    let call = remote.call(0);
    remote.answer(&call, "ready");
    std::thread::scope(|scope| {
        let held = remote.hold_pushes();
        let writers: Vec<_> = (1..=WRITERS)
            .map(|n| {
                let remote = &remote;
                scope.spawn(move || {
                    let call = remote.call(n);
                    remote.copy.leave_call(&call).unwrap();
                })
            })
            .collect();
        while remote.at_the_remote("pushes") < WRITERS {
            assert!(
                writers.iter().all(|writer| !writer.is_finished()),
                "writers queued behind another writer's push: {} of {WRITERS} reached the remote",
                remote.at_the_remote("pushes")
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(remote.copy.answer_to(&call), Some(Ok("ready".into())));
        assert!(
            writers.iter().all(|writer| !writer.is_finished()),
            "the read waited for a push"
        );
        drop(held);
    });
    let left = remote
        .copy
        .fetch::<Call>(&format!("{CALLS}there/"))
        .unwrap();
    assert_eq!(left.len(), WRITERS);
}
