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

/// `status` once the daemon has answered it. On a busy Mac one that has just started can take longer than `status` waits, and
/// then it says so in `daemon_silent`.
fn answered_status(home: &Path, cwd: &Path) -> Value {
    let started = Instant::now();
    loop {
        let status = typed(home, cwd, &["status"]);
        if status["data"]["daemon_silent"].is_null() || started.elapsed() > Duration::from_secs(60)
        {
            return status;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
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
    assert!(fix.contains("`npx ouro.bot@latest hatch`"), "{fix}");
    assert!(fix.contains("`ouro-v2 up --synthetic`"), "{fix}");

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
    // One on v1 may be running there, so nobody is told to start it here.
    let lane = serde_json::json!({"provider": "synthetic", "model": "synthetic-1"});
    let ready = serde_json::json!({"outward": lane, "inner": lane});
    write(&agents.join("old.ouro/agent.json"), &ready.to_string());
    write(&agents.join("old.ouro/bundle-meta.json"), "{}");
    let old = typed(&home, &elsewhere, &["status", "--agent", "old"]);
    assert_eq!(old["summary"], "agent old: not running on ouro-v2", "{old}");
    assert_eq!(old["data"]["ready"], true, "{old}");
    assert_eq!(old["data"]["status"], "on_v1", "{old}");
    // v1 may be answering there, so ouro-v2 doesn't say it can't.
    let data = old["data"].as_object().unwrap();
    assert!(data["can_answer"].is_null(), "{old}");
    assert!(data["cannot_answer"].is_null(), "{old}");
    assert!(!old["next"].to_string().contains("ouro-v2 up"), "{old}");
    let nobody = typed(&home, &elsewhere, &["status", "--agent", "nobody"]);
    let fix = nobody["error"]["fix"].as_str().unwrap();
    assert!(fix.contains(&format!("--agent {pal}")), "{fix}");
    assert_eq!(
        typed(&home, &elsewhere, &["status", "--agent", "twin"])["data"]["agent"],
        "twin"
    );
}

#[test]
fn up_synthetic_with_no_agent_makes_one_to_try_that_gives_way_to_a_real_one() {
    let dir = tempfile::tempdir().unwrap();
    // Not in a folder of its own: macOS allows 103 bytes for the path of the daemon's sense socket,
    // and its temporary folder takes 59 of them.
    let home = dir.path().to_path_buf();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let tryout = home.join("AgentBundles/tryout.ouro");

    // Only that command makes one, and only when nobody was named.
    let named = typed(
        &home,
        &elsewhere,
        &["up", "--synthetic", "--agent", "nobody"],
    );
    assert_eq!(named["error"]["code"], "agent_not_found", "{named}");
    let check = typed(&home, &elsewhere, &["up", "--synthetic", "--check"]);
    assert_eq!(check["ok"], true, "{check}");
    assert!(!tryout.exists());

    let up = typed(&home, &elsewhere, &["up", "--synthetic"]);
    let status = answered_status(&home, &elsewhere);
    let said = typed(&home, &elsewhere, &["run-turn", "--message", "hello there"]);
    let again = typed(&home, &elsewhere, &["up", "--synthetic"]);
    let down = typed(&home, &elsewhere, &["down"]);
    let after = typed(&home, &elsewhere, &["status"]);

    assert_eq!(up["ok"], true, "{up}");
    assert_eq!(up["data"]["made"]["agent"], "tryout", "{up}");
    assert_eq!(up["next"][0]["command"], "ouro-v2 chat --agent tryout");
    assert_eq!(status["data"]["ready"], true, "{status}");
    assert_eq!(status["data"]["daemon_running"], true, "{status}");
    assert!(
        said.to_string().contains("synthetic reply: hello there"),
        "{said}"
    );
    assert_eq!(again["data"]["already_running"], true, "{again}");
    assert!(again["data"]["made"].is_null(), "{again}");
    assert_eq!(down["ok"], true, "{down}");
    assert_eq!(after["summary"], "agent tryout: stopped", "{after}");
    assert_eq!(after["data"]["message"], "Agent `tryout` is stopped");

    let real = home.join("AgentBundles/pebble.ouro");
    write(&real.join("agent.json"), "{}");
    write(&real.join("bundle-meta.json"), r#"{"engine": "rust-v2"}"#);
    assert_eq!(
        typed(&home, &elsewhere, &["status"])["data"]["agent"],
        "pebble"
    );
}

#[test]
fn a_folder_already_called_tryout_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let theirs = home.join("AgentBundles/tryout.ouro/notes.md");
    write(&theirs, "mine");
    let up = typed(&home, dir.path(), &["up", "--synthetic"]);
    assert_eq!(up["ok"], false, "{up}");
    assert!(
        up["error"]["fix"]
            .as_str()
            .unwrap()
            .contains("nothing else is at that path"),
        "{up}"
    );
    assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "mine");
    assert!(!theirs.with_file_name("agent.json").exists());
}
