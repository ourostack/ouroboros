//! Sign-ins the agent's tools keep in the macOS login keychain, such as `gh`'s, with a copy in the
//! agent's vault. macOS can set that keychain aside at a restart and start an empty one; this puts
//! them back.
//!
//! A sign-in that is gone isn't always lost: somebody may have signed out. So this leaves a mark in
//! the keychain for each one it has seen there, and puts back only one whose mark is gone too.

use crate::AgentVault;
use crate::client::Items;
use crate::error::VaultError;
use crate::items::item_in;
use crate::local::{Ran, StoreKind};
use crate::local::{Secret, TOOL_WAIT, absent, keychain_failed, quoted, run};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;
use zeroize::Zeroizing;

/// The service of the marks. One says that the agent has seen this sign-in in this keychain.
const MARK: &str = "ouro.sign-ins";

/// `security -i` cuts a line off at 4096 bytes (seen on macos-latest by lane keychain-refill,
/// 2026-12-24), its end included.
const LONGEST_LINE: usize = 4095;

/// One generic password in the login keychain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub service: String,
    pub account: String,
}

impl SignIn {
    /// Those `vault.keychain` in the bundle's `agent.json` lists.
    pub fn listed(bundle: &Path) -> Vec<Self> {
        let config = std::fs::read_to_string(bundle.join("agent.json")).unwrap_or_default();
        let config: serde_json::Value = serde_json::from_str(&config).unwrap_or_default();
        let listed = config["vault"]["keychain"].as_array().into_iter().flatten();
        listed
            .filter_map(|one| {
                Some(Self {
                    service: one["service"].as_str().filter(|s| !s.is_empty())?.into(),
                    account: one["account"].as_str().unwrap_or_default().into(),
                })
            })
            .collect()
    }

    /// Each machine has its own copy: a tool may change its token as it uses it, and another
    /// machine's would then be stale.
    fn copy_name(&self, machine: &str) -> String {
        let Self { service, account } = self;
        format!("runtime/machines/{machine}/keychain/{service}/{account}")
    }

    fn read(&self) -> Result<Option<Secret>, VaultError> {
        // `-w` prints some secrets as hex without saying so; `-g` says which it did.
        let ran = self.find(&["-g"]);
        if absent(StoreKind::MacosKeychain, ran.status, &ran.detail) {
            return Ok(None);
        }
        if ran.status != Some(0) {
            return Err(self.failed("read", &ran));
        }
        let said = Zeroizing::new(ran.detail);
        let secret = said.lines().find_map(|l| l.strip_prefix("password: "));
        secret
            .and_then(shown)
            .map(|secret| Some(secret).filter(|s| !s.is_empty()))
            .ok_or_else(|| VaultError::failed(format!("{}'s sign-in isn't text", self.service)))
    }

    fn find(&self, how: &[&str]) -> Ran {
        let mut c = Command::new("security");
        c.args(["find-generic-password", "-s", &self.service]);
        c.args(["-a", &self.account]).args(how);
        run(c, None, TOOL_WAIT)
    }

    /// The item without its secret, which macOS shows without asking anyone.
    fn attributes(&self) -> Result<Option<Secret>, VaultError> {
        let ran = self.find(&[]);
        match ran.status {
            Some(0) => Ok(Some(ran.said)),
            _ if absent(StoreKind::MacosKeychain, ran.status, &ran.detail) => Ok(None),
            _ => Err(self.failed("look in", &ran)),
        }
    }

    fn mark(&self, agent: &str) -> Self {
        let Self { service, account } = self;
        Self {
            service: MARK.into(),
            account: format!("{agent}/{service}/{account}"),
        }
    }

    /// The command that adds `secret`, or why the keychain tool can't take it.
    fn line(&self, secret: &str) -> Result<Secret, VaultError> {
        let mut line = Zeroizing::new(String::from("add-generic-password -s "));
        line.push_str(&quoted(&self.service)?);
        line.push_str(" -a ");
        line.push_str(&quoted(&self.account)?);
        if secret.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            line.push_str(" -w ");
            line.push_str(&quoted(secret)?);
        } else {
            line.push_str(" -X ");
            for byte in secret.bytes() {
                line.push_str(&format!("{byte:02x}"));
            }
        }
        line.push('\n');
        if line.len() > LONGEST_LINE {
            return Err(VaultError::failed(format!(
                "{}'s sign-in is too long for macOS's keychain tool, so it can't be put back and no copy is kept",
                self.service
            )));
        }
        Ok(line)
    }

    /// Adds it. One made meanwhile is newer and stays: the keychain refuses a second.
    fn add(&self, secret: &str) -> Result<(), VaultError> {
        let line = self.line(secret)?;
        let mut c = Command::new("security");
        c.arg("-i");
        let ran = run(c, Some(&line), TOOL_WAIT);
        if ran.status == Some(0) {
            return Ok(());
        }
        Err(self.failed("save", &ran))
    }

    fn failed(&self, doing: &str, ran: &Ran) -> VaultError {
        let doing = format!("{doing} {}'s sign-in in", self.service);
        keychain_failed(&doing, StoreKind::MacosKeychain, ran)
    }
}

/// The secret in what `-g` prints: in quotes, or as hex with a rough rendering after it.
fn shown(text: &str) -> Option<Secret> {
    let Some(hex) = text.strip_prefix("0x") else {
        let text = text.trim_end();
        let inside = match text {
            "" => "",
            text => text.strip_prefix('"')?.strip_suffix('"')?,
        };
        return Some(Zeroizing::new(inside.into()));
    };
    let hex = hex.split(' ').next()?;
    let bytes = (0..hex.len()).step_by(2);
    let bytes = bytes.map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok());
    let bytes = Zeroizing::new(bytes.collect::<Option<Vec<u8>>>()?);
    Some(Zeroizing::new(std::str::from_utf8(&bytes).ok()?.into()))
}

/// Where new sign-ins go, or `None` on an account without a default keychain: saving there makes
/// macOS ask the person at the screen.
fn keychain() -> Option<(PathBuf, SystemTime)> {
    let mut c = Command::new("security");
    c.arg("default-keychain");
    let ran = run(c, None, TOOL_WAIT);
    let path = PathBuf::from(ran.said.trim().trim_matches('"'));
    let changed = std::fs::metadata(&path).ok()?.modified().ok()?;
    (ran.status == Some(0)).then_some((path, changed))
}

/// What one look did.
#[derive(Debug, Default)]
pub struct Looked {
    /// The services put back.
    pub put_back: Vec<String>,
    /// What went wrong for one sign-in while the others were kept.
    pub problems: Vec<String>,
}

/// The sign-ins as last seen, so that only a change opens the vault.
#[derive(Debug, Default, Clone)]
pub struct KeptSignIns {
    seen: Option<(PathBuf, SystemTime, Vec<SignIn>)>,
    /// Those the keychain refused to show, as they were then. Asking again may ask the person at
    /// the screen, so each is left alone until it changes.
    refused: Vec<(SignIn, Secret)>,
}

impl KeptSignIns {
    /// Saves changed sign-ins to `vault`, and puts them back into a keychain that lost them. It
    /// looks only when the keychain or the list changed since the last look the vault took part in.
    pub fn look(
        &mut self,
        vault: &AgentVault,
        machine: &str,
        listed: &[SignIn],
    ) -> Result<Looked, VaultError> {
        let mut looked = Looked::default();
        if !cfg!(target_os = "macos") || listed.is_empty() {
            return Ok(looked);
        }
        let Some((path, changed)) = keychain() else {
            return Ok(looked);
        };
        let now = Some((path, changed, listed.to_vec()));
        if self.seen == now {
            return Ok(looked);
        }
        let items = vault.read()?;
        let mut all_kept = true;
        for one in listed {
            let done = self.look_at(one, vault, machine, &items, &mut all_kept);
            match done {
                Ok(true) => looked.put_back.push(one.service.clone()),
                Ok(false) => {}
                Err(e) => looked.problems.push(e.to_string()),
            }
        }
        // Only for the vault is it worth trying again before the keychain changes.
        if all_kept {
            self.seen = now;
        }
        Ok(looked)
    }

    /// Keeps `one`, or puts it back and returns true. Sets `all_kept` to false when the vault
    /// didn't take a change.
    fn look_at(
        &mut self,
        one: &SignIn,
        vault: &AgentVault,
        machine: &str,
        items: &Items,
        all_kept: &mut bool,
    ) -> Result<bool, VaultError> {
        let name = one.copy_name(machine);
        let mark = one.mark(vault.agent());
        let marked = mark.attributes()?.is_some();
        let mut keep = |secret: &str| {
            let written = vault.write(&name, &one.account, secret, NOTE);
            *all_kept &= written.is_ok();
            written
        };
        let kept = || {
            let kept = item_in(items, &name)?.map(|item| item.password);
            Ok::<_, VaultError>(kept.filter(|secret| !secret.is_empty()))
        };
        let Some(attributes) = one.attributes()? else {
            let Some(kept) = kept()? else {
                return Ok(false);
            };
            if marked {
                // Signed out here, so the copy must not come back later.
                return keep("").map(|()| false);
            }
            one.add(&kept)?;
            mark.add("seen")?;
            return Ok(true);
        };
        if self.refused.contains(&(one.clone(), attributes.clone())) {
            return Ok(false);
        }
        self.refused.retain(|(refused, _)| refused != one);
        let here = match one.read() {
            Ok(Some(here)) => here,
            // Gone since, or empty: the next look sees which.
            Ok(None) => return Ok(false),
            Err(e) => {
                self.refused.push((one.clone(), attributes));
                return Err(e);
            }
        };
        if !marked {
            mark.add("seen")?;
        }
        one.line(&here)?;
        if kept()?.is_none_or(|kept| kept != here) {
            keep(&here)?;
        }
        Ok(false)
    }
}

/// Where one listed sign-in stands on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// The vault has a copy.
    Kept,
    /// In the keychain, and the vault has no copy.
    NotKept,
    /// It was here, and somebody signed out.
    SignedOut,
    /// Neither the keychain nor the vault has had it: another machine's, or a wrong name.
    NeverFound,
    /// Why it can't be told.
    Unknown(String),
}

impl Standing {
    /// Where each of `listed` stands. Reads no secret from the keychain.
    pub fn of(
        vault: &AgentVault,
        machine: &str,
        listed: &[SignIn],
    ) -> Result<Vec<Self>, VaultError> {
        let items = vault.read()?;
        let one = |one: &SignIn| {
            let copy = item_in(&items, &one.copy_name(machine))?;
            if copy.as_ref().is_some_and(|c| !c.password.is_empty()) {
                return Ok(Self::Kept);
            }
            if one.attributes()?.is_some() {
                return Ok(Self::NotKept);
            }
            let was_here = copy.is_some() || one.mark(vault.agent()).attributes()?.is_some();
            Ok(if was_here {
                Self::SignedOut
            } else {
                Self::NeverFound
            })
        };
        let told = |e: VaultError| Self::Unknown(e.to_string());
        Ok(listed.iter().map(|s| one(s).unwrap_or_else(told)).collect())
    }
}

const NOTE: &str = "A copy of a sign-in from this machine's login keychain. ouro-v2 keeps it current and puts it back when macOS replaces the keychain. Empty after a sign-out.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_read_as_the_keychain_tool_shows_it() {
        let read = |text| shown(text).map(|s| s.to_string());
        assert_eq!(read(r#""gho_made-up""#).unwrap(), "gho_made-up");
        assert_eq!(read(r#""6f6e65""#).unwrap(), "6f6e65");
        assert_eq!(
            read(r#"0x6F6E650A74776F  "one\012two""#).unwrap(),
            "one\ntwo"
        );
        assert_eq!(read("").unwrap(), "");
        assert_eq!(read("0xFF  \"\\377\""), None);
    }

    #[test]
    fn a_secret_too_long_to_put_back_is_refused() {
        let one = SignIn {
            service: "made-up".into(),
            account: String::new(),
        };
        assert!(one.line(&"a".repeat(3900)).is_ok());
        assert!(one.line(&"é".repeat(1100)).is_err());
        let refused = one.line(&"a".repeat(4096)).unwrap_err().to_string();
        assert!(refused.contains("too long"), "{refused}");
        assert!(!refused.contains("aaa"), "{refused}");
    }
}
