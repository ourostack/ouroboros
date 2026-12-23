//! Getting an agent's lost key back from its vault, and keeping a copy there, with a stand-in for
//! `ouro` that keeps its items in a folder.
#![cfg(unix)]

use sense_a2a::crypto::A2AIdentity;
use sense_a2a::keystore::{A2AKeyStore, KeyStoreError, MemoryKeyStore, SealedKeyStore};
use sense_a2a::vault_key::{KeyVault, open_or_restore};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use zeroize::Zeroizing;

const SEED: [u8; 32] = [7; 32];

fn did(seed: &[u8; 32]) -> String {
    A2AIdentity::from_seed(Zeroizing::new(*seed)).did
}

fn holding(seed: &[u8; 32]) -> MemoryKeyStore {
    let store = MemoryKeyStore::new();
    store.store_seed("alice", seed).unwrap();
    store
}

/// `ouro vault a2a-key --agent alice --did <did>|--save-from /dev/stdin`, on the file `item`.
fn vault(dir: &Path) -> KeyVault {
    says(
        dir,
        r#"cd "$(dirname "$0")"
[ "$1 $2 $3 $4" = "vault a2a-key --agent alice" ] || exit 9
case "$5" in
  --did) [ -f item ] || { echo 'code: a2a-key-missing' >&2; exit 1; }; cat item ;;
  --save-from) cat "$6" > item ;;
esac"#,
    )
}

fn says(dir: &Path, script: &str) -> KeyVault {
    let ouro = dir.join("ouro");
    std::fs::write(&ouro, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&ouro, std::fs::Permissions::from_mode(0o700)).unwrap();
    KeyVault::through(ouro, "alice")
}

#[test]
fn a_lost_key_comes_back_from_the_vault_with_the_same_did() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault(dir.path());
    let known = did(&SEED);
    vault.save(&holding(&SEED), "alice").unwrap();

    let empty = MemoryKeyStore::new();
    let opened = open_or_restore(&empty, "alice", None, Some(&known), Some(&vault)).unwrap();
    assert_eq!(opened.identity.did, known);
    assert!(!opened.created);
    assert!(
        opened.notices[0].contains("came back from the agent's vault"),
        "{:?}",
        opened.notices
    );
    assert_eq!(*empty.load_seed("alice").unwrap().unwrap(), SEED);
}

fn sealed_on(machine: &'static str, dir: &Path) -> SealedKeyStore {
    SealedKeyStore::with_machine_id(dir.into(), Box::new(move |_| Some(machine.into())))
}

/// The store the live agents use. It reports a key it can't open as an error of its own.
#[test]
fn a_sealed_key_that_is_gone_damaged_or_from_another_machine_comes_back_too() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault(dir.path());
    let known = did(&SEED);
    vault.save(&holding(&SEED), "alice").unwrap();
    let keys = dir.path().join("alice.identity");
    sealed_on("old-mac", &keys)
        .store_seed("alice", &SEED)
        .unwrap();
    let file = keys.join("alice.sealed");
    let store = sealed_on("new-mac", &keys);
    let restores = |case: &str| {
        let opened = open_or_restore(&store, "alice", None, Some(&known), Some(&vault))
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(opened.identity.did, known, "{case}");
        assert!(
            opened.notices[0].contains("came back from the agent's vault"),
            "{case}: {:?}",
            opened.notices
        );
        assert_eq!(*store.load_seed("alice").unwrap().unwrap(), SEED, "{case}");
        assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 1, "{case}");
    };
    restores("sealed to another machine");
    std::fs::write(&file, "{").unwrap();
    restores("damaged");
    std::fs::remove_file(&file).unwrap();
    restores("gone");
}

#[test]
fn a_sealed_file_that_may_hold_another_key_is_never_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let vault = vault(dir.path());
    vault.save(&holding(&SEED), "alice").unwrap();
    let keys = dir.path().join("alice.identity");
    let changed = [8; 32];
    sealed_on("old-mac", &keys)
        .store_seed("alice", &changed)
        .unwrap();
    let file = keys.join("alice.sealed");
    let store = sealed_on("new-mac", &keys);
    let refuses = |why: &str| {
        let before = std::fs::read(&file).unwrap();
        let err = open_or_restore(&store, "alice", None, Some(&did(&SEED)), Some(&vault))
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), before);
    };
    refuses(&format!("holds the key for {}", did(&changed)));
    std::fs::write(&file, r#"{"version": 2}"#).unwrap();
    refuses("written by a newer sense-a2a");
}

#[test]
fn a_key_that_is_here_never_waits_for_the_vault() {
    let dir = tempfile::tempdir().unwrap();
    let broken = says(dir.path(), "touch \"$0.ran\"; exit 1");
    let known = did(&SEED);
    let opened =
        open_or_restore(&holding(&SEED), "alice", None, Some(&known), Some(&broken)).unwrap();
    assert_eq!(opened.identity.did, known);
    assert!(!dir.path().join("ouro.ran").exists());
}

#[test]
fn a_key_the_vault_cannot_give_is_never_replaced_and_the_error_says_why() {
    let known = did(&SEED);
    let other = did(&[8; 32]);
    let dir = tempfile::tempdir().unwrap();
    let wrong = vault(dir.path());
    let missing = || {
        let store = MemoryKeyStore::new();
        let err = open_or_restore(&store, "alice", None, Some(&known), Some(&wrong)).unwrap_err();
        assert!(matches!(err, KeyStoreError::NotInVault { .. }));
        assert!(store.load_seed("alice").unwrap().is_none());
        err.to_string()
    };
    let said = missing();
    assert!(
        said.contains(&format!("the key for {known} is missing")),
        "{said}"
    );
    assert!(said.contains("the vault has no copy of it"), "{said}");

    // Another agent's key is not this one's.
    wrong.save(&holding(&[8; 32]), "alice").unwrap();
    let said = missing();
    assert!(said.contains(&format!("not the key for {known}")), "{said}");
    assert!(!said.contains(&other), "{said}");

    let locked = says(
        dir.path(),
        "echo 'seed_leaked' >&2; echo 'code: vault-read-failed' >&2; exit 1",
    );
    let why = locked.read(&known).unwrap_err();
    assert!(why.contains("(vault-read-failed)"), "{why}");
    assert!(!why.contains("seed_leaked"), "only the code is kept");
    let why = locked.save(&holding(&SEED), "alice").unwrap_err();
    assert!(why.contains("could not save the key"), "{why}");
    let why = locked.save(&MemoryKeyStore::new(), "alice").unwrap_err();
    assert!(why.contains("no longer in its store"), "{why}");
    let gone = KeyVault::through(dir.path().join("nothing-here"), "alice");
    assert!(gone.read(&known).unwrap_err().contains("did not complete"));
}

#[test]
fn an_agent_with_no_vault_is_told_only_that_its_key_is_missing() {
    let store = MemoryKeyStore::new();
    let err = open_or_restore(&store, "alice", None, Some(&did(&SEED)), None).unwrap_err();
    assert!(matches!(err, KeyStoreError::KnownKeyMissing { .. }));
    let dir = tempfile::tempdir().unwrap();
    assert!(KeyVault::of(dir.path()).is_none());
}

/// The real binary, with its key sealed to the machine as the live agents keep theirs.
#[cfg(target_os = "linux")]
#[test]
fn the_sense_saves_its_key_on_start_and_gets_it_back_after_losing_it() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    struct Running(Child);
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".ouro-cli/bin");
    let bundle = home.path().join("AgentBundles/alice.ouro");
    let keys = home.path().join(".ouro-cli/a2a/identities/alice.identity");
    for dir in [&bin, &bundle.join("state"), &keys] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700)).unwrap();
    SealedKeyStore::with_machine_id(
        keys.clone(),
        Box::new(|source| {
            (source == "machine-id")
                .then(|| std::fs::read_to_string("/etc/machine-id").ok())
                .flatten()
        }),
    )
    .store_seed("alice", &SEED)
    .unwrap();
    std::fs::write(
        bundle.join("agent.json"),
        r#"{"vault":{"email":"alice@example.com"}}"#,
    )
    .unwrap();
    vault(&bin);
    let socket = bundle.join("state/sense.sock");
    let _daemon = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let token = home.path().join("token");
    std::fs::write(&token, "synthetic-token").unwrap();

    // Runs the sense until it says `until` on stderr, then stops it.
    let run = |until: &str| {
        let mut sense = Running(
            Command::new(env!("CARGO_BIN_EXE_sense-a2a"))
                .env("HOME", home.path())
                .args(["--agent-name", "alice", "--listen", "127.0.0.1:0"])
                .args(["--public-url", "http://127.0.0.1:1/"])
                .arg("--sense-socket")
                .arg(&socket)
                .arg("--token-file")
                .arg(&token)
                .arg("--seen-dir")
                .arg(home.path().join("seen"))
                .arg("--state-dir")
                .arg(bundle.join("state"))
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut said = String::new();
        for line in BufReader::new(sense.0.stderr.take().unwrap()).lines() {
            said.push_str(&line.unwrap());
            said.push('\n');
            if said.contains(until) {
                return said;
            }
        }
        panic!("it stopped before saying {until:?}:\n{said}");
    };
    let published = || std::fs::read_to_string(bundle.join("a2a/public-identity.json")).unwrap();
    let lose_the_key = || {
        for file in std::fs::read_dir(&keys).unwrap() {
            std::fs::remove_file(file.unwrap().path()).unwrap();
        }
    };

    run("identity_vault_copy");
    let known = published();
    let item = bin.join("item");
    assert!(known.contains(&did_in(&item)));

    // The vault can't help: it waits, and makes no key.
    lose_the_key();
    std::fs::rename(&item, bin.join("item.away")).unwrap();
    let said = run("Trying again in a minute");
    assert!(said.contains("the vault has no copy of it"), "{said}");
    assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 0);

    std::fs::rename(bin.join("item.away"), &item).unwrap();
    run("came back from the agent's vault");
    assert_eq!(published(), known);
    assert_ne!(std::fs::read_dir(&keys).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
fn did_in(key_file: &Path) -> String {
    let text = std::fs::read(key_file).unwrap();
    let file: serde_json::Value = serde_json::from_slice(&text).unwrap();
    file["did"].as_str().unwrap().to_owned()
}
