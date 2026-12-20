//! Stamp the engine shared by the CLI and daemon. Builds never fetch or assume a tag is on main.
use serde_json::json;
use std::{env, path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(["--no-optional-locks", "--no-replace-objects"])
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn watch(name: &str) {
    // A worktree has its own HEAD and index but shares the loose and packed refs.
    if let Some(path) = git(&["rev-parse", "--git-path", name]) {
        let path = Path::new(&path);
        // A packed ref becomes a new loose file on the next fetch or commit.
        if let Some(existing) = path.ancestors().find(|p| p.exists())
            && (existing == path || name.starts_with("refs/"))
        {
            println!("cargo:rerun-if-changed={}", existing.display());
        }
    }
}

fn complete_range(commit: &str, tip: &str) -> bool {
    if git(&["rev-parse", "--is-shallow-repository"]).as_deref() == Some("false") {
        return true;
    }
    // A shallow boundary before the common history doesn't affect the answer. If either
    // divergent side hits a parentless commit (or our walk limit), we can't prove a negative.
    git(&[
        "rev-list",
        "--parents",
        "--max-count=129",
        &format!("{commit}...{tip}"),
    ])
    .is_some_and(|log| log.lines().count() < 129 && log.lines().all(|line| line.contains(' ')))
}

fn main() {
    println!("cargo:rerun-if-env-changed=OURO_V2_VERSION");
    for path in [
        "build.rs",
        "../../Cargo.toml",
        "../../Cargo.lock",
        "../../crates",
        "../../senses",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let version = env::var("OURO_V2_VERSION")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into());
    // A source archive unpacked inside another checkout must not inherit its identity.
    let tracked = git(&["ls-files", "--error-unmatch", "Cargo.toml"]).is_some();
    let head = tracked
        .then(|| git(&["rev-parse", "--verify", "HEAD^{commit}"]))
        .flatten();
    let mut main = None;
    let mut base = None;
    let mut on_main = None;
    let mut dirty = None;
    let mut history = Vec::new();
    let mut missing = Vec::new();
    if let Some(commit) = &head {
        for name in [
            "HEAD",
            "index",
            "packed-refs",
            "shallow",
            "refs/remotes/origin/main",
        ] {
            watch(name);
        }
        if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
            watch(&branch);
        }
        dirty = git(&[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--",
            "../../Cargo.toml",
            "../../Cargo.lock",
            "../../crates",
            "../../senses",
        ])
        .map(|s| !s.is_empty());
        main = git(&["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"]);
        if let Some(tip) = &main {
            let bases = git(&["merge-base", "--all", commit, tip]);
            base = bases.clone().filter(|s| s.lines().count() == 1);
            if base.as_ref() == Some(commit) {
                on_main = Some(true);
            } else if bases.is_some() && complete_range(commit, tip) {
                on_main = Some(false);
                if let Some(log) = git(&["rev-list", "--max-count=64", &format!("{commit}..{tip}")])
                {
                    missing.extend(log.lines().map(str::to_owned));
                }
            } else if base.as_ref() == Some(tip) {
                on_main = Some(false);
            } else {
                base = None;
            }
        }
        if let Some(log) = git(&["rev-list", "--first-parent", "--max-count=64", commit]) {
            history.extend(log.lines().map(str::to_owned));
        }
    }
    if env::var("PROFILE").as_deref() == Ok("release") && (head != main || dirty == Some(true)) {
        println!(
            "cargo:warning=This build isn't verified as the clean origin/main tip. Test it in target/; use `ouro-v2 update` to install a release."
        );
    }
    let build = json!({
        "version": version, "commit": head, "on_main": on_main, "main": main,
        "dirty": dirty, "base": base, "history": history, "missing": missing,
    });
    println!("cargo:rustc-env=OURO_ENGINE_BUILD={build}");
}
