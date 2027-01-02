use std::process::Command;
#[test]
fn probe_real_download() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("b");
    std::fs::create_dir(&bin).unwrap();
    for t in ["tar", "gzip", "sh"] {
        std::os::unix::fs::symlink(format!("/usr/bin/{t}"), bin.join(t)).unwrap();
    }
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", &bin)
            .output()
            .unwrap();
        eprintln!(
            "$ {args:?} -> {:?}\n{}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["git", "status"]);
    run(&["git", "install"]);
    run(&["git", "install"]);
    run(&["git", "status"]);
    run(&["git", "install", "--force"]);
    run(&["git", "status", "--json"]);
    run(&["git"]);
    run(&["clone", "https://github.com/octocat/Hello-World.git"]);
    let root = home.path().join(".ouro-cli/tools/git");
    let bare = Command::new(root.join("bin/git"))
        .args([
            "ls-remote",
            "https://github.com/octocat/Hello-World.git",
            "HEAD",
        ])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", &bin)
        .output()
        .unwrap();
    eprintln!("bare env: {bare:?}");
    eprintln!(
        "{:?}",
        Command::new("/bin/ls")
            .arg("-la")
            .arg(root.parent().unwrap())
            .output()
            .unwrap()
    );
    panic!("show");
}
