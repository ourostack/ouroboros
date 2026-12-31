//! A panic that nothing catches ends this binary's process, not only the thread it hit.

use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::{net::UnixStream, process::ExitStatusExt};
use std::process::{Command, Stdio};

#[test]
fn a_panic_ends_the_process() {
    // `--version` panics when nothing can read what it prints.
    let (write, read) = UnixStream::pair().unwrap();
    read.shutdown(Shutdown::Both).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_sense-mail"))
        .arg("--version")
        .stdout(OwnedFd::from(write))
        .stderr(Stdio::null())
        .status()
        .unwrap();
    // SIGABRT. A thread's own panic would have exited 101.
    assert_eq!(status.signal(), Some(6), "{status:?}");
}
