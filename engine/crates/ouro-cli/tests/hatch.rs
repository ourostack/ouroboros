//! `ouro-v2 hatch` as somebody's agent runs it: the real program, in a home of its own.

use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn ouro(home: &Path, args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(args)
        .arg("--json")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    let text = if out.stdout.is_empty() {
        out.stderr
    } else {
        out.stdout
    };
    let text = String::from_utf8(text).unwrap();
    let json = serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{e}: {text}"));
    (out.status.code().unwrap(), json)
}

struct Down<'a>(&'a Path);

impl Drop for Down<'_> {
    fn drop(&mut self) {
        ouro(self.0, &["down", "--agent", "Juniper"]);
    }
}

#[test]
fn an_agent_is_made_from_an_answers_file() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("answers.json");
    let file = file.to_str().unwrap();
    let mut answers = json!({
        "agentName": "Juniper", "humanName": "Nora", "helpWith": "school emails",
        "computer": ouro_core::turn::local_host_id(), "provider": "synthetic",
    });
    std::fs::write(file, answers.to_string()).unwrap();
    let _down = Down(home.path());

    let (exit, made) = ouro(home.path(), &["hatch", "--answers", file]);
    assert_eq!(exit, 0, "{made}");
    assert_eq!(made["data"]["already_here"], false, "{made}");
    let (exit, said) = ouro(
        home.path(),
        &["run-turn", "--agent", "Juniper", "--message", "hello"],
    );
    assert_eq!(exit, 0, "{said}");

    // Running it again leaves the agent as it is.
    answers["helpWith"] = json!("something else");
    std::fs::write(file, answers.to_string()).unwrap();
    let tacit = home
        .path()
        .join("AgentBundles/Juniper.ouro/psyche/TACIT.md");
    let before = std::fs::read_to_string(&tacit).unwrap();
    assert!(before.contains("> school emails"), "{before}");
    let (exit, again) = ouro(home.path(), &["hatch", "--answers", file]);
    assert_eq!(exit, 0, "{again}");
    assert_eq!(again["data"]["already_here"], true, "{again}");
    assert_eq!(std::fs::read_to_string(&tacit).unwrap(), before);
}

#[test]
fn a_code_asked_for_with_a_key_in_the_answers_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("answers.json");
    let answers = json!({
        "agentName": "Juniper", "humanName": "Nora", "helpWith": "school emails",
        "computer": ouro_core::turn::local_host_id(), "provider": "synthetic",
    });
    std::fs::write(&file, answers.to_string()).unwrap();
    // A file named from the folder it is in, and a fix that works from any other.
    let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
        .args(["hatch", "--answers", "answers.json", "--sign-in", "--json"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("OURO_AGENT_HOME")
        .output()
        .unwrap();
    let said = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    let said: Value = serde_json::from_str(said.trim()).unwrap_or_else(|e| panic!("{e}: {said}"));
    let error = &said["error"];
    assert!(
        error["problem"].as_str().unwrap().contains("--sign-in"),
        "{said}"
    );
    let folder = home.path().file_name().unwrap().to_str().unwrap();
    assert!(error["fix"].as_str().unwrap().contains(folder), "{said}");
    assert!(!home.path().join("AgentBundles").exists());
}
