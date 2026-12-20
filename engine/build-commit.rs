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
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
    }
    if let (Some(common), Some(branch)) = (
        git(&["rev-parse", "--git-common-dir"]),
        git(&["symbolic-ref", "-q", "HEAD"]),
    ) {
        println!("cargo:rerun-if-changed={common}/{branch}");
        println!("cargo:rerun-if-changed={common}/packed-refs");
    }
    println!("cargo:rerun-if-env-changed=OURO_BUILD_COMMIT");
    let commit = git(&["rev-parse", "HEAD"])
        .or_else(|| std::env::var("OURO_BUILD_COMMIT").ok())
        .unwrap_or_default();
    println!("cargo:rustc-env=OURO_BUILD_COMMIT={commit}");
}
