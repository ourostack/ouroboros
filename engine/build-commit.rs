//! The build script every engine binary shares (`build = "../../build-commit.rs"`): it hands
//! the git commit the binary is built from to `env!("OURO_BUILD_COMMIT")`, so `--version`, the
//! sense heartbeat and `ouro-v2 doctor` can say what is running. Without a git checkout (a
//! container build) it takes the `OURO_BUILD_COMMIT` the build was given, else leaves it empty.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-env-changed=OURO_BUILD_COMMIT");
    let commit = git(&["rev-parse", "HEAD"])
        .or_else(|| std::env::var("OURO_BUILD_COMMIT").ok())
        .unwrap_or_default();
    println!("cargo:rustc-env=OURO_BUILD_COMMIT={commit}");
    let package = env::var("CARGO_PKG_NAME").unwrap_or_default();
    let code = Some(package)
        .filter(|package| package.starts_with("sense-"))
        .and_then(|package| code::code(Path::new("../.."), &package))
        .unwrap_or_default();
    println!("cargo:rustc-env=OURO_BUILD_CODE={code}");
    lineage(&commit);
}

use std::{env, path::Path};

#[path = "crates/ouro-cli/src/build_code.rs"]
mod code;
#[path = "crates/ouro-cli/src/build_source.rs"]
mod source;

// Build-time only: the runtime updater supplies an exit-based reader for the shared source checks.
fn source_output(command: &mut std::process::Command) -> std::io::Result<std::process::Output> {
    command.output()
}

// A shallow boundary older than the common history doesn't affect the result. If either
// divergent side ends early we cannot prove a negative.
fn complete_range(commit: &str, tip: &str) -> bool {
    git(&["rev-parse", "--is-shallow-repository"]).as_deref() == Some("false")
        || git(&[
            "rev-list",
            "--parents",
            "--max-count=129",
            &format!("{commit}...{tip}"),
        ])
        .is_some_and(|log| log.lines().count() < 129 && log.lines().all(|line| line.contains(' ')))
}

fn lineage(commit: &str) {
    let engine = Path::new("../..");
    for input in source::INPUTS {
        let path = engine.join(input);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    // Cargo builds again every time while a path it watches is missing, as `packed-refs` is in a
    // new checkout. For a ref without its own file, the folder it would be written to says so.
    for name in [
        "HEAD",
        "index",
        "config",
        "shallow",
        "packed-refs",
        "reftable/tables.list",
        "refs/remotes/origin/main",
    ]
    .into_iter()
    .chain(branch.as_deref())
    {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && let Some(existing) = Path::new(&path).ancestors().find(|p| p.exists())
            && (existing == Path::new(&path) || name.starts_with("refs/"))
        {
            println!("cargo:rerun-if-changed={}", existing.display());
        }
    }
    // In a linked worktree the loop finds the worktree's own table, and its branches are in this one.
    if let Some(common) = git(&["rev-parse", "--git-common-dir"]) {
        let table = Path::new(&common).join("reftable/tables.list");
        if table.exists() {
            println!("cargo:rerun-if-changed={}", table.display());
        }
    }
    println!("cargo:rerun-if-env-changed=OURO_V2_VERSION");
    let tag = env::var("OURO_V2_VERSION")
        .ok()
        .filter(|tag| tag.starts_with("v2-") && !tag.contains(['|', '\r', '\n']))
        .unwrap_or_default();
    let tip = source::upstream(engine)
        .and_then(|_| git(&["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"]))
        .unwrap_or_default();
    let base = if tip.is_empty() || commit.is_empty() {
        None
    } else {
        git(&["merge-base", "--all", commit, &tip])
    };
    let (on_main, missing) = match base.as_deref() {
        Some(b) if b == commit => ("true", None),
        Some(b) if b == tip || complete_range(commit, &tip) => (
            "false",
            git(&["rev-list", "--max-count=64", &format!("{commit}..{tip}")]),
        ),
        _ => ("", None),
    };
    let history = git(&["rev-list", "--first-parent", "--max-count=64", "HEAD"]);
    let base = base.filter(|s| s.lines().count() == 1).unwrap_or_default();
    let list = |s: Option<String>| s.unwrap_or_default().replace('\n', ",");
    let dirty = source::dirty(engine)
        .map(|b| b.to_string())
        .unwrap_or_default();
    // A release is built before its commit is on main, and says so once it is: engine/tools/release_ahead.py
    // writes main's commit, "true" and the base over this many commas, which every reader skips.
    let room = if tip.is_empty() { 40 + 4 + 40 } else { 0 };
    println!(
        "cargo:rustc-env=OURO_BUILD_LINEAGE={tip}|{on_main}|{dirty}|{tag}|{base}|{}|{}{}",
        list(history),
        list(missing),
        ",".repeat(room)
    );
}
