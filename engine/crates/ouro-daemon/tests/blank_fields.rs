//! Some models fill in every field of a tool and put `""` or 0 in the ones they don't use. Every
//! tool called here reads such a field as left out. This calls the ones a daemon always lists; those
//! a turn or a Mac's Messages adds (`rest`, `subagent_spawn`, `read_chat`) are tested with their
//! own set-up. A call that needs a vault or a connected sense may stop there first.

use ouro_core::Trust;
use ouro_core::exec::{Clock, ManualClock};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// A call of each tool that has optional text or numbers, with only the fields it needs.
fn calls() -> Vec<(&'static str, Value)> {
    vec![
        // First, because it reads back the calls made before it.
        ("peek_session", json!({})),
        ("arc_query", json!({"table": "obligations"})),
        ("family_request", json!({})),
        ("fetch_url", json!({"url": "http://127.0.0.1:9/"})),
        ("grep", json!({"pattern": "Keep the wor[k]"})),
        (
            "grep",
            // Only notes: this chat's own log quotes the call.
            json!({"pattern": "Keep the wor[k]", "glob": "*.md", "context_lines": 2}),
        ),
        ("keep_secret", json!({"secret": "a made-up word"})),
        ("list_scheduled_tasks", json!({})),
        ("list_skills", json!({})),
        (
            "hand_off",
            json!({"job": "Compare tram A and tram B", "done_when": "one is picked"}),
        ),
        ("hand_off", json!({"id": "handoff-gone", "say": "Go on"})),
        ("hand_off", json!({"ask": "Which tram?"})),
        (
            "mail_sender",
            json!({"sender": "pat@example.com", "decision": "let_in"}),
        ),
        ("vouch_for", json!({"address": "+15550100009"})),
        ("look_up", json!({})),
        ("look_up", json!({"query": "boat", "kinds": [""]})),
        ("open_folder", json!({})),
        ("read_file", json!({"path": "habits/heartbeat.md"})),
        (
            "read_file",
            json!({"path": "habits/heartbeat.md", "offset": 2, "limit": 2}),
        ),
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
        ("tune_habit", json!({"id": "heartbeat", "cadence": "2h"})),
        ("tune_habit", json!({"id": "heartbeat", "status": "paused"})),
        ("tune_watch", json!({"id": "watch-gone", "max_wakes": 3})),
        (
            "tune_watch",
            json!({"ids": ["watch-gone"], "status": "watching"}),
        ),
        ("view_image", json!({"path": "dot.png"})),
        ("voice_call", json!({"to": "+15550142", "opening": "Hi!"})),
        ("whereabouts", json!({"friend_id": "friend-pat"})),
        (
            "record_feedback",
            json!({"about":"The cover", "kind":"praise", "message":"cover",
                "did":"Drew the cover", "lasts":"once"}),
        ),
    ]
}

#[test]
fn a_negative_count_is_still_refused() {
    let calls = [
        ("peek_session", json!({"limit": -1})),
        ("arc_query", json!({"table": "obligations", "limit": -1})),
        ("look_up", json!({"limit": -1})),
        (
            "fetch_url",
            json!({"url": "http://127.0.0.1:9/", "max_chars": -1}),
        ),
    ];
    let said = answers(calls.iter().map(|(name, call)| (*name, call)));
    for ((name, _), said) in calls.iter().zip(said) {
        assert!(
            said.contains("must be a positive integer") || said.contains("whole number above 0"),
            "{name}: {said}"
        );
    }
}

/// `web_search` goes to the web, and on a Mac `read_chat` reads its person's real Messages, so
/// nothing here calls them. `read_chat` has this test beside it, on a made-up Mac.
const NOT_CALLED: [&str; 2] = ["read_chat", "web_search"];

/// When the test happens.
const NOW: u64 = 1_798_000_000_000;

fn bundle(dir: &Path) -> std::path::PathBuf {
    let root = dir.join("companion.ouro");
    let write = |rel: &str, bytes: &[u8]| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        // Some tools show when a file was last changed, and midnight can fall between two desks.
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let day = std::time::UNIX_EPOCH + std::time::Duration::from_millis(NOW);
        file.set_modified(day).unwrap();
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
        br#"{"id":"friend-pat","name":"Pat","trustLevel":"family","kind":"human","externalIds":[{"provider":"imessage","externalId":"pat@example.test"},{"provider":"local","externalId":"pat"}]}"#,
    );
    root
}

/// Each optional text or number field, with what a model that doesn't use it puts there.
fn optional(schema: &Value) -> Vec<(String, Value)> {
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    let fields = schema["properties"].as_object().into_iter().flatten();
    fields
        .filter(|(name, _)| !required.contains(&json!(name)))
        .filter_map(|(name, field)| match field["type"].as_str()? {
            "string" => Some((name.clone(), json!(""))),
            "integer" | "number" => Some((name.clone(), json!(0))),
            _ => None,
        })
        .collect()
}

/// What each call answered on one new desk, without the parts that differ on every run.
fn answers<'a>(calls: impl Iterator<Item = (&'a str, &'a Value)>) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    // Paths come out in several forms on Windows, and only this name differs between desks.
    let place = dir
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let clock = Arc::new(ManualClock::new(NOW));
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let daemon = Arc::new(daemon.with_clock(Arc::clone(&clock) as Arc<dyn Clock>));
    let varies = regex::Regex::new("[0-9a-f]{8,}|\"(took|duration|elapsed)[a-z_]*\":[0-9.]+");
    let varies = varies.unwrap();
    let answer = |(n, (tool, input)): (usize, (&str, &Value))| {
        clock.advance(1_000);
        let session = format!("pat-{n}");
        if tool == "record_feedback" {
            let store = daemon.arc_store().unwrap();
            let payload = json!({"session":session, "params":{
                "idempotency_key":"cover", "transport":"imessage", "conversation_id":session,
                "sender_external_id":"pat@example.test", "sent_at":clock.now_ms(),
                "content_blocks":[{"kind":"text","text":"I love the cover!"}],
                "transport_meta":{"message_id":"cover"}
            }});
            store
                .record_inbound(
                    &ouro_arc::InboundEvent {
                        idempotency_key: "imessage:imessage:cover",
                        transport: "imessage",
                        payload: &payload,
                    },
                    clock.now_ms(),
                )
                .unwrap();
            store.complete_turn("imessage:imessage:cover").unwrap();
        }
        let mut req = TurnRequest::new(&session, &format!("/tool {tool} {input}"));
        req.transport = Some("imessage".into());
        req.friend_id = Some("friend-pat".into());
        req.trust = Trust::Family;
        daemon.run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
        // The stand-in's reply shows only the start of what the tool said.
        let (said, failed) = crate::scheduler::last_tool_result_for_session(&root, &session);
        if tool == "record_feedback" {
            assert!(!failed, "{said}");
            let receipt: Value = serde_json::from_str(&said).unwrap();
            assert!(root.join(receipt["saved"].as_str().unwrap()).is_file());
        }
        // A tool that reads the chat back quotes the call itself.
        let quoted = json!(input.to_string()).to_string();
        let said = said
            .replace(quoted.trim_matches('"'), "<call>")
            .replace(&place, "<dir>");
        varies.replace_all(&said, "#").into_owned()
    };
    calls.enumerate().map(answer).collect()
}

#[test]
fn a_blank_optional_field_is_the_same_as_leaving_it_out() {
    let dir = tempfile::tempdir().unwrap();
    let tools = (Daemon::open(bundle(dir.path())).unwrap())
        .tool_descriptors()
        .unwrap();
    let calls = calls();
    for tool in &tools {
        let fields = optional(&tool.input_schema);
        assert!(
            fields.is_empty()
                || NOT_CALLED.contains(&&*tool.name)
                || calls.iter().any(|(name, _)| *name == tool.name),
            "`{}` has optional fields ({fields:?}): add a call of it to `calls`",
            tool.name
        );
    }
    let fill = |(name, call): &(&str, Value)| {
        let tool = tools.iter().find(|t| t.name == *name);
        let mut filled = call.clone();
        for (field, unused) in optional(&tool.expect(name).input_schema) {
            if filled.get(&field).is_none() {
                filled[field] = unused;
            }
        }
        filled
    };
    let filled: Vec<Value> = calls.iter().map(fill).collect();
    let without = answers(calls.iter().map(|(name, call)| (*name, call)));
    let with = answers(calls.iter().map(|(name, _)| *name).zip(&filled));
    // Pat's file is as old as the test says, and not as old as it is.
    let dated = |said: &String| said.contains("[friend:friend-pat 2026-12-23]");
    assert!(without.iter().any(dated), "{without:#?}");
    let mut wrong = Vec::new();
    for (n, (name, _)) in calls.iter().enumerate() {
        println!(
            "{name}: {}",
            without[n].chars().take(160).collect::<String>()
        );
        if with[n] != without[n] {
            wrong.push(format!(
                "{name} {}\n  blank: {}\n  left out: {}",
                filled[n], with[n], without[n]
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}
