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
            Err(e) if e.kind() == ErrorKind::Interrupted => {
                report("interrupted");
                break;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            other => panic!("expected an interrupted wait, got {other:?}"),
        }
    }
    let mut data = [0; 5];
    stream.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"hello");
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

#[test]
#[ignore = "child fixture, run by a_short_pause_preserves_a_backpressured_sdk_write"]
fn paused_sdk_writer() {
    let mut stream = PolledStream::new(TcpStream::connect(input()).unwrap());
    stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    report("ready");
    // Worker on #5441, 2026-12-30: exceed Linux's ordinary socket buffers with 16 MiB;
    // a synthetic pattern also exposes lost or duplicated bytes when writes resume.
    let data: Vec<u8> = (0..16 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let mut remaining = data.as_slice();
    while !remaining.is_empty() {
        let written = stream.write(remaining).unwrap();
        assert!(written > 0);
        remaining = &remaining[written..];
    }
    stream.get_ref().shutdown(Shutdown::Write).unwrap();
    report("written");
    assert_eq!(input(), "quit");
}

#[test]
fn a_short_pause_preserves_a_backpressured_sdk_write() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let subject = Subject::start(
        "polled::paused_sdk_writer",
        &listener.local_addr().unwrap().to_string(),
    );
    let (mut peer, _) = listener.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(subject.receive(), "ready");
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(20));
        subject.pause();
    }
    let mut data = vec![];
    peer.read_to_end(&mut data).unwrap();
    assert_eq!(data.len(), 16 * 1024 * 1024);
    assert!(data.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8));
    assert_eq!(subject.receive(), "written");
    subject.finish();
}
