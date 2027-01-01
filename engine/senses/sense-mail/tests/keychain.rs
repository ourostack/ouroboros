//! What the sense reads from the login keychain, through stand-ins for the programs that open it.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Runs `sense-mail` with a keychain that holds `items`, each an account and its secret.
fn run(dir: &Path, items: &[(&str, &str)], args: &[&str]) -> Output {
    let cases: String = items
        .iter()
        .map(|(account, secret)| format!("  *'{account}'*) printf '%s\\n' '{secret}';;\n"))
        .collect();
    for (program, not_there) in [("security", 44), ("secret-tool", 1)] {
        let file = dir.join(program);
        let script = format!("#!/bin/sh\ncase \" $* \" in\n{cases}  *) exit {not_there};;\nesac\n");
        // A parallel fork can inherit this process's writer until exec. Only the child
        // opens the executable for writing, and it exits before the sense starts.
        let written = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh"])
            .arg(script)
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            written.status.success(),
            "writing {} failed ({}): {}",
            file.display(),
            written.status,
            String::from_utf8_lossy(&written.stderr)
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let token = dir.join("mail.token");
    std::fs::write(&token, "tok").unwrap();
    Command::new(env!("CARGO_BIN_EXE_sense-mail"))
        .args(["--stdio", "--token-file", &token.to_string_lossy()])
        .args(["--agent-id", "ada", "--mailbox", "ada@ouro.bot"])
        .args(args)
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

const SERVICE: [&str; 4] = [
    "--work-substrate-url",
    "https://Mail.example.com/x",
    "--keychain",
    "ouroboros-v2.ada",
];

#[test]
fn it_refuses_to_start_without_what_the_keychain_should_hold() {
    let dir = tempfile::tempdir().unwrap();
    let key = [&SERVICE[..], &["--private-key-id", "k1"]].concat();
    for (items, args, says) in [
        (&[][..], &SERVICE[..], "senses/mail@mail.example.com"),
        (
            &[("senses/mail@other.example.com", "t")],
            &SERVICE,
            "senses/mail@mail.example.com",
        ),
        (
            &[("senses/mail@mail.example.com", "t")],
            &key,
            "senses/mail-key/k1",
        ),
    ] {
        let out = run(dir.path(), items, args);
        let said = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(said.contains(says), "{says}: {said}");
    }
}

#[test]
fn a_secret_comes_from_one_place() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("secret");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_string_lossy();
    let held = [("senses/mail@mail.example.com", "t")];
    let both_tokens = [&SERVICE[..], &["--api-token-file", &file]].concat();
    let both_keys = [
        &SERVICE[..],
        &["--private-key-id", "k1", "--private-key-file", &file],
    ]
    .concat();
    let two_ids = [
        "--hey-bin",
        "hey",
        "--private-key-id",
        "a",
        "--private-key-id",
        "b",
        "--private-key-file",
        &file,
    ];
    let no_file = ["--hey-bin", "hey", "--private-key-id", "a"];
    for args in [&SERVICE[..2], &both_tokens, &both_keys, &two_ids, &no_file] {
        let out = run(dir.path(), &held, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}
