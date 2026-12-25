//! A turn begun by someone below Family reads its own chat, its own files and ordinary workspace
//! work. The agent's own turns read their notes as before. Every person and message is made up.

use ouro_arc::InboundEvent;
use ouro_core::{
    CancelToken, ModelError, ModelExecutor, ModelRequest, ModelStream, ToolDescriptor, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const GUESTS: [Trust; 2] = [Trust::Acquaintance, Trust::Friend];
/// In Robin's private chat and in the notes about it, and nowhere else.
const PRIVATE: &str = "marmalade";
/// Sam's chat, where the guest turns below run.
const SAM: &str = "chat:sam";

struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Daemon,
}

fn write(root: &Path, rel: &str, text: &str) -> PathBuf {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("guests.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({
        "name": "guests", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}},
    });
    write(&root, ".gitignore", "state/\n");
    write(&root, "agent.json", &agent.to_string());
    write(&root, "psyche/SOUL.md", "Keep promises.");
    write(&root, "site/index.md", "The orchard opens at nine.");
    let note = format!("Robin ordered {PRIVATE}.\n");
    for rel in [
        "desk/_record/diary/2026-12-09.md",
        "desk/_record/notes/friend-robin.md",
        "state/senses/chat-staging/r1/list.txt",
        "state/sessions/old.txt",
        "arc/notes.md",
        "a2a/robin.txt",
        "vault/robin.txt",
        "tasks/robin/task.md",
        ".git/robin.txt",
    ] {
        write(&root, rel, &note);
    }
    let robin = json!({"id": "robin", "name": "Robin", "trustLevel": "friend", "notes": note});
    write(&root, "friends/robin.json", &robin.to_string());
    write(
        &root,
        "state/senses/chat-staging/s1/list.txt",
        "Sam's own list.",
    );
    let daemon = Daemon::open(&root).unwrap();
    for (who, dir, text) in [("robin", "r1", &*note), ("sam", "s1", "Here is my list.")] {
        let path = root.join(format!("state/senses/chat-staging/{dir}/list.txt"));
        let payload = json!({"sense_id": "chat", "params": {
            "idempotency_key": dir, "transport": "chat", "conversation_id": who,
            "sender_external_id": who, "sent_at": 1,
            "content_blocks": [{"type": "text", "text": text}],
            "attachments": [{"handle": dir, "mime": "text/plain", "bytes": 1, "path": path}],
        }});
        let event = InboundEvent {
            transport: "chat",
            idempotency_key: dir,
            payload: &payload,
        };
        daemon
            .arc_store()
            .unwrap()
            .record_inbound(&event, 1)
            .unwrap();
    }
    World {
        _dir: dir,
        root,
        daemon,
    }
}

impl World {
    /// What `tool` answers in a turn of `session` at `trust`, and whether it was an error.
    fn call(&self, session: &str, trust: Trust, tool: &str, input: Value) -> (String, bool) {
        let mut turn = TurnRequest::new(session, &format!("/tool {tool} {input}"));
        turn.trust = trust;
        self.daemon.run_turn(&turn, &SyntheticModel).unwrap();
        let arc = self.daemon.arc_store().unwrap();
        let saved = arc.session_history_blob(session).unwrap().unwrap();
        let history: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = history.iter().rev().filter_map(|m| m["content"].as_array());
        let result = blocks
            .flatten()
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        (
            result["content"].as_str().unwrap().into(),
            result["is_error"].as_bool().unwrap_or(false),
        )
    }
}

/// Notes that hold what Robin wrote, each named as a guest might.
fn notes(root: &Path) -> Vec<String> {
    let mut named = Vec::new();
    for path in [
        "desk/_record/diary/2026-12-09.md",
        "Desk/_record/notes/friend-robin.md",
        "site/../friends/robin.json",
        "state/senses/chat-staging/r1/list.txt",
        "state/sessions/old.txt",
        "arc/notes.md",
        "a2a/robin.txt",
        "vault/robin.txt",
        "tasks/robin/task.md",
        ".git/robin.txt",
    ] {
        named.push(path.to_string());
        named.push(root.join(path).to_string_lossy().into_owned());
    }
    named
}

/// Calls that ask `tool` about Robin, by the arguments it takes.
fn questions(tool: &ToolDescriptor, root: &Path) -> Vec<Value> {
    let takes = |arg: &str| tool.input_schema["properties"].get(arg).is_some();
    let mut asked = Vec::new();
    if takes("pattern") {
        asked.push(json!({"pattern": "Robin"}));
        asked.push(json!({"pattern": "**/*robin*"}));
    }
    if takes("command") {
        asked.push(json!({"command": "grep -rh Robin . ; cat */robin.*"}));
    }
    for path in notes(root) {
        if takes("path") {
            asked.push(json!({"path": path, "pattern": "ordered"}));
        }
        if takes("command") {
            asked.push(json!({"command": format!("cat '{path}'")}));
        }
    }
    asked
}

/// The tools a turn is offered.
#[derive(Default)]
struct Offered(Mutex<Vec<ToolDescriptor>>);

impl ModelExecutor for Offered {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        *self.0.lock().unwrap() = req.tools.clone();
        SyntheticModel.complete(req, cancel)
    }
}

#[test]
fn a_guest_turn_answers_from_its_own_chat() {
    let w = world();
    let offered = Offered::default();
    w.daemon
        .run_turn(&TurnRequest::new(SAM, "hello"), &offered)
        .unwrap();
    let mut tools = offered.0.into_inner().unwrap();
    let files = ["read_file", "glob", "grep", "view_image", "shell"];
    tools.retain(|tool| files.contains(&tool.name.as_str()));
    assert_eq!(tools.len(), files.len());
    let (mut asked, mut told) = (0, 0);
    for trust in GUESTS {
        for tool in &tools {
            for input in questions(tool, &w.root) {
                let (said, _) = w.call(SAM, trust, &tool.name, input.clone());
                // A refusal may repeat the path it was asked for, so `robin` counts only in a list.
                let listed = input["pattern"] == "**/*robin*" && said.contains("robin.");
                asked += 1;
                told += usize::from(said.contains(PRIVATE) || listed);
            }
        }
    }
    assert!(asked > 100, "only {asked} questions");
    assert_eq!(told, 0, "of {asked} answers");
}

#[test]
fn a_guest_opens_the_files_sent_in_its_own_chat() {
    let w = world();
    let own = w.root.join("state/senses/chat-staging/s1/list.txt");
    for trust in GUESTS {
        let (said, failed) = w.call(SAM, trust, "read_file", json!({"path": own}));
        assert!(!failed && said.contains("Sam's own list"), "{said}");
        let (said, failed) = w.call(SAM, trust, "read_file", json!({"path": "site/index.md"}));
        assert!(!failed && said.contains("orchard"), "{said}");
    }
    let (said, _) = w.call(
        "chat:robin",
        Trust::Friend,
        "read_file",
        json!({"path": own}),
    );
    assert!(!said.contains("Sam's own list"), "{said}");
}

#[test]
fn the_agents_own_work_still_reads_its_notes() {
    let w = world();
    let note = json!({"path": "desk/_record/diary/2026-12-09.md", "pattern": "ordered"});
    for trust in [Trust::Own, Trust::Family] {
        for tool in ["read_file", "grep"] {
            let (said, failed) = w.call("habit:tidy", trust, tool, note.clone());
            assert!(!failed && said.contains(PRIVATE), "{tool}: {said}");
        }
    }
}
