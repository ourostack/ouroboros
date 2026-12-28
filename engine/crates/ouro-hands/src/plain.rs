//! How the file tools open, list and remove what [`crate::fs::reach`] let a turn reach. `reach`
//! returns the real path, so below Family no link is followed from there on. Family turns act as the
//! owner and follow links as any program does.

use ouro_core::Trust;
use std::fs::{File, Permissions};
use std::io::Result;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum How {
    Read,
    /// Makes the file and its folders when they are missing, and empties it.
    Replace(New),
    /// Makes the file and its folders when they are missing.
    Append(New),
}

/// The permissions of a file made here, and of the folders made for it. Whatever is already there
/// keeps its own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum New {
    /// What the daemon's umask gives.
    Usual,
    /// Exactly 0644, and 0755 for a folder, whatever the umask.
    Shared,
    /// A 0600 file, for a caller that then sets its mode. Its folders are as usual.
    Private,
    /// `Private`, with its folders as `Shared` has them.
    PrivateInShared,
}

impl New {
    #[cfg(unix)]
    fn shares_folders(self) -> bool {
        matches!(self, New::Shared | New::PrivateInShared)
    }

    fn is_private(self) -> bool {
        matches!(self, New::Private | New::PrivateInShared)
    }
}

/// Gives a new file or folder the permissions `bits` whatever the umask, and leaves the setgid bit
/// a shared folder passes on. Best effort: a disk that keeps no modes still keeps the file.
#[cfg(unix)]
fn share(made: &File, bits: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = made.metadata() {
        let mode = (meta.permissions().mode() & !0o777) | bits;
        let _ = made.set_permissions(std::fs::Permissions::from_mode(mode));
    }
}

/// Makes `dir` and every folder missing above it.
fn make_folders(dir: &Path, new: New) -> Result<()> {
    #[cfg(unix)]
    if new.shares_folders() {
        let missing = dir.ancestors().take_while(|dir| !dir.exists());
        for dir in missing.collect::<Vec<_>>().into_iter().rev() {
            // Only a folder made here: one another program made meanwhile keeps its mode.
            if std::fs::create_dir(dir).is_ok() {
                let _ = File::open(dir).map(|made| share(&made, 0o755));
            }
        }
    }
    let _ = new;
    std::fs::create_dir_all(dir)
}

pub(crate) fn open(path: &Path, trust: Trust, how: How) -> Result<File> {
    #[cfg(unix)]
    if trust < Trust::Family {
        return real::open(path, how);
    }
    let _ = trust;
    let (new, append) = match how {
        How::Read => return File::open(path),
        How::Replace(new) => (new, false),
        How::Append(new) => (new, true),
    };
    if let Some(parent) = path.parent() {
        make_folders(parent, new)?;
    }
    let mut options = if new.is_private() {
        ouro_core::private_files::options()
    } else {
        File::options()
    };
    options.write(true).read(append).append(append);
    match options.clone().create_new(true).open(path) {
        Ok(file) => {
            #[cfg(unix)]
            if new == New::Shared {
                share(&file, 0o644);
            }
            Ok(file)
        }
        // There already, or a link: whatever it is, open it as it is.
        Err(_) => options.create(true).truncate(!append).open(path),
    }
}

pub(crate) fn read(path: &Path, trust: Trust) -> Result<Vec<u8>> {
    Ok(read_with_mode(path, trust)?.0)
}

/// What the file holds and the permissions it has, both of the one file that was opened.
pub(crate) fn read_with_mode(path: &Path, trust: Trust) -> Result<(Vec<u8>, Permissions)> {
    let mut file = open(path, trust, How::Read)?;
    let mut held = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut held)?;
    Ok((held, file.metadata()?.permissions()))
}

pub(crate) fn replace(path: &Path, trust: Trust, new: New, content: &[u8]) -> Result<()> {
    std::io::Write::write_all(&mut open(path, trust, How::Replace(new))?, content)
}

/// Removes a file, or an empty folder when `folder`.
pub(crate) fn remove(path: &Path, trust: Trust, folder: bool) -> Result<()> {
    #[cfg(unix)]
    if trust < Trust::Family {
        return real::remove(path, folder);
    }
    let _ = trust;
    match folder {
        true => std::fs::remove_dir(path),
        false => std::fs::remove_file(path),
    }
}

/// The folders and plain files in `dir`, sorted by name, and whether each is a folder.
pub(crate) fn list(dir: &Path, trust: Trust) -> Result<Vec<(PathBuf, bool)>> {
    #[cfg(unix)]
    if trust < Trust::Family {
        return real::list(dir);
    }
    let _ = trust;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        match entry.file_type() {
            Ok(kind) if kind.is_dir() || kind.is_file() => {
                found.push((entry.path(), kind.is_dir()))
            }
            _ => {}
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(unix)]
mod real {
    use super::{File, How, New, Path, PathBuf, Result, share};
    use rustix::fd::OwnedFd;
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, mkdirat, openat, statat, unlinkat};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::io::Error;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    /// Goes through a folder that may not be listed: `O_PATH`, or macOS's `O_SEARCH` (`O_EXEC | O_DIRECTORY`).
    #[cfg(target_os = "linux")]
    const PASS: OFlags = OFlags::PATH;
    #[cfg(target_os = "macos")]
    const PASS: OFlags = OFlags::from_bits_retain(0x4010_0000);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const PASS: OFlags = OFlags::RDONLY;

    fn step() -> OFlags {
        PASS | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }

    /// Says what a link in the way means; any other error stays as it is.
    fn said(e: Errno, name: &OsStr) -> Error {
        match e {
            Errno::LOOP | Errno::NOTDIR => Error::other(format!(
                "`{}` is a link or a file here, not the folder or file this path needs, so nothing was opened. Fix: list the folder it is in, then use the path you find",
                name.to_string_lossy()
            )),
            e => e.into(),
        }
    }

    /// Opens the folder at `path`, one name at a time from the top, making what is
    /// missing as `make` says.
    fn folder(path: &Path, make: Option<New>) -> Result<OwnedFd> {
        let mut at = rustix::fs::open("/", step(), Mode::empty())?;
        for part in path.components() {
            let name = match part {
                Component::RootDir => continue,
                Component::Normal(name) => name,
                _ => return Err(std::io::ErrorKind::InvalidInput.into()),
            };
            let next = || openat(&at, name, step(), Mode::empty());
            at = match next() {
                Err(Errno::NOENT) if make.is_some() => {
                    match mkdirat(&at, name, Mode::from_raw_mode(0o777)) {
                        // Only a folder made here: one another program made keeps its mode.
                        Ok(()) if make.is_some_and(New::shares_folders) => {
                            // `step`'s handle may only be passed through, not changed.
                            let flags = OFlags::RDONLY
                                | OFlags::DIRECTORY
                                | OFlags::NOFOLLOW
                                | OFlags::CLOEXEC;
                            if let Ok(made) = openat(&at, name, flags, Mode::empty()) {
                                share(&made.into(), 0o755);
                            }
                        }
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(e) => return Err(e.into()),
                    }
                    next()?
                }
                got => got.map_err(|e| said(e, name))?,
            };
        }
        Ok(at)
    }

    /// The folder `path` is in, open, and its name there.
    fn within(path: &Path, make: Option<New>) -> Result<(OwnedFd, &OsStr)> {
        let missing = || Error::from(std::io::ErrorKind::InvalidInput);
        let name = path.file_name().ok_or_else(missing)?;
        Ok((folder(path.parent().ok_or_else(missing)?, make)?, name))
    }

    pub fn open(path: &Path, how: How) -> Result<File> {
        let (flags, new) = match how {
            How::Read => (OFlags::RDONLY, None),
            How::Replace(new) => (OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC, Some(new)),
            How::Append(new) => (OFlags::RDWR | OFlags::CREATE | OFlags::APPEND, Some(new)),
        };
        let (at, name) = within(path, new)?;
        // Without waiting for a pipe's other end.
        let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mode = match new {
            Some(new) if new.is_private() => Mode::from_raw_mode(0o600),
            _ => Mode::from_raw_mode(0o666),
        };
        if new == Some(New::Shared)
            && let Ok(made) = openat(&at, name, flags | OFlags::EXCL, mode)
        {
            let made = made.into();
            share(&made, 0o644);
            return Ok(made);
        }
        Ok(openat(at, name, flags, mode)
            .map_err(|e| said(e, name))?
            .into())
    }

    pub fn remove(path: &Path, folder: bool) -> Result<()> {
        let (at, name) = within(path, None)?;
        let flags = match folder {
            true => AtFlags::REMOVEDIR,
            false => AtFlags::empty(),
        };
        Ok(unlinkat(at, name, flags)?)
    }

    pub fn list(dir: &Path) -> Result<Vec<(PathBuf, bool)>> {
        let at = folder(dir, None)?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut found = Vec::new();
        for entry in Dir::new(openat(&at, ".", flags, Mode::empty())?)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            let mut kind = entry.file_type();
            if kind == FileType::Unknown
                && let Ok(stat) = statat(&at, name, AtFlags::SYMLINK_NOFOLLOW)
            {
                kind = FileType::from_raw_mode(stat.st_mode);
            }
            if name != "." && name != ".." && (kind.is_dir() || kind.is_file()) {
                found.push((dir.join(name), kind.is_dir()));
            }
        }
        found.sort();
        Ok(found)
    }
}
