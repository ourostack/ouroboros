//! Keeps a save that lands while bundle sync has git replace the bundle's files. Git compares each
//! file with what it expects and then replaces it, so a save between the two would be in no file
//! and no commit. Nobody waits for anybody: the save is made as always and also leaves a copy, and
//! sync keeps those that git replaced where a person finds them.

use crate::not_live_db;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io, process};

/// Sync's marker, from before a merge replaces files until that is finished.
pub const MERGING: &str = "state/bundle-sync-interrupted";
/// Starts that marker when it's about a merge that replaces files.
pub const MERGING_FILES: &str = "files ";
/// Where that marker goes then, so that a save can tell that a merge came and went meanwhile.
pub const MERGED: &str = "state/bundle-sync-merged";
/// A folder for each save made during a merge, named so that they sort by time. `now/<path>` is the
/// file as the save left it, and `merge` the marker. `was/<path>` is the file as the save found it.
/// `was` is empty if there was none, and missing if the save can't tell.
pub const SAVED: &str = "state/bundle-sync-saved";

/// The marker of the merge that may be replacing files.
fn merging(bundle: &Path) -> Option<Vec<u8>> {
    let marker = fs::read(bundle.join(MERGING)).ok()?;
    marker
        .starts_with(MERGING_FILES.as_bytes())
        .then_some(marker)
}

/// A save to one of the bundle's files: started before the file is written, and told afterwards
/// what it wrote.
pub struct Saving {
    /// The bundle, and the file's path in it. `None` for a file that sync doesn't replace.
    at: Option<(PathBuf, PathBuf)>,
    /// The file as it was, `Some(None)` if there was none, and `None` if that isn't known.
    was: Option<Option<Vec<u8>>>,
    merging: Option<Vec<u8>>,
    merged: Option<Vec<u8>>,
}

impl Saving {
    pub fn of(bundle: &Path, path: &Path) -> Self {
        let at = synced(bundle, path).map(|rel| (bundle.to_path_buf(), rel));
        let merging = at.as_ref().and_then(|_| merging(bundle));
        // Read only during a merge, so that a save costs what it did the rest of the time.
        let was = merging
            .as_ref()
            .and_then(|_| match not_live_db(path).and_then(fs::read) {
                Ok(text) => Some(Some(text)),
                Err(e) => (e.kind() == io::ErrorKind::NotFound).then_some(None),
            });
        Self {
            merged: at.as_ref().and_then(|_| fs::read(bundle.join(MERGED)).ok()),
            merging,
            was,
            at,
        }
    }

    /// The file was replaced by `now`.
    pub fn made(self, now: &[u8]) {
        self.leave(|_| now.to_vec());
    }

    /// `text` was written at the end of the file.
    pub fn added(self, text: &[u8]) {
        self.leave(|saving| {
            // With what others added at the same moment, unless something else is there by now.
            let was = saving.was.clone().flatten().unwrap_or_default();
            let file = saving.at.as_ref().map(|(bundle, rel)| bundle.join(rel));
            let file = file.and_then(|file| not_live_db(&file).and_then(fs::read).ok());
            file.filter(|file| {
                let since = file.strip_prefix(&was[..]);
                since.is_some_and(|since| match &saving.was {
                    Some(_) => since.windows(text.len().max(1)).any(|part| part == text),
                    None => since.ends_with(text),
                })
            })
            .unwrap_or_else(|| [&was[..], text].concat())
        });
    }

    fn leave(self, now: impl FnOnce(&Self) -> Vec<u8>) {
        let Some((bundle, rel)) = &self.at else {
            return;
        };
        // A merge that hasn't begun has yet to compare the file and sees this save, and one that
        // is over has left its marker as the last.
        let merge = merging(bundle).or(self.merging.clone()).or_else(|| {
            let last = fs::read(bundle.join(MERGED)).ok();
            last.filter(|last| self.merged.as_ref() != Some(last))
        });
        if let Some(merge) = merge {
            let was = self.was.as_ref().map(Option::as_deref);
            if let Err(e) = keep(bundle, rel, was, &now(&self), &merge) {
                eprintln!(
                    "bundle sync: could not keep a copy of `{}`: {e}",
                    rel.display()
                );
            }
        }
    }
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

fn keep(
    bundle: &Path,
    rel: &Path,
    was: Option<Option<&[u8]>>,
    now: &[u8],
    merge: &[u8],
) -> io::Result<()> {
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
    if was.is_some() {
        fs::create_dir_all(pending.join("was"))?;
    }
    for (side, bytes) in [("was", was.flatten()), ("now", Some(now))] {
        let file = pending.join(side).join(rel);
        if let (Some(bytes), Some(folder)) = (bytes, file.parent()) {
            fs::create_dir_all(folder)?;
            fs::write(&file, bytes)?;
        }
    }
    fs::write(pending.join("merge"), merge)?;
    fs::rename(&pending, saved.join(name))
}
