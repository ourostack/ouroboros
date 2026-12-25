//! Sign-ins the agent's tools keep in the macOS login keychain, such as `gh`'s, with a copy in the
//! agent's vault. macOS can set that keychain aside at a restart and start an empty one; this puts
//! them back.
//!
//! A sign-in that is gone isn't always lost: somebody may have signed out. So this leaves a mark in
//! the keychain, and puts sign-ins back only into a keychain that has lost the mark too.

use crate::AgentVault;
use crate::error::VaultError;
use crate::items::item_in;
use crate::local::{Ran, StoreKind};
use crate::local::{Secret, TOOL_WAIT, absent, keychain_failed, quoted, run};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;
use zeroize::Zeroizing;

/// The keychain item whose presence says this is still the keychain the agent used before.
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

    fn is_there(&self) -> Result<bool, VaultError> {
        let ran = self.find(&[]);
        match ran.status {
            Some(0) => Ok(true),
            _ if absent(StoreKind::MacosKeychain, ran.status, &ran.detail) => Ok(false),
            _ => Err(self.failed("look in", &ran)),
        }
    }

    /// The command that saves `secret`, or why the keychain tool can't take it.
    fn line(&self, secret: &str) -> Result<Secret, VaultError> {
        let mut line = Zeroizing::new(String::from("add-generic-password -U -s "));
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

    fn save(&self, secret: &str) -> Result<(), VaultError> {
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
}

impl KeptSignIns {
    /// Saves changed sign-ins to `vault`, and puts them back into a keychain that lost them. It
    /// looks only when the keychain or the list changed since the last look that worked.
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
        let mark = SignIn {
            service: MARK.into(),
            account: vault.agent().into(),
        };
        let replaced = !mark.is_there()?;
        let items = vault.read()?;
        let (mut all_back, mut all_kept) = (true, true);
        for one in listed {
            let name = one.copy_name(machine);
            let kept = item_in(&items, &name)?.map(|item| item.password);
            let kept = kept.filter(|secret| !secret.is_empty());
            let mut keep = |secret: &str| {
                let written = vault.write(&name, &one.account, secret, NOTE);
                all_kept &= written.is_ok();
                written
            };
            let done = match (one.read(), kept) {
                (Err(e), _) => Err(e),
                (Ok(Some(here)), Some(kept)) if here == kept => Ok(()),
                (Ok(Some(here)), _) => one.line(&here).and_then(|_| keep(&here)),
                (Ok(None), Some(kept)) if replaced => {
                    let saved = one.save(&kept);
                    match &saved {
                        Ok(()) => looked.put_back.push(one.service.clone()),
                        Err(_) => all_back = false,
                    }
                    saved
                }
                // Signed out here, so the copy must not come back later.
                (Ok(None), Some(_)) => keep(""),
                (Ok(None), None) => Ok(()),
            };
            looked.problems.extend(done.err().map(|e| e.to_string()));
        }
        // The mark goes in last: without it, a later look tries again what failed here.
        if replaced && all_back {
            looked
                .problems
                .extend(mark.save("kept").err().map(|e| e.to_string()));
        }
        // Only the vault is asked again in a minute. The keychain may have asked the person at the
        // screen, so after a refusal it is left alone until it changes.
        if all_kept {
            self.seen = now;
        }
        Ok(looked)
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
