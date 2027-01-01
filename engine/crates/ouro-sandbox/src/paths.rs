//! Allowlist path handling shared by every backend.

use crate::spec::{SandboxError, SandboxSpec};
use std::path::{Path, PathBuf};

/// Canonical form (symlinks resolved, Windows verbatim prefix removed). Sandboxes match real
/// paths, so `/tmp` must become `/private/tmp` on macOS before it reaches a profile.
pub fn canonical(path: &Path) -> Result<PathBuf, SandboxError> {
    let real = path.canonicalize().map_err(|e| {
        SandboxError::InvalidSpec(format!(
            "allowlist path {} is not usable: {e}",
            path.display()
        ))
    })?;
    #[cfg(windows)]
    {
        let text = real.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(stripped));
        }
    }
    Ok(real)
}

/// Opens a file that a command could have replaced: a plain one only, and never through a link.
pub fn open_plain(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        // A pipe would wait here for someone to write to it.
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

pub struct ResolvedPaths {
    pub read: Vec<PathBuf>,
    pub list: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
}

fn dedup(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
}

/// `path`, which must be the real one: a link in its place would open where it leads.
pub(crate) fn still_real(path: &Path) -> Result<PathBuf, SandboxError> {
    let real = canonical(path)?;
    let given = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"));
    if real != given.map_or(path, Path::new) {
        return Err(SandboxError::InvalidSpec(format!(
            "allowlist path {} is, or is under, a link, so nothing ran. Fix: name the real path, or have the owner remove the link",
            path.display()
        )));
    }
    Ok(real)
}

/// Declared paths, checked to be real. Writable paths are also readable.
pub fn resolve(spec: &SandboxSpec) -> Result<ResolvedPaths, SandboxError> {
    let all = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|p| still_real(p))
            .collect::<Result<Vec<_>, _>>()
    };
    let write = all(&spec.write_paths)?;
    let mut read = all(&spec.read_paths)?;
    read.extend(write.iter().cloned());
    Ok(ResolvedPaths {
        read: dedup(read),
        list: dedup(all(&spec.list_paths)?),
        write: dedup(write),
    })
}

/// Directories every process needs to run at all (loaders, libraries), and the devices, each by
/// name, since `/dev` also holds what is other programs' business. Only paths
/// that exist on this host are returned. Every one is read-only: backends only ever pass them to
/// read rules, never to write rules.
pub fn system_read_paths() -> Vec<PathBuf> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/usr",
            "/bin",
            "/sbin",
            "/System",
            "/Library",
            "/private/etc",
            "/private/var/db",
            "/private/var/select",
            "/dev/null",
            "/dev/zero",
            "/dev/random",
            "/dev/urandom",
            "/dev/fd",
            "/dev/dtracehelper",
            // Homebrew's prefixes (Apple silicon, then Intel), so a sandboxed command can run
            // the tools and libraries installed with it, but never change them.
            "/opt/homebrew",
            "/usr/local/opt",
            "/usr/local/Cellar",
        ]
    } else {
        &[
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib32",
            "/lib64",
            "/libx32",
            "/etc",
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
        ]
    };
    candidates
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .chain(crate::timeout::dir())
        .collect()
}

/// The folders under a home that macOS guards with a privacy prompt the first time a program
/// reads inside them (Desktop, Documents, Downloads, the Music and Photos libraries, Movies,
/// iCloud Drive, cloud-storage apps). Programs that walk a broad tree skip these so the walk
/// never asks the owner for access it doesn't need. The home is made canonical when it exists.
pub fn protected_folders(home: &Path) -> Vec<PathBuf> {
    const NAMES: &[&str] = &[
        "Desktop",
        "Documents",
        "Downloads",
        "Movies",
        "Music",
        "Pictures",
        "Library/CloudStorage",
        "Library/Mobile Documents",
    ];
    let home = canonical(home).unwrap_or_else(|_| home.to_path_buf());
    NAMES.iter().map(|name| home.join(name)).collect()
}
