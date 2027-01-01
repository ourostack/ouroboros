//! A panic that nothing catches ends this binary's process, not only the thread it hit.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

#[test]
fn a_panic_ends_the_process() {
    // `--version` panics when what it prints can't be written, as to this socket with no peer.
    let nowhere = UnixDatagram::unbound().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_sense-mail"))
        .arg("--version")
        .stdout(OwnedFd::from(nowhere))
        .stderr(Stdio::null())
        .status()
        .unwrap();
    // SIGABRT. A thread's own panic would have exited 101.
    assert_eq!(status.signal(), Some(6), "{status:?}");
}
