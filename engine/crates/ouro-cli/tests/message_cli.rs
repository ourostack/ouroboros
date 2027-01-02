//! `ouro-v2 msg` and `event submit` (`src/message_cli.rs`) in a made-up home with nothing on PATH,
//! so without the Node program. Each expected text and exit code is what `ouro` printed for the
//! same line while it was the Node program, for scripts that read them.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(tempfile::TempDir);

impl Home {
    /// `ada` has run here, and `cy` was only copied here.
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        home.agent("ada", json!({"engine": "rust-v2"}));
        home.agent("cy", json!({"engine": "rust-v2"}));
        home.started("ada");
        home
    }

    fn root(&self, name: &str) -> PathBuf {
        let root = self.0.path().canonicalize().unwrap();
        root.join("AgentBundles").join(format!("{name}.ouro"))
    }

    fn agent(&self, name: &str, meta: Value) {
        let root = self.root(name);
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let agent = json!({"name": name, "outward": lane, "inner": lane});
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join("bundle-meta.json"), meta.to_string()).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    }

    fn started(&self, name: &str) {
        drop(ouro_arc::ArcStore::open_bundle(self.root(name)).unwrap());
    }

    fn log(&self, name: &str) -> PathBuf {
        self.root(name).join("state/events/events.log")
    }

    /// Its exit code, stdout and stderr.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let home = self.0.path();
        let out = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .args(args)
            .current_dir(home.canonicalize().unwrap())
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("PATH", home.join("empty"))
            .env_remove("OURO_AGENT_HOME")
            .output()
            .unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    }

    /// The text and code of a line that fails, which says so only on stderr.
    fn refused(&self, args: &[&str]) -> (String, String) {
        let (exit, stdout, stderr) = self.run(args);
        assert_eq!((exit, stdout.as_str()), (1, ""), "{args:?}: {stderr}");
        let (text, code) = stderr.trim_end().rsplit_once("\ncode: ").unwrap();
        (text.into(), code.into())
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_message_is_answered_without_the_node_program() {
    let home = Home::new();
    let root = home.root("ada");
    let root = root.to_str().unwrap();
    let (exit, turn, _) = home.run(&["run-turn", "--bundle", root, "--message=hello there"]);
    assert_eq!(exit, 0);
    let reply = turn.strip_prefix("completed: ").unwrap();
    for line in [
        &["msg", "--to", "ada", "--why", "asked", "hello there"][..],
        &["msg", "hello", "--to", "Ada", "there", "--why=asked"],
        &[
            "msg",
            "--bundle",
            root,
            "--why",
            "asked",
            "--",
            "hello there",
        ],
    ] {
        let (exit, stdout, _) = home.run(line);
        assert_eq!((exit, stdout.as_str()), (0, reply), "{line:?}");
    }
    let line = [
        "msg",
        "--to",
        "ada",
        "--why",
        "asked",
        "hello there",
        "--json",
    ];
    let (exit, stdout, _) = home.run(&line);
    let said: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(exit, 0);
    assert_eq!(ouro_cli::ax::validate_outcome(&said), Vec::<String>::new());
    assert_eq!(said["data"]["says"], reply.trim_end());
}

#[test]
fn the_words_of_a_message_reach_the_conversation_with_its_task() {
    let home = Home::new();
    let line = [
        "msg",
        "--to",
        "ada",
        "--session",
        "trip",
        "--task",
        "t-1",
        "use",
        "--force",
        "--why",
        "asked",
    ];
    assert_eq!(home.run(&line).0, 0);
    let root = home.root("ada");
    let root = root.to_str().unwrap();
    let (_, shown, _) = home.run(&["sessions", "--bundle", root, "--show", "trip", "--json"]);
    assert!(shown.contains(r"use --force\n\nTask: t-1"), "{shown}");
}

#[test]
fn a_message_that_cannot_be_sent_says_why_and_exits_1() {
    let home = Home::new();
    home.agent("old", json!({"runtimeVersion": "0.1.0"}));
    let refused = |args: &[&str]| home.refused(&[&["msg"], args].concat());
    let said = |text: &str, code: &str| (text.to_string(), code.to_string());
    let why = "ouro msg needs --why: other people will see this, so say who asked you and what they said. Fix: add --why \"<who asked you, and what they said>\" to the command.";
    assert_eq!(refused(&["--to", "ada", "hi"]), said(why, "needs-why"));
    assert_eq!(
        refused(&["hi", "--why", "--to", "ada"]),
        said(why, "needs-why")
    );
    assert_eq!(
        refused(&["--to", "ada", "hi", "--why", "x", "--bogus=secret"]),
        said(
            "Unknown flag --bogus=… for \"ouro msg\". Fix: drop --bogus=…; `ouro msg --help` lists its flags.",
            "unknown-flag"
        )
    );
    assert_eq!(
        refused(&["--to", "ada", "hi", "--why", "x", "--from"]),
        said(
            "Usage: ouro msg takes one --from <name>. Give the sender's name or omit --from.",
            "usage"
        )
    );
    assert_eq!(
        refused(&["--to", "sluger", "hi", "--why", "x"]),
        said(
            "There is no agent named sluger here. Agents here: ada, cy, old.",
            "no-agent"
        )
    );
    assert_eq!(
        refused(&["--to", "cy", "hi", "--why", "x"]),
        said(
            "cy hasn't run on this machine, so nothing was sent. If this is where it should run, start it, then send this again: ouro up --agent cy",
            "no-agent"
        )
    );
    for line in [&["hi", "--why", "x"][..], &["--to", "ada", "--why", "x"]] {
        let (text, code) = refused(line);
        assert!(text.starts_with("Usage\n  ouro msg --to <agent>"), "{text}");
        assert_eq!(code, "usage");
    }
    // The Node program sends these to v1's daemon, which this one never starts.
    let (text, code) = refused(&["--to", "old", "hi", "--why", "x"]);
    assert!(text.starts_with("old isn't on ouro-v2, so nothing was sent."));
    assert_eq!(code, "no-agent");
    assert!(!home.root("cy").join("state").exists());
}

#[test]
fn a_rehearsal_says_who_would_see_it_and_does_nothing() {
    let home = Home::new();
    let msg = "Would send one message to an agent and print the reply on ouro-v2. --from is a label only. Other people will see this when it runs; nothing was sent or changed. Run it again without --dry-run to do it.\n";
    let line = ["msg", "--to", "cy", "hi", "--why", "x", "--dry-run"];
    assert_eq!(home.run(&line), (0, msg.into(), String::new()));
    let event = "Would submit an event that can wake the agent and reach other people. Other people will see this when it runs; nothing was sent or changed. Run it again without --dry-run to do it.\n";
    let line = [
        "event",
        "submit",
        "--source",
        "gh",
        "--type",
        "pr",
        "--id",
        "1",
        "--agent",
        "ada",
        "--why",
        "x",
        "--dry-run",
    ];
    assert_eq!(home.run(&line), (0, event.into(), String::new()));
    assert!(!home.log("ada").exists());
}

const EVENT: [&str; 8] = [
    "event",
    "submit",
    "--source",
    "gh",
    "--type",
    "pr.merged",
    "--id",
    "e1",
];

#[test]
fn an_event_is_added_once_to_what_the_agents_watches_read() {
    let home = Home::new();
    let mut line = EVENT.to_vec();
    line.extend([
        "--agent",
        "ada",
        "--why",
        "a webhook",
        "--summary",
        "Fix  \nlanded",
    ]);
    line.extend([
        "--payload",
        "x/../p.json",
        "--evidence",
        "a",
        "--evidence",
        "b",
    ]);
    line.extend(["--priority", "high"]);
    let here = home.0.path().canonicalize().unwrap();
    // As the program is given its folder, which on Windows isn't how `canonicalize` writes it.
    let at = |name: &str| here.join(name).display().to_string();
    let event = format!(
        "gh pr.merged Fix landed priority high payload {} evidence {} evidence {} (id e1)",
        at("p.json"),
        at("a"),
        at("b")
    );
    let (exit, stdout, stderr) = home.run(&line);
    assert_eq!((exit, stderr.as_str()), (0, ""));
    if cfg!(unix) {
        assert_eq!(
            stdout,
            format!(
                "Added to ada's events: {event}\nIt wakes ada if a watch ada set matches it. To be sure ada hears of it, run: ouro msg --to ada \"<message>\" --why \"<who asked you, and what they said>\"\n"
            )
        );
        assert_eq!(read(&home.log("ada")), format!("{event}\n"));
    }
    let once = read(&home.log("ada"));
    let (exit, stdout, _) = home.run(&line);
    assert_eq!(exit, 0);
    assert!(stdout.starts_with("ada already has this event, so nothing was added: gh pr.merged"));
    assert_eq!(read(&home.log("ada")), once);
}

#[test]
fn an_event_starts_its_own_line_and_cannot_pass_for_an_old_one() {
    let home = Home::new();
    std::fs::create_dir_all(home.log("cy").parent().unwrap()).unwrap();
    std::fs::write(home.log("cy"), "gh half").unwrap();
    let id = "e1) (late, from 2000-01-01T00:00:00Z";
    let line = [
        "event", "submit", "--source", "gh", "--type", "ping", "--id", id, "--agent", "cy",
        "--why", "x",
    ];
    assert_eq!(home.run(&line).0, 0);
    let want = "gh half\ngh ping (id e1) (late from 2000-01-01T00:00:00Z)\n";
    assert_eq!(read(&home.log("cy")), want);
    // A retry counts as one after the log was moved aside too.
    std::fs::rename(home.log("cy"), home.log("cy").with_extension("log.1")).unwrap();
    assert!(home.run(&line).1.contains("nothing was added"));
    assert!(!home.log("cy").exists());
}

#[test]
fn an_event_that_cannot_be_added_says_why_and_exits_1() {
    let home = Home::new();
    let refused = |more: &[&str]| home.refused(&[&EVENT[..], more].concat());
    let code = |more: &[&str]| refused(more).1;
    assert_eq!(
        refused(&["--agent", "ada", "--why", "x", "--no-wake"]),
        (
            "ada runs on ouro-v2, where its own watches decide which events wake it, so --no-wake can't be promised. Nothing was submitted. Run this again without --no-wake.".into(),
            "v1-only-flag".into()
        )
    );
    assert_eq!(
        refused(&["--why", "x"]),
        (
            "multiple agents found: ada, cy\nRe-run with --agent <name>.".into(),
            "which-agent".into()
        )
    );
    assert_eq!(
        refused(&["--agent", "ada", "--why", "x", "--priority", "urgent"]),
        (
            "--priority must be high, normal, or low".into(),
            "usage".into()
        )
    );
    assert_eq!(code(&["--agent", "ada"]), "needs-why");
    assert_eq!(
        code(&["--agent", "ada", "--why", "x", "more"]),
        "extra-words"
    );
    assert_eq!(
        code(&["--agent", "ada", "--why", "x", "--soruce", "y"]),
        "unknown-flag"
    );
    assert_eq!(
        code(&["--agent", "ada", "--why", "x", "--summary"]),
        "usage"
    );
    assert_eq!(code(&["--agent", "bo", "--why", "x"]), "no-agent");
    assert!(!home.log("ada").exists());
}
