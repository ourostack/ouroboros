//! The build script and the local installer use the same source and origin checks.
use std::{path::Path, process::Command};

pub const INPUTS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "build-commit.rs",
    "crates",
    "senses",
    "words",
    ".cargo/config",
    ".cargo/config.toml",
    "../.cargo/config",
    "../.cargo/config.toml",
];

pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["--no-optional-locks", "--no-replace-objects"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    // Both the build script and updater include this module. The runtime supplies its
    // exit-based reader without making the build script depend on ouro-core.
    let out = super::source_output(&mut command).ok()?;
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
