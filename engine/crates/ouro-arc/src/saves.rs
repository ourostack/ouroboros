//! Keeps a save that lands while bundle sync has git replace the bundle's files. Git compares each
//! file with what it expects and then replaces it, so a save between the two would be in no file
//! and no commit. Nobody waits for anybody: the save is made as always and also leaves a copy, and
//! sync puts back what git replaced.

use crate::not_live_db;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io, process};

/// Sync's marker, from before a merge replaces files until that is finished.
pub const MERGING: &str = "state/bundle-sync-interrupted";
/// Starts that marker when it's about a merge that replaces files.
pub const MERGING_FILES: &str = "files ";
/// A folder for each save made meanwhile, named so that they sort by time: `was/<path>` has the
/// file as the save found it, if there was one, and `now/<path>` as the save left it.
pub const SAVED: &str = "state/bundle-sync-saved";

/// Whether sync may be replacing files.
pub fn merging(bundle: &Path) -> bool {
    fs::read(bundle.join(MERGING)).is_ok_and(|text| text.starts_with(MERGING_FILES.as_bytes()))
}

/// A save to one of the bundle's files: started before the file is read for the last time or
/// written, and told afterwards what it wrote.
pub struct Saving {
    /// The bundle, and the file's path in it. `None` for a file that sync doesn't replace.
    at: Option<(PathBuf, PathBuf)>,
    was: Option<Vec<u8>>,
    merging: bool,
}

impl Saving {
    pub fn of(bundle: &Path, path: &Path) -> Self {
        let at = synced(bundle, path).map(|rel| (bundle.to_path_buf(), rel));
        Self {
            merging: at.is_some() && merging(bundle),
            was: at.as_ref().and_then(|_| read(path)),
            at,
        }
    }

    /// The file was replaced by `now`.
    pub fn made(self, now: &[u8]) {
        let Some((bundle, rel)) = &self.at else {
            return;
        };
        // In this order nothing slips through. With no marker yet, git has yet to compare the file
        // and sees this save. With none any more, git is done, and the file shows what it did.
        if (self.merging || merging(bundle) || read(&bundle.join(rel)).as_deref() != Some(now))
            && let Err(e) = keep(bundle, rel, self.was.as_deref(), now)
        {
            eprintln!(
                "bundle sync: could not keep a copy of `{}`: {e}",
                rel.display()
            );
        }
    }

    /// `text` was written at the end of the file.
    pub fn added(self, text: &[u8]) {
        let mut now = self.was.clone().unwrap_or_default();
        now.extend_from_slice(text);
        self.made(&now);
    }
}

fn read(path: &Path) -> Option<Vec<u8>> {
    not_live_db(path).and_then(fs::read).ok()
}

/// `path` from the bundle's folder, if it's one of the files that sync commits and git replaces.
fn synced(bundle: &Path, path: &Path) -> Option<PathBuf> {
    if !bundle.join(".git").is_dir() || path.is_symlink() {
        return None;
    }
    let rel = match path.strip_prefix(bundle) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => {
            let folder = path.parent()?.canonicalize().ok()?;
            let folder = folder.strip_prefix(bundle.canonicalize().ok()?).ok()?;
            folder.join(path.file_name()?)
        }
    };
    let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
    let top = rel.iter().next()?;
    (plain && top != "state" && top != ".git").then_some(rel)
}

fn keep(bundle: &Path, rel: &Path, was: Option<&[u8]>, now: &[u8]) -> io::Result<()> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let name = format!("{ms:013}-{}-{count:06}", process::id());
    let saved = bundle.join(SAVED);
    // Sync passes over it until it's whole.
    let pending = saved.join(format!(".{name}"));
    for (side, bytes) in [("was", was), ("now", Some(now))] {
        let file = pending.join(side).join(rel);
        if let (Some(bytes), Some(folder)) = (bytes, file.parent()) {
            fs::create_dir_all(folder)?;
            fs::write(&file, bytes)?;
        }
    }
    fs::rename(&pending, saved.join(name))
}
