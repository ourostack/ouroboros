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
    dir: tempfile::TempDir,
    copy: Copies,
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
            at_ms: 20,
            left_ms: 20,
        }
    }

    fn answer(&self, call: &Call, text: &str) {
        self.copy
            .leave(
                &format!("{ANSWERS}{}/{}", call.from, call.id),
                &Answer {
                    id: call.id.clone(),
                    left_ms: call.left_ms,
                    said: Ok(text.into()),
                },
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
        let began = Instant::now();
        while !self.dir.path().join("fetches").exists() {
            assert!(began.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(20));
        }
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
            .leave(&format!("{CALLS}{}/{}", new.to, new.id), &new)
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
