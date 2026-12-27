//! Files and folders only this user may open, whatever umask the process was started with.
//!
//! The umask is left alone: MCP servers inherit it, and they write into checkouts too.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// The permission bits that let anyone but the owner in.
pub const OTHERS: u32 = 0o077;

/// Options that create a missing file as 0600. A file that is already there keeps its mode.
pub fn options() -> OpenOptions {
    #[allow(unused_mut, reason = "only Unix has a mode to set")]
    let mut options = File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Creates `dir` as 0700, and any folder missing above it as usual. One that is there keeps its mode.
pub fn create_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    #[allow(unused_mut, reason = "only Unix has a mode to set")]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(dir) {
        Err(_) if dir.is_dir() => Ok(()),
        made => made,
    }
}

/// Creates an empty file at `path` unless something is there. It never opens a file that exists:
/// closing a database another connection in this process has open would drop that one's locks.
pub fn create_file(path: &Path) -> io::Result<()> {
    match options().write(true).create_new(true).open(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// [`fs::write`], with a new file private.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    let mut file = options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    file.write_all(bytes.as_ref())
}

/// The mode of the file or folder at `path` when others have any access to it. A link has none of
/// its own, and where it leads is the owner's choice: name `<link>/.` to mean the folder it leads to.
#[cfg(unix)]
pub fn open_to_others(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let mode = meta.permissions().mode() & 0o7777;
    (!meta.is_symlink() && mode & OTHERS != 0).then_some(mode)
}

/// Takes everyone else's access off the file or folder at `path`, without opening it.
#[cfg(unix)]
pub fn close_to_others(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(mode) = open_to_others(path) else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode & !OTHERS))
}
