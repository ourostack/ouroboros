//! A panic that nothing catches ends this binary's process, not only the thread it hit.

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

#[test]
fn a_panic_ends_the_process() {
    // `--version` panics when nothing can read what it prints.
    let (read, write) = std::io::pipe().unwrap();
    drop(read);
    let status = Command::new(env!("CARGO_BIN_EXE_sense-mail"))
        .arg("--version")
        .stdout(write)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    // SIGABRT. A thread's own panic would have exited 101.
    assert_eq!(status.signal(), Some(6), "{status:?}");
}
