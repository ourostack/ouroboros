//! The program itself: what it reads from the login keychain, through stand-ins for the programs
//! that open it, and how it ends.

use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Runs `sense-voice` with an empty keychain.
fn run(dir: &Path, args: &[&str]) -> Output {
    for (program, not_there) in [("security", 44), ("secret-tool", 1)] {
        let file = dir.join(program);
        std::fs::write(&file, format!("#!/bin/sh\nexit {not_there}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let token = dir.join("voice.token");
    std::fs::write(&token, "tok").unwrap();
    Command::new(env!("CARGO_BIN_EXE_sense-voice"))
        .args(["--stdio", "--token-file", &token.to_string_lossy()])
        .args(["--agent-id", "ada", "--listen", "127.0.0.1:0"])
        .args(["--public-base-url", "https://voice.example.com"])
        .args(["--audio-root-dir", &dir.to_string_lossy()])
        .args(args)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn it_refuses_to_start_without_one_place_for_the_twilio_token() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("secret");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_string_lossy();
    let keychain = ["--keychain", "ouroboros-v2.ada"];
    let both = [&keychain[..], &["--twilio-auth-token-file", &file]].concat();
    let one = "give either --keychain or --twilio-auth-token-file";
    for (args, says) in [
        (&keychain[..], "senses/voice-twilio"),
        (&both, one),
        (&[], one),
    ] {
        let out = run(dir.path(), args);
        let said = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains(says), "{says}: {said}");
    }
}

/// `launchctl bootout`, which is how a restart or an update ends it, sends SIGTERM.
#[test]
fn it_stops_cleanly_when_told_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "x").unwrap();
        file
    };
    let mut sense = Command::new(env!("CARGO_BIN_EXE_sense-voice"))
        .arg("--sense-socket")
        .arg(dir.path().join("no.sock"))
        .arg("--token-file")
        .arg(file("token"))
        .arg("--twilio-auth-token-file")
        .arg(file("twilio"))
        .args(["--agent-id", "ada", "--listen", "127.0.0.1:0"])
        .args(["--public-base-url", "https://voice.example.com"])
        .arg("--audio-root-dir")
        .arg(dir.path())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(sense.stderr.take().unwrap()).lines();
    assert!(said.any(|line| line.unwrap().contains("media_unconfigured")));
    // Read on, so it never writes to a closed pipe.
    let rest = std::thread::spawn(move || said.count());
    let pid = sense.id().to_string();
    let told = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(told.success());
    assert_eq!(sense.wait().unwrap().code(), Some(0));
    rest.join().unwrap();
}
