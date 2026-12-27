//! Some models fill in every field of a tool and put `""` in the ones they don't use. Every
//! built-in tool reads such a field as left out. This calls the ones a daemon always lists; those
//! a turn or a Mac's Messages adds (`rest`, `subagent_spawn`, `read_chat`) are tested with their
//! own set-up. A call that needs a vault or a connected sense may stop there first.

use ouro_core::Trust;
use ouro_core::exec::{Clock, ManualClock};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// A call of each tool that has optional text, with only the fields it needs.
fn calls() -> Vec<(&'static str, Value)> {
    vec![
        ("arc_query", json!({"table": "obligations"})),
        ("grep", json!({"pattern": "Keep the wor[k]"})),
        ("list_scheduled_tasks", json!({})),
        ("list_skills", json!({})),
        (
            "mail_sender",
            json!({"sender": "pat@example.com", "decision": "let_in"}),
        ),
        ("peek_session", json!({})),
        ("recall_memory", json!({})),
        ("recall_memory", json!({"query": "boat", "kinds": [""]})),
        (
            "report_friction",
            json!({"component": "shell", "severity": "low", "symptom": "slow"}),
        ),
        (
            "schedule_task",
            json!({"title": "t", "prompt": "p", "in_minutes": 5}),
        ),
        (
            "schedule_task",
            json!({"title": "t", "prompt": "p", "on_event": "ping"}),
        ),
        (
            "schedule_task",
            json!({"title": "t", "prompt": "p", "cron": "0 4 * * *"}),
        ),
        (
            "send_message",
            json!({"sense": "imessage", "conversation_id": "chat-1", "text": "hi"}),
        ),
        (
            "set_time_zone",
            json!({"time_zone": "Asia/Tokyo", "friend_id": "friend-pat"}),
        ),
        ("shared_login", json!({})),
        ("shell", json!({"command": "echo hi"})),
        (
            "steer_session",
            json!({"session": "imessage:chat-1", "guidance": "skip it"}),
        ),
        (
            "track_promise",
            json!({"action": "open", "friend": "Pat", "promise": "send the deck"}),
        ),
        ("tune_habit", json!({"id": "heartbeat", "cadence": "2h"})),
        ("tune_habit", json!({"id": "heartbeat", "status": "paused"})),
        ("view_image", json!({"path": "dot.png"})),
        ("voice_call", json!({"to": "+15550142"})),
        ("whereabouts", json!({"friend_id": "friend-pat"})),
    ]
}

/// It goes to the web, so nothing here calls it.
const NOT_CALLED: [&str; 1] = ["web_search"];

fn bundle(dir: &Path) -> std::path::PathBuf {
    let root = dir.join("companion.ouro");
    let write = |rel: &str, bytes: &[u8]| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    let agent = json!({
        "name": "companion",
        "outward": {"provider": "synthetic", "model": "synthetic-1"},
        "inner": {"provider": "synthetic", "model": "synthetic-1"},
    });
    write(".gitignore", b"state/\n");
    write("agent.json", agent.to_string().as_bytes());
    write("psyche/SOUL.md", b"Helpful, truthful, reversible.");
    write("dot.png", b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
    write(
        "habits/heartbeat.md",
        b"---\ntitle: Heartbeat\ncadence: 30m\nafter_activity: 5m\nstatus: active\n---\nKeep the work moving.\n",
    );
    write(
        "friends/friend-pat.json",
        br#"{"id":"friend-pat","name":"Pat","trustLevel":"family","kind":"human"}"#,
    );
    root
}

fn optional_text(schema: &Value) -> Vec<String> {
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    let fields = schema["properties"].as_object().into_iter().flatten();
    fields
        .filter(|(name, field)| field["type"] == "string" && !required.contains(&json!(name)))
        .map(|(name, _)| name.clone())
        .collect()
}

/// What the tool answered on a new desk, without the parts that differ on every run.
fn answer(tool: &str, input: &Value) -> String {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(1_798_000_000_000));
    let daemon = (Daemon::open(&root).unwrap()).with_clock(clock as Arc<dyn Clock>);
    let mut req = TurnRequest::new("imessage:chat-pat", &format!("/tool {tool} {input}"));
    req.transport = Some("imessage".into());
    req.friend_id = Some("friend-pat".into());
    req.trust = Trust::Family;
    let report = (Arc::new(daemon))
        .run_turn_arc(&req, Arc::new(SyntheticModel))
        .unwrap();
    let place = dir.path().canonicalize().unwrap();
    // A tool that reads the chat back quotes the call itself.
    let quoted = json!(input.to_string()).to_string();
    let said = (report.text)
        .replace(quoted.trim_matches('"'), "<call>")
        .replace(place.to_str().unwrap(), "<dir>")
        .replace(dir.path().to_str().unwrap(), "<dir>");
    regex::Regex::new("[0-9a-f]{8,}|\"(took|duration|elapsed)[a-z_]*\":[0-9.]+")
        .unwrap()
        .replace_all(&said, "#")
        .into_owned()
}

#[test]
fn a_blank_optional_field_is_the_same_as_leaving_it_out() {
    let dir = tempfile::tempdir().unwrap();
    let tools = (Daemon::open(bundle(dir.path())).unwrap())
        .tool_descriptors()
        .unwrap();
    let calls = calls();
    let mut wrong = Vec::new();
    for (name, _) in &calls {
        assert!(tools.iter().any(|t| t.name == *name), "no tool `{name}`");
    }
    for tool in tools {
        let fields = optional_text(&tool.input_schema);
        if fields.is_empty() || NOT_CALLED.contains(&&*tool.name) {
            continue;
        }
        let mut tried = calls
            .iter()
            .filter(|(name, _)| *name == tool.name)
            .peekable();
        assert!(
            tried.peek().is_some(),
            "`{}` has optional text ({fields:?}): add a call of it to `calls`",
            tool.name
        );
        for (name, call) in tried {
            let mut filled = call.clone();
            for field in &fields {
                if filled.get(field).is_none() {
                    filled[field] = json!("");
                }
            }
            let (without, with) = (answer(name, call), answer(name, &filled));
            println!(
                "{name} {call}: {}",
                without.chars().take(160).collect::<String>()
            );
            if with != without {
                wrong.push(format!(
                    "{name} {filled}\n  blank: {with}\n  left out: {without}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}
