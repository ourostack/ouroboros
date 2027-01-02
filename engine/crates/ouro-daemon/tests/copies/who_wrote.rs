//! What a turn is told of who wrote is looked up while the other copy's notes are read (#6635).

use super::slow_remote::{FETCH, Hold, before};
use super::*;
use ouro_mcp::{CallContext, ServerBackend, ToolCallResult, ToolSpec, serve_stdio};
use std::collections::BTreeMap;

/// A friends server whose picture is what `friends/picture` says, and then `told`. That one is
/// outside the folder where friends keeps its records, as the files of another friends may be.
struct Friends;

impl ServerBackend for Friends {
    fn server_info(&self) -> (String, String) {
        ("friends-mcp-server".into(), "0.1.0".into())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let tool = |name| ToolSpec::new(name, "Hears.", json!({"type": "object"}));
        vec![tool("observe"), tool("perceive"), tool("remember")]
    }

    fn call_tool(&self, name: &str, args: Value, _: &CallContext) -> ToolCallResult {
        match name {
            "remember" => std::fs::write("told", args["what"].as_str().unwrap()).unwrap(),
            "perceive" => {
                let read = |file| std::fs::read_to_string(file).unwrap_or_default();
                let picture = format!("{} {}", read("friends/picture"), read("told"));
                let asked = (std::fs::File::options().create(true).append(true)).open("asked");
                asked.unwrap().write_all(b".").unwrap();
                if Path::new("friends-fails").exists() {
                    return ToolCallResult::error("no");
                }
                return ToolCallResult::text(json!({"text": picture}).to_string());
            }
            _ => {}
        }
        ToolCallResult::text("{}")
    }
}

#[test]
#[ignore = "child-process helper; the friends server of the tests below"]
fn serve_friends() {
    println!();
    let server = ouro_mcp::McpServer::new(Arc::new(Friends));
    serve_stdio(&server, std::io::stdin(), std::io::stdout()).unwrap();
}

/// How `copy` got its last answer ready. The second look after it finds the notes just read, so its
/// row doesn't say how reading them ended.
fn answer_ready(copy: &Copy) -> BTreeMap<String, Value> {
    let rows = copy.daemon.telemetry().into_iter();
    let mut rows = rows.filter(|e| e.name == "turn_preparation");
    let read =
        rows.rfind(|e| !e.attrs.get("notes_read").unwrap_or(&Value::Null)["ended"].is_null());
    read.expect("an answer that read the notes").attrs
}

fn personal() -> Value {
    json!({"conversation_type":"personal","tenant_id":"one"})
}

/// Two copies that have heard each other, the second with a friends server that has answered once.
/// What the first one said since is on the remote only.
struct Met {
    w: World,
    b: Copy,
    there: Chatting,
    _a: (Copy, Chatting),
}

impl Met {
    fn new() -> Self {
        let w = World::with_remote();
        let root = w.root("studio");
        let path = root.join("agent.json");
        let mut agent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        agent["mcpServers"] = json!({"friends": {
            "command": std::env::current_exe().unwrap(),
            "args": ["--ignored", "--exact", "copies::who_wrote::serve_friends", "--nocapture"],
        }});
        std::fs::write(&path, agent.to_string()).unwrap();
        for machine in ["mini", "studio"] {
            let path = w.root(machine).join("friends/asker.json");
            let asker = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, asker.replace("acquaintance", "family")).unwrap();
        }
        std::fs::write(root.join("friends/picture"), "the picture is old").unwrap();
        let (a, b) = (w.start("mini"), w.start("studio"));
        let (here, there) = (w.teams_on(&a), w.teams_on(&b));
        for copy in [&a, &b, &a, &b] {
            copy.copies.beat();
            w.clock.advance(SECOND);
        }
        let asked = next_in_chat(&w, &b, &there, "hello", personal());
        assert!(asked.contains("the picture is old"), "{asked}");
        next_in_chat(&w, &a, &here, "the spare is blue", personal());
        a.copies.beat();
        w.clock.advance(SECOND);
        Self {
            w,
            b,
            there,
            _a: (a, here),
        }
    }

    fn pictures(&self) -> usize {
        std::fs::read(self.w.root("studio").join("asked"))
            .unwrap()
            .len()
    }

    /// What the next turn is told, when `meanwhile` happens once friends has given its picture and
    /// the notes are still being read.
    fn told(&self, meanwhile: impl FnOnce()) -> String {
        let before_it = self.pictures();
        let hold = Hold::new(&self.w, "notes");
        before(&self.w, "studio", FETCH, &hold.first());
        let asked = std::thread::scope(|s| {
            let turn =
                s.spawn(|| next_in_chat(&self.w, &self.b, &self.there, "which spare?", personal()));
            hold.until_entered();
            crate::patience::until("friends was asked", || self.pictures() > before_it);
            meanwhile();
            hold.release();
            turn.join().unwrap()
        });
        let row = answer_ready(&self.b);
        assert_eq!(
            row["notes_read"]["ended"], "read",
            "asked only after the notes: {row:?}"
        );
        assert!(asked.contains("the spare is blue"), "{asked}");
        asked
    }
}

#[test]
fn friends_is_asked_who_wrote_while_the_notes_are_read() {
    let met = Met::new();
    let before_it = met.pictures();
    let asked = met.told(|| {});
    assert!(asked.contains("the picture is old"), "{asked}");
    assert_eq!(
        met.pictures(),
        before_it + 2,
        "not once for the answer and once for its second look"
    );
}

#[test]
fn what_friends_learns_while_the_notes_are_read_is_told() {
    let met = Met::new();
    let asked = met.told(|| {
        std::fs::write(
            met.w.root("studio").join("friends/picture"),
            "the picture is new",
        )
        .unwrap();
    });
    assert!(asked.contains("the picture is new"), "{asked}");
    assert!(!asked.contains("the picture is old"), "{asked}");
}

#[test]
fn what_another_turn_tells_friends_while_the_notes_are_read_is_told() {
    let met = Met::new();
    let asked = met.told(|| {
        let tools = met.b.daemon.mcp_tools();
        let told = tools.call("friends", "remember", json!({"what": "and they moved"}));
        assert!(told.unwrap().is_ok());
    });
    assert!(
        asked.contains("the picture is old and they moved"),
        "{asked}"
    );
}

#[test]
fn without_the_notes_the_turn_is_told_who_wrote_and_the_other_way_around() {
    let met = Met::new();
    std::fs::write(met.w.root("studio").join("friends-fails"), "").unwrap();
    let asked = met.told(|| {});
    assert!(!asked.contains("the picture is"), "{asked}");
    std::fs::remove_file(met.w.root("studio").join("friends-fails")).unwrap();
    met.w.lose_remote();
    let asked = next_in_chat(&met.w, &met.b, &met.there, "and now?", personal());
    assert_eq!(answer_ready(&met.b)["notes_read"]["ended"], "failed");
    assert!(asked.contains("the picture is old"), "{asked}");
}
