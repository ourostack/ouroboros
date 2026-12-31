use super::tests::World;
use super::*;
use std::io::Write;
use std::process::{Child, Stdio};

struct Writer(Child);

impl Drop for Writer {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().unwrap();
        }
        self.0.wait().unwrap();
    }
}

fn prepare(w: &World, reference: &str, no_deref: bool, delete: bool) -> Writer {
    let root = w.bundle();
    eprintln!("TEST-OWNED repository: {}", root.display());
    let log = root.join("state/ref-writer.log");
    let output = fs::File::create(&log).unwrap();
    let mut command = git_in(&root);
    #[cfg(windows)]
    {
        let actual = w.sh(r#"cygpath -w "$(command -v git)""#);
        let mut direct = Command::new(actual);
        direct.args(command.get_args());
        for (key, value) in command.get_envs() {
            if let Some(value) = value {
                direct.env(key, value);
            } else {
                direct.env_remove(key);
            }
        }
        command = direct;
    }
    command
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(output.try_clone().unwrap())
        .stderr(output);
    let mut writer = Writer(command.spawn().unwrap());
    eprintln!("TEST-OWNED Git PID: {}", writer.0.id());
    let old = w.sh("git -C twin.ouro rev-parse HEAD");
    let option = if no_deref { "option no-deref\n" } else { "" };
    let change = if delete {
        format!("delete {reference} {old}")
    } else {
        format!("update {reference} {old} {old}")
    };
    write!(
        writer.0.stdin.as_mut().unwrap(),
        "start\n{option}{change}\nprepare\n"
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let said = fs::read_to_string(&log).unwrap();
        if said.contains("prepare: ok") {
            break;
        }
        assert!(writer.0.try_wait().unwrap().is_none(), "{said}");
        assert!(Instant::now() < until, "Git prepare timed out: {said}");
        thread::sleep(Duration::from_millis(10));
    }
    writer
}

fn backdate(lock: &Path) {
    let file = fs::File::options().write(true).open(lock).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1_577_836_800))
        .unwrap();
}

#[test]
fn killed_tracking_and_branch_transactions_leave_locks_that_stop_actual_sync() {
    for reference in ["refs/remotes/origin/main", "refs/heads/main"] {
        let w = World::new();
        w.sh("cd other && echo remote > remote.md && git add remote.md && git commit -qm remote && git push -q");
        let lock = w.bundle().join(".git").join(format!("{reference}.lock"));
        let mut writer = prepare(&w, reference, false, false);
        backdate(&lock);
        assert_eq!(fs::metadata(&lock).unwrap().len(), 0);
        writer.0.kill().unwrap();
        assert!(!writer.0.wait().unwrap().success());
        assert!(writer.0.try_wait().unwrap().is_some());
        fs::write(w.bundle().join("diary.md"), "local work\n").unwrap();
        let before = w.sh("git -C remote.git rev-parse main");
        assert!(!w.sync(), "baseline unexpectedly recovered {reference}");
        assert!(lock.exists());
        assert!(w.line().1.contains("lock"), "{:?}", w.line());
        assert_eq!(w.sh("git -C remote.git rev-parse main"), before);
        eprintln!(
            "REPRODUCED: killed Git left old empty {reference}.lock; actual sync failed; remote unchanged"
        );
        fs::remove_file(&lock).unwrap();
        assert!(w.sync(), "{:?}", w.line());
        assert_ne!(w.sh("git -C remote.git rev-parse main"), before);
        eprintln!(
            "CONTROL: removing only the test-owned abandoned lock restored actual sync and backed up local work"
        );
    }
}

#[test]
fn live_prepared_git_keeps_an_empty_branch_lock_without_an_open_file_handle() {
    let w = World::new();
    let lock = w.bundle().join(".git/refs/heads/main.lock");
    let mut writer = prepare(&w, "refs/heads/main", false, false);
    backdate(&lock);
    assert_eq!(fs::metadata(&lock).unwrap().len(), 0);
    assert!(writer.0.try_wait().unwrap().is_none());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let probe = fs::File::options()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock)
            .unwrap();
        assert_eq!(probe.metadata().unwrap().len(), 0);
        drop(probe);
        eprintln!(
            "REPRODUCED: live prepared Git owns an old empty branch lock while an exclusive Windows open succeeds"
        );
    }
    fs::write(w.bundle().join("diary.md"), "local work\n").unwrap();
    let before = w.sh("git -C remote.git rev-parse main");
    assert!(!w.sync());
    assert!(lock.exists());
    assert_eq!(w.sh("git -C remote.git rev-parse main"), before);
    writer
        .0
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"commit\n")
        .unwrap();
    drop(writer.0.stdin.take());
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = writer.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until, "Git commit timed out");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!lock.exists());
    assert!(w.sync(), "{:?}", w.line());
    assert_ne!(w.sh("git -C remote.git rev-parse main"), before);
    eprintln!(
        "VERIFIED: sync protected live Git; its transaction completed; the following sync backed up local work"
    );
}

#[test]
fn killed_no_deref_head_transaction_leaves_a_nonempty_lock_that_must_be_protected() {
    let w = World::new();
    let lock = w.bundle().join(".git/HEAD.lock");
    let mut writer = prepare(&w, "HEAD", true, false);
    backdate(&lock);
    let contents = fs::read(&lock).unwrap();
    assert!(!contents.is_empty());
    writer.0.kill().unwrap();
    assert!(!writer.0.wait().unwrap().success());
    assert!(lock.exists());
    fs::write(w.bundle().join("diary.md"), "local work\n").unwrap();
    assert!(!w.sync());
    assert!(lock.exists());
    assert_eq!(fs::read(&lock).unwrap(), contents);
    eprintln!("REPRODUCED: killed no-deref HEAD transaction leaves a nonempty HEAD.lock; actual sync fails and preserves it");
}

#[test]
fn live_packed_ref_deletion_remains_protected_during_actual_sync() {
    let w = World::new();
    w.sh("git -C twin.ouro pack-refs --all --prune");
    let mut writer = prepare(&w, "refs/remotes/origin/main", false, true);
    let lock = w.bundle().join(".git/packed-refs.lock");
    backdate(&lock);
    let contents = fs::read(&lock).unwrap();
    assert_eq!(contents.len(), 0);
    assert!(writer.0.try_wait().unwrap().is_none());
    let ok = w.sync();
    assert_eq!(fs::read(&lock).unwrap(), contents);
    writer
        .0
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"abort\n")
        .unwrap();
    drop(writer.0.stdin.take());
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = writer.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until, "Git abort timed out");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!lock.exists());
    eprintln!(
        "VERIFIED: live Git's empty packed-refs.lock survived actual sync (sync success: {ok}); its transaction aborted normally"
    );
}
