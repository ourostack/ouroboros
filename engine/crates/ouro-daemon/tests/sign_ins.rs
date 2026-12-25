//! A daemon that starts after macOS set the login keychain aside. The rules for what comes back
//! are tested in ouro-vault's `tests/keychain.rs`.

use ouro_daemon::Daemon;
use ouro_vault::stand_in::StandIn;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const EMAIL: &str = "ada@keychain-test.invalid";

fn security(args: &[&str]) -> Option<String> {
    let out = Command::new("security").args(args).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    out.status.success().then(|| text.trim().to_owned())
}

fn start(root: &Path) -> Arc<Daemon> {
    let daemon = Arc::new(Daemon::open(root).unwrap());
    ouro_daemon::heart::sign_ins::keep(&daemon);
    daemon
}

fn soon(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(50);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// It replaces the account's login keychain, so it runs only where the machine is thrown away.
#[test]
#[ignore = "replaces this account's login keychain"]
fn a_daemon_signs_its_tools_in_again_when_it_starts_with_a_new_keychain() {
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted"),
        "this replaces the login keychain, so it runs only on a GitHub runner"
    );
    let server = StandIn::start(EMAIL, "open sesame");
    let root = std::env::home_dir()
        .unwrap()
        .join("AgentBundles/keychain-test.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "I keep promises.").unwrap();
    let agent = json!({
        "version": 2,
        "enabled": true,
        "outward": {"provider": "github-copilot", "model": "made-up"},
        "inner": {"provider": "github-copilot", "model": "made-up"},
        "vault": {
            "email": EMAIL,
            "serverUrl": server.url,
            "keychain": [{"service": "made-up tool", "account": "ada"}],
        },
    });
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let tool = ["-s", "made-up tool", "-a", "ada"];
    let read = || security(&[&["find-generic-password", "-w"], &tool[..]].concat());
    let marked = || security(&["find-generic-password", "-s", "ouro.sign-ins"]).is_some();
    let unlock = format!("{}:{EMAIL}", server.url);
    security(&[
        "add-generic-password",
        "-s",
        "ouro.vault",
        "-a",
        &unlock,
        "-w",
        "open sesame",
    ])
    .unwrap();
    security(
        &[
            &["add-generic-password"],
            &tool[..],
            &["-w", "made-up token"],
        ]
        .concat(),
    )
    .unwrap();

    let daemon = start(&root);
    soon("the daemon keeps the sign-in", marked);
    drop(daemon);

    let login = security(&["login-keychain"]).unwrap();
    let login = PathBuf::from(login.trim_matches('"'));
    let path = login.to_str().unwrap();
    security(&["lock-keychain", path]).unwrap();
    std::fs::rename(&login, login.with_file_name("login_renamed_1.keychain-db")).unwrap();
    security(&["create-keychain", "-p", "synthetic", path]).unwrap();
    security(&["list-keychains", "-d", "user", "-s", path]).unwrap();
    security(&["default-keychain", "-d", "user", "-s", path]).unwrap();
    assert_eq!(read(), None);

    let daemon = start(&root);
    soon("the sign-in comes back", || read().is_some());
    assert_eq!(read().as_deref(), Some("made-up token"));
    let said = |d: &Daemon| {
        d.telemetry()
            .into_iter()
            .any(|e| e.name == "sign_ins_put_back")
    };
    soon("the daemon says so", || said(&daemon));
}
