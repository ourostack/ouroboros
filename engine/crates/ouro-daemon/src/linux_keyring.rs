//! Where a Linux machine keeps a provider credential: the Secret Service, or, where none answers
//! (a server, a small install, WSL), a file sealed to this machine and user. Never plaintext.
//!
//! A sealed copy exists only while the keyring has refused the newest write, so it is read first:
//! an older credential left in a keyring that comes back can't win over it.

use crate::credentials::Unseen;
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

/// Whether the keyring has an item, locked or not.
#[derive(Debug, PartialEq, Eq)]
enum Held {
    No,
    Yes,
    Slow,
    Unknown(String),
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
        // A machine whose keyring never works must still reach its vault, so a failure isn't an error
        // here. `held` tells the two apart before a write or a delete relies on it.
        if !out.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!text.is_empty()).then_some(text))
    }

    pub(crate) fn set(&self, service: &str, account: &str, secret: &str) -> Result<(), String> {
        self.keep(service, account, secret, true)
    }

    /// Puts back a copy of what the agent's vault holds, on a machine that holds none. The vault can
    /// be read again, so this starts no sealed file. A keyring that failed the lookup may hold a
    /// newer credential, so it is asked again first.
    pub(crate) fn set_copy(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), String> {
        let sealed = self.is_sealed(service, account);
        if !sealed && self.held(service, account) != Held::No {
            return Err("the Linux keyring may hold a newer credential".into());
        }
        self.keep(service, account, secret, sealed)
    }

    /// Takes the vault's credential in place of the one here. It is sealed when the keyring refuses
    /// it but may hold an older one, which would win once that keyring answers again.
    pub(crate) fn replace_with_copy(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), String> {
        let may_seal = !self.surely_holds_none(service, account);
        self.keep(service, account, secret, may_seal)
    }

    pub(crate) fn surely_holds_none(&self, service: &str, account: &str) -> bool {
        !self.is_sealed(service, account) && self.held(service, account) == Held::No
    }

    pub(crate) fn unseen(&self, service: &str, account: &str, deadline: Instant) -> Option<Unseen> {
        if self.is_sealed(service, account) {
            return None;
        }
        match self.held_before(service, account, deadline) {
            Held::No => None,
            Held::Yes => Some(Unseen::Locked),
            Held::Slow => Some(Unseen::Slow),
            Held::Unknown(why) => Some(Unseen::NoAnswer(why)),
        }
    }

    /// `lookup` and `clear` say nothing about a locked item, just as for one that isn't there.
    /// `search` lists it, without asking anyone to unlock it.
    fn held(&self, service: &str, account: &str) -> Held {
        self.held_before(service, account, Instant::now() + SAVE_WAIT)
    }

    fn held_before(&self, service: &str, account: &str, deadline: Instant) -> Held {
        let mut search = Command::new(&self.tool);
        search.args(["search", "--all", "service", service, "account", account]);
        match output_by(&mut search, Some(deadline)) {
            Ok(out) => {
                // An unlocked item is listed with its secret.
                let listed = Zeroizing::new(out.stdout);
                if !out.status.success() {
                    Held::Unknown(String::from_utf8_lossy(&out.stderr).trim().to_string())
                } else if listed.trim_ascii().is_empty() {
                    Held::No
                } else {
                    Held::Yes
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Held::No,
            Err(e) if e.kind() == ErrorKind::TimedOut => Held::Slow,
            Err(e) => Held::Unknown(e.to_string()),
        }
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
        let was_sealed = self.is_sealed(service, account);
        let cleared = output_by(&mut clear, Some(Instant::now() + SAVE_WAIT));
        self.drop_sealed(service, account)?;
        // With no copy of ours to remove, one may be left from when the tool was installed.
        if !was_sealed && matches!(&cleared, Err(e) if e.kind() == ErrorKind::NotFound) {
            return Err(
                "the keychain's tool didn't start: `secret-tool` isn't installed, so a keyring can't be asked about a copy it may hold from before. If this machine never had a working keyring, nothing is left"
                    .into(),
            );
        }
        match self.held(service, account) {
            Held::No => Ok(()),
            Held::Yes => Err(
                "no copy is left in a file, but the Linux keyring still holds one, and may be locked. Unlock the keyring, then delete the credential again"
                    .into(),
            ),
            Held::Slow => Err(
                "no copy is left in a file, but the Linux keyring didn't answer in time and may still hold one. Delete the credential again once it answers"
                    .into(),
            ),
            Held::Unknown(why) if why.is_empty() => Err(
                "no copy is left in a file, but the Linux keyring gave no answer about one it may still hold, and may be locked. Delete the credential again once it answers"
                    .into(),
            ),
            Held::Unknown(why) => Err(format!(
                "no copy is left in a file, but the Linux keyring couldn't be asked to remove one it may hold from before ({why}). If this machine never had a working keyring, nothing is left"
            )),
        }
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

        fn replace_with_copy(
            &self,
            service: &str,
            account: &str,
            secret: &str,
        ) -> Result<(), String> {
            self.replace_with_copy(service, account, secret)
        }

        fn surely_holds_none(&self, service: &str, account: &str) -> bool {
            self.surely_holds_none(service, account)
        }

        fn unseen(&self, service: &str, account: &str, deadline: Instant) -> Option<Unseen> {
            self.unseen(service, account, deadline)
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

    /// A `secret-tool` that keeps one item in a file. While `refuse` exists it has no D-Bus, and
    /// while `locked` exists it answers as gnome-keyring does when locked. While `slow` exists it
    /// doesn't answer in time.
    fn keyring(dir: &Path) -> LinuxKeyring {
        let tool = dir.join("secret-tool");
        let held = dir.join("held");
        let refuse = dir.join("refuse");
        let locked = dir.join("locked");
        let slow = dir.join("slow");
        let script = format!(
            r#"#!/bin/sh
[ -e '{slow}' ] && exec sleep 5
[ -e '{refuse}' ] && {{ echo 'Cannot autolaunch D-Bus' >&2; exit 1; }}
if [ -e '{locked}' ]; then
  case "$1" in
    store) echo 'Cannot create an item in a locked collection' >&2; exit 1;;
    search) [ -e '{held}' ] && echo '[/1]'; exit 0;;
    *) exit 1;;
  esac
fi
case "$1" in
  store) cat > '{held}';;
  lookup) [ -e '{held}' ] && cat '{held}';;
  search) [ -e '{held}' ] && {{ echo '[/1]'; cat '{held}'; }}; exit 0;;
  clear) [ -e '{held}' ] && rm '{held}';;
esac
"#,
            held = held.display(),
            refuse = refuse.display(),
            locked = locked.display(),
            slow = slow.display()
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
    fn the_vaults_key_taken_while_the_keyring_is_away_still_wins_when_it_returns() {
        for away in ["refuse", "locked"] {
            let dir = tempfile::tempdir().unwrap();
            let keyring = keyring(dir.path());
            keyring.set(SERVICE, ACCOUNT, "sk-old").unwrap();
            let away = dir.path().join(away);
            std::fs::write(&away, "").unwrap();
            keyring
                .replace_with_copy(SERVICE, ACCOUNT, "sk-vault")
                .unwrap();
            std::fs::remove_file(&away).unwrap();
            let found = keyring.get(SERVICE, ACCOUNT, None).unwrap();
            assert_eq!(found.as_deref(), Some("sk-vault"), "{}", away.display());
        }

        let bare = tempfile::tempdir().unwrap();
        let machine = none(bare.path());
        assert!(
            machine
                .replace_with_copy(SERVICE, ACCOUNT, "sk-vault")
                .is_err()
        );
        assert!(machine.surely_holds_none(SERVICE, ACCOUNT));
        assert!(sealed_files(bare.path()).is_empty());
    }

    #[test]
    fn the_vaults_key_takes_the_place_of_one_the_keyring_did_not_show_only_when_asked() {
        for away in ["refuse", "locked"] {
            let dir = tempfile::tempdir().unwrap();
            let kept = std::sync::Arc::new(keyring(dir.path()));
            kept.set(SERVICE, ACCOUNT, "sk-newer").unwrap();
            let away = dir.path().join(away);
            std::fs::write(&away, "").unwrap();
            let redactor = std::sync::Arc::new(ouro_core::redact::SecretRedactor::new());
            let manager = crate::credentials::CredentialManager::new("ada", redactor)
                .with_keychain(kept.clone())
                .with_provider_vault(std::sync::Arc::new(|_: &str| {
                    Ok(Some("sk-vault".to_string().into()))
                }));
            let take = |replace| manager.store_from_provider_vault("anthropic", replace);

            if away.ends_with("locked") {
                let refused = take(false).unwrap_err().to_string();
                assert!(refused.contains("--replace"), "{refused}");
            } else {
                // A host whose keyring never works must still be able to refresh from its vault.
                let source = take(false).unwrap();
                assert_eq!(source, crate::credentials::CredentialSource::Vault);
                let said = manager.vault_instead().remove(0);
                assert!(said.only_maybe && said.why.contains("D-Bus"), "{said:?}");
            }
            assert!(sealed_files(dir.path()).is_empty());
            std::fs::remove_file(&away).unwrap();
            let found = kept.get(SERVICE, ACCOUNT, None).unwrap();
            assert_eq!(found.as_deref(), Some("sk-newer"), "{}", away.display());
            std::fs::write(&away, "").unwrap();

            take(true).unwrap();
            std::fs::remove_file(&away).unwrap();
            let found = kept.get(SERVICE, ACCOUNT, None).unwrap();
            assert_eq!(found.as_deref(), Some("sk-vault"), "{}", away.display());
        }
    }

    /// `keyring` as an agent uses it, with `sk-vault` in the agent's vault.
    fn agent(keyring: LinuxKeyring) -> crate::credentials::CredentialManager {
        let redactor = std::sync::Arc::new(ouro_core::redact::SecretRedactor::new());
        crate::credentials::CredentialManager::new("ada", redactor)
            .with_keychain(std::sync::Arc::new(keyring))
            .with_provider_vault(std::sync::Arc::new(|_: &str| {
                Ok(Some("sk-vault".to_string().into()))
            }))
    }

    #[test]
    fn a_key_used_from_the_vault_in_place_of_an_unread_one_is_said_until_it_is_replaced() {
        for away in ["refuse", "locked"] {
            let dir = tempfile::tempdir().unwrap();
            let kept = keyring(dir.path());
            kept.set(SERVICE, ACCOUNT, "sk-newer").unwrap();
            let away = dir.path().join(away);
            std::fs::write(&away, "").unwrap();
            let agent = agent(kept);
            let used = || {
                let found = agent.resolve("anthropic", &Default::default()).unwrap();
                found.secret.to_string()
            };
            // It still starts.
            assert_eq!(used(), "sk-vault");
            let said = agent.status("anthropic", false).vault_instead.unwrap();
            assert_eq!(said.only_maybe, away.ends_with("refuse"), "{said:?}");
            assert!(
                !said.why.is_empty() && !said.why.contains("sk-"),
                "{said:?}"
            );

            // The one in memory stays in use once the keyring answers, so it is still said.
            std::fs::remove_file(&away).unwrap();
            assert_eq!(used(), "sk-vault");
            assert_eq!(agent.vault_instead(), [said]);
            agent.forget("anthropic");
            assert_eq!(used(), "sk-newer");
            assert_eq!(agent.vault_instead(), []);
        }

        let bare = tempfile::tempdir().unwrap();
        let agent = agent(none(bare.path()));
        agent.resolve("anthropic", &Default::default()).unwrap();
        assert_eq!(agent.vault_instead(), [], "nothing here could hold one");
    }

    #[test]
    fn a_waiting_turn_leaves_the_vault_alone_while_a_locked_keyring_holds_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let kept = keyring(dir.path());
        kept.set(SERVICE, ACCOUNT, "sk-newer").unwrap();
        let agent = agent(kept);
        let look = || agent.read_kept("anthropic", crate::providers::LOOK_AGAIN);

        let away = dir.path().join("locked");
        std::fs::write(&away, "").unwrap();
        let why = look().unwrap_err().to_string();
        assert!(why.contains("locked"), "{why}");
        std::fs::remove_file(&away).unwrap();
        assert_eq!(look().unwrap().unwrap().secret.as_str(), "sk-newer");

        // A host whose keyring can't be asked has only its vault.
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        assert!(look().unwrap().is_none());
        std::fs::remove_file(dir.path().join("refuse")).unwrap();
        std::fs::remove_file(dir.path().join("held")).unwrap();
        std::fs::write(&away, "").unwrap();
        assert!(look().unwrap().is_none(), "a locked keyring without one");
    }

    #[test]
    fn a_turn_refused_the_vaults_key_takes_its_repair_from_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let kept = keyring(dir.path());
        kept.set(SERVICE, ACCOUNT, "sk-here").unwrap();
        std::fs::write(dir.path().join("locked"), "").unwrap();
        let agent = agent(kept);
        let used = agent.resolve("anthropic", &Default::default()).unwrap();
        assert_eq!(used.secret.as_str(), "sk-vault");
        let look = || agent.read_kept("anthropic", crate::providers::LOOK_AGAIN);
        assert!(look().unwrap().is_none(), "the retry goes on to the vault");
        assert_eq!(agent.vault_instead().len(), 1);
        std::fs::remove_file(dir.path().join("locked")).unwrap();
        assert_eq!(look().unwrap().unwrap().secret.as_str(), "sk-here");
    }

    #[test]
    fn a_keyring_that_does_not_answer_in_time_may_hold_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let kept = keyring(dir.path());
        std::fs::write(dir.path().join("slow"), "").unwrap();
        let soon = Instant::now() + std::time::Duration::from_millis(200);
        assert_eq!(kept.unseen(SERVICE, ACCOUNT, soon), Some(Unseen::Slow));
    }

    #[test]
    fn a_key_that_can_be_kept_nowhere_here_is_used_from_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("home"), "not a folder").unwrap();
        let kept = keyring(dir.path());
        std::fs::write(dir.path().join("refuse"), "").unwrap();
        let agent = agent(kept);
        let source = agent.store_from_provider_vault("anthropic", true).unwrap();
        assert_eq!(source, crate::credentials::CredentialSource::Vault);
        assert_eq!(agent.vault_instead().len(), 1);

        // One the keyring is known to hold would win once it is unlocked.
        std::fs::write(dir.path().join("held"), "sk-old").unwrap();
        std::fs::write(dir.path().join("locked"), "").unwrap();
        std::fs::remove_file(dir.path().join("refuse")).unwrap();
        assert!(agent.store_from_provider_vault("anthropic", true).is_err());
    }

    #[test]
    fn a_copy_put_back_never_replaces_a_key_the_keyring_did_not_show() {
        for away in ["refuse", "locked"] {
            let dir = tempfile::tempdir().unwrap();
            let keyring = keyring(dir.path());
            keyring.set(SERVICE, ACCOUNT, "sk-newer").unwrap();
            let away = dir.path().join(away);
            std::fs::write(&away, "").unwrap();
            assert_eq!(keyring.get(SERVICE, ACCOUNT, None), Ok(None));
            assert!(keyring.set_copy(SERVICE, ACCOUNT, "sk-vault").is_err());
            assert!(sealed_files(dir.path()).is_empty());

            std::fs::remove_file(&away).unwrap();
            assert!(keyring.set_copy(SERVICE, ACCOUNT, "sk-vault").is_err());
            let found = keyring.get(SERVICE, ACCOUNT, None).unwrap();
            assert_eq!(found.as_deref(), Some("sk-newer"));

            keyring.delete(SERVICE, ACCOUNT).unwrap();
            keyring.set_copy(SERVICE, ACCOUNT, "sk-vault").unwrap();
            let found = keyring.get(SERVICE, ACCOUNT, None).unwrap();
            assert_eq!(found.as_deref(), Some("sk-vault"));
        }
    }

    #[test]
    fn a_key_in_a_locked_keyring_is_not_called_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = keyring(dir.path());
        std::fs::write(dir.path().join("locked"), "").unwrap();
        keyring.delete(SERVICE, ACCOUNT).unwrap();

        std::fs::write(dir.path().join("held"), "sk-old").unwrap();
        let why = keyring.delete(SERVICE, ACCOUNT).unwrap_err();
        assert!(why.contains("Unlock the keyring"), "{why}");
        assert!(!why.contains("sk-old"), "{why}");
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
