//! Signing-key custody (`#1692`): the OS keychain through a scripted `security` and
//! `secret-tool`, the `--plaintext-key-dir` fallback, moving v1's plaintext key file in, and
//! keeping key material out of every message.
//!
//! Nothing here touches this machine's real keychain: the keychain tests script the tool, and
//! the binary tests stop before any key store is used. Every key is synthetic.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use sense_a2a::crypto::A2AIdentity;
use sense_a2a::keystore::{
    A2AKeyStore, FileKeyStore, KeyCustody, KeyStoreError, KeychainKind, KeychainTool,
    MemoryKeyStore, OsKeychainKeyStore, ToolOutput, choose_store, load_or_mint_seed, open_identity,
    open_known_identity,
};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;

/// Synthetic keys, readable as text so a leak in any encoding is easy to spot.
const SEED: [u8; 32] = *b"synthetic-a2a-seed-for-tests-01!";
const OTHER: [u8; 32] = *b"another-synthetic-seed-for-test!";
const SERVICE: &str = "bot.ouro.a2a.test";
const SECURITY: &str = "/usr/bin/security";

fn did(seed: &[u8; 32]) -> String {
    A2AIdentity::from_seed(Zeroizing::new(*seed)).did
}

#[cfg(unix)]
#[test]
fn adopted_identity_ignores_a_restored_old_keychain_and_never_remints() {
    use sense_a2a::keystore::{canonical_store, keep_off_keychain};
    let home = tempfile::tempdir().unwrap();
    let login = MemoryKeyStore::new();
    let id = "slugger";
    login.store_seed(id, &SEED).unwrap();
    let expected = did(&SEED);

    assert!(keep_off_keychain(home.path(), &login, id, &did(&OTHER)).is_err());
    assert!(canonical_store(home.path(), id).unwrap().is_none());
    assert_eq!(
        open_identity(&login, id, None).unwrap().identity.did,
        expected
    );

    let files = keep_off_keychain(home.path(), &login, id, &expected).unwrap();
    let path = files.key_file(id).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        open_identity(&login, id, None).unwrap().identity.did,
        expected
    );
    assert!(
        canonical_store(home.path(), "other-agent")
            .unwrap()
            .is_none()
    );

    login.delete_seed(id).unwrap();
    login.store_seed(id, &OTHER).unwrap();
    assert!(keep_off_keychain(home.path(), &login, id, &did(&OTHER)).is_err());
    keep_off_keychain(home.path(), &login, id, &expected).unwrap();
    let reopened = canonical_store(home.path(), id).unwrap().unwrap();
    let opened = open_identity(&reopened, id, None).unwrap();
    assert!(!opened.created);
    assert_eq!(opened.identity.did, expected);
    assert_eq!(
        open_identity(&login, id, None).unwrap().identity.did,
        did(&OTHER)
    );

    std::fs::write(&path, "corrupt").unwrap();
    assert!(open_identity(&reopened, id, None).is_err());
    std::fs::remove_file(&path).unwrap();
    let reopened = canonical_store(home.path(), id).unwrap().unwrap();
    let err = open_identity(&reopened, id, None).unwrap_err().to_string();
    assert!(err.contains("restore the canonical A2A key"), "{err}");
    assert!(!path.exists());
}

/// The encrypted file that keeps an identity off the login keychain, on synthetic machines.
#[cfg(unix)]
mod sealed {
    use super::*;
    use sense_a2a::keystore::{SealedKeyStore, copy_key_file};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    const ID: &str = "slugger";

    /// A store on the machine called `machine`; an empty name is a machine with no identifier.
    fn on(dir: &Path, machine: &'static str) -> SealedKeyStore {
        SealedKeyStore::with_machine_id(dir.into(), Box::new(move |_| Some(machine.to_string())))
    }

    fn plain(dir: &Path) -> PathBuf {
        dir.join("slugger.json")
    }

    fn put_plain(dir: &Path, seed: &[u8; 32]) {
        FileKeyStore::new(dir, "test").store_seed(ID, seed).unwrap();
    }

    fn opened_did(store: &SealedKeyStore) -> String {
        open_identity(store, ID, None).unwrap().identity.did
    }

    #[test]
    fn a_plaintext_key_is_encrypted_once_with_the_same_did_and_then_removed() {
        let dir = tempfile::tempdir().unwrap();
        put_plain(dir.path(), &SEED);
        let store = on(dir.path(), "mac-one");
        assert!(store.custody(ID).plaintext);

        let first = open_identity(&store, ID, None).unwrap();
        assert_eq!(first.identity.did, did(&SEED));
        assert!(!first.created && !first.custody.plaintext);
        assert_eq!(first.custody.store, "sealed-file");
        assert!(!plain(dir.path()).exists());

        let path = store.key_file(ID).unwrap();
        assert_eq!(path, dir.path().join("slugger.sealed"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let bytes = std::fs::read(&path).unwrap();
        assert_no_key(&String::from_utf8_lossy(&bytes), &SEED);
        // Only the encrypted file is left: no temporary copy.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        assert_eq!(opened_did(&on(dir.path(), "mac-one")), did(&SEED));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(matches!(
            store.store_seed(ID, &OTHER),
            Err(KeyStoreError::AlreadyStored { .. })
        ));
    }

    #[test]
    fn another_machine_refuses_to_open_it_makes_no_key_and_takes_a_copy_of_the_same_key() {
        let dir = tempfile::tempdir().unwrap();
        on(dir.path(), "mac-one").store_seed(ID, &SEED).unwrap();
        let sealed = dir.path().join("slugger.sealed");
        let before = std::fs::read(&sealed).unwrap();

        let moved = on(dir.path(), "mac-two");
        let err = open_identity(&moved, ID, None).unwrap_err().to_string();
        assert!(err.contains("No new key was made"), "{err}");
        assert!(err.contains(&did(&SEED)), "{err}");
        assert!(
            err.contains(&plain(dir.path()).display().to_string()),
            "{err}"
        );
        assert_eq!(std::fs::read(&sealed).unwrap(), before);

        // A different key is not taken for it, and neither file changes.
        put_plain(dir.path(), &OTHER);
        let err = open_identity(&moved, ID, None).unwrap_err();
        assert!(matches!(err, KeyStoreError::KeyConflict { .. }), "{err}");
        assert_eq!(std::fs::read(&sealed).unwrap(), before);
        assert!(plain(dir.path()).exists());
        std::fs::remove_file(plain(dir.path())).unwrap();

        // The same key, copied out on the first machine, is encrypted to this one.
        let copies = tempfile::tempdir().unwrap();
        let copy = copies.path().join("copy.json");
        let first = on(dir.path(), "mac-one");
        assert_eq!(copy_key_file(&first, ID, &copy).unwrap(), did(&SEED));
        assert!(copy_key_file(&first, ID, &copy).is_err());
        std::fs::rename(&copy, plain(dir.path())).unwrap();
        assert_eq!(opened_did(&moved), did(&SEED));
        assert!(!plain(dir.path()).exists());
        assert_eq!(opened_did(&on(dir.path(), "mac-two")), did(&SEED));
        assert!(open_identity(&on(dir.path(), "mac-one"), ID, None).is_err());
    }

    #[test]
    fn a_key_that_cannot_be_encrypted_keeps_working_and_says_it_is_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        put_plain(dir.path(), &SEED);
        let opened = open_identity(&on(dir.path(), ""), ID, None).unwrap();
        assert_eq!(opened.identity.did, did(&SEED));
        assert!(opened.custody.plaintext);
        assert_eq!(opened.custody.store, "plaintext-file");
        let why = opened.custody.why.unwrap();
        assert!(why.contains("no readable identifier"), "{why}");
        assert!(plain(dir.path()).exists());

        // Nothing is written, not even the folder, when a new one cannot be encrypted.
        let fresh = dir.path().join("fresh");
        assert!(on(&fresh, "").store_seed(ID, &SEED).is_err());
        assert!(!fresh.exists());
    }

    #[test]
    fn a_changed_key_replaces_the_old_one_only_after_the_handoff_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = on(dir.path(), "mac-one");
        store.store_seed(ID, &SEED).unwrap();
        let err = store.change_key(ID, |_, _| Err("disk full".into()));
        assert!(err.unwrap_err().to_string().contains("disk full"));
        assert_eq!(opened_did(&store), did(&SEED));

        let mut handed = None;
        let (old, new) = store
            .change_key(ID, |old, new| {
                assert_eq!(opened_did_unlocked(dir.path()), did(&SEED));
                handed = Some((old.did.clone(), new.did.clone()));
                Ok(())
            })
            .unwrap();
        assert_eq!(old.did, did(&SEED));
        assert_eq!(handed, Some((old.did, new.did.clone())));
        assert_eq!(opened_did(&on(dir.path(), "mac-one")), new.did);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        // An old copy put back beside it is refused, not taken for the key.
        put_plain(dir.path(), &SEED);
        let err = store.change_key(ID, |_, _| Ok(())).unwrap_err();
        assert!(matches!(err, KeyStoreError::KeyConflict { .. }), "{err}");

        // A key that can't be encrypted here is not changed.
        let bare = tempfile::tempdir().unwrap();
        put_plain(bare.path(), &SEED);
        assert!(on(bare.path(), "").change_key(ID, |_, _| Ok(())).is_err());
        assert_eq!(opened_did(&on(bare.path(), "")), did(&SEED));
    }

    /// The DID the sealed file names, read without the store's lock.
    fn opened_did_unlocked(dir: &Path) -> String {
        let text = std::fs::read_to_string(dir.join("slugger.sealed")).unwrap();
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        file["did"].as_str().unwrap().to_owned()
    }

    #[test]
    fn a_damaged_or_relabelled_file_does_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let store = on(dir.path(), "mac-one");
        store.store_seed(ID, &SEED).unwrap();
        let path = dir.path().join("slugger.sealed");
        let good = std::fs::read_to_string(&path).unwrap();
        let mut body: serde_json::Value = serde_json::from_str(&good).unwrap();
        body["did"] = did(&OTHER).into();
        let short = good.replacen("\"nonce\": \"", "\"nonce\": \"AAAA", 1);
        let version = good.replacen("\"version\": 1", "\"version\": 2", 1);
        for (bad, says) in [
            (body.to_string(), "does not open here"),
            (short, "does not open here"),
            (version, "Update sense-a2a to use it, and keep this file"),
            (good[..40].to_string(), "is damaged"),
        ] {
            std::fs::write(&path, &bad).unwrap();
            let err = open_identity(&store, ID, None).unwrap_err().to_string();
            assert!(err.contains(says), "{err}");
            // This may be the only copy of the key.
            assert!(!err.to_lowercase().contains("delete"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
        // A damaged file cannot vouch for a key put beside it, so that key is not adopted.
        put_plain(dir.path(), &OTHER);
        assert!(open_identity(&store, ID, None).is_err());
        assert!(plain(dir.path()).exists());

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = open_identity(&store, ID, None).unwrap_err().to_string();
        assert!(
            err.contains("chmod 600") && !err.contains("delete"),
            "{err}"
        );
        store.delete_seed(ID).unwrap();
        store.delete_seed(ID).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn processes_starting_together_all_get_the_key_while_it_is_encrypted() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            put_plain(dir.path(), &SEED);
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        let store = on(dir.path(), "mac-one");
                        start.wait();
                        assert_eq!(opened_did(&store), did(&SEED));
                    });
                }
            });
            assert!(!plain(dir.path()).exists());
        }
    }

    #[test]
    fn a_machine_identifier_that_cannot_be_read_asks_for_a_retry_not_a_new_copy() {
        let dir = tempfile::tempdir().unwrap();
        on(dir.path(), "mac-one").store_seed(ID, &SEED).unwrap();
        let err = open_identity(&on(dir.path(), ""), ID, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("try again") && !err.contains("another machine"),
            "{err}"
        );
    }

    #[test]
    fn a_move_into_a_store_still_in_plaintext_records_where_the_key_ends_up() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        put_plain(&keys, &SEED);
        let old = dir.path().join("old");
        put_plain(&old, &SEED);
        let store = on(&keys, "mac-one");
        sense_a2a::keystore::move_key_file(&plain(&old), &store, ID).unwrap();
        let left = std::fs::read_to_string(plain(&old)).unwrap();
        assert!(left.contains("slugger.sealed"), "{left}");
    }

    #[test]
    fn a_copy_can_go_through_a_linked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = on(&dir.path().join("keys"), "mac-one");
        store.store_seed(ID, &SEED).unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        copy_key_file(&store, ID, &link.join("copy.json")).unwrap();
        let meta = std::fs::metadata(real.join("copy.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn copying_an_identity_that_has_no_key_makes_none() {
        let dir = tempfile::tempdir().unwrap();
        let empty = MemoryKeyStore::new();
        let copy = dir.path().join("copy.json");
        assert!(copy_key_file(&empty, ID, &copy).is_err());
        assert!(!copy.exists() && empty.load_seed(ID).unwrap().is_none());
    }
}

fn b64url(seed: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(seed)
}

fn hex(seed: &[u8; 32]) -> String {
    seed.iter().map(|b| format!("{b:02x}")).collect()
}

/// Fails if `text` holds any 16-character run of `seed` written as base64url, base64, hex or
/// raw text.
fn assert_no_key(text: &str, seed: &[u8; 32]) {
    let forms = [
        b64url(seed),
        STANDARD.encode(seed),
        hex(seed),
        String::from_utf8_lossy(seed).into_owned(),
    ];
    for form in forms {
        for run in form.as_bytes().windows(16) {
            let run = std::str::from_utf8(run).unwrap();
            assert!(!text.contains(run), "key material leaked into: {text}");
        }
    }
}

// ---- A scripted keychain tool ------------------------------------------------------------

#[derive(Clone)]
enum Mode {
    /// Behaves like the real tool.
    Normal,
    /// Every call exits with this code (`None`: stopped by a signal) and prints this on stderr.
    Fail(Option<i32>, &'static str),
    /// The tool is not installed.
    Missing,
    /// The tool is there but cannot be started.
    CannotRun,
    /// Writes report success and keep nothing.
    LoseWrites,
    /// Reads and deletes behave; every write exits with this code and prints this on stderr.
    WritesFail(Option<i32>, &'static str),
    #[cfg(target_os = "linux")]
    /// Only the query for the default keychain receives this answer.
    DefaultKeychain(i32, String, &'static str),
    /// Reads succeed and print these bytes.
    ReadPrints(Vec<u8>),
}

#[derive(Clone)]
struct Call {
    program: String,
    args: Vec<String>,
    stdin: Vec<u8>,
}

/// Plays `/usr/bin/security` and `secret-tool` over an in-memory keychain, with the exit codes
/// the real tools use: `security` exits 44 when no item matches and 45 when one already
/// exists; `secret-tool lookup` exits 1 and prints nothing when no item matches.
struct FakeKeychain {
    default: tempfile::NamedTempFile,
    items: Mutex<HashMap<(String, String), String>>,
    calls: Mutex<Vec<Call>>,
    mode: Mutex<Mode>,
}

impl FakeKeychain {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            default: tempfile::NamedTempFile::new().unwrap(),
            items: Mutex::default(),
            calls: Mutex::default(),
            mode: Mutex::new(Mode::Normal),
        })
    }

    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn put(&self, account: &str, seed: &[u8; 32]) {
        self.items
            .lock()
            .unwrap()
            .insert((SERVICE.into(), account.into()), b64url(seed));
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    /// How many calls asked the tool to write a key.
    fn writes(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.args.first().is_some_and(|a| a == "-i" || a == "store"))
            .count()
    }
}

fn output(code: Option<i32>, stdout: &str, stderr: &str) -> ToolOutput {
    ToolOutput {
        code,
        stdout: Zeroizing::new(stdout.as_bytes().to_vec()),
        stderr: stderr.as_bytes().to_vec(),
    }
}

/// A read that succeeds and prints `bytes`.
fn printed(bytes: &[u8]) -> ToolOutput {
    ToolOutput {
        code: Some(0),
        stdout: Zeroizing::new(bytes.to_vec()),
        stderr: Vec::new(),
    }
}

const MAC_NOT_FOUND: &str =
    "security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.";

/// Splits one `security -i` line into words as `security` does: double quotes group, and a
/// backslash inside them takes the next character as it is.
fn security_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quoted = false;
    let mut chars = line.trim_end_matches('\n').chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_with(String::new);
            }
            '\\' if quoted => {
                if let Some(next) = chars.next() {
                    word.get_or_insert_with(String::new).push(next);
                }
            }
            ' ' if !quoted => words.extend(word.take()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// Reports whether a `security -i` `add-generic-password` line passes `-U` as a flag,
/// ignoring `-U` inside option values such as the `-w` secret or `-a`/`-s` names.
fn security_line_has_replace_flag(line: &str) -> bool {
    let words = security_words(line);
    let mut iter = words.iter().skip(1);
    while let Some(word) = iter.next() {
        if word == "--" {
            break;
        }
        let Some(flags) = word.strip_prefix('-') else {
            continue;
        };
        if flags.is_empty() || flags.starts_with('-') {
            continue;
        }
        let mut chars = flags.chars();
        while let Some(flag) = chars.next() {
            if flag == 'U' {
                return true;
            }
            // Value-taking `add-generic-password` options consume the rest of this word
            // (e.g. `-w<secret>`) or the next word (e.g. `-w <secret>`).
            if matches!(
                flag,
                'a' | 'c' | 'C' | 'D' | 'G' | 'j' | 'l' | 'p' | 's' | 'T' | 'w' | 'X'
            ) {
                if chars.as_str().is_empty() {
                    iter.next();
                }
                break;
            }
        }
    }
    false
}

impl KeychainTool for FakeKeychain {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> std::io::Result<ToolOutput> {
        self.calls.lock().unwrap().push(Call {
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            stdin: stdin.unwrap_or_default().to_vec(),
        });
        let mode = self.mode.lock().unwrap().clone();
        let keeps = !matches!(mode, Mode::LoseWrites);
        let mut items = self.items.lock().unwrap();
        let item = |service: &str, account: &str| (service.to_string(), account.to_string());
        Ok(match (&mode, program, args) {
            (Mode::Missing, ..) => return Err(std::io::ErrorKind::NotFound.into()),
            (Mode::CannotRun, ..) => return Err(std::io::ErrorKind::PermissionDenied.into()),
            (Mode::Fail(code, stderr), ..) => output(*code, "", stderr),
            #[cfg(target_os = "linux")]
            (Mode::DefaultKeychain(code, out, err), SECURITY, ["default-keychain"]) => {
                output(Some(*code), out, err)
            }
            (_, SECURITY, ["default-keychain"]) => {
                printed(self.default.path().as_os_str().as_encoded_bytes())
            }
            (Mode::WritesFail(code, stderr), SECURITY, ["-i"])
            | (Mode::WritesFail(code, stderr), "secret-tool", ["store", ..]) => {
                output(*code, "", stderr)
            }
            (_, SECURITY, ["find-generic-password", "-s", service, "-a", account, "-w"]) => {
                match (&mode, items.get(&item(service, account))) {
                    (Mode::ReadPrints(bytes), _) => printed(bytes),
                    (_, Some(value)) => output(Some(0), &format!("{value}\n"), ""),
                    (_, None) => output(Some(44), "", MAC_NOT_FOUND),
                }
            }
            (_, SECURITY, ["-i"]) => {
                let line = String::from_utf8(stdin.unwrap_or_default().to_vec()).unwrap();
                let words = security_words(&line);
                let [command, s, service, a, account, w, value] = words.as_slice() else {
                    panic!("unexpected security -i input ({} words)", words.len());
                };
                assert_eq!(
                    (command.as_str(), s.as_str(), a.as_str(), w.as_str()),
                    ("add-generic-password", "-s", "-a", "-w")
                );
                match items.entry(item(service, account)) {
                    Entry::Occupied(_) => output(
                        Some(45),
                        "",
                        "security: SecKeychainItemCreateFromContent (<default>): The specified item already exists in the keychain.",
                    ),
                    Entry::Vacant(slot) => {
                        if keeps {
                            slot.insert(value.clone());
                        }
                        output(Some(0), "", "")
                    }
                }
            }
            (_, SECURITY, ["delete-generic-password", "-s", service, "-a", account]) => {
                match items.remove(&item(service, account)) {
                    Some(_) => output(Some(0), "", ""),
                    None => output(Some(44), "", MAC_NOT_FOUND),
                }
            }
            (_, "secret-tool", ["lookup", "service", service, "account", account]) => {
                match (&mode, items.get(&item(service, account))) {
                    (Mode::ReadPrints(bytes), _) => printed(bytes),
                    (_, Some(value)) => output(Some(0), value, ""),
                    (_, None) => output(Some(1), "", ""),
                }
            }
            (
                _,
                "secret-tool",
                [
                    "store",
                    "--label",
                    _,
                    "service",
                    service,
                    "account",
                    account,
                ],
            ) => {
                // Like the real tool: the secret comes on stdin, and a matching item is replaced.
                let value = String::from_utf8(stdin.unwrap_or_default().to_vec()).unwrap();
                if keeps {
                    items.insert(item(service, account), value);
                }
                output(Some(0), "", "")
            }
            (_, "secret-tool", ["clear", "service", service, "account", account]) => {
                items.remove(&item(service, account));
                output(Some(0), "", "")
            }
            (_, program, args) => panic!("unexpected keychain call: {program} {args:?}"),
        })
    }
}

fn mac(fake: &Arc<FakeKeychain>) -> OsKeychainKeyStore {
    OsKeychainKeyStore::with_tool(SERVICE, KeychainKind::MacOs, fake.clone())
}

#[test]
fn mac_reads_take_the_bounded_route_and_keep_unlock_guidance() {
    struct BoundedRead(std::io::ErrorKind);
    impl KeychainTool for BoundedRead {
        fn run(&self, _: &str, _: &[&str], _: Option<&[u8]>) -> std::io::Result<ToolOutput> {
            panic!("a macOS read must not take the unbounded tool route");
        }

        fn mac_read(&self, args: &[&str]) -> std::io::Result<ToolOutput> {
            assert_eq!(
                args,
                ["find-generic-password", "-s", SERVICE, "-a", "alice", "-w"]
            );
            Err(std::io::Error::new(
                self.0,
                format!(
                    "{}. {}",
                    ouro_core::macos_keychain::LOCKED,
                    ouro_core::macos_keychain::UNLOCK
                ),
            ))
        }
    }
    for kind in [std::io::ErrorKind::TimedOut, std::io::ErrorKind::NotFound] {
        let store = OsKeychainKeyStore::with_tool(
            SERVICE,
            KeychainKind::MacOs,
            Arc::new(BoundedRead(kind)),
        );
        let error = store.load_seed("alice").err().unwrap();
        assert!(
            matches!(error, KeyStoreError::Backend(_)),
            "a failed lock probe must not authorize a fallback: {error}"
        );
        let error = error.to_string();
        assert!(error.contains("locked"), "{error}");
        assert!(error.contains("security unlock-keychain"), "{error}");
        assert_no_key(&error, &SEED);
    }
}

fn secret_service(fake: &Arc<FakeKeychain>) -> OsKeychainKeyStore {
    OsKeychainKeyStore::with_tool(SERVICE, KeychainKind::SecretService, fake.clone())
}

fn no_keychain(fake: &Arc<FakeKeychain>) -> OsKeychainKeyStore {
    OsKeychainKeyStore::with_tool(
        SERVICE,
        KeychainKind::Unsupported("this test machine has none"),
        fake.clone(),
    )
}

// ---- The OS keychain -----------------------------------------------------------------------

#[test]
fn this_machine_reports_the_keychain_it_has() {
    let kind = KeychainKind::native();
    if cfg!(target_os = "macos") {
        assert_eq!(kind, KeychainKind::MacOs);
    } else if cfg!(target_os = "linux") {
        assert_eq!(kind, KeychainKind::SecretService);
    } else {
        assert!(matches!(kind, KeychainKind::Unsupported(_)));
    }
    assert_eq!(OsKeychainKeyStore::new(SERVICE).kind(), kind);
}

// 2026-12-22: Slugger's key was lost with its keychain and a new one was made, so its peers
// refused it.
#[test]
fn a_lost_key_whose_did_the_bundle_names_is_never_replaced() {
    let store = MemoryKeyStore::new();
    let known = did(&SEED);
    let err = open_known_identity(&store, "alice", None, Some(&known))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("the key for {known} is missing")),
        "{err}"
    );
    assert!(err.contains("No new key was made"), "{err}");
    assert!(store.load_seed("alice").unwrap().is_none());

    // Once the key is back, the same identity opens.
    store.store_seed("alice", &SEED).unwrap();
    let opened = open_known_identity(&store, "alice", None, Some(&known)).unwrap();
    assert_eq!(opened.identity.did, known);
}

#[test]
fn the_macos_keychain_keeps_a_new_key_and_never_sees_it_on_a_command_line() {
    let fake = FakeKeychain::new();
    let store = mac(&fake);
    assert!(store.load_seed("alice").unwrap().is_none());

    let first = open_identity(&store, "alice", None).unwrap();
    assert!(first.created);
    assert!(first.notices.is_empty());
    assert_eq!(
        first.custody,
        KeyCustody {
            store: "macos-keychain",
            location: format!("service {SERVICE}, account alice"),
            plaintext: false,
            readable_by: "any process running as this OS user, through /usr/bin/security, without a prompt (the keychain item trusts that tool)",
            why: None,
        }
    );
    let again = open_identity(&store, "alice", None).unwrap();
    assert!(!again.created);
    assert_eq!(again.identity.did, first.identity.did);

    let stored = fake.items.lock().unwrap()[&(SERVICE.to_string(), "alice".to_string())].clone();
    let calls = fake.calls();
    assert!(calls.iter().all(|c| c.program == SECURITY));
    for call in &calls {
        assert!(
            call.args.iter().all(|a| !a.contains(&stored)),
            "a key went on the command line: {:?}",
            call.args
        );
    }
    let writes: Vec<&Call> = calls.iter().filter(|c| c.args == ["-i"]).collect();
    assert_eq!(writes.len(), 1, "one key, written once");
    let line = String::from_utf8(writes[0].stdin.clone()).unwrap();
    let words = security_words(&line);
    assert_eq!(
        words.first().map(String::as_str),
        Some("add-generic-password")
    );
    assert!(words.windows(2).any(|pair| pair == ["-w", stored.as_str()]));
    assert!(
        !security_line_has_replace_flag(&line),
        "a write must never replace an item"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a2a_never_adds_a_key_without_a_confirmed_default_keychain() {
    let missing = "security: SecKeychainCopyDefault: A default keychain could not be found.";
    let dir = tempfile::tempdir().unwrap();
    let gone = format!("    \"{}\"\n", dir.path().join("gone.db").display());
    for (code, stdout, stderr, absent) in [
        (1, "", missing, true),
        (0, gone.as_str(), "", false),
        (1, "", "User interaction is not allowed.", false),
        (51, "", "", false),
        (0, "    \"\"\n", "", false),
        (0, "not a keychain path", "", false),
    ] {
        let fake = FakeKeychain::new();
        fake.set_mode(Mode::DefaultKeychain(code, stdout.into(), stderr));
        let result = mac(&fake).store_seed("alice", &SEED);
        assert_eq!(fake.writes(), 0, "an add can raise the macOS reset dialog");
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, SECURITY);
        assert_eq!(calls[0].args, ["default-keychain"]);
        assert!(calls[0].stdin.is_empty());
        let Err(KeyStoreError::Backend(why)) = result else {
            panic!("a failed save must not select another key store")
        };
        assert_eq!(why.contains("no default keychain"), absent, "{why}");
        if stdout == gone {
            assert!(why.contains("default keychain file is missing"), "{why}");
            assert!(why.contains("Keychain Access"), "{why}");
        }
        assert!(!why.contains(&b64url(&SEED)));
    }
}

#[test]
fn the_macos_keychain_write_check_distinguishes_the_replace_flag_from_key_bytes() {
    // Bytes `[0xf9, 0x40, 0x00]` encode as `"-UAA"` in base64url, exercising both a key
    // starting with `"-U"` and one containing `"-U"` in the middle.
    let mut starts_with_dash_u = SEED;
    starts_with_dash_u[0..3].copy_from_slice(&[0xf9, 0x40, 0x00]);
    let mut contains_dash_u = SEED;
    contains_dash_u[3..6].copy_from_slice(&[0xf9, 0x40, 0x00]);

    for (account, seed) in [
        ("starts-dash-u", starts_with_dash_u),
        ("mid-dash-u", contains_dash_u),
    ] {
        let encoded = b64url(&seed);
        assert!(
            encoded.contains("-U"),
            "fixture seed must encode -U: {encoded}"
        );

        let fake = FakeKeychain::new();
        let store = mac(&fake);
        store.store_seed(account, &seed).unwrap();
        assert_eq!(*store.load_seed(account).unwrap().unwrap(), seed);

        let write = fake.calls().into_iter().find(|c| c.args == ["-i"]).unwrap();
        let line = String::from_utf8(write.stdin).unwrap();
        assert!(line.contains("-U"));
        assert!(
            !security_line_has_replace_flag(&line),
            "a -U substring inside the -w secret must not trigger the replace-flag check"
        );
    }

    // Actual `-U` flags (standalone or bundled) must still be caught, while `-U` inside
    // option values or after `--` must not.
    for with_flag in [
        r#"add-generic-password -U -s "svc" -a "alice" -w "secret""#,
        r#"add-generic-password -s "svc" -a "alice" -w "secret" -U"#,
        r#"add-generic-password -AU -s "svc" -a "alice" -w "secret""#,
        r#"add-generic-password -Us "svc" -a "alice" -w "secret""#,
        r#"add-generic-password -ww -U"#,
    ] {
        assert!(
            security_line_has_replace_flag(with_flag),
            "must detect -U flag in: {with_flag}"
        );
    }
    for without_flag in [
        r#"add-generic-password -s "svc" -a "alice" -w "abc-Udef""#,
        r#"add-generic-password -s "-U" -a "-U" -w "-U""#,
        r#"add-generic-password -s "svc" -a "alice" -w-U"#,
        r#"add-generic-password -s "svc" -a "alice" -w "secret" -- -U"#,
    ] {
        assert!(
            !security_line_has_replace_flag(without_flag),
            "must not report -U flag in: {without_flag}"
        );
    }
}

#[test]
fn the_macos_keychain_quotes_names_and_refuses_line_breaks() {
    let fake = FakeKeychain::new();
    let odd = "svc \"quoted\" \\ back";
    let store = OsKeychainKeyStore::with_tool(odd, KeychainKind::MacOs, fake.clone());
    store.store_seed("alice", &SEED).unwrap();
    assert!(
        fake.items
            .lock()
            .unwrap()
            .contains_key(&(odd.to_string(), "alice".to_string()))
    );
    assert_eq!(*store.load_seed("alice").unwrap().unwrap(), SEED);

    let err = store
        .store_seed("alice\nadd-generic-password", &SEED)
        .unwrap_err();
    assert!(
        matches!(&err, KeyStoreError::Backend(m) if m.contains("line breaks")),
        "{err}"
    );
    assert_eq!(fake.writes(), 1);
}

#[test]
fn no_store_ever_replaces_a_key_it_holds() {
    let fake = FakeKeychain::new();
    let dir = tempfile::tempdir().unwrap();
    let mut stores: Vec<Box<dyn A2AKeyStore>> = vec![
        Box::new(mac(&fake)),
        Box::new(OsKeychainKeyStore::with_tool(
            "secret.service.test",
            KeychainKind::SecretService,
            fake.clone(),
        )),
        Box::new(MemoryKeyStore::new()),
    ];
    if cfg!(unix) {
        stores.push(Box::new(FileKeyStore::new(dir.path().join("keys"), "test")));
    }
    for store in &stores {
        store.store_seed("alice", &SEED).unwrap();
        assert_eq!(
            store.store_seed("alice", &OTHER),
            Err(KeyStoreError::AlreadyStored {
                identity_id: "alice".into()
            }),
            "{}",
            store.backend_name()
        );
        assert_eq!(*store.load_seed("alice").unwrap().unwrap(), SEED);
        assert_eq!(*load_or_mint_seed(store.as_ref(), "alice").unwrap(), SEED);
        store.delete_seed("alice").unwrap();
        store.delete_seed("alice").unwrap();
        assert!(store.load_seed("alice").unwrap().is_none());
    }
    // `secret-tool store` replaces a matching item, so it is called only when there is none.
    let stores_called = fake
        .calls()
        .iter()
        .filter(|c| c.args.first().is_some_and(|a| a == "store"))
        .count();
    assert_eq!(stores_called, 1);
}

#[test]
fn a_keychain_that_cannot_answer_is_never_taken_for_an_empty_one() {
    let cases: [(Option<i32>, &str); 6] = [
        (Some(36), "locked"),
        (Some(51), "refused access"),
        (Some(50), "could not be found"),
        (Some(128), "cancelled"),
        (Some(1), "returned an error"),
        (None, "stopped by a signal"),
    ];
    for (code, says) in cases {
        let fake = FakeKeychain::new();
        fake.put("alice", &SEED);
        fake.set_mode(Mode::Fail(code, ""));
        let store = mac(&fake);
        for err in [
            store.load_seed("alice").map(|_| ()).unwrap_err(),
            load_or_mint_seed(&store, "alice").map(|_| ()).unwrap_err(),
            open_identity(&store, "alice", None)
                .map(|_| ())
                .unwrap_err(),
        ] {
            assert!(
                matches!(&err, KeyStoreError::Backend(m) if m.contains(says)),
                "{code:?}: {err}"
            );
        }
        assert_eq!(
            fake.writes(),
            0,
            "a failed read must never lead to a new key"
        );
        let err = store.delete_seed("alice").unwrap_err();
        assert!(
            matches!(&err, KeyStoreError::Backend(m) if m.contains("delete failed") && m.contains(says)),
            "{code:?}: {err}"
        );
    }

    // A stored value that is not a key fails too, and is never replaced.
    let not_keys: [&[u8]; 4] = [b"not base64!\n", b"\n", b"c2hvcnQ\n", &[0xff, 0xfe, b'\n']];
    for value in not_keys {
        let fake = FakeKeychain::new();
        fake.set_mode(Mode::ReadPrints(value.to_vec()));
        for store in [mac(&fake), secret_service(&fake)] {
            let err = open_identity(&store, "alice", None).unwrap_err();
            assert!(matches!(err, KeyStoreError::InvalidSeed(_)), "{err}");
        }
        assert_eq!(fake.writes(), 0);
    }
}

#[test]
fn secret_service_tells_no_item_from_no_service_from_a_failure() {
    let fake = FakeKeychain::new();
    let store = secret_service(&fake);
    assert!(store.load_seed("alice").unwrap().is_none());

    let opened = open_identity(&store, "alice", None).unwrap();
    assert!(opened.created);
    assert_eq!(opened.custody.store, "secret-service");
    let store_call = fake
        .calls()
        .into_iter()
        .find(|c| c.args.first().is_some_and(|a| a == "store"))
        .unwrap();
    let kept = String::from_utf8(store_call.stdin).unwrap();
    assert!(store_call.args.iter().all(|a| !a.contains(&kept)));
    assert!(
        store_call
            .args
            .contains(&"Ouroboros A2A identity (alice)".to_string())
    );

    for stderr in [
        "secret-tool: Cannot autolaunch D-Bus without X11 $DISPLAY",
        "secret-tool: The name org.freedesktop.secrets was not provided by any .service files",
    ] {
        fake.set_mode(Mode::Fail(Some(1), stderr));
        let err = store.load_seed("bob").unwrap_err();
        assert!(matches!(err, KeyStoreError::Unavailable { .. }), "{err}");
    }

    fake.set_mode(Mode::Fail(
        Some(1),
        "\n\u{1b}[31msecret-tool: Cannot create an item in a locked collection\u{1b}[0m\nsecond line",
    ));
    let err = open_identity(&store, "bob", None).unwrap_err();
    let KeyStoreError::Backend(message) = &err else {
        panic!("{err:?}");
    };
    assert!(message.contains("locked collection"), "{message}");
    assert!(!message.contains('\u{1b}') && !message.contains('\n'));
    assert!(!message.contains("second line"));
    assert_eq!(fake.writes(), 1, "only alice's key was ever written");

    for (stderr, says) in [
        (
            "secret-tool: Cannot delete an item in a locked collection",
            "Secret Service delete failed: secret-tool: Cannot delete an item in a locked collection (secret-tool exit 1)",
        ),
        (
            "",
            "Secret Service delete failed: no detail (secret-tool exit 1)",
        ),
    ] {
        fake.set_mode(Mode::Fail(Some(1), stderr));
        assert_eq!(
            store.delete_seed("alice"),
            Err(KeyStoreError::Backend(says.into()))
        );
    }
}

#[test]
fn a_keychain_that_will_not_keep_a_key_makes_no_identity() {
    // Each keychain finds no key, then refuses the write.
    let cases = [
        (
            KeychainKind::MacOs,
            Some(51),
            "",
            "macOS Keychain write failed: the keychain refused access (security exit 51)",
        ),
        (
            KeychainKind::SecretService,
            Some(1),
            "secret-tool: Cannot create an item in a locked collection",
            "Secret Service write failed: secret-tool: Cannot create an item in a locked collection (secret-tool exit 1)",
        ),
        (
            KeychainKind::SecretService,
            Some(1),
            "",
            "Secret Service write failed: no detail (secret-tool exit 1)",
        ),
    ];
    for (kind, code, stderr, says) in cases {
        let fake = FakeKeychain::new();
        fake.set_mode(Mode::WritesFail(code, stderr));
        let store = OsKeychainKeyStore::with_tool(SERVICE, kind, fake.clone());
        for err in [
            open_identity(&store, "alice", None)
                .map(|_| ())
                .unwrap_err(),
            load_or_mint_seed(&store, "alice").map(|_| ()).unwrap_err(),
            store.store_seed("alice", &SEED).unwrap_err(),
        ] {
            assert_eq!(err, KeyStoreError::Backend(says.into()));
        }
        assert!(store.load_seed("alice").unwrap().is_none());
    }

    // A tool that is installed but cannot be started is a failure, not a missing keychain.
    let fake = FakeKeychain::new();
    fake.set_mode(Mode::CannotRun);
    for (store, tool) in [
        (mac(&fake), "/usr/bin/security"),
        (secret_service(&fake), "secret-tool"),
    ] {
        assert_eq!(
            open_identity(&store, "alice", None)
                .map(|_| ())
                .unwrap_err(),
            KeyStoreError::Backend(format!("cannot run {tool}: permission denied"))
        );
    }
}

#[test]
fn a_machine_without_a_keychain_says_so_before_anything_is_written() {
    let fake = FakeKeychain::new();
    fake.set_mode(Mode::Missing);
    for (store, tool) in [
        (mac(&fake), "/usr/bin/security"),
        (secret_service(&fake), "secret-tool"),
    ] {
        let err = open_identity(&store, "alice", None).unwrap_err();
        assert_eq!(
            err,
            KeyStoreError::Unavailable {
                reason: format!("{tool} is not installed")
            }
        );
        // Plaintext key files rely on Unix file modes, so they are offered only where those are.
        let message = err.to_string();
        assert_eq!(
            message.contains("--plaintext-key-dir"),
            cfg!(unix),
            "{message}"
        );
    }

    let quiet = FakeKeychain::new();
    let store = no_keychain(&quiet);
    assert!(matches!(
        store.load_seed("alice"),
        Err(KeyStoreError::Unavailable { .. })
    ));
    assert!(matches!(
        store.store_seed("alice", &SEED),
        Err(KeyStoreError::Unavailable { .. })
    ));
    assert!(matches!(
        store.delete_seed("alice"),
        Err(KeyStoreError::Unavailable { .. })
    ));
    assert!(quiet.calls().is_empty());
    assert_eq!(
        store.custody("alice").readable_by,
        "nothing: this machine has no OS keychain"
    );
}

#[test]
fn a_key_the_store_did_not_keep_is_never_used() {
    let fake = FakeKeychain::new();
    fake.set_mode(Mode::LoseWrites);
    for store in [mac(&fake), secret_service(&fake)] {
        let err = open_identity(&store, "alice", None).unwrap_err();
        assert!(
            matches!(&err, KeyStoreError::Backend(m) if m.contains("did not keep the new key")),
            "{err}"
        );
        assert!(load_or_mint_seed(&store, "alice").is_err());
    }
}

/// A store another process fills with its own key between this process's look and its write.
struct Racing {
    inner: MemoryKeyStore,
    raced: AtomicBool,
}

impl A2AKeyStore for Racing {
    fn load_seed(&self, id: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyStoreError> {
        self.inner.load_seed(id)
    }
    fn store_seed(&self, id: &str, seed: &[u8; 32]) -> Result<(), KeyStoreError> {
        if !self.raced.swap(true, Ordering::SeqCst) {
            self.inner.store_seed(id, &OTHER)?;
        }
        self.inner.store_seed(id, seed)
    }
    fn delete_seed(&self, id: &str) -> Result<(), KeyStoreError> {
        self.inner.delete_seed(id)
    }
    fn backend_name(&self) -> &'static str {
        "racing"
    }
    fn custody(&self, id: &str) -> KeyCustody {
        self.inner.custody(id)
    }
}

#[test]
fn when_another_process_keeps_a_key_first_theirs_is_the_one_used() {
    let store = Racing {
        inner: MemoryKeyStore::new(),
        raced: AtomicBool::new(false),
    };
    let opened = open_identity(&store, "alice", None).unwrap();
    assert_eq!(opened.identity.did, did(&OTHER));
    assert!(!opened.created);
}

// ---- Choosing a store ----------------------------------------------------------------------

#[test]
fn a_plaintext_key_dir_is_used_only_where_there_is_no_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");

    let fake = FakeKeychain::new();
    let store = choose_store(mac(&fake), None, "alice").unwrap();
    assert_eq!(store.backend_name(), "macos-keychain");
    assert!(
        fake.calls().is_empty(),
        "choosing the keychain does not use it"
    );

    // A keychain that answers, with or without a key, refuses the flag.
    let refused = |store: OsKeychainKeyStore| match choose_store(store, Some(&keys), "alice") {
        Err(KeyStoreError::KeychainPresent { store, hint }) => (store, hint),
        Err(other) => panic!("{other}"),
        Ok(store) => panic!("chose {}", store.backend_name()),
    };
    assert_eq!(
        refused(mac(&fake)),
        ("macos-keychain".to_string(), String::new())
    );
    fake.put("alice", &SEED);
    assert_eq!(refused(mac(&fake)).0, "macos-keychain");
    let message = choose_store(mac(&fake), Some(&keys), "alice")
        .err()
        .unwrap()
        .to_string();
    assert!(message.contains("drop the flag"), "{message}");

    // ...and names the key file the directory holds, with how to move it in.
    std::fs::create_dir_all(&keys).unwrap();
    std::fs::write(keys.join("alice.json"), "{}").unwrap();
    let (_, hint) = refused(secret_service(&fake));
    assert!(
        hint.contains("ouro a2a identity --agent <agent> --identity-id alice --move-key-file"),
        "{hint}"
    );
    assert!(hint.contains(&keys.join("alice.json").display().to_string()));

    // With no keychain, the directory is used, and its custody says plaintext and why.
    let store = choose_store(no_keychain(&fake), Some(&keys), "alice").unwrap();
    let custody = store.custody("alice");
    assert_eq!(custody.store, "plaintext-file");
    assert!(custody.plaintext);
    assert_eq!(
        custody.location,
        keys.join("alice.json").display().to_string()
    );
    let why = custody.why.unwrap();
    assert!(
        why.contains("this test machine has none") && why.contains("--plaintext-key-dir"),
        "{why}"
    );
    let missing = FakeKeychain::new();
    missing.set_mode(Mode::Missing);
    let store = choose_store(secret_service(&missing), Some(&keys), "alice").unwrap();
    assert_eq!(store.backend_name(), "plaintext-file");

    // A keychain that exists but fails is never swapped for a file.
    let locked = FakeKeychain::new();
    locked.set_mode(Mode::Fail(Some(36), ""));
    let err = choose_store(mac(&locked), Some(&keys), "alice")
        .err()
        .unwrap();
    assert!(matches!(err, KeyStoreError::Backend(_)), "{err}");
}

// ---- Key material stays out of every message ----------------------------------------------

#[test]
fn no_keychain_error_custody_or_debug_output_carries_key_material() {
    let mut said: Vec<String> = Vec::new();

    let fake = FakeKeychain::new();
    fake.put("alice", &SEED);
    for mode in [
        Mode::Fail(Some(36), "security: User interaction is not allowed."),
        Mode::Fail(
            Some(1),
            "secret-tool: Cannot create an item in a locked collection",
        ),
        Mode::ReadPrints(format!("{}\n", &b64url(&SEED)[..40]).into()),
        Mode::ReadPrints(format!("{}\n", STANDARD.encode(SEED)).into()),
        Mode::ReadPrints(hex(&SEED).into()),
        Mode::Missing,
    ] {
        fake.set_mode(mode);
        for store in [mac(&fake), secret_service(&fake)] {
            let errors = [
                store.load_seed("alice").map(|_| ()).err(),
                open_identity(&store, "alice", None).map(|_| ()).err(),
                store.store_seed("bob", &SEED).err(),
            ];
            for err in errors.into_iter().flatten() {
                said.push(err.to_string());
                said.push(format!("{err:?}"));
            }
        }
    }

    let memory = MemoryKeyStore::new();
    memory.store_seed("alice", &SEED).unwrap();
    let opened = open_identity(&memory, "alice", None).unwrap();
    said.push(format!("{opened:?}"));
    for custody in [
        opened.custody.clone(),
        mac(&fake).custody("alice"),
        secret_service(&fake).custody("alice"),
        FileKeyStore::new("/keys", "why").custody("alice"),
    ] {
        said.push(serde_json::to_string(&custody).unwrap());
        said.push(format!("{custody:?}"));
    }

    assert!(said.len() > 30, "the scenarios ran");
    for text in &said {
        assert_no_key(text, &SEED);
    }
}

// ---- The binary, up to the point where it would open a key store --------------------------

fn sense_a2a(args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_sense-a2a"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn the_binary_never_takes_a_key_from_a_file_it_is_handed() {
    for args in [
        &["--stdio", "--key-file", "k.json"][..],
        &[
            "send",
            "--to",
            "http://127.0.0.1:9",
            "--text",
            "hi",
            "--client-identity-file",
            "k.json",
        ],
        &["identity", "--plaintext-key-file", "k.json"],
    ] {
        let (code, out, err) = sense_a2a(args);
        assert_eq!(code, Some(2), "{args:?}");
        assert!(out.is_empty());
        assert!(
            err.contains("does not take a signing key from a file you name"),
            "{err}"
        );
        assert!(
            err.contains("sense-a2a identity --move-key-file <path>"),
            "{err}"
        );
    }
    let (code, _, err) = sense_a2a(&["identity", "--bogus"]);
    assert_eq!(code, Some(2));
    assert!(err.contains("unknown argument --bogus"));
    assert!(
        err.contains("sense-a2a identity [--agent-name <name>]"),
        "{err}"
    );
}

#[test]
fn the_binary_will_not_move_a_key_file_that_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.json");
    let (code, out, err) = sense_a2a(&[
        "identity",
        "--keychain-service",
        SERVICE,
        "--move-key-file",
        missing.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(2));
    assert!(out.is_empty());
    assert!(err.contains("does not exist"), "{err}");
}

// ---- Plaintext key files: the fallback store and v1's file (Unix: they rely on file modes) --

#[cfg(unix)]
mod plaintext_files {
    use super::*;
    use sense_a2a::keystore::{
        DEFAULT_IDENTITY_ID, KeyMove, SystemKeychainTool, move_key_file, v1_client_identity_file,
    };
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A key file as v1's `loadOrMintA2AIdentityFile` writes it.
    fn v1_body(seed: &[u8; 32]) -> Value {
        json!({"version": 1, "did": did(seed), "seed": b64url(seed)})
    }

    fn write_key_file(path: &Path, body: &Value, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = format!("{}\n", serde_json::to_string_pretty(body).unwrap());
        std::fs::write(path, text).unwrap();
        chmod(path, mode);
    }

    #[test]
    fn the_fallback_writes_each_key_once_into_a_file_only_its_owner_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        let store = FileKeyStore::new(&keys, "this test machine has no keychain");
        let first = open_identity(&store, "alice", None).unwrap();
        assert!(first.created);
        let path = keys.join("alice.json");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&keys), 0o700);
        // The format v1 reads: version, DID and an unpadded base64url seed.
        let body: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(body["version"], 1);
        assert_eq!(body["did"], first.identity.did);
        assert_eq!(body["seed"].as_str().unwrap().len(), 43);
        let names: Vec<String> = std::fs::read_dir(&keys)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["alice.json"], "no temporary file is left behind");

        let again = open_identity(&store, "alice", None).unwrap();
        assert!(!again.created);
        assert_eq!(again.identity.did, first.identity.did);
        assert!(again.custody.plaintext);
        assert_eq!(
            again.custody.why.as_deref(),
            Some("this test machine has no keychain")
        );
    }

    #[test]
    fn a_key_file_that_is_exposed_linked_or_odd_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir(&keys).unwrap();
        let store = FileKeyStore::new(&keys, "test");
        let path = keys.join("alice.json");

        write_key_file(&path, &v1_body(&SEED), 0o640);
        let before = std::fs::read(&path).unwrap();
        let err = open_identity(&store, "alice", None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("can be read by other OS users (mode 640)"),
            "{err}"
        );
        assert_no_key(&err, &SEED);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "nothing is made over it"
        );

        let real = dir.path().join("real.json");
        write_key_file(&real, &v1_body(&SEED), 0o600);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let err = store.load_seed("alice").unwrap_err().to_string();
        assert!(err.contains("is a symbolic link"), "{err}");

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = store.load_seed("alice").unwrap_err().to_string();
        assert!(err.contains("is not a regular file"), "{err}");
        let err = store.delete_seed("alice").unwrap_err().to_string();
        assert!(err.contains("could not be removed"), "{err}");
        assert_eq!(
            store.custody("../escape").location,
            keys.display().to_string()
        );

        let big = keys.join("big.json");
        std::fs::write(&big, vec![b' '; 5000]).unwrap();
        chmod(&big, 0o600);
        let err = store.load_seed("big").unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");

        write_key_file(
            &keys.join("moved.json"),
            &json!({"version": 1, "did": did(&SEED), "movedTo": "macos-keychain (service s, account moved)"}),
            0o600,
        );
        let err = store.load_seed("moved").unwrap_err().to_string();
        assert!(
            err.contains("was moved to macos-keychain") && err.contains("Drop --plaintext-key-dir"),
            "{err}"
        );

        let long = "x".repeat(129);
        for id in ["", ".hidden", "../escape", "a/b", "a\\b", long.as_str()] {
            let err = store.load_seed(id).unwrap_err();
            assert!(
                matches!(&err, KeyStoreError::Backend(m) if m.contains("cannot name a key file")),
                "{id}: {err}"
            );
        }

        let linked = dir.path().join("linked-keys");
        std::os::unix::fs::symlink(&keys, &linked).unwrap();
        let err = FileKeyStore::new(&linked, "test")
            .store_seed("carol", &SEED)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symbolic link"), "{err}");
        assert!(!keys.join("carol.json").exists());
    }

    #[test]
    fn v1s_key_file_is_never_split_from_its_identity() {
        let home = tempfile::tempdir().unwrap();
        let v1 = v1_client_identity_file(home.path());
        assert!(v1.ends_with(".ouro-cli/a2a/client-identity.json"));
        write_key_file(&v1, &v1_body(&SEED), 0o600);

        // The store has none and the file holds a key: no new key, and how to move it.
        let store = MemoryKeyStore::new();
        let err = open_identity(&store, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap_err();
        assert!(
            matches!(&err, KeyStoreError::UnmovedKeyFile { did: d, .. } if *d == did(&SEED)),
            "{err}"
        );
        let message = err.to_string();
        assert!(
            message.contains(&format!(
                "sense-a2a identity --identity-id default --move-key-file {}",
                v1.display()
            )),
            "{message}"
        );
        assert!(store.load_seed(DEFAULT_IDENTITY_ID).unwrap().is_none());

        // A file that cannot be read may still hold the key: no new key either.
        chmod(&v1, 0o644);
        let err = open_identity(&store, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap_err();
        assert!(
            err.to_string().contains("can be read by other OS users"),
            "{err}"
        );
        assert!(store.load_seed(DEFAULT_IDENTITY_ID).unwrap().is_none());
        chmod(&v1, 0o600);

        // The store holds the same key: the identity opens, with a notice to empty the file.
        store.store_seed(DEFAULT_IDENTITY_ID, &SEED).unwrap();
        let opened = open_identity(&store, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap();
        assert_eq!(opened.identity.did, did(&SEED));
        assert_eq!(opened.notices.len(), 1);
        assert!(
            opened.notices[0].contains("plaintext copy")
                && opened.notices[0].contains("--move-key-file"),
            "{}",
            opened.notices[0]
        );

        // The store holds a different key: it is used, and the notice names both.
        let newer = MemoryKeyStore::new();
        newer.store_seed(DEFAULT_IDENTITY_ID, &OTHER).unwrap();
        let opened = open_identity(&newer, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap();
        assert_eq!(opened.identity.did, did(&OTHER));
        assert!(
            opened.notices[0].contains(&did(&SEED)) && opened.notices[0].contains(&did(&OTHER))
        );

        // An unreadable leftover is a notice once the store has the key, not a failure.
        chmod(&v1, 0o644);
        let opened = open_identity(&store, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap();
        assert!(opened.notices[0].contains("could not check an old key file"));

        // v1 moved the key to a store this one is not: no new key, and where the old one went.
        let sealed = "sealed-file (service bot.ouro.a2a, account default)";
        write_key_file(
            &v1,
            &json!({"version": 1, "did": did(&SEED), "movedTo": sealed}),
            0o600,
        );
        let empty = MemoryKeyStore::new();
        let err = open_identity(&empty, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap_err();
        assert!(
            err.to_string().contains(sealed) && err.to_string().contains("no new key was made"),
            "{err}"
        );
        assert!(empty.load_seed(DEFAULT_IDENTITY_ID).unwrap().is_none());

        // No file: a new key, with nothing to report.
        let fresh = tempfile::tempdir().unwrap();
        let opened = open_identity(
            &MemoryKeyStore::new(),
            DEFAULT_IDENTITY_ID,
            Some(&v1_client_identity_file(fresh.path())),
        )
        .unwrap();
        assert!(opened.created && opened.notices.is_empty());
    }

    #[test]
    fn moving_v1s_key_file_keeps_the_identity_and_leaves_no_key_behind() {
        let home = tempfile::tempdir().unwrap();
        let v1 = v1_client_identity_file(home.path());
        write_key_file(&v1, &v1_body(&SEED), 0o600);
        let fake = FakeKeychain::new();
        let store = mac(&fake);

        let moved = move_key_file(&v1, &store, DEFAULT_IDENTITY_ID).unwrap();
        assert_eq!(moved, KeyMove::Moved { did: did(&SEED) });
        assert_eq!(
            *store.load_seed(DEFAULT_IDENTITY_ID).unwrap().unwrap(),
            SEED
        );
        for call in fake.calls() {
            for arg in &call.args {
                assert_no_key(arg, &SEED);
            }
        }

        // The file now only says where the key went, so v1 stops ("has no seed") rather than
        // making a new key, and it keeps its mode.
        let text = std::fs::read_to_string(&v1).unwrap();
        assert_no_key(&text, &SEED);
        let body: Value = serde_json::from_str(&text).unwrap();
        assert!(body.get("seed").is_none());
        assert_eq!(body["did"], did(&SEED));
        assert_eq!(
            body["movedTo"],
            store.custody(DEFAULT_IDENTITY_ID).describe()
        );
        assert!(
            body["note"]
                .as_str()
                .unwrap()
                .contains("no longer holds a key")
        );
        assert_eq!(mode(&v1), 0o600);

        let opened = open_identity(&store, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap();
        assert_eq!(opened.identity.did, did(&SEED));
        assert!(!opened.created && opened.notices.is_empty());

        let err = move_key_file(&v1, &store, DEFAULT_IDENTITY_ID)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already moved"), "{err}");
    }

    #[test]
    fn a_moved_key_its_store_no_longer_has_is_reported_not_replaced() {
        let home = tempfile::tempdir().unwrap();
        let v1 = v1_client_identity_file(home.path());
        write_key_file(&v1, &v1_body(&SEED), 0o600);
        let fake = FakeKeychain::new();
        move_key_file(&v1, &mac(&fake), DEFAULT_IDENTITY_ID).unwrap();

        // The item goes missing: deleted, or out of this session's sight.
        mac(&fake).delete_seed(DEFAULT_IDENTITY_ID).unwrap();
        let err = open_identity(&mac(&fake), DEFAULT_IDENTITY_ID, Some(&v1))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("was moved to macos-keychain") && err.contains("no new key was made"),
            "{err}"
        );
        assert_eq!(fake.writes(), 1, "only the move wrote a key");

        // Another store doesn't get a key of its own either: the identity would silently change its DID.
        let elsewhere =
            OsKeychainKeyStore::with_tool("another.service", KeychainKind::MacOs, fake.clone());
        let err = open_identity(&elsewhere, DEFAULT_IDENTITY_ID, Some(&v1))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no new key was made"), "{err}");
        assert_eq!(fake.writes(), 1, "only the move wrote a key");

        // Deleting the note starts a new identity.
        std::fs::remove_file(&v1).unwrap();
        assert!(
            open_identity(&mac(&fake), DEFAULT_IDENTITY_ID, Some(&v1))
                .unwrap()
                .created
        );
    }

    #[test]
    fn a_key_file_whose_key_is_stored_is_emptied_and_a_different_one_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let same = dir.path().join("same.json");
        write_key_file(&same, &v1_body(&SEED), 0o600);
        let store = MemoryKeyStore::new();
        store.store_seed("alice", &SEED).unwrap();
        assert_eq!(
            move_key_file(&same, &store, "alice").unwrap(),
            KeyMove::AlreadyStored { did: did(&SEED) }
        );
        assert_no_key(&std::fs::read_to_string(&same).unwrap(), &SEED);

        let different = dir.path().join("different.json");
        write_key_file(&different, &v1_body(&OTHER), 0o600);
        let before = std::fs::read(&different).unwrap();
        let err = move_key_file(&different, &store, "alice").unwrap_err();
        assert_eq!(
            err,
            KeyStoreError::KeyConflict {
                path: different.display().to_string(),
                identity_id: "alice".into(),
                store: "memory (this process, identity alice)".into(),
                file_did: did(&OTHER),
                stored_did: did(&SEED),
            }
        );
        assert_eq!(std::fs::read(&different).unwrap(), before);
        assert_eq!(*store.load_seed("alice").unwrap().unwrap(), SEED);
    }

    #[test]
    fn a_key_file_that_is_exposed_damaged_or_missing_is_never_moved() {
        let dir = tempfile::tempdir().unwrap();
        let cases: [(&str, Value, u32, &str); 5] = [
            (
                "exposed.json",
                v1_body(&SEED),
                0o644,
                "can be read by other OS users (mode 644)",
            ),
            (
                "wrong-did.json",
                json!({"version": 1, "did": did(&OTHER), "seed": b64url(&SEED)}),
                0o600,
                "names a DID its seed does not make",
            ),
            (
                "short.json",
                json!({"version": 1, "seed": &b64url(&SEED)[..40]}),
                0o600,
                "not a 32-byte Ed25519 seed",
            ),
            ("empty.json", json!({"version": 1}), 0o600, "holds no seed"),
            (
                "text.json",
                json!("just a string"),
                0o600,
                "is not an A2A identity file",
            ),
        ];
        let store = MemoryKeyStore::new();
        for (name, body, file_mode, says) in cases {
            let path = dir.path().join(name);
            write_key_file(&path, &body, file_mode);
            let before = std::fs::read(&path).unwrap();
            let err = move_key_file(&path, &store, "alice")
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{name}: {err}");
            assert_no_key(&err, &SEED);
            assert_eq!(std::fs::read(&path).unwrap(), before, "{name} was changed");
            assert!(store.load_seed("alice").unwrap().is_none());
        }

        let err = move_key_file(&dir.path().join("missing.json"), &store, "alice")
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");

        // A store that does not keep the key leaves the file as it was.
        let path = dir.path().join("kept.json");
        write_key_file(&path, &v1_body(&SEED), 0o600);
        let before = std::fs::read(&path).unwrap();
        let fake = FakeKeychain::new();
        fake.set_mode(Mode::LoseWrites);
        let err = move_key_file(&path, &mac(&fake), "alice")
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not keep the key"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // The store's own file is not moved into itself.
        let keys = dir.path().join("keys");
        let files = FileKeyStore::new(&keys, "test");
        files.store_seed("alice", &SEED).unwrap();
        let own = keys.join("alice.json");
        let err = move_key_file(&own, &files, "alice")
            .unwrap_err()
            .to_string();
        assert!(err.contains("already kept"), "{err}");
        assert_eq!(*files.load_seed("alice").unwrap().unwrap(), SEED);
    }

    #[test]
    fn no_move_message_notice_or_moved_file_carries_key_material() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client-identity.json");
        write_key_file(&path, &v1_body(&SEED), 0o600);
        let mut said: Vec<String> = Vec::new();

        let other = MemoryKeyStore::new();
        other.store_seed("alice", &OTHER).unwrap();
        for err in [
            move_key_file(&path, &other, "alice").unwrap_err(),
            open_identity(&MemoryKeyStore::new(), "alice", Some(&path)).unwrap_err(),
        ] {
            said.push(err.to_string());
            said.push(format!("{err:?}"));
        }
        let same = MemoryKeyStore::new();
        same.store_seed("alice", &SEED).unwrap();
        said.push(format!(
            "{:?}",
            open_identity(&same, "alice", Some(&path)).unwrap()
        ));
        said.push(format!(
            "{:?}",
            open_identity(&other, "alice", Some(&path)).unwrap()
        ));
        move_key_file(&path, &same, "alice").unwrap();
        said.push(std::fs::read_to_string(&path).unwrap());

        for text in &said {
            assert_no_key(text, &SEED);
        }
    }

    #[test]
    fn the_real_tool_runner_feeds_stdin_and_reports_how_the_tool_exited() {
        let tool = SystemKeychainTool;
        let out = tool
            .run(
                "/bin/sh",
                &["-c", "cat; echo oops >&2; exit 3"],
                Some(b"synthetic input"),
            )
            .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout.as_slice(), b"synthetic input");
        assert_eq!(out.stderr, b"oops\n");

        // A tool that exits without reading its input still reports how it exited.
        let input = vec![b'x'; 1 << 20];
        let out = tool
            .run("/bin/sh", &["-c", "exit 7"], Some(&input))
            .unwrap();
        assert_eq!(out.code, Some(7));

        // With no input the tool reads an empty stdin; a signal leaves no exit code.
        let out = tool.run("/bin/sh", &["-c", "cat"], None).unwrap();
        assert_eq!((out.code, out.stdout.len()), (Some(0), 0));
        let out = tool.run("/bin/sh", &["-c", "kill -9 $$"], None).unwrap();
        assert_eq!(out.code, None);

        let err = tool
            .run("/nonexistent/keychain-tool", &[], None)
            .err()
            .unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// True when this process can write a file its mode forbids, as root can.
    fn modes_are_bypassed(path: &Path) -> bool {
        std::fs::OpenOptions::new().write(true).open(path).is_ok()
    }

    #[test]
    fn a_key_file_that_cannot_be_emptied_or_opened_keeps_its_key_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client-identity.json");
        write_key_file(&path, &v1_body(&SEED), 0o400);
        if modes_are_bypassed(&path) {
            return; // Running as root: file modes do not stop this process.
        }
        let before = std::fs::read(&path).unwrap();
        let store = MemoryKeyStore::new();
        let err = move_key_file(&path, &store, "alice")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("could not be emptied") && err.contains("delete the file by hand"),
            "{err}"
        );
        assert_no_key(&err, &SEED);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(*store.load_seed("alice").unwrap().unwrap(), SEED);
        // The copy left behind is reported each time the identity opens.
        let opened = open_identity(&store, "alice", Some(&path)).unwrap();
        assert!(
            opened.notices[0].contains("plaintext copy"),
            "{}",
            opened.notices[0]
        );

        // A key file that cannot be opened may still hold the key, so no key is made.
        chmod(&path, 0o000);
        let err = open_identity(&MemoryKeyStore::new(), "alice", Some(&path))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("cannot be opened (permission denied)"),
            "{err}"
        );
    }

    #[test]
    fn a_failed_move_leaves_the_file_as_it_was_and_a_move_can_land_in_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = v1_client_identity_file(dir.path());
        write_key_file(&v1, &v1_body(&SEED), 0o600);
        let before = std::fs::read(&v1).unwrap();

        // A keychain that refuses the write.
        let fake = FakeKeychain::new();
        fake.set_mode(Mode::WritesFail(Some(51), ""));
        let err = move_key_file(&v1, &mac(&fake), DEFAULT_IDENTITY_ID).unwrap_err();
        assert!(
            matches!(&err, KeyStoreError::Backend(m) if m.contains("write failed")),
            "{err}"
        );
        // Another process keeping a different key first.
        let racing = Racing {
            inner: MemoryKeyStore::new(),
            raced: AtomicBool::new(false),
        };
        let err = move_key_file(&v1, &racing, DEFAULT_IDENTITY_ID).unwrap_err();
        assert!(
            matches!(&err, KeyStoreError::KeyConflict { stored_did, .. } if *stored_did == did(&OTHER)),
            "{err}"
        );
        assert_eq!(std::fs::read(&v1).unwrap(), before);

        // Where there is no keychain, the key moves into the --plaintext-key-dir store.
        let keys = dir.path().join("keys");
        let files = FileKeyStore::new(&keys, "this test machine has no keychain");
        assert_eq!(
            move_key_file(&v1, &files, DEFAULT_IDENTITY_ID).unwrap(),
            KeyMove::Moved { did: did(&SEED) }
        );
        let kept = keys.join("default.json");
        assert_eq!(mode(&kept), 0o600);
        let body: Value = serde_json::from_slice(&std::fs::read(&v1).unwrap()).unwrap();
        assert_eq!(
            body["movedTo"],
            format!("plaintext-file ({})", kept.display())
        );
        let opened = open_identity(&files, DEFAULT_IDENTITY_ID, Some(&v1)).unwrap();
        assert_eq!(opened.identity.did, did(&SEED));
        assert!(opened.custody.plaintext && opened.notices.is_empty());
    }

    #[test]
    fn the_binary_will_not_move_an_exposed_or_damaged_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let exposed = dir.path().join("exposed.json");
        write_key_file(&exposed, &v1_body(&SEED), 0o644);
        let damaged = dir.path().join("damaged.json");
        write_key_file(
            &damaged,
            &json!({"version": 1, "did": did(&OTHER), "seed": b64url(&SEED)}),
            0o600,
        );
        for (path, says) in [
            (&exposed, "can be read by other OS users (mode 644)"),
            (&damaged, "names a DID its seed does not make"),
        ] {
            let before = std::fs::read(path).unwrap();
            let (code, out, err) = sense_a2a(&[
                "identity",
                "--keychain-service",
                SERVICE,
                "--move-key-file",
                path.to_str().unwrap(),
            ]);
            assert_eq!(code, Some(2));
            assert!(out.is_empty());
            assert!(err.contains(says), "{err}");
            assert_no_key(&err, &SEED);
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }
}
