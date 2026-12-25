//! An unlock kept in the macOS login keychain, when macOS sets that keychain aside at a restart
//! and starts an empty one.

use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, AgentVault, Unlocks, VaultErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

const EMAIL: &str = "ada@keychain-test.invalid";

fn security(args: &[&str]) -> String {
    let out = Command::new("security").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "security {}: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn vault(home: &Path, server: &StandIn) -> AgentVault {
    let at = Address::new("ada", Some(&server.url), EMAIL);
    AgentVault::at(Unlocks::of_this_machine(home.into()), at)
}

fn copilot(home: &Path, server: &StandIn) -> String {
    let kept = vault(home, server).copilot_credential().unwrap().unwrap();
    kept.to_string()
}

/// What macOS does when the login keychain doesn't open with the login password.
fn set_login_keychain_aside() -> PathBuf {
    let login = security(&["login-keychain"]);
    let login = PathBuf::from(login.trim().trim_matches('"'));
    let path = login.to_str().unwrap();
    let aside = login.with_file_name("login_renamed_1.keychain-db");
    security(&["lock-keychain", path]);
    std::fs::rename(&login, &aside).unwrap();
    security(&["create-keychain", "-p", "synthetic", path]);
    security(&["list-keychains", "-d", "user", "-s", path]);
    security(&["default-keychain", "-d", "user", "-s", path]);
    aside
}

/// Replaces the account's login keychain, so it runs only where the whole machine is thrown away
/// afterwards: `cargo on-macos test -p ouro-vault -- --ignored`, and rust-v2.yml.
#[test]
#[ignore = "replaces this account's login keychain"]
fn an_agent_opens_its_vault_after_macos_sets_the_login_keychain_aside() {
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted"),
        "this replaces the login keychain, so it runs only on a GitHub runner"
    );
    let home = tempfile::tempdir().unwrap();
    let server = StandIn::start(EMAIL, "open sesame");
    let account = format!("{}:{EMAIL}", server.url);
    let item = ["-s", "ouro.vault", "-a", &account];
    let save =
        |secret| security(&[&["add-generic-password", "-U"], &item[..], &["-w", secret]].concat());
    save("open sesame");
    let sealed = home.path().join(".ouro-cli/vault-unlock-sealed");
    assert!(!sealed.exists());
    vault(home.path(), &server)
        .save_copilot_credential("ghu_synthetic")
        .unwrap();
    let copies: Vec<_> = std::fs::read_dir(&sealed).unwrap().collect();
    assert_eq!(copies.len(), 1, "one copy, made by using the vault");
    let copy = copies[0].as_ref().unwrap().path();
    assert!(!std::fs::read_to_string(&copy).unwrap().contains("sesame"));

    let aside = set_login_keychain_aside();
    assert!(aside.exists());
    let gone = Command::new("security")
        .arg("find-generic-password")
        .args(item)
        .status();
    assert_eq!(gone.unwrap().code(), Some(44), "the new keychain is empty");
    assert_eq!(
        copilot(home.path(), &server),
        r#"{"githubToken":"ghu_synthetic"}"#
    );

    // Without the copy this is the outage: nothing on the machine opens the vault.
    std::fs::remove_file(&copy).unwrap();
    let locked = vault(home.path(), &server).copilot_credential();
    assert_eq!(locked.unwrap_err().kind, VaultErrorKind::Locked);

    // The unlock saved in the new keychain wins over a copy of an older one, and replaces it.
    std::fs::write(&copy, "an older copy").unwrap();
    save("open sesame");
    copilot(home.path(), &server);
    security(&[&["delete-generic-password"], &item[..]].concat());
    assert!(copilot(home.path(), &server).contains("ghu_synthetic"));
}
