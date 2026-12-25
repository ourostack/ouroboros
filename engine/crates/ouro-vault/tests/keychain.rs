//! An unlock kept in the macOS login keychain, when macOS sets that keychain aside at a restart
//! and starts an empty one.

use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, AgentVault, KeptSignIns, SignIn, Standing, Unlocks, VaultErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

const COPILOT: &str = "providers/github-copilot";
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
    let kept = vault(home, server)
        .copilot_credential(COPILOT)
        .unwrap()
        .unwrap();
    kept.to_string()
}

/// What macOS does when the login keychain doesn't open with the login password.
fn set_login_keychain_aside() -> PathBuf {
    let login = security(&["login-keychain"]);
    let login = PathBuf::from(login.trim().trim_matches('"'));
    let path = login.to_str().unwrap();
    let mut numbered =
        (1..).map(|n| login.with_file_name(format!("login_renamed_{n}.keychain-db")));
    let aside = numbered.find(|p| !p.exists()).unwrap();
    security(&["lock-keychain", path]);
    std::fs::rename(&login, &aside).unwrap();
    security(&["create-keychain", "-p", "synthetic", path]);
    security(&["list-keychains", "-d", "user", "-s", path]);
    security(&["default-keychain", "-d", "user", "-s", path]);
    aside
}

/// These tests replace the account's login keychain, so they run only where the whole machine is
/// thrown away afterwards, one at a time: `cargo on-macos test -p ouro-vault -- --ignored`, and
/// rust-v2.yml.
fn on_a_throwaway_machine() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    assert_eq!(
        std::env::var("RUNNER_ENVIRONMENT").as_deref(),
        Ok("github-hosted"),
        "this replaces the login keychain, so it runs only on a GitHub runner"
    );
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
#[ignore = "replaces this account's login keychain"]
fn an_agent_opens_its_vault_after_macos_sets_the_login_keychain_aside() {
    let _one = on_a_throwaway_machine();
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
        .save_copilot_credential(COPILOT, "ghu_synthetic")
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
    let locked = vault(home.path(), &server).copilot_credential(COPILOT);
    assert_eq!(locked.unwrap_err().kind, VaultErrorKind::Locked);

    // The unlock saved in the new keychain wins over a copy of an older one, and replaces it.
    std::fs::write(&copy, "an older copy").unwrap();
    save("open sesame");
    copilot(home.path(), &server);
    security(&[&["delete-generic-password"], &item[..]].concat());
    assert!(copilot(home.path(), &server).contains("ghu_synthetic"));
}

/// The token `gh` itself finds in the keychain for a made-up account. It asks no server.
fn gh_token(config: &Path) -> Option<String> {
    let out = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .env("GH_CONFIG_DIR", config)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .output()
        .unwrap();
    let token = String::from_utf8(out.stdout).unwrap().trim().to_owned();
    (!token.is_empty()).then_some(token)
}

#[test]
#[ignore = "replaces this account's login keychain"]
fn tools_are_signed_in_again_after_macos_sets_the_login_keychain_aside() {
    let _one = on_a_throwaway_machine();
    let home = tempfile::tempdir().unwrap();
    let server = StandIn::start(EMAIL, "open sesame");
    let account = format!("{}:{EMAIL}", server.url);
    security(&[
        "add-generic-password",
        "-s",
        "ouro.vault",
        "-a",
        &account,
        "-w",
        "open sesame",
    ]);
    let one = |service: &str, account: &str| SignIn {
        service: service.into(),
        account: account.into(),
    };
    let save = |on: &SignIn, secret: &str| {
        let (s, a) = (&on.service, &on.account);
        security(&["add-generic-password", "-U", "-s", s, "-a", a, "-w", secret]);
    };
    let read = |on: &SignIn| {
        let mut find = Command::new("security");
        find.args([
            "find-generic-password",
            "-w",
            "-s",
            &on.service,
            "-a",
            &on.account,
        ]);
        let out = find.output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        out.status
            .success()
            .then(|| text.trim_end_matches('\n').to_owned())
    };
    let gh_config = tempfile::tempdir().unwrap();
    std::fs::write(
        gh_config.path().join("hosts.yml"),
        "github.com:\n    users:\n        made-up:\n    user: made-up\n",
    )
    .unwrap();

    // As `gh` saves its own: one for the account in use and one under its name.
    let (gh, gh_named) = (one("gh:github.com", ""), one("gh:github.com", "made-up"));
    let (odd, long) = (one("odd", "a b"), one("long", "x"));
    let (out, new, too_long) = (
        one("signed out", "x"),
        one("new", "x"),
        one("too long", "x"),
    );
    let listed = [&gh, &gh_named, &odd, &long, &out, &new, &too_long].map(Clone::clone);
    let odd_secret = " \"q\" \\ ü\nline ";
    let long_secret = "a".repeat(3900);
    save(&gh, "gho_first");
    save(&gh_named, "gho_first");
    save(&odd, odd_secret);
    save(&long, &long_secret);
    save(&out, "made-up");
    save(&too_long, &"a".repeat(5000));
    assert_eq!(gh_token(gh_config.path()).as_deref(), Some("gho_first"));

    let vault = vault(home.path(), &server);
    let mut kept = KeptSignIns::default();
    let looked = kept.look(&vault, "mac-1", &listed).unwrap();
    assert!(looked.put_back.is_empty());
    assert_eq!(looked.problems.len(), 1, "{:?}", looked.problems);
    assert!(
        looked.problems[0].contains("too long"),
        "{:?}",
        looked.problems
    );
    // Its own mark changed the keychain. After that nothing did, so nothing opens the vault.
    kept.look(&vault, "mac-1", &listed).unwrap();
    let asked = server.account().asked.len();
    kept.look(&vault, "mac-1", &listed).unwrap();
    assert_eq!(server.account().asked.len(), asked);

    // A tool changes its token, and somebody signs out of another.
    save(&gh, "gho_second");
    save(&gh_named, "gho_second");
    security(&[
        "delete-generic-password",
        "-s",
        &out.service,
        "-a",
        &out.account,
    ]);
    kept.look(&vault, "mac-1", &listed).unwrap();
    let mut restarted = KeptSignIns::default();
    let looked = restarted.look(&vault, "mac-1", &listed).unwrap();
    assert!(looked.put_back.is_empty());
    assert_eq!(read(&out), None, "a sign-out isn't undone");

    let stand = || Standing::of(&vault, "mac-1", &listed).unwrap();
    use Standing::{Kept, NeverFound, NotKept, SignedOut};
    let expected = [Kept, Kept, Kept, Kept, SignedOut, NeverFound, NotKept];
    assert_eq!(stand(), expected);
    // The docs name this to find an item's name.
    let names = security(&["dump-keychain"]);
    assert!(names.contains("gh:github.com") && !names.contains("gho_second"));

    set_login_keychain_aside();
    assert_eq!(gh_token(gh_config.path()), None, "gh is signed out");
    // Another machine's sign-ins are its own.
    let other = KeptSignIns::default()
        .look(&vault, "mac-2", &listed)
        .unwrap();
    assert!(other.put_back.is_empty());
    save(&new, "signed in since");
    let looked = KeptSignIns::default()
        .look(&vault, "mac-1", &listed)
        .unwrap();
    assert_eq!(
        looked.put_back,
        ["gh:github.com", "gh:github.com", "odd", "long"]
    );
    assert_eq!(looked.problems, [""; 0]);
    assert_eq!(gh_token(gh_config.path()).as_deref(), Some("gho_second"));
    assert_eq!(read(&long), Some(long_secret));
    let hex: String = odd_secret.bytes().map(|b| format!("{b:02x}")).collect();
    assert_eq!(read(&odd), Some(hex), "`security -w` shows it as hex");
    assert_eq!(read(&new).as_deref(), Some("signed in since"));
    assert_eq!(read(&out), None);

    // One that comes back as something that can't be read keeps its copy.
    let stuck = one("stuck", "x");
    let only = [stuck.clone()];
    let looks = |kept: &mut KeptSignIns| kept.look(&vault, "mac-1", &only).unwrap();
    save(&stuck, "good copy");
    let mut kept = KeptSignIns::default();
    looks(&mut kept);
    set_login_keychain_aside();
    security(&["add-generic-password", "-s", "stuck", "-a", "x", "-X", "ff"]);
    assert_eq!(looks(&mut kept).problems.len(), 1);
    save(&new, "another change");
    assert_eq!(
        looks(&mut kept).problems.len(),
        0,
        "it isn't asked for again"
    );
    security(&["delete-generic-password", "-s", "stuck", "-a", "x"]);
    assert_eq!(looks(&mut kept).put_back, ["stuck"]);
    assert_eq!(read(&stuck).as_deref(), Some("good copy"));

    // An account without a default keychain is left alone: saving there would ask at the screen.
    let login = security(&["default-keychain"]);
    let login = login.trim().trim_matches('"');
    std::fs::remove_file(login).unwrap();
    let looked = KeptSignIns::default()
        .look(&vault, "mac-1", &listed)
        .unwrap();
    assert!(looked.put_back.is_empty() && looked.problems.is_empty());
    security(&["create-keychain", "-p", "synthetic", login]);
}
