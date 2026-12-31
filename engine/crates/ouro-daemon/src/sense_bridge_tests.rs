#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::{SenseSocketServer, SocketListener, SocketStream};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn a_sense_connection_is_not_inherited_and_unread_data_survives_the_childs_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sense.sock");
    let listener = SocketListener::bind(&path).unwrap();
    let connect = || {
        let peer = SocketStream::connect(&path).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (stream, _) = listener.accept().unwrap();
        (peer, SenseSocketServer::sense_connection(stream).unwrap())
    };
    let (mut ends_before_child, mut first) = connect();
    let (mut read_after_child, mut second) = connect();
    let payload = vec![b'x'; 32 * 1024];
    first.writer.write_all(&payload).unwrap();
    second.writer.write_all(&payload).unwrap();

    // Piped stdio makes Windows spawn with handle inheritance enabled. The child
    // acknowledges startup, then stays alive until its stdin closes.
    let mut child = Command::new("cmd.exe")
        .args(["/D", "/Q", "/C", "echo ready&set /p hold=&exit /b 0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();

    // Do not call closer here: shutdown could hide an inherited handle by sending
    // FIN while that handle is still open in the child.
    drop(first);
    let mut before = Vec::new();
    let ended = ends_before_child.read_to_end(&mut before);
    let still_running = child.try_wait().unwrap().is_none();

    // Exercise the host's actual shutdown too, leaving every byte unread until
    // after the child exits, when an inherited socket could reset the connection.
    (second.closer)();
    drop(second);
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    let mut after = Vec::new();
    let drained = read_after_child.read_to_end(&mut after);

    assert_eq!(ready.trim(), "ready");
    assert!(still_running, "the child exited before the EOF check");
    assert!(status.success());
    assert!(
        ended.is_ok(),
        "the child held the sense connection: {ended:?}"
    );
    assert_eq!(before, payload);
    assert!(
        drained.is_ok(),
        "unread data was lost at child exit: {drained:?}"
    );
    assert_eq!(after, payload);
}
