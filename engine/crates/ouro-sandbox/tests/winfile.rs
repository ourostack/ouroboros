//! The Windows file facts the sense socket relies on, read from real files on a Windows runner.
#![cfg(windows)]

use ouro_sandbox::{
    WindowsProcess, remove_windows_socket, windows_file, windows_process, windows_process_from,
};

#[test]
fn a_windows_file_is_told_by_its_own_id_and_tag() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    let fa = windows_file(&a).unwrap();
    assert!(!fa.af_unix_socket);
    assert_eq!(fa, windows_file(&a).unwrap());
    assert_ne!(fa.id, windows_file(&b).unwrap().id);

    let sock = dir.path().join("s.sock");
    drop(uds_windows::UnixListener::bind(&sock).unwrap());
    assert!(windows_file(&sock).unwrap().af_unix_socket);

    // A symlink is read as itself, never as the file it leads to.
    let link = dir.path().join("link.sock");
    match std::os::windows::fs::symlink_file(&sock, &link) {
        Ok(()) => {
            let fl = windows_file(&link).unwrap();
            assert!(!fl.af_unix_socket);
            assert_ne!(fl.id, windows_file(&sock).unwrap().id);
        }
        // Creating a symlink needs Developer Mode or an administrator; CI runners have both.
        Err(e) => eprintln!("skipped the symlink case: {e}"),
    }
}

#[test]
fn only_the_socket_that_was_read_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sock");
    drop(uds_windows::UnixListener::bind(&path).unwrap());
    let first = windows_file(&path).unwrap();

    // Another file now at the path is kept.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "someone's").unwrap();
    assert!(!remove_windows_socket(&path, &first).unwrap());
    // A file that isn't a socket is kept even when its own id is given.
    let regular = windows_file(&path).unwrap();
    assert!(!remove_windows_socket(&path, &regular).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone's");

    // The socket that was read is removed, and its name is free at once.
    std::fs::remove_file(&path).unwrap();
    drop(uds_windows::UnixListener::bind(&path).unwrap());
    let second = windows_file(&path).unwrap();
    assert!(remove_windows_socket(&path, &second).unwrap());
    assert!(std::fs::symlink_metadata(&path).is_err());
    std::fs::write(&path, "again").unwrap();
}

#[test]
fn a_process_is_gone_only_when_windows_says_so() {
    assert_eq!(windows_process(std::process::id()), WindowsProcess::Running);
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    // Waited for and its handle closed: the id names no running process.
    drop(child);
    assert_eq!(windows_process(pid), WindowsProcess::Gone);
    for not_a_pid in [0, 7] {
        assert_eq!(windows_process(not_a_pid), WindowsProcess::Unknown);
    }
}

/// Windows gives an exited process's id to another, so an id in use proves nothing about a
/// process from before that one started.
#[test]
fn a_process_whose_id_another_has_now_is_gone() {
    let now = || {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        u64::try_from(since.unwrap().as_millis()).unwrap()
    };
    let before = now();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let mut child = std::process::Command::new("cmd")
        .args(["/C", "pause"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let pid = child.id();
    let (earlier, own) = (
        windows_process_from(pid, before),
        windows_process_from(pid, now()),
    );
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(earlier, WindowsProcess::Gone);
    assert_eq!(own, WindowsProcess::Running);
    // Windows' own process, which has run since the start and may not be inspected.
    assert_eq!(windows_process_from(4, 1), WindowsProcess::Gone);
    assert_eq!(windows_process_from(4, now()), WindowsProcess::Running);
    assert_eq!(windows_process_from(0, 1), WindowsProcess::Unknown);
}
