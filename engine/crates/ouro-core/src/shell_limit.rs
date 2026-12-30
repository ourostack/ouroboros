//! When Ouro stops a foreground shell command, as the command's own `ouro mcp call` can read it.
//!
//! The first limit goes in [`Trust::SHELL_ENV`], which can't change once the command runs, and a
//! pause or the computer's sleep moves the real one on. So the variable also names a folder where
//! Ouro then writes the new limit, signed with a key made for this one command. The key never
//! leaves Ouro's memory, so a command that may write there, as Family's may anywhere, can't sign a
//! later one. It could put back a copy of what Ouro signed before, so Ouro signs only a little
//! ahead and does it again while the command runs.

use crate::exec::{OsRng, Rng, Trust};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde_json::{Value, json};
use std::cell::Cell;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FILE: &str = "until.json";
/// Longer than any limit Ouro writes, so a file put in its place isn't read to its end.
// 1 KiB: agent slugger-mini 2026-12-30, ouroboros#5473, what Ouro writes is about 130 bytes; sure
const MOST_BYTES: u64 = 1024;
/// The furthest ahead Ouro signs, and so the longest that a copy put back can count for. Half of it
/// is always left while the command runs.
// 20 s: agent slugger-mini 2026-12-30, ouroboros#5473, outlasts a busy computer's stalls; a guess
const AHEAD_MS: u64 = 20_000;
/// A limit this close to the real one stands, so a command nobody pauses seldom needs a file.
// 100 ms: agent slugger-mini 2026-12-30, ouroboros#5473, more than starting one takes; a guess
const CLOSE_MS: u64 = 100;

/// What is signed. `readTurn` in `src/repertoire/mcp-write-guard.ts` checks the same words.
fn words(until_ms: u64) -> String {
    format!("ouro shell until {until_ms}")
}

/// One foreground command's time limit. Dropping it, when the call ends, takes back any longer one.
pub struct ShellLimit {
    first_ms: u64,
    /// The one its command reads now.
    until_ms: Cell<u64>,
    moves: Option<(PathBuf, SigningKey)>,
}

impl ShellLimit {
    /// A command that Ouro stops at `until_ms`, as far as it knows yet. `dir`, a new folder, holds the
    /// later limit. Without it the command loses its turn's trust at the first one.
    pub fn new(until_ms: u64, dir: PathBuf) -> Self {
        let mut seed = [0; 32];
        OsRng.fill(&mut seed);
        let made = crate::private_files::create_dir(&dir);
        Self {
            first_ms: until_ms,
            until_ms: Cell::new(until_ms),
            moves: made.is_ok().then(|| (dir, SigningKey::from_bytes(&seed))),
        }
    }

    /// The folder the command has to be able to read.
    pub fn dir(&self) -> Option<&Path> {
        self.moves.as_ref().map(|(dir, _)| dir.as_path())
    }

    /// Keeps the limit where it really is: `left` from `now_ms`. That much is left of the command's
    /// time, and none of it goes by while it is `paused`.
    pub fn stops_in(&self, left: Duration, paused: bool, now_ms: u64) -> io::Result<()> {
        let Some((dir, key)) = &self.moves else {
            return Ok(());
        };
        let left = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
        // Windows can't freeze a paused command, so it runs on, with no end in sight.
        let end = match paused {
            true => u64::MAX,
            false => now_ms.saturating_add(left),
        };
        let has = self.until_ms.get();
        let soon = has < now_ms.saturating_add(AHEAD_MS / 2);
        let early = has.saturating_add(CLOSE_MS) < end;
        let late = has > end.saturating_add(CLOSE_MS);
        if !(late || (soon && early)) {
            return Ok(());
        }
        let until_ms = end.min(now_ms.saturating_add(AHEAD_MS));
        let signature = key.sign(words(until_ms).as_bytes()).to_bytes();
        let said = json!({"until": until_ms, "signature": URL_SAFE_NO_PAD.encode(signature)});
        // Renamed into place, so nobody reads half of it or has Ouro write through a link.
        let mut new = tempfile::NamedTempFile::new_in(dir)?;
        io::Write::write_all(&mut new, said.to_string().as_bytes())?;
        new.persist(dir.join(FILE))?;
        self.until_ms.set(until_ms);
        Ok(())
    }

    /// What [`Trust::SHELL_ENV`] holds for this command in a turn at `trust`.
    pub fn for_shell(&self, trust: Trust) -> String {
        let mut turn = json!({"trust": trust.as_str(), "until": self.first_ms});
        if let Some((dir, key)) = &self.moves {
            turn["moved"] = json!({
                "file": dir.join(FILE).to_string_lossy(),
                "key": URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes()),
            });
        }
        turn.to_string()
    }
}

impl Drop for ShellLimit {
    fn drop(&mut self) {
        if let Some((dir, _)) = &self.moves {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// The later limit that `moved`, from [`ShellLimit::for_shell`], leads to. `None` unless Ouro
/// signed it.
pub(crate) fn moved_until(moved: &Value) -> Option<u64> {
    let path = Path::new(moved["file"].as_str()?);
    // Opening a pipe put in its place would wait for whoever writes to it.
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let mut said = String::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(MOST_BYTES).read_to_string(&mut said).ok()?;
    let said: Value = serde_json::from_str(&said).ok()?;
    let until_ms = said["until"].as_u64()?;
    let bytes = |text: &Value| URL_SAFE_NO_PAD.decode(text.as_str()?).ok();
    let key = VerifyingKey::from_bytes(&bytes(&moved["key"])?.try_into().ok()?).ok()?;
    let signature = Signature::from_slice(&bytes(&said["signature"])?).ok()?;
    key.verify_strict(words(until_ms).as_bytes(), &signature)
        .ok()
        .map(|()| until_ms)
}
