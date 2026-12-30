use crate::paused_process::{Subject, input, report};
use ouro_sense_sdk::polled::{PolledStream, wait};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

#[test]
#[ignore = "child fixture, run by a_short_pause_interrupts_a_read_without_closing_the_sdk_stream"]
fn paused_sdk_subject() {
    let mut stream = PolledStream::new(TcpStream::connect(input()).unwrap());
    stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    report("ready");
    loop {
        match wait(stream.get_ref()) {
            Err(e) if e.kind() == ErrorKind::Interrupted => report("interrupted"),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            other => panic!("expected an interrupted wait, got {other:?}"),
        }
        // The parent sends the payload only after observing Interrupted.
        let mut data = [0; 5];
        match stream.read(&mut data) {
            Ok(5) => {
                assert_eq!(&data, b"hello");
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            other => panic!("unexpected read: {other:?}"),
        }
    }
    assert!(
        !wait(stream.get_ref()).unwrap(),
        "a real EOF is still false"
    );
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    report("eof");
    assert_eq!(input(), "quit");
}

#[test]
fn a_short_pause_interrupts_a_read_without_closing_the_sdk_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let subject = Subject::start(
        "polled::paused_sdk_subject",
        &listener.local_addr().unwrap().to_string(),
    );
    let (mut peer, _) = listener.accept().unwrap();
    assert_eq!(subject.receive(), "ready");
    std::thread::sleep(Duration::from_millis(20));
    subject.pause();
    assert_eq!(subject.receive(), "interrupted");
    peer.write_all(b"hello").unwrap();
    peer.shutdown(Shutdown::Write).unwrap();
    assert_eq!(subject.receive(), "eof");
    subject.finish();
}
