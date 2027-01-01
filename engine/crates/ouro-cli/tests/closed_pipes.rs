//! `ouro-v2 … | head -1` ends quietly: a reader that has gone costs only the output it didn't read.

use std::process::{Command, Stdio};

fn nobody_reads() -> Stdio {
    let (read, write) = std::io::pipe().unwrap();
    drop(read);
    write.into()
}

fn ouro() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
}

#[test]
fn a_closed_stdout_leaves_the_exit_code_and_stderr_alone() {
    let ended = ouro().arg("--version").stdout(nobody_reads()).output();
    let ended = ended.unwrap();
    assert_eq!(ended.status.code(), Some(0), "{ended:?}");
    assert!(ended.stderr.is_empty(), "{ended:?}");
}

#[test]
fn a_closed_stderr_leaves_a_refusal_its_exit_code() {
    let read = ouro().arg("no-such-command").output().unwrap();
    assert!(!read.stderr.is_empty(), "{read:?}");
    let unread = ouro()
        .arg("no-such-command")
        .stderr(nobody_reads())
        .output()
        .unwrap();
    assert_eq!(unread.status.code(), read.status.code(), "{unread:?}");
    assert!(read.status.code().is_some_and(|code| code != 0), "{read:?}");
}
