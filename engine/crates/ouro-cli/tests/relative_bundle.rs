//! An agent whose `agent.json` has no name is named by its bundle's folder, also when `--bundle`
//! is a path without that name in it. With neither `--bundle` nor `--agent`, a command finds the
//! agent by the folder it runs in, or else the only one on ouro-v2.

use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_relative_bundle_path_still_names_the_agent_and_its_sync_commits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("twin.ouro");
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(root.join("agent.json"), r#"{"sync": {"enabled": true}}"#).unwrap();
    let ouro = |cwd: &Path, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
        c.current_dir(cwd).args(args).stdin(Stdio::null());
        c
    };
    for (cwd, bundle) in [(root.clone(), "."), (root.join("state"), "..")] {
        let out = ouro(&cwd, &["status", "--bundle", bundle, "--json"])
            .output()
            .unwrap();
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["data"]["agent"], "twin", "--bundle {bundle}: {said}");
    }

    git(
        dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["remote", "add", "origin", "../remote.git"]);
    git(&root, &["add", "-A"]);
    let first = [
        "-c",
        "user.name=o",
        "-c",
        "user.email=o@x",
        "commit",
        "-qm",
        "first",
    ];
    git(&root, &first);
    git(&root, &["push", "-q", "origin", "main"]);
    std::fs::write(root.join("diary.md"), "hi\n").unwrap();

    let up = ["up", "--foreground", "--bundle", ".", "--synthetic"];
    let mut daemon = ouro(&root, &up)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let record = root.join("state/bundle-sync.json");
    let started = Instant::now();
    while !record.exists() && started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert_eq!(
        git(
            &dir.path().join("remote.git"),
            &["log", "-1", "--format=%an:%s"]
        ),
        "twin:twin sync: update",
        "{}",
        std::fs::read_to_string(record).unwrap_or_default()
    );
}

/// Runs `ouro-v2 <args> --json` in `cwd` with `home` as the person's home folder.
fn typed(home: &Path, cwd: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .current_dir(cwd)
        .args(args)
        .arg("--json")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OURO_AGENT_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

#[test]
fn a_command_with_no_flag_finds_the_only_agent_on_ouro_v2() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let agents = home.join("AgentBundles");
    let agent = |name: &str, json: &str, engine: &str| {
        let root = agents.join(format!("{name}.ouro"));
        write(&root.join("agent.json"), json);
        write(&root.join("bundle-meta.json"), engine);
    };
    const V2: &str = r#"{"engine": "rust-v2"}"#;
    let status = |cwd: &Path| typed(&home, cwd, &["status"]);

    let none = status(&elsewhere);
    assert_eq!(none["error"]["code"], "agent_not_found", "{none}");
    let fix = none["error"]["fix"].as_str().unwrap();
    assert!(fix.contains("`ouro hatch`"), "{fix}");

    // None of these is an agent it may pick: v1's, a library, and one that is turned off.
    agent("butler", "{}", "{}");
    agent("Guide", r#"{"kind": "library"}"#, V2);
    assert_eq!(status(&elsewhere)["error"]["code"], "agent_not_found");
    let up = typed(&home, &elsewhere, &["up"]);
    assert_eq!(up["error"]["code"], "agent_not_found", "{up}");
    assert!(!agents.join("butler.ouro/state").exists());
    agent("resting", r#"{"enabled": false}"#, V2);
    let off = status(&elsewhere);
    assert_eq!(off["error"]["code"], "which_agent", "{off}");
    assert_eq!(off["error"]["valid"], serde_json::json!(["resting"]));

    agent("twin", "{}", V2);
    assert_eq!(status(&elsewhere)["data"]["agent"], "twin");

    // The folder a command runs in still decides, on ouro-v2 or not, also when it lost its agent.json.
    let butler = agents.join("butler.ouro");
    assert_eq!(status(&butler)["data"]["agent"], "butler");
    let emptied = dir.path().join("emptied.ouro");
    std::fs::create_dir_all(&emptied).unwrap();
    let said = status(&emptied);
    let problem = said["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("not an .ouro bundle"), "{said}");

    // From any folder inside it too.
    write(&butler.join("notes/today/a.md"), "");
    let inside = status(&butler.join("notes/today"));
    assert_eq!(inside["data"]["agent"], "butler");

    // A command given an agent names it in what to run next, which could otherwise reach another.
    let given = typed(
        &home,
        &elsewhere,
        &["bundle", "inspect", "--bundle", butler.to_str().unwrap()],
    );
    let commands = given["next"].as_array().unwrap();
    assert!(!commands.is_empty(), "{given}");
    for next in commands {
        let command = next["command"].as_str().unwrap();
        assert!(command.contains(" --agent butler"), "{command}");
    }

    // A command that is about no agent leaves the only one alone.
    typed(&home, &elsewhere, &["version"]);
    assert!(!agents.join("twin.ouro/state").exists());

    // Another agent's sign is its database, and one whose agent.json is broken still counts.
    write(&agents.join("my pal.ouro/state/ouro.db"), "");
    write(&agents.join("my pal.ouro/agent.json"), "{");
    let several = status(&elsewhere);
    let pal = ouro_core::ouro_cli::shell_word("my pal");
    assert_eq!(several["error"]["code"], "which_agent", "{several}");
    assert_eq!(
        several["error"]["fix"],
        format!("run it again with `--agent {pal}` or `--agent twin`")
    );
    let nobody = typed(&home, &elsewhere, &["status", "--agent", "nobody"]);
    let fix = nobody["error"]["fix"].as_str().unwrap();
    assert!(fix.contains(&format!("--agent {pal}")), "{fix}");
    assert_eq!(
        typed(&home, &elsewhere, &["status", "--agent", "twin"])["data"]["agent"],
        "twin"
    );
}
