//! Where a Linux machine keeps a provider credential: the Secret Service, or, where none answers
//! (a server, a small install, WSL), a file sealed to this machine and user. Never plaintext.
//!
//! A sealed copy exists only while the keyring has refused the newest write, so it is read first:
//! an older credential left in a keyring that comes back can't win over it.

use ouro_core::macos_keychain::SAVE_WAIT;
use ouro_core::ouro_cli::{output_by, output_fed_until};
use ouro_vault::{LocalStore, Slot, StoreKind};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;
use zeroize::Zeroizing;

pub(crate) struct LinuxKeyring {
    tool: PathBuf,
    /// `None` when this process has no home folder to keep a sealed file in.
    sealed: Option<LocalStore>,
}

fn slot(service: &str, account: &str) -> Slot {
    Slot {
        service: service.into(),
        account: account.into(),
        id: format!("{service}:{account}"),
        noun: "provider credential",
        label: "Ouroboros Provider Credential".into(),
        reseal: "store the credential again here with `ouro-v2 auth`, or, if the agent hasn't been made yet, delete that file",
    }
}

impl LinuxKeyring {
    pub(crate) fn of_this_machine() -> Self {
        Self::at("secret-tool".into(), std::env::home_dir())
    }

    fn at(tool: PathBuf, home: Option<PathBuf>) -> Self {
        let sealed = home.map(|home| LocalStore {
            kind: StoreKind::SealedFile,
            home,
        });
        Self { tool, sealed }
    }

    pub(crate) fn is_sealed(&self, service: &str, account: &str) -> bool {
        self.sealed
            .as_ref()
            .is_some_and(|store| store.has_file(&slot(service, account)))
    }

    pub(crate) fn get(
        &self,
        service: &str,
        account: &str,
        deadline: Option<Instant>,
    ) -> Result<Option<String>, String> {
        if let Some(store) = &self.sealed
            && let Some(secret) = store
                .read(&slot(service, account))
                .map_err(|e| e.to_string())?
        {
            return Ok(Some(secret.to_string()));
        }
        let mut lookup = Command::new(&self.tool);
        lookup.args(["lookup", "service", service, "account", account]);
        let out = match output_by(&mut lookup, deadline) {
            Ok(out) => out,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("linux secret-tool unavailable: {e}")),
        };
        if !out.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!text.is_empty()).then_some(text))
    }

    pub(crate) fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.keep(service, account, secret, true)
    }

    /// Keeps a copy of what the agent's vault holds. The vault can be read again, so this starts no
    /// sealed file; one that is already here is replaced, because it would be read first.
    pub(crate) fn set_copy(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), String> {
        self.keep(service, account, secret, self.is_sealed(service, account))
    }

    fn keep(
        &self,
        service: &str,
        account: &str,
        secret: &str,
        may_seal: bool,
    ) -> Result<(), String> {
        let Err(refused) = self.write_keyring(service, account, secret) else {
            return self.drop_sealed(service, account);
        };
        let Some(store) = self.sealed.as_ref().filter(|_| may_seal) else {
            return Err(refused);
        };
        store.write(&slot(service, account), secret).map_err(|e| {
            format!(
                "{refused}, and it couldn't be sealed to this machine instead ({e}). Install a keyring (gnome-keyring and libsecret-tools), or give this machine an /etc/machine-id"
            )
        })
    }

    fn write_keyring(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        let slot = slot(service, account);
        let mut store = Command::new(&self.tool);
        store.args(["store", "--label", &slot.label]);
        store.args(["service", service, "account", account]);
        let until = Instant::now() + SAVE_WAIT;
        let input = Zeroizing::new(secret.as_bytes().to_vec());
        match output_fed_until(&mut store, Some(input), &|| Instant::now() >= until) {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => {
                let why = String::from_utf8_lossy(&out.stderr);
                let why = why.trim().trim_end_matches('.');
                let why = if why.is_empty() {
                    "no reason given"
                } else {
                    why
                };
                Err(format!("the Linux keyring refused it: {why}"))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Err("this machine has no Linux keyring (`secret-tool` isn't installed)".into())
            }
            Err(e) if e.kind() == ErrorKind::TimedOut => {
                Err("the Linux keyring didn't answer".into())
            }
            Err(e) => Err(format!("the Linux keyring couldn't be asked: {e}")),
        }
    }

    /// Removes the sealed copy, which would otherwise be read before the keyring.
    fn drop_sealed(&self, service: &str, account: &str) -> Result<(), String> {
        match &self.sealed {
            Some(store) => store
                .remove_file(&slot(service, account))
                .map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    pub(crate) fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        let mut clear = Command::new(&self.tool);
        clear.args(["clear", "service", service, "account", account]);
        let cleared = output_by(&mut clear, Some(Instant::now() + SAVE_WAIT));
        self.drop_sealed(service, account)?;
        let why = match cleared {
            Ok(out) if out.status.success() => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            // With nothing to say, it had no such item.
            Ok(out) if out.stderr.trim_ascii().is_empty() => return Ok(()),
            Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_string(),
            Err(e) => e.to_string(),
        };
        Err(format!(
            "no copy is left in a file, but the Linux keyring couldn't be asked to remove one it may hold from before ({why}). If this machine never had a working keyring, nothing is left"
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    impl crate::credentials::KeychainBackend for LinuxKeyring {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            self.get(service, account, None)
        }

        fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
            self.set(service, account, secret)
        }

        fn delete(&self, service: &str, account: &str) -> Result<(), String> {
            self.delete(service, account)
        }

        fn is_sealed(&self, service: &str, account: &str) -> bool {
            self.is_sealed(service, account)
        }

        fn backend_name(&self) -> &'static str {
            "linux-secret-service"
        }
    }

    const SERVICE: &str = "ouroboros-v2.ada";
    const ACCOUNT: &str = "providers/anthropic";

    /// A `secret-tool` that keeps one item in a file, and refuses to store while `refuse` exists.
    fn keyring(dir: &Path) -> LinuxKeyring {
        let tool = dir.join("secret-tool");
        let held = dir.join("held");
        let refuse = dir.join("refuse");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\nstore) [ -e '{1}' ] && {{ echo 'Cannot autolaunch D-Bus' >&2; exit 1; }}; cat > '{0}';;\nlookup) [ -e '{0}' ] && cat '{0}';;\nclear) [ -e '{1}' ] && {{ echo 'Cannot autolaunch D-Bus' >&2; exit 1; }}; rm -f '{0}';;\nesac\n",
            held.display(),
            refuse.display()
        );
        // Written by a child: a file this process has open for writing can be inherited by another
        // test's child, and Linux then refuses to run it.
        let made = Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(&tool)
            .arg(script)
            .status()
            .unwrap();
        assert!(made.success());
        LinuxKeyring::at(tool, Some(dir.join("home")))
    }

    fn none(dir: &Path) -> LinuxKeyring {
        LinuxKeyring::at(dir.join("not-installed"), Some(dir.join("home")))
    }

    fn sealed_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir.join("home/.ouro-cli/vault-unlock-sealed"))
            .map(|all| all.map(|one| one.unwrap().path()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_machine_with_no_keyring_keeps_the_key_sealed_and_finds_it_again() {
        let dir = tempfile::tempdir().unwrap();
        none(dir.path())
            .set(SERVICE, ACCOUNT, "sk-made-up")
            .unwrap();

        let files = sealed_files(dir.path());
        assert_eq!(files.len(), 1);
        let text = std::fs::read_to_string(&files[0]).unwrap();
        assert!(!text.contains("sk-made-up"), "{text}");
        let mode = std::fs::metadata(&files[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let later = none(dir.path());
        assert!(later.is_sealed(SERVICE, ACCOUNT));
        let found = later.get(SERVICE, ACCOUNT, None).unwrap();
        assert_eq!(found.as_deref(), Some("sk-made-up"));
        assert_eq!(later.get("ouroboros-v2.bob", ACCOUNT, None), Ok(None));

        later.delete(SERVICE, ACCOUNT).unwrap();
        assert!(sealed_files(dir.path()).is_empty());
        assert_eq!(later.get(SERVICE, ACCOUNT, None), Ok(None));
    }

    #[test]
    fn a_keyring_that_answers_is_the_only_place() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        keyring.set(SERVICE, ACCOUNT, "sk-one").unwrap();
        assert!(sealed_files(dir.path()).is_empty());
        assert!(!keyring.is_sealed(SERVICE, ACCOUNT));
        let found = keyring.get(SERVICE, ACCOUNT, None).unwrap();
        assert_eq!(found.as_deref(), Some("sk-one"));
    }

    #[test]
    fn the_newest_key_wins_when_a_keyring_goes_away_and_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        let found = || keyring.get(SERVICE, ACCOUNT, None).unwrap().unwrap();
        keyring.set(SERVICE, ACCOUNT, "sk-old").unwrap();

        std::fs::write(dir.path().join("refuse"), "").unwrap();
        keyring.set(SERVICE, ACCOUNT, "sk-new").unwrap();
        assert_eq!(found(), "sk-new");

        std::fs::remove_file(dir.path().join("refuse")).unwrap();
        assert_eq!(found(), "sk-new");
        keyring.set(SERVICE, ACCOUNT, "sk-newest").unwrap();
        assert!(sealed_files(dir.path()).is_empty());
        assert_eq!(found(), "sk-newest");
    }

    #[test]
    fn a_sealed_key_that_cannot_be_opened_is_not_replaced_by_an_older_one() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        keyring.set(SERVICE, ACCOUNT, "sk-old").unwrap();
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        keyring.set(SERVICE, ACCOUNT, "sk-new").unwrap();
        std::fs::write(&sealed_files(dir.path())[0], "{}").unwrap();
        let why = keyring.get(SERVICE, ACCOUNT, None).unwrap_err();
        assert!(why.contains("ouro-v2 auth"), "{why}");
        // `ouro-v2 hatch` stops on this before there is an agent to run `auth` for.
        let file = sealed_files(dir.path()).remove(0);
        assert!(why.contains(file.to_str().unwrap()), "{why}");
        assert!(why.contains("delete that file"), "{why}");
    }

    #[test]
    fn the_vaults_copy_starts_no_sealed_file_but_replaces_one() {
        let dir = tempfile::tempdir().unwrap();
        let machine = none(dir.path());
        let why = machine.set_copy(SERVICE, ACCOUNT, "sk-vault").unwrap_err();
        assert!(why.contains("no Linux keyring"), "{why}");
        assert!(sealed_files(dir.path()).is_empty());

        machine.set(SERVICE, ACCOUNT, "sk-typed").unwrap();
        machine.set_copy(SERVICE, ACCOUNT, "sk-vault").unwrap();
        let found = machine.get(SERVICE, ACCOUNT, None).unwrap();
        assert_eq!(found.as_deref(), Some("sk-vault"));
    }

    #[test]
    fn an_older_key_in_a_keyring_that_does_not_answer_is_not_called_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        keyring.set(SERVICE, ACCOUNT, "sk-old").unwrap();
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        keyring.set(SERVICE, ACCOUNT, "sk-new").unwrap();

        let why = keyring.delete(SERVICE, ACCOUNT).unwrap_err();
        assert!(why.contains("Cannot autolaunch D-Bus"), "{why}");
        assert!(sealed_files(dir.path()).is_empty());

        std::fs::remove_file(dir.path().join("refuse")).unwrap();
        keyring.delete(SERVICE, ACCOUNT).unwrap();
        assert_eq!(keyring.get(SERVICE, ACCOUNT, None), Ok(None));
    }

    #[test]
    fn a_keyring_that_refuses_everything_does_not_stop_a_machine_that_can_seal() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        let place = crate::credentials::can_keep(&keyring);
        assert_eq!(place, Ok(crate::credentials::CredentialSource::SealedFile));
        assert!(sealed_files(dir.path()).is_empty());
    }

    #[test]
    fn a_failed_removal_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let machine = none(dir.path());
        machine.set(SERVICE, ACCOUNT, "sk-made-up").unwrap();
        // A folder in the file's place can't be removed as a file, whoever runs the test.
        let file = sealed_files(dir.path()).remove(0);
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(machine.delete(SERVICE, ACCOUNT).is_err());
    }

    #[test]
    fn nowhere_to_keep_it_says_what_to_do_without_the_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("home"), "not a folder").unwrap();
        let why = none(dir.path())
            .set(SERVICE, ACCOUNT, "sk-made-up")
            .unwrap_err();
        assert!(why.contains("gnome-keyring"), "{why}");
        assert!(!why.contains("sk-made-up"), "{why}");
    }
}
