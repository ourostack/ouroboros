//! `acp-serve` binds each ACP session to the folder its client opened. The agent runs from
//! inside its own bundle, which has a `README.md` of its own, and two sessions open at once on
//! two repositories:
//!
//! - each reads its own repository's `README.md`, never the other's and never the bundle's;
//! - what a session writes lands in its own repository;
//! - an MCP server one session declares is that session's alone;
//! - `session/new` names the field it refuses;
//! - `session/load` opens a chat a server that has ended saved, and not one held at a higher trust.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// How long the agent may take over any one message before the test gives up on it.
const PATIENCE: Duration = Duration::from_secs(60);

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An agent bundle in `dir` that answers with the synthetic model, with a `README.md` no
/// session may read by mistake.
fn bundle(dir: &Path, name: &str) -> PathBuf {
    let root = dir.join(format!("{name}.ouro"));
    let agent = json!({
        "name": name,
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
        "senses": {"cli": {"enabled": true}},
    });
    write(&root, "agent.json", &agent.to_string());
    write(&root, "psyche/SOUL.md", "Stay sharp.");
    write(&root, "README.md", "from the bundle");
    root
}

/// `path` as the filesystem resolves it, so two spellings of one folder compare equal.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}

/// `ouro-v2 acp-serve` on a bundle, spoken to over its stdio. It is killed if the test ends
/// without closing it.
struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    inbox: Receiver<Value>,
    next_id: u64,
}

impl Agent {
    /// Starts the agent with the bundle as its working directory, where a session that
    /// ignored its `cwd` would end up.
    fn start(bundle: &Path) -> Self {
        Self::start_at(bundle, "own")
    }

    /// [`Self::start`] with `--trust <trust>`.
    fn start_at(bundle: &Path, trust: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ouro-v2"))
            .arg("acp-serve")
            .arg("--bundle")
            .arg(bundle)
            .args(["--synthetic", "--trust", trust])
            .current_dir(bundle)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, inbox) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                let message = serde_json::from_str(&line)
                    .unwrap_or_else(|e| json!({"unreadable": line, "error": e.to_string()}));
                if sender.send(message).is_err() {
                    return;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            inbox,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let stdin = self.stdin.as_mut().unwrap();
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        id
    }

    /// Reads until the reply to each of `ids` has come, returning the replies by id and the
    /// messages that came before them.
    fn until(&self, ids: &[u64]) -> (HashMap<u64, Value>, Vec<Value>) {
        let mut replies = HashMap::new();
        let mut before = Vec::new();
        while replies.len() < ids.len() {
            let message = self
                .inbox
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|e| panic!("no reply to {ids:?} ({e}) after {before:?}"));
            assert!(message.get("unreadable").is_none(), "{message}");
            assert_ne!(
                message["method"], "session/request_permission",
                "nothing here needs approval"
            );
            match message["id"].as_u64() {
                Some(id) if message.get("method").is_none() && ids.contains(&id) => {
                    replies.insert(id, message);
                }
                _ => before.push(message),
            }
        }
        (replies, before)
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.request(method, params);
        self.until(&[id]).0.remove(&id).unwrap()
    }

    /// Opens a session in `cwd` with the client's `mcp_servers`; returns its id and the folder
    /// the agent says it bound the session to.
    fn open(&mut self, cwd: &Path, mcp_servers: Value) -> (String, PathBuf) {
        let reply = self.call(
            "session/new",
            json!({"cwd": cwd, "mcpServers": mcp_servers}),
        );
        let result = &reply["result"];
        let id = result["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        let bound = result["_meta"]["ouro"]["workspace"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        (id.to_string(), PathBuf::from(bound))
    }

    /// Sends each session its prompt, all before reading any reply, then returns the text the
    /// agent streamed to each session once every turn has ended.
    fn prompt_all(&mut self, prompts: &[(&str, &str)]) -> HashMap<String, String> {
        let ids: Vec<u64> = prompts
            .iter()
            .map(|(session, text)| {
                self.request(
                    "session/prompt",
                    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
                )
            })
            .collect();
        let (replies, before) = self.until(&ids);
        for reply in replies.values() {
            assert_eq!(
                reply["result"]["stopReason"], "end_turn",
                "{reply} after {before:?}"
            );
        }
        let mut said: HashMap<String, String> = prompts
            .iter()
            .map(|(session, _)| (session.to_string(), String::new()))
            .collect();
        for message in &before {
            let params = &message["params"];
            if message["method"] != "session/update"
                || params["update"]["sessionUpdate"] != "agent_message_chunk"
            {
                continue;
            }
            let session = params["sessionId"].as_str().unwrap();
            let text = params["update"]["content"]["text"].as_str().unwrap();
            said.get_mut(session)
                .unwrap_or_else(|| panic!("text for a session nobody prompted: {message}"))
                .push_str(text);
        }
        said
    }

    /// Closes the agent's stdin, as a client does when it is done, and checks that the agent
    /// exits cleanly.
    fn close(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "acp-serve exited with {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "acp-serve kept running after its client closed stdin"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn two_sessions_open_at_once_each_work_in_their_own_repository() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "agent");
    let peer = bundle(dir.path(), "peer");
    let repo_a = dir.path().join("repo-a");
    let repo_b = dir.path().join("repo-b");
    write(&repo_a, "README.md", "from repo A");
    write(&repo_b, "README.md", "from repo B");

    let mut agent = Agent::start(&root);
    let init = agent.call("initialize", json!({"protocolVersion": 1}));
    assert_eq!(init["result"]["protocolVersion"], 1, "{init}");

    // Session A brings an MCP server of its own: another agent, served over stdio.
    let peer_server = json!([{
        "name": "peer",
        "command": env!("CARGO_BIN_EXE_ouro-v2"),
        "args": ["mcp-serve", "--bundle", peer, "--synthetic"],
        "env": [],
    }]);
    let (a, bound_a) = agent.open(&repo_a, peer_server);
    let (b, bound_b) = agent.open(&repo_b, json!([]));
    assert_ne!(a, b);
    assert_eq!(canonical(&bound_a), canonical(&repo_a));
    assert_eq!(canonical(&bound_b), canonical(&repo_b));

    // Both sessions read `README.md` at once: each gets its own repository's.
    let read = r#"/tool read_file {"path":"README.md"}"#;
    let said = agent.prompt_all(&[(&a, read), (&b, read)]);
    assert!(said[&a].contains("from repo A"), "{}", said[&a]);
    assert!(said[&b].contains("from repo B"), "{}", said[&b]);
    assert!(!said[&a].contains("from repo B"), "{}", said[&a]);
    assert!(!said[&b].contains("from repo A"), "{}", said[&b]);
    for text in said.values() {
        assert!(!text.contains("from the bundle"), "{text}");
    }

    // What session B writes lands in repo B, and nowhere else.
    let note = r#"/tool write_file {"path":"NOTES.md","content":"written in B"}"#;
    agent.prompt_all(&[(&b, note)]);
    let written = std::fs::read_to_string(repo_b.join("NOTES.md")).unwrap();
    assert_eq!(written, "written in B");
    assert!(!repo_a.join("NOTES.md").exists());
    assert!(!root.join("NOTES.md").exists());

    // The MCP server session A declared answers session A, and session B has no such tool.
    let ask = r#"/tool mcp__peer__ouro_delegate {"task":"ping"}"#;
    let said = agent.prompt_all(&[(&a, ask), (&b, ask)]);
    assert!(said[&a].contains("synthetic reply: ping"), "{}", said[&a]);
    assert!(!said[&b].contains("synthetic reply: ping"), "{}", said[&b]);

    agent.close();
}

#[test]
fn a_chat_is_loaded_by_a_later_server_unless_that_one_has_a_lower_trust() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "agent");
    let repo = dir.path().join("repo");
    write(&repo, "README.md", "from the repo");

    let mut agent = Agent::start_at(&root, "own");
    let (chat, _) = agent.open(&repo, json!([]));
    agent.prompt_all(&[(&chat, "the heron is blue")]);
    agent.close();
    let params = json!({"sessionId": chat, "cwd": repo, "mcpServers": []});

    let mut below = Agent::start_at(&root, "friend");
    let id = below.request("session/load", params.clone());
    let (replies, before) = below.until(&[id]);
    assert_eq!(replies[&id]["error"]["code"], -32602, "{replies:?}");
    assert!(before.is_empty(), "{before:?}");
    // The refusal kept nothing of the chat, so it can't be prompted either.
    let prompt = json!({"sessionId": chat, "prompt": [{"type": "text", "text": "hi"}]});
    assert_eq!(
        below.call("session/prompt", prompt)["error"]["code"],
        -32602
    );
    below.close();

    let mut later = Agent::start_at(&root, "own");
    let init = later.call("initialize", json!({"protocolVersion": 1}));
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    let id = later.request("session/load", params);
    let (replies, before) = later.until(&[id]);
    let bound = replies[&id]["result"]["_meta"]["ouro"]["workspace"]
        .as_str()
        .unwrap_or_else(|| panic!("{replies:?}"));
    assert_eq!(canonical(Path::new(bound)), canonical(&repo));
    assert_eq!(before.len(), 2, "{before:?}");
    // It goes on in the folder, as before.
    let read = r#"/tool read_file {"path":"README.md"}"#;
    let said = later.prompt_all(&[(&chat, read)]);
    assert!(said[&chat].contains("from the repo"), "{}", said[&chat]);
    later.close();
}

#[test]
fn session_new_names_the_folder_it_will_not_bind() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path(), "agent");
    let repo = dir.path().join("repo");
    write(&repo, "README.md", "from the repo");
    std::fs::create_dir_all(root.join("state")).unwrap();

    let mut agent = Agent::start(&root);
    agent.call("initialize", json!({"protocolVersion": 1}));
    let missing = dir.path().join("missing");
    for (params, problem) in [
        (json!({"mcpServers": []}), "cwd is required"),
        (
            json!({"cwd": "repo", "mcpServers": []}),
            "is not an absolute path",
        ),
        (json!({"cwd": missing, "mcpServers": []}), "does not exist"),
        (
            json!({"cwd": repo.join("README.md"), "mcpServers": []}),
            "is not a folder",
        ),
        (
            json!({"cwd": root.join("state"), "mcpServers": []}),
            "is inside the agent's own runtime state",
        ),
    ] {
        let reply = agent.call("session/new", params);
        let error = &reply["error"];
        assert_eq!(error["code"], -32602, "{reply}");
        assert_eq!(error["data"]["field"], "cwd", "{reply}");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains(problem), "{message}");
    }

    // The agent still opens a session on a folder it can work in.
    let (_, bound) = agent.open(&repo, json!([]));
    assert_eq!(canonical(&bound), canonical(&repo));
    agent.close();
}
