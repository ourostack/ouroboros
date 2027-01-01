//! Resets connections to a sense running in its own process, then checks that it still answers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Fixture(Child);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn fixture_ready(addr: SocketAddr) {
    println!("RESET_FIXTURE_READY {addr}");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
}

pub fn check_resets(fixture: &str) {
    let mut child = Fixture(
        Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", fixture, "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "fixture did not start"
        );
        if line.contains("RESET_FIXTURE_READY ") {
            break;
        }
    }
    let addr: SocketAddr = line
        .split("RESET_FIXTURE_READY ")
        .nth(1)
        .expect("fixture did not start")
        .trim()
        .parse()
        .unwrap();

    let reset = |bytes: &[u8], wait: bool| {
        let mut client = TcpStream::connect(addr).unwrap();
        socket2::SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        client.write_all(bytes).unwrap();
        if wait {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let health = |child: &mut Child| {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        if let Err(error) = client.read_to_string(&mut response) {
            let _ = child.kill();
            let status = child.wait().unwrap();
            let mut errors = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut errors)
                .unwrap();
            panic!("health read failed: {error}; fixture {status}: {errors}");
        }
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    };
    // Longer than the listener reads ahead, so the reset lands while the body is being read.
    let long = [
        &b"POST /webhook HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5000\r\n\r\n"[..],
        &[b'1'; 2500][..],
    ]
    .concat();
    for (bytes, wait) in [
        (&b""[..], false),
        (&b"GET /hea"[..], false),
        (
            &b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n"[..],
            false,
        ),
        (
            &b"POST /webhook HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\n12345678901234567890123456789012345678901234567890"[..],
            true,
        ),
        (&long[..], true),
    ] {
        for _ in 0..10 {
            reset(bytes, wait);
        }
        health(&mut child.0);
    }

    #[cfg(unix)]
    {
        let pid = child.0.id().to_string();
        assert!(
            Command::new("/bin/kill")
                .args(["-STOP", &pid])
                .status()
                .unwrap()
                .success()
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let state = Command::new("/bin/ps")
                .args(["-o", "state=", "-p", &pid])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&state.stdout)
                .trim()
                .starts_with('T')
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture did not pause"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..3 {
            reset(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n", false);
        }
        assert!(
            Command::new("/bin/kill")
                .args(["-CONT", &pid])
                .status()
                .unwrap()
                .success()
        );
        health(&mut child.0);
    }
    child.0.stdin.take().unwrap().write_all(b"stop\n").unwrap();
    let status = child.0.wait().unwrap();
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    let mut errors = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    assert!(status.success(), "{status}: {line}{rest}\n{errors}");
}
