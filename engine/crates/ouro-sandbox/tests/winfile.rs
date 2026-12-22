//! The Windows file facts the sense socket relies on, read from real files on a Windows runner.
#![cfg(windows)]

use ouro_sandbox::{remove_windows_file, windows_file};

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
fn only_the_file_that_was_read_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sock");
    drop(uds_windows::UnixListener::bind(&path).unwrap());
    let first = windows_file(&path).unwrap();

    // Another file now at the path is kept.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "someone's").unwrap();
    assert!(!remove_windows_file(&path, &first).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "someone's");

    // The file that was read is removed, and its name is free at once.
    let second = windows_file(&path).unwrap();
    assert!(remove_windows_file(&path, &second).unwrap());
    assert!(std::fs::symlink_metadata(&path).is_err());
    std::fs::write(&path, "again").unwrap();
}
