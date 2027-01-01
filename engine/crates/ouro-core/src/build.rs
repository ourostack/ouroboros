//! What this binary is: its release version and the git commit it was built from. Each engine
//! binary records its commit once at start ([`set_commit`], from its build script's
//! `OURO_BUILD_COMMIT`); `--version`, the daemon's `/v1/health`, each sense's heartbeat and
//! `ouro-v2 doctor` read it here.

use std::sync::OnceLock;

static COMMIT: OnceLock<&'static str> = OnceLock::new();
static CODE: OnceLock<&'static str> = OnceLock::new();

/// The release workflow reads this same list for Cargo, packaging and archive verification.
pub fn release_binaries() -> impl Iterator<Item = &'static str> {
    include_str!("../release-binaries.txt").split_ascii_whitespace()
}

/// The release version: the release job's `OURO_V2_VERSION` tag, else the crate version.
pub const VERSION: &str = match option_env!("OURO_V2_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// Which build this is, told apart from every other: the release tag, or the commit of a build no
/// release job made. All of those have the same [`VERSION`].
pub fn identity() -> String {
    if option_env!("OURO_V2_VERSION").is_some_and(|v| !v.is_empty()) {
        return VERSION.into();
    }
    source_build(commit())
}

fn source_build(commit: &str) -> String {
    match commit {
        "unknown" => "a source build".into(),
        // 12: arimendelow 2026-12-27, Git's usual short length for a repository this size; guess.
        commit => format!("source build {}", commit.get(..12).unwrap_or(commit)),
    }
}

/// Records the commit this binary was built from; the first call wins.
pub fn set_commit(commit: &'static str) {
    let _ = COMMIT.set(commit);
}

/// The commit this binary was built from, or `unknown` when it was built outside git or never
/// said.
pub fn commit() -> &'static str {
    COMMIT
        .get()
        .copied()
        .filter(|c| !c.is_empty())
        .unwrap_or("unknown")
}

/// Records which source this binary was built from (its build script's `OURO_BUILD_CODE`).
pub fn set_code(code: &'static str) {
    let _ = CODE.set(code);
}

/// The word for the source this binary was built from, which two builds share when they run the
/// same code. Empty when it isn't known.
pub fn code() -> &'static str {
    CODE.get().copied().unwrap_or_default()
}

/// `<name> <version> (<commit>)`, the `--version` line.
pub fn describe(name: &str) -> String {
    format!("{name} {VERSION} ({})", commit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commit_is_unknown_until_set_and_the_first_set_wins() {
        assert_eq!(commit(), "unknown");
        set_commit("");
        assert_eq!(commit(), "unknown");
        assert!(describe("x").starts_with(&format!("x {VERSION} (")));
    }

    #[test]
    fn two_source_builds_are_told_apart_by_commit() {
        assert_eq!(source_build("unknown"), "a source build");
        assert_eq!(
            source_build("0123456789abcdef"),
            "source build 0123456789ab"
        );
        assert_ne!(identity(), VERSION, "tests run in a source build");
    }
}
