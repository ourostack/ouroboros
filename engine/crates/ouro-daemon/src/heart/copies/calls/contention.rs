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
    clock: Arc<ManualClock>,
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
        std::fs::write(bundle.join(".gitignore"), "state/\n").unwrap();
        std::fs::create_dir(bundle.join("state")).unwrap();
        make_key(&bundle).unwrap();
        let clock = Arc::new(ManualClock::new(20));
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
            clock.clone(),
            Box::new(Here::default),
            Arc::new(NullSink),
        );
        copy.git_limit = HELD_LIMIT;
        Self { dir, copy, clock }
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
            digest: None,
            key: format!("key-{n}"),
            reminder: None,
            wake: None,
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

/// Has the next note or read of `remote`'s copy hang, and returns what came of it once it was ended.
/// The one after it has nothing in its way.
fn hangs<T>(remote: &mut Remote, helper: &str, go: impl Fn(&Copies) -> T) -> T {
    let held = remote.hold(helper, "held");
    // Time to get to where it hangs. Ended before that, it is ended all the same.
    remote.copy.remote_limit = Duration::from_secs(3);
    let came = go(&remote.copy);
    remote.copy.remote_limit = HELD_LIMIT;
    let setting = format!("remote.origin.{}", helper.replace('-', ""));
    git(&remote.copy.place.bundle, &["config", "--unset", &setting]);
    drop(held);
    came
}

#[test]
fn a_note_that_hangs_is_ended_and_the_next_one_goes_out() {
    let mut remote = Remote::new();
    remote.copy.open().unwrap();
    let remote_at = remote.dir.path().join("remote.git");
    let publish = |copy: &Copies| copy.publish_round();
    remote.copy.remote_limit = HELD_LIMIT;
    publish(&remote.copy).unwrap();
    let there = || own_note(&remote_at);
    let first = there();
    assert!(hangs(&mut remote, "receive-pack", publish).is_err());
    assert_eq!(there(), first);
    publish(&remote.copy).unwrap();
    assert_ne!(there(), first);
}

#[test]
fn a_read_that_hangs_is_ended_and_the_next_one_gets_through() {
    let mut remote = Remote::new();
    remote.copy.open().unwrap();
    let read = |copy: &Copies| copy.read(&[], copy.remote_limit);
    assert!(hangs(&mut remote, "upload-pack", read).is_err());
    assert!(lock(&remote.copy.state).blind_since.is_some());
    read(&remote.copy).unwrap();
    assert!(lock(&remote.copy.state).blind_since.is_none());
}

/// A copy whose note is out, and read back.
fn up() -> Remote {
    let mut remote = Remote::new();
    remote.copy.remote_limit = HELD_LIMIT;
    remote.copy.open().unwrap();
    remote.copy.publish(false).unwrap();
    remote.copy.read(&[], HELD_LIMIT).unwrap();
    assert_eq!(notes_here(&remote), 1);
    remote
}

fn notes_here(remote: &Remote) -> usize {
    remote.copy.heard().unwrap().0.len()
}

/// The commit of this copy's note in the repository at `root`.
fn own_note(root: &Path) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(root)
        .args(["rev-parse", &format!("{REFS}here")])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A note written at `now`, ready to go out.
fn ready(copy: &Copies, now: u64) -> remote::Outgoing<'_> {
    let looked = copy.look_first(NoteFor::Caller).unwrap();
    let note = copy.note(now, false).unwrap();
    copy.make_ready(note, now, Vec::new(), &looked).unwrap()
}

/// Puts `note` on the remote as a push does that got there though it was ended.
fn arrives(remote: &Remote, note: &remote::Outgoing) {
    let to = format!("+{}:{REFS}here", note.commit);
    let at = remote.dir.path().join("remote.git");
    let repo = remote.copy.place.repo();
    git(&repo, &["push", "-q", at.to_str().unwrap(), &to]);
}

#[test]
fn a_read_that_fails_keeps_the_notes_that_are_here() {
    let mut remote = up();
    let before = lock(&remote.copy.state).on_remote.clone();
    let read = |copy: &Copies| copy.read(&[], copy.remote_limit);
    assert!(hangs(&mut remote, "upload-pack", read).is_err());
    assert_eq!(notes_here(&remote), 1);
    assert!(lock(&remote.copy.state).on_remote == before);
}

#[test]
fn a_short_read_that_fails_does_not_undo_a_slow_one_that_began_before_it() {
    let remote = up();
    std::thread::scope(|s| {
        let held = remote.hold_fetches();
        let slow = s.spawn(|| remote.copy.read(&[], HELD_LIMIT));
        remote.fetching();
        let short = remote.copy.read(&[], Duration::from_millis(500));
        assert!(short.is_err());
        drop(held);
        slow.join().unwrap().unwrap();
    });
    assert_eq!(notes_here(&remote), 1);
    assert!(lock(&remote.copy.state).blind_since.is_none());
}

#[test]
fn a_read_that_began_before_a_note_went_out_leaves_that_note_here() {
    let remote = up();
    let read = remote.copy.begin_read();
    let time = remote::Time::new(HELD_LIMIT, HELD_LIMIT);
    remote
        .copy
        .fetch_notes(&read, time, &remote.copy.stop, &|_| {})
        .unwrap();
    remote.clock.advance(MINUTE);
    // Also one that went out after git listed what the read brought.
    let came = remote.copy.look_over(&read).unwrap().unwrap();
    remote.copy.publish(false).unwrap();
    assert!(remote.copy.keep_what_came(&read, &came).unwrap());
    let there = own_note(&remote.dir.path().join("remote.git"));
    assert_eq!(own_note(&remote.copy.place.repo()), there);
}

/// As on `main`, where each slow one was ended after as long.
#[test]
fn rounds_that_hang_hold_up_no_other_and_messages_do_not_pile_them_up() {
    const APART: Duration = Duration::from_secs(1);
    let mut remote = up();
    remote.copy.git_limit = APART;
    std::thread::scope(|s| {
        let held = remote.hold_pushes();
        let began = Instant::now();
        s.spawn(|| remote.copy.run());
        // Less than a push may take.
        while remote.at_the_remote("pushes") < 4 && began.elapsed() < HELD_LIMIT / 2 {
            remote.copy.kick();
            std::thread::sleep(Duration::from_millis(20));
        }
        let pushes = remote.at_the_remote("pushes");
        let could = began.elapsed().as_secs() / APART.as_secs() + 1;
        remote.copy.stop.store(true, Ordering::SeqCst);
        remote.copy.kick();
        drop(held);
        assert!(pushes >= 4, "{pushes}");
        assert!(pushes as u64 <= could, "{pushes} of {could}");
    });
}

/// The time in a note is the clock's, and a clock can be set back.
#[test]
fn a_newer_note_stays_on_the_remote_though_the_clock_was_set_back() {
    let remote = up();
    let older = ready(&remote.copy, 2 * MINUTE);
    let newer = ready(&remote.copy, MINUTE);
    arrives(&remote, &newer);
    let time = remote::Time::new(HELD_LIMIT, HELD_LIMIT);
    assert_eq!(remote.copy.send(older, time), Ok(false));
    let there = own_note(&remote.dir.path().join("remote.git"));
    assert_eq!(there, newer.commit);
}

/// Git goes on without a hook that it may not run.
#[cfg(unix)]
#[test]
fn a_copied_bundle_still_keeps_an_older_note_from_replacing_a_newer_one() {
    use std::os::unix::fs::PermissionsExt;
    let remote = up();
    let hook = remote.copy.place.repo().join("ouro-hooks/pre-push");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o644)).unwrap();
    let older = ready(&remote.copy, MINUTE);
    let newer = ready(&remote.copy, MINUTE);
    arrives(&remote, &newer);
    let time = remote::Time::new(HELD_LIMIT, HELD_LIMIT);
    assert_eq!(remote.copy.send(older, time), Ok(false));
    let there = own_note(&remote.dir.path().join("remote.git"));
    assert_eq!(there, newer.commit);
}

/// It has no time left to read first what came of a push that was ended.
#[test]
fn the_last_note_takes_the_place_of_one_that_got_there_though_it_was_ended() {
    let mut remote = up();
    remote.clock.advance(MINUTE);
    let none = remote::Time::new(Duration::ZERO, Duration::ZERO);
    let ended: Vec<_> = (0..5).map(|n| ready(&remote.copy, MINUTE + n)).collect();
    let (commit, number) = (ended[0].commit.clone(), ended[4].number);
    arrives(&remote, &ended[0]);
    for note in ended {
        assert!(remote.copy.send(note, none).is_err());
    }
    remote.copy.git_limit = Duration::from_secs(20);
    let held = remote.hold_fetches();
    let last = remote.copy.publish(true);
    let read = remote.at_the_remote("fetches");
    drop(held);
    last.unwrap();
    assert_eq!(read, 0);
    assert!(lock(&remote.copy.state).note_out > number);
    assert_ne!(own_note(&remote.dir.path().join("remote.git")), commit);
}

#[test]
fn the_last_note_stays_whatever_gets_to_the_remote_beside_it() {
    let remote = up();
    remote.clock.advance(MINUTE);
    std::thread::scope(|s| {
        let held = remote.hold_pushes();
        let tool = s.spawn(|| remote.copy.publish(false));
        remote.started("pushes");
        let last = s.spawn(|| remote.copy.publish(true));
        while remote.at_the_remote("pushes") < 2 {
            assert!(!last.is_finished());
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(held);
        tool.join().unwrap().unwrap();
        last.join().unwrap().unwrap();
    });
    remote.copy.read(&[], HELD_LIMIT).unwrap();
    assert!(remote.copy.heard().unwrap().0[0].stopped);
}

/// How many commits are in the notes' repository here, needed or not.
fn commits_here(remote: &Remote) -> usize {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(remote.copy.place.repo())
        .args(["cat-file", "--batch-all-objects", "--batch-check"])
        .output()
        .unwrap();
    let objects = String::from_utf8(out.stdout).unwrap();
    objects.lines().filter(|o| o.contains(" commit ")).count()
}

#[test]
fn notes_that_never_get_out_do_not_pile_up_here() {
    let remote = up();
    let setting = "remote.origin.receivepack";
    git(&remote.copy.place.bundle, &["config", setting, "false"]);
    for n in 1..TIDY_FIRST {
        assert_eq!(commits_here(&remote) as u64, n);
        remote.clock.advance(MINUTE);
        assert!(remote.copy.publish(false).is_err());
    }
    assert_eq!(commits_here(&remote), 1, "the one that is out");
}

#[test]
fn a_tidy_up_leaves_a_note_that_is_on_its_way() {
    let remote = up();
    remote.clock.advance(MINUTE);
    let note = ready(&remote.copy, MINUTE);
    let commit = note.commit.clone();
    lock(&remote.copy.state).tidy_due = true;
    remote.copy.tidy_when_due();
    let state = lock(&remote.copy.state);
    assert!(
        !state.tidy_due && state.tidied_partly,
        "it comes again soon"
    );
    drop(state);
    let time = remote::Time::new(HELD_LIMIT, HELD_LIMIT);
    remote.copy.send(note, time).unwrap();
    assert_eq!(own_note(&remote.dir.path().join("remote.git")), commit);
}

/// What a slow read brings is old by then, so waiting for a fresh one could go on for ever.
#[test]
fn a_line_goes_out_though_every_read_is_slow() {
    let mut remote = up();
    remote.copy.git_limit = Duration::from_secs(1);
    remote.slow();
    remote.clock.advance(10 * MINUTE);
    remote.copy.read(&[], HELD_LIMIT).unwrap();
    assert!(lock(&remote.copy.state).blind_since.is_none());
    let handed = remote.clock.now_ms();
    remote.clock.advance(SETTLE);
    assert_eq!(remote.copy.line("synthetic", handed), Say::Act);
}

/// Runs `body` with a git of its own, for the test named `test` here.
#[cfg(unix)]
fn with_slow_git(test: &str, body: impl FnOnce(&crate::slow_git::SlowGit)) {
    crate::slow_git::with_slow_git(&format!("{}::{test}", module_path!()), body);
}

/// Git can take as long as it likes to list what a read brought (#6436).
#[cfg(unix)]
#[test]
fn a_note_goes_out_while_a_read_lists_what_it_brought() {
    let test = "a_note_goes_out_while_a_read_lists_what_it_brought";
    with_slow_git(test, |git| {
        let remote = up();
        let there = || own_note(&remote.dir.path().join("remote.git"));
        let first = there();
        std::thread::scope(|s| {
            let held = git.hold(remote.dir.path(), "for-each-ref");
            let read = s.spawn(|| remote.copy.read(&[], HELD_LIMIT));
            held.until_entered();
            remote.clock.advance(MINUTE);
            s.spawn(|| remote.copy.publish_round());
            // Not when the remote has it: git's push can take a while longer to end (#6486).
            crate::patience::until("this copy knows its note is out", || {
                lock(&remote.copy.state).on_remote != first
            });
            assert!(!read.is_finished());
            drop(held);
            read.join().unwrap().unwrap();
        });
        assert_eq!(
            own_note(&remote.copy.place.repo()),
            there(),
            "the read took it for an older one"
        );
    });
}

#[cfg(unix)]
#[test]
fn rounds_that_waited_for_the_repository_send_one_note() {
    let test = "rounds_that_waited_for_the_repository_send_one_note";
    with_slow_git(test, |git| {
        const ROUNDS: u64 = 3;
        let remote = up();
        let asked = || lock(&remote.copy.state).rounds_asked;
        let before = asked();
        std::thread::scope(|s| {
            let held = git.hold(remote.dir.path(), "update-ref");
            s.spawn(|| remote.copy.read(&[], HELD_LIMIT));
            held.until_entered();
            let rounds: Vec<_> = (0..ROUNDS)
                .map(|_| s.spawn(|| remote.copy.publish_round()))
                .collect();
            crate::patience::until("each round asks", || asked() == before + ROUNDS);
            drop(held);
            let said = rounds.into_iter().map(|round| round.join().unwrap());
            assert_eq!(said.filter(Result::is_ok).count(), 1);
        });
        let pushes = || git.started().iter().filter(|c| *c == "push").count();
        assert_eq!(pushes(), 1);
        // What comes up later takes another, and so does a caller who waits for its own.
        remote.copy.publish_round().unwrap();
        remote.copy.publish(false).unwrap();
        assert_eq!(pushes(), 3);
    });
}
