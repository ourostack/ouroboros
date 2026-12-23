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

pub struct ResolvedPaths {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
}

fn dedup(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
}

/// Declared paths made canonical. Writable paths are also readable.
pub fn resolve(spec: &SandboxSpec) -> Result<ResolvedPaths, SandboxError> {
    let write = spec
        .write_paths
        .iter()
        .map(|p| canonical(p))
        .collect::<Result<Vec<_>, _>>()?;
    let mut read = spec
        .read_paths
        .iter()
        .map(|p| canonical(p))
        .collect::<Result<Vec<_>, _>>()?;
    read.extend(write.iter().cloned());
    Ok(ResolvedPaths {
        read: dedup(read),
        write: dedup(write),
    })
}

/// Directories every process needs to run at all (loaders, libraries, devices). Only paths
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
            "/dev",
            // Homebrew's prefixes (Apple silicon, then Intel), so a sandboxed command can run
            // the tools and libraries installed with it, but never change them.
            "/opt/homebrew",
            "/usr/local/opt",
            "/usr/local/Cellar",
        ]
    } else {
        &[
            "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/etc", "/dev",
        ]
    };
    candidates
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .chain(crate::timeout::dir())
        .collect()
}
