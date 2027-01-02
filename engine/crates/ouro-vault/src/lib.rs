//! An agent's vault as v2 uses it. The daemon, the senses and the CLI open it here with the unlock
//! a person saved on this machine; `ouro` reads and writes the same items.
//!
//! What v2 keeps there: provider credentials, the key the agent's copies encrypt their notes
//! with, the agent's A2A key, copies of its tools' sign-ins, and the account its people share logins
//! with.

mod client;
mod contents;
mod crypto;
mod error;
mod items;
mod local;
mod shared_logins;
mod sign_ins;
#[cfg(feature = "stand-in")]
pub mod stand_in;
mod unlock;

pub use contents::{Contents, KeptItem, UnlockHere};
pub use error::{VaultError, VaultErrorKind};
pub use items::{ItemText, copies_key_is_valid, takes_api_key};
pub use local::{LocalStore, Slot, StoreKind, WindowsCredentials};
pub use sign_ins::{KeptSignIns, Looked, SignIn, Standing};
pub use unlock::{Address, Unlocks};

use client::{Client, Items};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The vault of one agent. Making one opens nothing: each use does.
#[derive(Debug, Clone)]
pub struct AgentVault {
    unlocks: Unlocks,
    at: Address,
    /// Where the agent's account for shared logins is.
    bitwarden: String,
    /// Set once nobody waits for the job this was made for.
    left: Arc<AtomicBool>,
}

/// Bitwarden's US cloud, where agents' own accounts are.
const BITWARDEN: &str = "https://vault.bitwarden.com";

/// How often a read is asked again after a passing failure, and the first wait, which doubles.
/// As `ouro`'s store does.
const RETRIES: u32 = 3;
const RETRY_WAIT: Duration = Duration::from_millis(500);

const TOO_LATE: &str = "the vault did not answer in time";

impl AgentVault {
    /// The vault of the agent in `bundle`, or `None` for an agent without one. An unlock is saved
    /// for the agent this machine knows by its folder in `~/AgentBundles`, so any other bundle,
    /// such as a copy, has no vault here.
    pub fn of(bundle: &Path) -> Option<Self> {
        let home = std::env::home_dir()?;
        let name = bundle.file_name()?.to_str()?.strip_suffix(".ouro")?;
        let theirs = home.join("AgentBundles").join(format!("{name}.ouro"));
        if theirs.canonicalize().ok()? != bundle.canonicalize().ok()? {
            return None;
        }
        let config = std::fs::read_to_string(bundle.join("agent.json")).ok()?;
        let config: serde_json::Value = serde_json::from_str(&config).ok()?;
        let vault = &config["vault"];
        let at = Address::new(name, vault["serverUrl"].as_str(), vault["email"].as_str()?);
        Some(Self::at(Unlocks::of_this_machine(home), at))
    }

    /// The vault at an address, opened with what `unlocks` holds.
    pub fn at(unlocks: Unlocks, at: Address) -> Self {
        Self {
            unlocks,
            at,
            bitwarden: BITWARDEN.into(),
            left: Arc::default(),
        }
    }

    /// Reads shared logins from this server instead of Bitwarden's own.
    pub fn with_bitwarden(mut self, server: &str) -> Self {
        self.bitwarden = server.into();
        self
    }

    pub fn agent(&self) -> &str {
        &self.at.agent
    }

    /// Does `job` on a thread of its own and stops waiting for it once `stop` says so. A job left
    /// behind ends with the request it is in, and writes nothing after that.
    pub fn until<T: Send + 'static>(
        &self,
        stop: &dyn Fn() -> bool,
        job: impl FnOnce(&Self) -> Result<T, VaultError> + Send + 'static,
    ) -> Result<T, VaultError> {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        let too_late = || VaultError::new(VaultErrorKind::Passing, TOO_LATE);
        if stop() {
            return Err(too_late());
        }
        let (tx, rx) = channel();
        let mut vault = self.clone();
        vault.left = Arc::default();
        let left = vault.left.clone();
        std::thread::spawn(move || tx.send(job(&vault)));
        loop {
            match rx.recv_timeout(Duration::from_millis(5)) {
                Ok(done) => return done,
                Err(RecvTimeoutError::Timeout) if !stop() => {}
                Err(RecvTimeoutError::Timeout) => {
                    left.store(true, Ordering::SeqCst);
                    return Err(too_late());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(VaultError::failed("reading the vault stopped short"));
                }
            }
        }
    }

    /// [`Self::until`] `limit` has passed.
    pub fn within<T: Send + 'static>(
        &self,
        limit: Duration,
        job: impl FnOnce(&Self) -> Result<T, VaultError> + Send + 'static,
    ) -> Result<T, VaultError> {
        let end = Instant::now() + limit;
        self.until(&|| Instant::now() >= end, job)
    }

    fn read(&self) -> Result<Items, VaultError> {
        let opened = unlock::open(&self.unlocks, &self.at)?;
        opened.settle(self.asking_again(&opened.client, |client| client.items()))
    }

    fn write(&self, name: &str, username: &str, text: &str, notes: &str) -> Result<(), VaultError> {
        self.write_over(name, username, text, notes, &|_| true)
    }

    fn write_over(
        &self,
        name: &str,
        username: &str,
        text: &str,
        notes: &str,
        replaces: &dyn Fn(&str) -> bool,
    ) -> Result<(), VaultError> {
        let text = |_: &Items| Ok(text.to_owned().into());
        self.write_with(name, username, text, notes, replaces)
    }

    fn write_with(
        &self,
        name: &str,
        username: &str,
        password: impl FnOnce(&Items) -> Result<local::Secret, VaultError>,
        notes: &str,
        replaces: &dyn Fn(&str) -> bool,
    ) -> Result<(), VaultError> {
        let opened = unlock::open(&self.unlocks, &self.at)?;
        let wanted = || self.wanted();
        let mut client = client::lock(&opened.client);
        opened.settle(client.save(name, username, password, notes, replaces, &wanted))
    }

    /// An error once nobody waits for this job any more.
    fn wanted(&self) -> Result<(), VaultError> {
        match self.left.load(Ordering::SeqCst) {
            true => Err(VaultError::new(VaultErrorKind::Passing, TOO_LATE)),
            false => Ok(()),
        }
    }

    /// Asks `client`, again after a passing failure for as long as someone waits.
    fn asking_again<T>(
        &self,
        client: &Mutex<Client>,
        ask: impl Fn(&mut Client) -> Result<T, VaultError>,
    ) -> Result<T, VaultError> {
        let once = || {
            let mut client = client::lock(client);
            self.wanted()?;
            ask(&mut client)
        };
        let mut wait = RETRY_WAIT;
        for _ in 0..RETRIES {
            match once() {
                Err(e) if e.kind == VaultErrorKind::Passing => self.wanted()?,
                answered => return answered,
            }
            std::thread::sleep(wait);
            wait *= 2;
        }
        once()
    }
}
