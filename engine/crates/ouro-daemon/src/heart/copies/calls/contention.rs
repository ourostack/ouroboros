//! Synthetic local remotes only: exercise the same reads and writes as a waiting turn.

#![allow(clippy::unwrap_used)]

use super::*;
use ouro_core::{ManualClock, telemetry::NullSink};
use std::process::Command;
use std::sync::Barrier;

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
        let copy = Copies::new(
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
            )
            .unwrap();
    }

    /// Holds every fetch from the remote until `release`. A held fetch or push that isn't released
    /// within `GIT_LIMIT` fails, so whatever wrongly waits for one never gets its answer, on a
    /// fast machine or a slow one.
    fn hold_fetches(&self) {
        self.hold("fetches", "uploadpack", "git-upload-pack");
    }

    /// Holds every push to the remote until `release`.
    fn hold_pushes(&self) {
        self.hold("pushes", "receivepack", "git-receive-pack");
    }

    fn hold(&self, kind: &str, setting: &str, then: &str) {
        std::fs::create_dir(self.dir.path().join(kind)).unwrap();
        std::fs::write(self.dir.path().join("held"), "").unwrap();
        let dir = self.dir.path().to_string_lossy().replace('\\', "/");
        // The count ends the wait of a process whose test was killed.
        let command = format!(
            "mktemp '{dir}/{kind}/XXXXXX' > /dev/null; n=0; \
             while [ -e '{dir}/held' ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done; {then}"
        );
        let setting = format!("remote.origin.{setting}");
        git(&self.copy.place.bundle, &["config", &setting, &command]);
    }

    fn release(&self) {
        std::fs::remove_file(self.dir.path().join("held")).unwrap();
    }

    fn started(&self, kind: &str) -> usize {
        std::fs::read_dir(self.dir.path().join(kind))
            .unwrap()
            .count()
    }

    fn wait_for_starts(&self, kind: &str, n: usize) {
        until(&format!("{n} {kind} to start"), || self.started(kind) == n);
    }

    /// Waits until `n` callers share the read that is under way.
    fn wait_for_readers(&self, n: usize) {
        until(&format!("{n} callers to share a read"), || {
            // `reading` keeps one reference itself.
            lock(&self.copy.calls.reading)
                .as_ref()
                .is_some_and(|read| Arc::strong_count(read) == n + 1)
        });
    }
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let began = Instant::now();
    while !ready() {
        assert!(began.elapsed() < GIT_LIMIT, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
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
        )
        .unwrap();
    assert_eq!(remote.copy.answer_to(&call), None);
    remote.answer(&call, "here");
    assert_eq!(remote.copy.answer_to(&call), Some(Ok("here".into())));
    assert_eq!(other.copy.answer_to(&call), Some(Ok("other remote".into())));
    let failure = NoReceipt {
        why: "synthetic refusal".into(),
        never_sent: true,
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
    assert!(
        remote
            .copy
            .leave("refs/ouro/calls/there/failed", &call)
            .is_err()
    );
}

#[test]
fn concurrent_writers_preserve_every_call_and_answer_once() {
    let remote = Remote::new();
    std::thread::scope(|scope| {
        for n in 0..8 {
            let remote = &remote;
            scope.spawn(move || {
                let call = remote.call(n);
                remote
                    .copy
                    .leave(&format!("{CALLS}{}/{}", call.to, call.id), &call)
                    .unwrap();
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
    slow.hold_fetches();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| slow.copy.answer_to(&call));
        slow.wait_for_starts("fetches", 1);
        assert_eq!(fast.copy.answer_to(&call), Some(Ok("fast".into())));
        slow.release();
        assert_eq!(reader.join().unwrap(), Some(Ok("slow".into())));
    });
}

#[test]
fn stopping_calls_bounds_the_remote_read_for_every_waiter() {
    let remote = Remote::new();
    let call = remote.call(0);
    remote.answer(&call, "synthetic");
    remote.hold_fetches();
    let barrier = Barrier::new(9);
    let began = Instant::now();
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
        remote.wait_for_starts("fetches", 1);
        remote.wait_for_readers(8);
        remote.copy.stop_calls();
        for reader in readers {
            assert_eq!(reader.join().unwrap(), None);
        }
        // A held read that nobody stops lasts the whole limit.
        assert!(began.elapsed() < GIT_LIMIT);
        remote.release();
    });
}

#[test]
fn cancelling_either_reader_does_not_cancel_the_other_readers_answer() {
    for cancel_first in [false, true] {
        let remote = Remote::new();
        let call = remote.call(0);
        remote.answer(&call, "synthetic");
        remote.hold_fetches();
        let first = CancelToken::new();
        let second = CancelToken::new();
        std::thread::scope(|scope| {
            let one = scope.spawn(|| remote.copy.answer_to_until(&call, &first));
            remote.wait_for_starts("fetches", 1);
            let (sent, received) = std::sync::mpsc::channel();
            let copy = &remote.copy;
            let borrowed_call = &call;
            let other = second.clone();
            let two = scope.spawn(move || {
                sent.send(copy.answer_to_until(borrowed_call, &other))
                    .unwrap();
            });
            remote.wait_for_readers(2);
            if cancel_first {
                first.cancel();
                remote.release();
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
                assert_eq!(
                    received.recv_timeout(GIT_LIMIT).unwrap(),
                    Some(Ok("synthetic".into()))
                );
            } else {
                second.cancel();
                assert_eq!(received.recv_timeout(GIT_LIMIT).unwrap(), None);
                remote.release();
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
            }
            two.join().unwrap();
        });
        assert_eq!(remote.started("fetches"), 1);
    }
}

#[test]
fn eight_waiting_calls_share_one_read_and_do_not_hold_up_a_write() {
    let remote = Remote::new();
    let calls: Vec<_> = (0..8).map(|n| remote.call(n)).collect();
    for call in &calls {
        remote.answer(call, &call.id);
    }
    remote.hold_fetches();
    let new = remote.call(8);
    std::thread::scope(|scope| {
        let readers: Vec<_> = calls
            .iter()
            .map(|call| scope.spawn(|| remote.copy.answer_to(call)))
            .collect();
        remote.wait_for_starts("fetches", 1);
        remote.wait_for_readers(8);
        remote
            .copy
            .leave(&format!("{CALLS}{}/{}", new.to, new.id), &new)
            .unwrap();
        remote.release();
        for (reader, call) in readers.into_iter().zip(&calls) {
            assert_eq!(reader.join().unwrap(), Some(Ok(call.id.clone())));
        }
    });
    assert_eq!(
        remote.started("fetches"),
        1,
        "one read must serve all eight"
    );
    remote.answer(&new, "new reply");
    assert_eq!(remote.copy.answer_to(&new), Some(Ok("new reply".into())));
    let found = remote
        .copy
        .fetch::<Call>(&format!("{CALLS}{}/", new.to))
        .unwrap();
    assert_eq!(found, [new]);
}

#[test]
fn slow_pushes_do_not_serialize_writers_or_hold_up_a_read() {
    let remote = Remote::new();
    let call = remote.call(0);
    remote.answer(&call, "ready");
    remote.hold_pushes();
    std::thread::scope(|scope| {
        for n in 1..=8 {
            let remote = &remote;
            scope.spawn(move || {
                let call = remote.call(n);
                remote
                    .copy
                    .leave(&format!("{CALLS}{}/{}", call.to, call.id), &call)
                    .unwrap();
            });
        }
        // None has finished, so all eight are under way together.
        remote.wait_for_starts("pushes", 8);
        assert_eq!(remote.copy.answer_to(&call), Some(Ok("ready".into())));
        remote.release();
    });
    assert_eq!(
        remote
            .copy
            .fetch::<Call>(&format!("{CALLS}there/"))
            .unwrap()
            .len(),
        8
    );
}
