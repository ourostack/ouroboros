//! `state/pause.json`: a pause or resume chosen while the database couldn't be written, such as when
//! the daemon froze holding SQLite's write lock. [`ArcStore::flag`] reads it beside the saved
//! flag, and the later choice stands.

use crate::error::{Result, io_err};
use crate::store::{ArcStore, bundle_db_path};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The flag that pauses everything an agent sends unprompted.
pub(crate) const PAUSED: &str = "paused";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Choice {
    pub paused: bool,
    pub at_ms: u64,
}

fn beside(db: &Path) -> PathBuf {
    db.with_file_name("pause.json")
}

/// The choice beside the database at `db`. One that can't be read counts as none.
pub(crate) fn read(db: &Path) -> Option<Choice> {
    serde_json::from_slice(&std::fs::read(beside(db)).ok()?).ok()
}

/// Saves a pause or resume beside a bundle's database without opening the database.
pub fn save_pause_beside_db(bundle_dir: &Path, paused: bool, at_ms: u64) -> Result<()> {
    let db = bundle_db_path(bundle_dir);
    if read(&db).is_some_and(|saved| saved.at_ms > at_ms) {
        return Ok(());
    }
    let path = beside(&db);
    let tmp = path.with_file_name(format!(".pause.json.{}.tmp-ouro", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(&Choice { paused, at_ms })?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io_err(&path, e)
    })
}

/// The pause or resume saved beside a bundle's database, for when the database can't be read.
pub fn pause_beside_db(bundle_dir: &Path) -> Option<bool> {
    read(&bundle_db_path(bundle_dir)).map(|choice| choice.paused)
}

impl ArcStore {
    /// Copies a later choice from beside the database into it, so a backup carries it.
    pub(crate) fn take_in_pause(&self) -> Result<()> {
        if let Some(choice) = read(self.path()) {
            self.set_flag_if_newer(PAUSED, choice.paused, choice.at_ms)?;
        }
        Ok(())
    }
}
