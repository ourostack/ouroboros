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
            wake: None,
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
                }, None,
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

    fn slow_pushes(&self) {
        let log = self.dir.path().join("pushes");
        let log = log.to_string_lossy().replace('\\', "/");
        git(
            &self.copy.place.bundle,
            &[
                "config",
                "remote.origin.receivepack",
                &format!("printf 'push\\n' >> '{log}'; sleep 3; git-receive-pack"),
            ],
        );
    }

    fn started(&self, kind: &str) {
        let began = Instant::now();
        while !self.dir.path().join(kind).exists() {
            assert!(began.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(20));
        }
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
            }, None,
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
            .leave("refs/ouro/calls/there/failed", &call, None)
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
                    .leave(&format!("{CALLS}{}/{}", call.to, call.id), &call, None)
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
    slow.slow();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| slow.copy.answer_to(&call));
        slow.fetching();
        let began = Instant::now();
        assert_eq!(fast.copy.answer_to(&call), Some(Ok("fast".into())));
        assert!(began.elapsed() < Duration::from_secs(2));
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
        remote.slow();
        let first = CancelToken::new();
        let second = CancelToken::new();
        std::thread::scope(|scope| {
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
            std::thread::sleep(Duration::from_millis(100));
            if cancel_first {
                first.cancel();
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
                assert_eq!(
                    received.recv_timeout(GIT_LIMIT).unwrap(),
                    Some(Ok("synthetic".into()))
                );
            } else {
                second.cancel();
                assert_eq!(
                    received
                        .recv_timeout(LOOK_FOR_ANSWER + Duration::from_millis(500))
                        .unwrap(),
                    None
                );
                assert_eq!(one.join().unwrap(), Some(Ok("synthetic".into())));
            }
            two.join().unwrap();
        });
        let fetches = std::fs::read_to_string(remote.dir.path().join("fetches")).unwrap();
        assert_eq!(fetches.lines().count(), 1);
    }
}

#[test]
fn eight_waiting_calls_share_a_three_second_read_and_do_not_hold_up_writes() {
    let alone = Remote::new();
    let call = alone.call(0);
    alone.answer(&call, "one");
    alone.slow();
    let began = Instant::now();
    assert_eq!(alone.copy.answer_to(&call), Some(Ok("one".into())));
    let single = began.elapsed();

    let remote = Remote::new();
    let calls: Vec<_> = (0..8).map(|n| remote.call(n)).collect();
    for call in &calls {
        remote.answer(call, &call.id);
    }
    remote.slow();
    let barrier = Barrier::new(9);
    let (latencies, writes) = std::thread::scope(|scope| {
        let readers: Vec<_> = calls
            .iter()
            .map(|call| {
                let copy = &remote.copy;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let began = Instant::now();
                    let said = copy.answer_to(call);
                    assert_eq!(said, Some(Ok(call.id.clone())));
                    began.elapsed()
                })
            })
            .collect();
        barrier.wait();
        remote.fetching();
        let began = Instant::now();
        let new = remote.call(8);
        remote
            .copy
            .leave(&format!("{CALLS}{}/{}", new.to, new.id), &new, None)
            .unwrap();
        remote.answer(&new, "new reply");
        let writes = began.elapsed();
        (
            readers
                .into_iter()
                .map(|r| r.join().unwrap())
                .collect::<Vec<_>>(),
            writes,
        )
    });
    let fetches = std::fs::read_to_string(remote.dir.path().join("fetches")).unwrap();
    eprintln!(
        "CALLS_TIMING single={single:?} eight={latencies:?} new_call_and_reply={writes:?} fetches={}",
        fetches.lines().count()
    );
    assert!(
        latencies
            .iter()
            .all(|latency| *latency < single + Duration::from_secs(2)),
        "callers queued behind another caller's network read: {latencies:?}"
    );
    assert!(
        writes < Duration::from_secs(2),
        "leaving a call and reply waited for the fetch: {writes:?}"
    );
    assert_eq!(fetches.lines().count(), 1, "one read must serve the cohort");
    let new = remote.call(8);
    assert_eq!(remote.copy.answer_to(&new), Some(Ok("new reply".into())));
    let found = remote
        .copy
        .fetch::<Call>(&format!("{CALLS}{}/", new.to))
        .unwrap();
    assert_eq!(found, [new]);
}

#[test]
fn slow_pushes_do_not_serialize_writers_or_hold_up_a_read() {
    let alone = Remote::new();
    let call = alone.call(0);
    alone.slow_pushes();
    let began = Instant::now();
    alone
        .copy
        .leave(&format!("{CALLS}{}/{}", call.to, call.id), &call, None)
        .unwrap();
    let single = began.elapsed();

    let remote = Remote::new();
    remote.answer(&call, "ready");
    remote.slow_pushes();
    let barrier = Barrier::new(9);
    let (latencies, read) = std::thread::scope(|scope| {
        let writers: Vec<_> = (1..=8)
            .map(|n| {
                let remote = &remote;
                let barrier = &barrier;
                scope.spawn(move || {
                    let call = remote.call(n);
                    barrier.wait();
                    let began = Instant::now();
                    remote
                        .copy
                        .leave(&format!("{CALLS}{}/{}", call.to, call.id), &call, None)
                        .unwrap();
                    began.elapsed()
                })
            })
            .collect();
        barrier.wait();
        remote.started("pushes");
        let began = Instant::now();
        assert_eq!(remote.copy.answer_to(&call), Some(Ok("ready".into())));
        let read = began.elapsed();
        (
            writers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>(),
            read,
        )
    });
    eprintln!("CALLS_PUSH_TIMING single={single:?} eight={latencies:?} read_during_push={read:?}");
    assert!(
        latencies
            .iter()
            .all(|latency| *latency < single + Duration::from_secs(2)),
        "writers queued behind another writer's network wait: {latencies:?}"
    );
    assert!(
        read < Duration::from_secs(2),
        "read waited for a push: {read:?}"
    );
    assert_eq!(
        remote
            .copy
            .fetch::<Call>(&format!("{CALLS}there/"))
            .unwrap()
            .len(),
        8
    );
}
