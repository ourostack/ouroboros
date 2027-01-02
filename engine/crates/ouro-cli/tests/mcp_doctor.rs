//! `ouro-v2 mcp doctor` and `mcp canary` with the real program and a made-up agent in a throwaway
//! home, where no Node program can be found.

use ouro_cli::{EXIT_DONE, EXIT_ERROR, EXIT_USAGE};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn agent(home: &Path, name: &str, meta: &Value) -> PathBuf {
    let root = home.join("AgentBundles").join(format!("{name}.ouro"));
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": name, "outward": lane, "inner": lane, "desk": false,
        "senses": {"cli": {"enabled": true}}});
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("bundle-meta.json"), meta.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
    root
}

struct Ran {
    exit: i32,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }
}

fn ouro_v2(home: &Path, args: &[&str]) -> Ran {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ouro-v2"));
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OURO_AGENT_HOME");
    // Only the system's own folders, so nothing of Node's is there.
    #[cfg(unix)]
    cmd.env("PATH", "/usr/bin:/bin");
    let out = cmd.output().unwrap();
    Ran {
        exit: out.status.code().unwrap(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

/// Stops the agent when the test ends, however it ends.
struct Stop<'a>(&'a Path);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(["down", "--agent", "ada"])
            .env("HOME", self.0)
            .env("USERPROFILE", self.0)
            .env_remove("OURO_AGENT_HOME")
            .output();
    }
}

#[test]
fn the_doctor_tells_a_stopped_agent_from_one_that_answers() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    agent(home, "ada", &json!({"engine": "rust-v2"}));

    let stopped = ouro_v2(home, &["mcp", "doctor", "--agent", "ada", "--json"]);
    assert_eq!(stopped.exit, EXIT_ERROR, "{}{}", stopped.out, stopped.err);
    let said = stopped.json();
    assert_eq!(said["ok"], false);
    assert_eq!(said["error"]["code"], "agent_not_answering", "{said}");
    assert_eq!(said["error"]["fix"], "run `ouro-v2 up --agent ada`");
    assert_eq!(said["data"]["daemon"], "not-running");
    // The server itself worked, which is what v1's word for it says.
    assert_eq!(
        said["data"]["classification"],
        "ouro-bridge-healthy-at-capture"
    );

    let _stop = Stop(home);
    let up = ouro_v2(
        home,
        &[
            "up",
            "--agent",
            "ada",
            "--synthetic",
            "--addr",
            "127.0.0.1:0",
        ],
    );
    assert_eq!(up.exit, EXIT_DONE, "{}{}", up.out, up.err);
    let well = ouro_v2(home, &["mcp", "doctor", "--agent", "ada"]);
    assert_eq!(well.exit, EXIT_DONE, "{}{}", well.out, well.err);
    assert!(well.out.starts_with("mcp doctor: ok\n"), "{}", well.out);
    assert!(well.out.contains("daemon=running"), "{}", well.out);
    assert!(
        well.out
            .contains("ouro setup --tool claude-code --agent ada")
    );

    let canary = ["mcp", "canary", "--agent", "ada", "--json"];
    let well = ouro_v2(home, &canary);
    assert_eq!(well.exit, EXIT_DONE, "{}{}", well.out, well.err);
    assert_eq!(well.json()["data"]["senses"]["cli"], "interactive");

    let mut needs = canary.to_vec();
    needs.extend(["--require-sense", "mail", "--require-sense", "voice"]);
    let missing = ouro_v2(home, &needs).json();
    let problem = missing["error"]["problem"].as_str().unwrap();
    assert!(problem.contains("missing: mail"), "{missing}");
    assert!(problem.contains("missing: voice"), "{missing}");
}

#[test]
fn an_agent_on_v1_is_left_to_v1_and_a_wrong_flag_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    agent(dir.path(), "old", &json!({"runtimeVersion": "0.1.0"}));
    let v1 = ouro_v2(dir.path(), &["mcp", "doctor", "--agent", "old"]);
    assert_eq!(v1.exit, EXIT_ERROR);
    assert!(
        v1.err.contains("`ouro mcp doctor --agent old`"),
        "{}",
        v1.err
    );
    let wrong = ouro_v2(dir.path(), &["mcp", "doctor", "--agent", "old", "--fast"]);
    assert_eq!(wrong.exit, EXIT_USAGE);
}
