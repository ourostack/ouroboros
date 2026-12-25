//! Getting an agent's lost key back from its vault, and keeping a copy there.

use ouro_vault::stand_in::StandIn;
use ouro_vault::{Address, AgentVault, StoreKind, Unlocks};
use sense_a2a::crypto::A2AIdentity;
#[cfg(unix)]
use sense_a2a::keystore::SealedKeyStore;
use sense_a2a::keystore::{A2AKeyStore, KeyStoreError, MemoryKeyStore};
use sense_a2a::vault_key::{KeyVault, open_or_restore};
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

fn server() -> StandIn {
    StandIn::start("alice@ouro.bot", "open sesame")
}

fn vault(server: &StandIn, home: &Path) -> KeyVault {
    server.vault(home, "alice").into()
}

/// The item the vault keeps `did`'s key in.
fn item(did: &str) -> String {
    format!("runtime/a2a-keys/{}", &did["did:key:".len()..])
}

#[test]
fn a_lost_key_comes_back_from_the_vault_with_the_same_did() {
    let dir = tempfile::tempdir().unwrap();
    let server = server();
    let vault = vault(&server, dir.path());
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

/// Unix only, like the store itself: it relies on Unix file permissions.
#[cfg(unix)]
fn sealed_on(machine: &'static str, dir: &Path) -> SealedKeyStore {
    SealedKeyStore::with_machine_id(dir.into(), Box::new(move |_| Some(machine.into())))
}

/// The store the live agents use. It reports a key it can't open as an error of its own.
#[cfg(unix)]
#[test]
fn a_sealed_key_that_is_gone_damaged_or_from_another_machine_comes_back_too() {
    let dir = tempfile::tempdir().unwrap();
    let server = server();
    let vault = vault(&server, dir.path());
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

#[cfg(unix)]
#[test]
fn a_sealed_file_that_may_hold_another_key_is_never_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let server = server();
    let vault = vault(&server, dir.path());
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
    let server = server();
    let vault = vault(&server, dir.path());
    let known = did(&SEED);
    let opened =
        open_or_restore(&holding(&SEED), "alice", None, Some(&known), Some(&vault)).unwrap();
    assert_eq!(opened.identity.did, known);
    assert_eq!(server.asked(""), 0);
}

#[test]
fn a_key_the_vault_cannot_give_is_never_replaced_and_the_error_says_why() {
    let known = did(&SEED);
    let other = did(&[8; 32]);
    let dir = tempfile::tempdir().unwrap();
    let server = server();
    let vault = vault(&server, dir.path());
    let missing = || {
        let store = MemoryKeyStore::new();
        let err = open_or_restore(&store, "alice", None, Some(&known), Some(&vault)).unwrap_err();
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

    // Another agent's key is not this one's, whatever its item is called.
    let seed = "CAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg";
    let record = serde_json::json!({"version": 1, "did": known, "seed": seed});
    server.put(&item(&known), "", &record.to_string());
    let said = missing();
    assert!(said.contains(&format!("not the key for {known}")), "{said}");
    assert!(!said.contains(&other), "{said}");

    let locked: KeyVault = AgentVault::at(
        Unlocks::in_one_store(dir.path().join("elsewhere"), StoreKind::PlaintextFile),
        Address::new("alice", Some(&server.url), "alice@ouro.bot"),
    )
    .into();
    for why in [
        locked.read(&known).unwrap_err(),
        locked.save(&holding(&SEED), "alice").unwrap_err(),
    ] {
        assert!(why.contains("ouro vault unlock --agent alice"), "{why}");
    }
    let why = locked.save(&MemoryKeyStore::new(), "alice").unwrap_err();
    assert!(why.contains("no longer in its store"), "{why}");
}

#[test]
fn an_agent_with_no_vault_is_told_only_that_its_key_is_missing() {
    let store = MemoryKeyStore::new();
    let err = open_or_restore(&store, "alice", None, Some(&did(&SEED)), None).unwrap_err();
    assert!(matches!(err, KeyStoreError::KnownKeyMissing { .. }));
    let dir = tempfile::tempdir().unwrap();
    assert!(KeyVault::of(dir.path()).is_none());
}

/// The real binary on one machine, whose home is `home`.
#[cfg(target_os = "linux")]
struct Machine {
    home: tempfile::TempDir,
    _daemon: std::os::unix::net::UnixListener,
}

#[cfg(target_os = "linux")]
impl Machine {
    /// A machine with alice's bundle, and neither her key nor the vault's unlock.
    fn new(server: &StandIn) -> Self {
        let home = tempfile::tempdir().unwrap();
        let bundle = home.path().join("AgentBundles/alice.ouro");
        let config = serde_json::json!({"email": "alice@ouro.bot", "serverUrl": server.url});
        let config = serde_json::json!({ "vault": config }).to_string();
        std::fs::create_dir_all(bundle.join("state")).unwrap();
        std::fs::write(bundle.join("agent.json"), config).unwrap();
        std::fs::write(home.path().join("token"), "synthetic-token").unwrap();
        let _daemon =
            std::os::unix::net::UnixListener::bind(bundle.join("state/sense.sock")).unwrap();
        Self { home, _daemon }
    }

    /// The same with the key, sealed to the machine as the live agents keep theirs, and the unlock.
    fn with_key(server: &StandIn) -> Self {
        let this = Self::new(server);
        let keys = this.sealed_keys();
        std::fs::create_dir_all(&keys).unwrap();
        let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(&keys, private).unwrap();
        SealedKeyStore::with_machine_id(
            keys,
            Box::new(|source| {
                (source == "machine-id")
                    .then(|| std::fs::read_to_string("/etc/machine-id").ok())
                    .flatten()
            }),
        )
        .store_seed("alice", &SEED)
        .unwrap();
        vault(server, this.home.path());
        this
    }

    fn sealed_keys(&self) -> std::path::PathBuf {
        self.home
            .path()
            .join(".ouro-cli/a2a/identities/alice.identity")
    }

    fn bundle(&self) -> std::path::PathBuf {
        self.home.path().join("AgentBundles/alice.ouro")
    }

    /// The binary, told where keys go on a runner, which has no keychain.
    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_sense-a2a"));
        c.env("HOME", self.home.path()).args(args);
        if !self.sealed_keys().exists() {
            c.arg("--plaintext-key-dir")
                .arg(self.home.path().join("keys"));
        }
        c
    }

    fn replace_lost_key(&self) -> std::process::Output {
        let mut c = self.command(&["identity", "--agent-name", "alice"]);
        c.arg("--replace-lost-key").arg(self.bundle());
        c.output().unwrap()
    }

    /// Runs the sense until it says `until` on stderr and `done` holds, then stops it.
    fn run(&self, until: &str, done: impl Fn() -> bool) -> String {
        use std::io::{BufRead, BufReader};
        struct Running(std::process::Child);
        impl Drop for Running {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let (home, state) = (self.home.path(), self.bundle().join("state"));
        let mut sense = Running(
            self.command(&["--agent-name", "alice", "--listen", "127.0.0.1:0"])
                .args(["--public-url", "http://127.0.0.1:1/"])
                .arg("--sense-socket")
                .arg(state.join("sense.sock"))
                .arg("--token-file")
                .arg(home.join("token"))
                .arg("--seen-dir")
                .arg(home.join("seen"))
                .arg("--state-dir")
                .arg(&state)
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut said = String::new();
        for line in BufReader::new(sense.0.stderr.take().unwrap()).lines() {
            said.push_str(&line.unwrap());
            said.push('\n');
            if said.contains(until) {
                crate::relay::until("what the sense should do", &done);
                return said;
            }
        }
        panic!("it stopped before saying {until:?}:\n{said}");
    }
}

/// The real binary, with its key sealed to the machine as the live agents keep theirs.
#[cfg(target_os = "linux")]
#[test]
fn the_sense_saves_its_key_on_start_and_gets_it_back_after_losing_it() {
    let server = server();
    let alice = Machine::with_key(&server);
    let (bundle, keys) = (alice.bundle(), alice.sealed_keys());
    let run = |until: &str| alice.run(until, || true);
    let published = || std::fs::read_to_string(bundle.join("a2a/public-identity.json")).unwrap();
    let lose_the_key = || {
        for file in std::fs::read_dir(&keys).unwrap() {
            std::fs::remove_file(file.unwrap().path()).unwrap();
        }
    };

    run("identity_vault_copy");
    let known = published();
    assert!(known.contains(&did(&SEED)));

    // The vault can't help: it waits, and makes no key.
    lose_the_key();
    let kept = server.account().sync["ciphers"].take();
    assert_eq!(kept.as_array().unwrap().len(), 1);
    server.account().sync["ciphers"] = serde_json::json!([]);
    let said = run("Trying again in a minute");
    assert!(said.contains("the vault has no copy of it"), "{said}");
    assert_eq!(std::fs::read_dir(&keys).unwrap().count(), 0);

    server.account().sync["ciphers"] = kept;
    run("came back from the agent's vault");
    assert_eq!(published(), known);
    assert_ne!(std::fs::read_dir(&keys).unwrap().count(), 0);
}

/// A rehearsal of losing the whole machine. The bundle is cloned to a new one, which has neither
/// the key nor the vault's unlock, and the friend knows only the old DID.
#[cfg(target_os = "linux")]
#[test]
fn an_agent_whose_machine_is_gone_comes_back_with_a_new_did_its_friends_accept() {
    let server = server();
    let first = Machine::with_key(&server);
    first.run("identity_vault_copy", || true);
    let public = "a2a/public-identity.json";
    let old = did(&SEED);

    let bob = crate::handoff::Friend::of(&old);
    let second = Machine::new(&server);
    let bundle = second.bundle();
    std::fs::create_dir_all(bundle.join("a2a")).unwrap();
    std::fs::copy(first.bundle().join(public), bundle.join(public)).unwrap();
    drop(first);
    let peers = serde_json::json!({"peers": [{"did": bob.did, "url": bob.url}]});
    let peers_file = sense_a2a::peers_file_in(&bundle.join("state"));
    std::fs::create_dir_all(peers_file.parent().unwrap()).unwrap();
    std::fs::write(peers_file, peers.to_string()).unwrap();

    let said = second.run("Trying again in a minute", || true);
    assert!(said.contains("--replace-lost-key"), "{said}");
    let out = second.replace_lost_key();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let new = sense_a2a::published_own_did(&bundle.join("state")).unwrap();
    assert_ne!(new, old);
    assert!(
        !second.replace_lost_key().status.success(),
        "the new key isn't lost"
    );

    // The vault is still locked here: it waits, and the friend holds the old DID.
    let said = second.run("Trying again in a minute", || true);
    assert!(said.contains("lead them to"), "{said}");
    assert!(bob.knows_only(&old));

    // The unlock is back, as from a buddy's copy sealed to the new DID.
    vault(&server, second.home.path());
    second.run("so peers follow", || {
        bob.knows_only(&new) && sense_a2a::lost_own_did(&bundle.join("state")).is_none()
    });

    // Once is enough.
    let said = second.run("identity_vault_copy", || true);
    assert!(!said.contains("so peers follow"), "{said}");
    let handoffs = sense_a2a::handoff::own_handoffs(&bundle).unwrap();
    assert_eq!(handoffs.len(), 1);
}

/// A vault that opens and never had the old key can't help, so the agent doesn't wait for it.
#[cfg(target_os = "linux")]
#[test]
fn a_new_key_starts_even_when_the_vault_never_had_the_old_one() {
    let server = server();
    let alice = Machine::new(&server);
    let bundle = alice.bundle();
    vault(&server, alice.home.path());
    sense_a2a::publish_own_did(&bundle.join("state"), &did(&SEED)).unwrap();
    assert!(alice.replace_lost_key().status.success());
    let said = alice.run("identity_vault_copy", || true);
    assert!(said.contains("re-link each of them"), "{said}");
}

/// The relay is down when the vault opens: the agent keeps the lost DID until its peers there are
/// told. A key change that never finished has left a handoff to a key nobody has.
#[cfg(target_os = "linux")]
#[test]
fn peers_on_a_relay_that_was_down_still_hear_of_the_new_key() {
    let server = server();
    let alice = Machine::new(&server);
    let (bundle, state) = (alice.bundle(), alice.bundle().join("state"));
    let old = A2AIdentity::from_seed(Zeroizing::new(SEED));
    let [bob, never] = [(); 2].map(|()| A2AIdentity::generate().unwrap());
    vault(&server, alice.home.path())
        .save(&holding(&SEED), "alice")
        .unwrap();
    sense_a2a::publish_own_did(&state, &old.did).unwrap();
    sense_a2a::handoff::keep_own_handoff(&bundle, &old, &never, 1).unwrap();
    let relay = crate::relay::FakeRelay::start();
    relay.join(&old);
    let theirs = relay.join(&bob);
    theirs
        .set_senders(&theirs.sender_digests([old.did.clone()].iter()))
        .unwrap();
    let on = |relay: &str| {
        let peers = serde_json::json!({"relay": relay, "peers": [{"did": bob.did}]});
        let file = sense_a2a::peers_file_in(&state);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, peers.to_string()).unwrap();
    };
    assert!(alice.replace_lost_key().status.success());
    let new = sense_a2a::published_own_did(&state).unwrap();

    on("http://127.0.0.1:1");
    alice.run("aren't told of the new key yet", || true);
    assert_eq!(sense_a2a::lost_own_did(&state).as_deref(), Some(&*old.did));
    let handoffs = sense_a2a::handoff::own_handoffs(&bundle).unwrap();
    assert_eq!(handoffs.last().unwrap().new_did, new);

    on(&relay.url);
    alice.run("move to the new key within seconds", || {
        sense_a2a::lost_own_did(&state).is_none()
    });
    assert_eq!(relay.waiting_for(&bob.did), 1);
}

/// A home folder restored onto another machine brings a sealed key that doesn't open there.
#[cfg(target_os = "linux")]
#[test]
fn a_key_sealed_to_the_lost_machine_is_moved_aside_for_a_new_one() {
    let server = server();
    let alice = Machine::with_key(&server);
    let (keys, state) = (alice.sealed_keys(), alice.bundle().join("state"));
    std::fs::remove_dir_all(&keys).unwrap();
    let old_mac = |source: &str| (source == "machine-id").then(|| "old-mac".into());
    SealedKeyStore::with_machine_id(keys.clone(), Box::new(old_mac))
        .store_seed("alice", &SEED)
        .unwrap();
    let old = did(&SEED);
    sense_a2a::publish_own_did(&state, &old).unwrap();
    let out = alice.replace_lost_key();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_ne!(sense_a2a::published_own_did(&state).unwrap(), old);
    assert_eq!(sense_a2a::lost_own_did(&state), Some(old));
    let aside = std::fs::read_dir(&keys).unwrap().flatten();
    let mut names = aside.map(|f| f.file_name().into_string().unwrap());
    assert!(names.any(|name| name.contains(".lost-")));

    // Without a vault here the lost DID stays, for when there is one.
    std::fs::write(alice.bundle().join("agent.json"), "{}").unwrap();
    alice.run("it has no vault here", || true);
    assert!(sense_a2a::lost_own_did(&state).is_some());
}
