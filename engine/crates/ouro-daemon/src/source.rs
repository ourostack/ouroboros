//! Shared by the build script and local installer. Neither trusts a cached clean flag alone.
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command, time::UNIX_EPOCH};

pub const INPUTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "crates",
    "senses",
    ".cargo/config",
    ".cargo/config.toml",
    "../.cargo/config",
    "../.cargo/config.toml",
];

pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["--no-optional-locks", "--no-replace-objects"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

pub fn upstream(dir: &Path) -> Option<String> {
    let remote = git(dir, &["remote", "get-url", "--all", "origin"])?;
    let url = remote.trim();
    let repo = url.trim_end_matches('/');
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    matches!(
        repo,
        "https://github.com/ourostack/ouroboros"
            | "git@github.com:ourostack/ouroboros"
            | "ssh://git@github.com/ourostack/ouroboros"
    )
    .then(|| url.to_owned())
}

pub fn dirty(engine: &Path) -> Option<bool> {
    let mut args = vec!["status", "--porcelain", "--untracked-files=all", "--"];
    args.extend_from_slice(INPUTS);
    git(engine, &args).map(|s| !s.is_empty())
}

/// A local-only receipt. Include mtimes to catch an edit made after stamping and restored
/// after compilation. Published releases never depend on the build machine's file times.
pub fn inputs(engine: &Path) -> Option<String> {
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend_from_slice(INPUTS);
    let paths = git(engine, &args)?;
    if paths.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for name in paths.split_terminator('\0') {
        let path = engine.join(name);
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(
            meta.modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos()
                .to_le_bytes(),
        );
        hash.update(meta.len().to_le_bytes());
        hash.update(fs::read(path).ok()?);
    }
    Some(format!("{:x}", hash.finalize()))
}
