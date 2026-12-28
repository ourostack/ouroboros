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
    Replace,
    /// Makes the file and its folders when they are missing.
    Append,
}

pub(crate) fn open(path: &Path, trust: Trust, how: How) -> Result<File> {
    #[cfg(unix)]
    if trust < Trust::Family {
        return real::open(path, how);
    }
    let _ = trust;
    if how != How::Read
        && let Some(parent) = path.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = File::options();
    match how {
        How::Read => options.read(true),
        How::Replace => options.write(true).create(true).truncate(true),
        How::Append => options.read(true).append(true).create(true),
    };
    options.open(path)
}

pub(crate) fn read(path: &Path, trust: Trust) -> Result<Vec<u8>> {
    Ok(read_with_mode(path, trust)?.0)
}

/// What the file holds and its mode, both of the one file that was opened.
pub(crate) fn read_with_mode(path: &Path, trust: Trust) -> Result<(Vec<u8>, Permissions)> {
    let mut file = open(path, trust, How::Read)?;
    let mut held = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut held)?;
    Ok((held, file.metadata()?.permissions()))
}

/// Makes an empty file at `path` unless something is there, so that what writes it next keeps the
/// mode it gets here whatever the umask: 0600 when `private`, or else 0644. Folders missing above it
/// get 0755 when `shared`, and what the umask gives when not.
#[cfg(unix)]
pub(crate) fn make(path: &Path, trust: Trust, shared: bool, private: bool) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let made = if trust < Trust::Family {
        real::make(path, shared)
    } else {
        if let Some(parent) = path.parent() {
            make_folders(parent, shared)?;
        }
        let mut options = File::options();
        options.write(true).create_new(true).mode(0o600).open(path)
    };
    match made {
        Ok(_) if private => {}
        Ok(file) => set_mode(&file, 0o644),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Only Unix has these modes.
#[cfg(not(unix))]
pub(crate) fn make(_: &Path, _: Trust, _: bool, _: bool) -> Result<()> {
    Ok(())
}

/// Takes everyone else's access off `mode`.
pub(crate) fn close(mode: &mut Permissions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        mode.set_mode(mode.mode() & 0o700);
    }
    #[cfg(not(unix))]
    let _ = mode;
}

/// Gives a file or folder made here the permissions in `bits`, and leaves the setgid bit a shared
/// folder passes on. Best effort: a disk that keeps no modes still keeps the file.
#[cfg(unix)]
fn set_mode(made: &File, bits: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = made.metadata() {
        let mode = (meta.permissions().mode() & !0o777) | (bits & 0o777);
        let _ = made.set_permissions(Permissions::from_mode(mode));
    }
}

/// Makes `dir` and every folder missing above it.
#[cfg(unix)]
fn make_folders(dir: &Path, shared: bool) -> Result<()> {
    use rustix::fs::OFlags;
    if shared {
        let missing = dir.ancestors().take_while(|dir| !dir.exists());
        for dir in missing.collect::<Vec<_>>().into_iter().rev() {
            // Only a folder made here: one another program made meanwhile keeps its mode.
            if std::fs::create_dir(dir).is_ok() {
                // It may have become a link since.
                let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                if let Ok(made) = rustix::fs::open(dir, flags, rustix::fs::Mode::empty()) {
                    set_mode(&made.into(), 0o755);
                }
            }
        }
    }
    std::fs::create_dir_all(dir)
}

pub(crate) fn replace(path: &Path, trust: Trust, content: &[u8]) -> Result<()> {
    std::io::Write::write_all(&mut open(path, trust, How::Replace)?, content)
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
    use super::{File, How, Path, PathBuf, Result, set_mode};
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

    /// Opens the folder at `path`, one name at a time from the top, making it when `make`. One made
    /// here gets 0755 when `shared`, whatever the umask.
    fn folder(path: &Path, make: bool, shared: bool) -> Result<OwnedFd> {
        let mut at = rustix::fs::open("/", step(), Mode::empty())?;
        for part in path.components() {
            let name = match part {
                Component::RootDir => continue,
                Component::Normal(name) => name,
                _ => return Err(std::io::ErrorKind::InvalidInput.into()),
            };
            let next = || openat(&at, name, step(), Mode::empty());
            at = match next() {
                Err(Errno::NOENT) if make => match mkdirat(&at, name, Mode::from_raw_mode(0o777)) {
                    Ok(()) => {
                        // `step`'s handle may only be passed through, not changed.
                        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW;
                        if shared
                            && let Ok(made) =
                                openat(&at, name, flags | OFlags::CLOEXEC, Mode::empty())
                        {
                            set_mode(&made.into(), 0o755);
                        }
                        next()?
                    }
                    Err(Errno::EXIST) => next()?,
                    Err(e) => return Err(e.into()),
                },
                got => got.map_err(|e| said(e, name))?,
            };
        }
        Ok(at)
    }

    /// The folder `path` is in, open, and its name there.
    fn within(path: &Path, make: bool, shared: bool) -> Result<(OwnedFd, &OsStr)> {
        let missing = || Error::from(std::io::ErrorKind::InvalidInput);
        let name = path.file_name().ok_or_else(missing)?;
        Ok((
            folder(path.parent().ok_or_else(missing)?, make, shared)?,
            name,
        ))
    }

    /// A new 0600 file, or an error when anything is there, a link included.
    pub fn make(path: &Path, shared: bool) -> Result<File> {
        let (at, name) = within(path, true, shared)?;
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o600);
        Ok(openat(at, name, flags, mode)?.into())
    }

    pub fn open(path: &Path, how: How) -> Result<File> {
        let (at, name) = within(path, how != How::Read, false)?;
        let flags = match how {
            How::Read => OFlags::RDONLY,
            How::Replace => OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
            How::Append => OFlags::RDWR | OFlags::CREATE | OFlags::APPEND,
        };
        // Without waiting for a pipe's other end.
        let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o666);
        Ok(openat(at, name, flags, mode)
            .map_err(|e| said(e, name))?
            .into())
    }

    pub fn remove(path: &Path, folder: bool) -> Result<()> {
        let (at, name) = within(path, false, false)?;
        let flags = match folder {
            true => AtFlags::REMOVEDIR,
            false => AtFlags::empty(),
        };
        Ok(unlinkat(at, name, flags)?)
    }

    pub fn list(dir: &Path) -> Result<Vec<(PathBuf, bool)>> {
        let at = folder(dir, false, false)?;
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
