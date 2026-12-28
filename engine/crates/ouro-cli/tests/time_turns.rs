//! `ouro-v2 time-turns` times the engine on an agent of its own and leaves every other one alone,
//! and `run-turn` says that its turn is kept, and where to time instead.

use ouro_cli::run;
use ouro_daemon::{ControlConfig, ControlServer, Daemon, SyntheticModel};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// An agent named `real` under `home`, whose lanes use `provider`.
fn agent(home: &Path, provider: &str) -> PathBuf {
    let root = home.join("AgentBundles/real.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    let lane = json!({"provider": provider, "model": "some-model"});
    let agent = json!({"name": "real", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

/// Every file under `dir` and what is in it.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.insert(path.clone(), Vec::new());
            found.extend(files(&path));
        } else {
            let bytes = std::fs::read(&path).unwrap();
            found.insert(path, bytes);
        }
    }
    found
}

#[test]
fn timing_uses_a_throwaway_agent_and_leaves_the_real_one_as_it_was() {
    let home = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let real = agent(home.path(), "anthropic");
    let before = files(&real);
    // From inside the real agent's folder, where every other command would pick it.
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["time-turns", "--count", "3", "--json"])
        .current_dir(&real)
        .env("HOME", home.path())
        .env("OURO_AGENT_HOME", home.path().join("AgentBundles"))
        .env("TMPDIR", scratch.path())
        .env("TMP", scratch.path())
        .env("TEMP", scratch.path())
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["data"]["count"], 3, "{v}");
    let ms = |key: &str| v["data"][key].as_f64().unwrap();
    assert!(ms("min_ms") > 0.0, "{v}");
    assert!(
        ms("min_ms") <= ms("p50_ms") && ms("p95_ms") <= ms("max_ms"),
        "{v}"
    );
    assert!(files(&real) == before, "it touched the real agent");
    // On a Mac the engine keeps its `timeout` command there, one copy for every agent.
    let shared = ["ouro-bin", "ouro-bin/timeout"].map(|name| scratch.path().join(name));
    let mut left: Vec<_> = files(scratch.path()).into_keys().collect();
    left.retain(|path| !(cfg!(target_os = "macos") && shared.contains(path)));
    assert!(left.is_empty(), "left behind: {left:?}");
}

fn call(args: &[&str]) -> (i32, String) {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    (out.exit, format!("{}{}", out.stdout, out.stderr))
}

#[test]
fn an_agent_cannot_be_named_for_timing() {
    for flag in ["--agent", "--bundle"] {
        let (exit, text) = call(&["time-turns", flag, "real"]);
        assert_eq!(exit, ouro_cli::EXIT_USAGE, "{text}");
    }
    let (exit, text) = call(&["time-turns", "--count", "0"]);
    assert_eq!(exit, ouro_cli::EXIT_USAGE, "{text}");
}

#[test]
fn a_turn_on_a_real_agent_says_it_is_kept_and_names_the_way_to_time() {
    let home = tempfile::tempdir().unwrap();
    let root = agent(home.path(), "anthropic");
    let bundle = root.to_str().unwrap();
    let turn = ["run-turn", "--bundle", bundle, "--message", "hi"];

    // Whoever reads the reply off stdout, as `ouro msg` does, gets the reply alone.
    let args = [&turn[..], &["--synthetic"]].concat();
    let args: Vec<String> = args.into_iter().map(String::from).collect();
    let out = run(&args, &mut Cursor::new(Vec::new()));
    assert_eq!(out.exit, 0, "{}", out.stderr);
    assert!(out.stdout.starts_with("completed: "), "{}", out.stdout);
    assert!(!out.stdout.contains("time-turns"), "{}", out.stdout);
    let text = out.stderr;
    assert!(
        text.contains("used the offline model and is kept in real's record (session cli)"),
        "{text}"
    );

    let daemon = Arc::new(Daemon::open(&root).unwrap());
    let model = Arc::new(SyntheticModel);
    let _server = ControlServer::start(daemon, model, None, ControlConfig::default()).unwrap();
    let (exit, text) = call(&[&turn[..], &["--json"]].concat());
    assert_eq!(exit, 0, "{text}");
    let v: Value = serde_json::from_str(text.trim()).unwrap();
    let note = v["data"]["note"].as_str().unwrap();
    assert!(note.contains("used the model its daemon runs on, the live one unless"));
    assert!(note.contains("is kept in real's record"), "{note}");
    assert!(note.contains("`ouro-v2 time-turns`"), "{note}");
    assert!(!v["data"]["text"].as_str().unwrap().contains("time-turns"));
    let next = v["next"].to_string();
    assert!(next.contains("ouro-v2 time-turns --json"), "{next}");
}

#[test]
fn a_made_up_agents_turn_says_nothing_of_it() {
    let home = tempfile::tempdir().unwrap();
    let root = agent(home.path(), "synthetic");
    let (exit, text) = call(&[
        "run-turn",
        "--bundle",
        root.to_str().unwrap(),
        "--message",
        "hi",
    ]);
    assert_eq!(exit, 0, "{text}");
    assert!(!text.contains("time-turns"), "{text}");
}

#[test]
fn help_says_that_a_turn_is_kept_and_where_to_time() {
    let (_, help) = call(&["run-turn", "--help"]);
    assert!(
        help.contains("uses the agent's live model and is kept in its record"),
        "{help}"
    );
    assert!(help.contains("as one with `--synthetic` is too"), "{help}");
    assert!(help.contains("`ouro-v2 time-turns`"), "{help}");
}
