use ouro_arc::KIND_OBLIGATIONS;
use ouro_core::{
    CancelToken, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream, Trust,
};
use ouro_daemon::{Daemon, DaemonTurnRunner, SyntheticModel, TurnRequest};
use ouro_mind::LaneName;
use ouro_mind::prompt::{TURN_CONTEXT_CLOSE, turn_context_of};
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::runner::{TurnReply, TurnRequest as SenseTurnRequest, TurnRunner};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn bundle_with_synthetic(dir: &Path) -> PathBuf {
    let root = dir.join("memory-agent.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "memory-agent",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write(
        &root,
        "psyche/SOUL.md",
        "Keep promises and remember friends.",
    );
    root
}

fn last_tool_result_for_session(root: &Path, session_prefix: &str) -> (String, bool) {
    let dir = root.join("state").join("sessions");
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(session_prefix))
        })
        .collect();
    entries.sort();
    for path in entries.into_iter().rev() {
        let text = std::fs::read_to_string(&path).unwrap();
        let msgs: Vec<Value> = serde_json::from_str(&text).unwrap();
        for m in msgs.iter().rev() {
            if let Some(arr) = m.get("content").and_then(Value::as_array) {
                for block in arr.iter().rev() {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let content = block["content"].as_str().unwrap_or("").to_string();
                        let is_err = block["is_error"].as_bool().unwrap_or(false);
                        return (content, is_err);
                    }
                }
            }
        }
    }
    panic!(
        "no tool_result found under {} for prefix `{session_prefix}`",
        dir.display()
    );
}

struct CapturingSynthetic {
    seen: Mutex<Vec<ModelRequest>>,
}

impl CapturingSynthetic {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl ModelExecutor for CapturingSynthetic {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        self.seen.lock().unwrap().push(req.clone());
        SyntheticModel.complete(req, cancel)
    }
}

/// The evidence on the request's current user turn, inside its `<turn_context>` tags.
fn turn_context(req: &ModelRequest) -> &str {
    let block = req
        .messages
        .iter()
        .rev()
        .find_map(turn_context_of)
        .expect("the current user turn carries its turn context");
    let (_, body) = block.split_once(">\n").unwrap();
    body.strip_suffix(TURN_CONTEXT_CLOSE)
        .unwrap()
        .strip_suffix('\n')
        .unwrap()
}

#[test]
fn look_up_tool_indexes_ranks_redacts_secrets_and_enforces_trust() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_with_synthetic(dir.path());
    write(
        &root,
        "desk/_record/diary/2026-12-09.md",
        "# Launch Prep\nShipping FTS5 BM25 memory recall with token=super-vault-secret-9988.\n",
    );
    write(
        &root,
        "desk/_record/notes/friend-ari.md",
        "- Ari prefers no emojis and fast Rust builds.\n",
    );
    write(
        &root,
        "friends/ari.json",
        &json!({
            "id": "ari",
            "name": "Ari Mendelow",
            "relationship": "creator",
            "trustLevel": "family",
            "preferences": ["no emojis"]
        })
        .to_string(),
    );

    let clock = Arc::new(ManualClock::new(1_796_860_800_000));
    let d = Daemon::open(&root)
        .unwrap()
        .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>);
    d.redactor().add_vault_value("super-vault-secret-9988");

    let store = d.arc_store().unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-launch",
            &json!({
                "title": "Verify FTS5 BM25 recall tests",
                "status": "open",
                "updatedAt": "2026-12-09T18:00:00Z"
            }),
        )
        .unwrap();

    // The agent's own work runs look_up, gets ranked hits, and has vault secrets redacted.
    let own = |ask: &str| {
        let mut turn = TurnRequest::new("cli:mem", ask);
        turn.trust = Trust::Own;
        turn
    };
    let ask = own(r#"/tool look_up {"query":"FTS5 BM25 recall?","limit":5}"#);
    let turn = d.run_turn(&ask, &SyntheticModel).unwrap();
    assert_eq!(turn.status, "completed");
    let (raw, is_err) = last_tool_result_for_session(&root, "cli_mem");
    assert!(!is_err, "{raw}");
    assert!(
        !raw.contains("super-vault-secret-9988"),
        "secret leaked into look_up output: {raw}"
    );
    assert!(raw.contains("[REDACTED:vault]"), "{raw}");

    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let hits = parsed["hits"].as_array().unwrap();
    assert!(hits.len() >= 2, "{parsed}");
    for hit in hits {
        assert!(hit["kind"].is_string());
        assert!(hit["id"].is_string());
        assert!(hit["title"].is_string());
        assert!(hit["snippet"].is_string());
        assert!(hit["updated_at_ms"].is_u64());
        assert!(hit["score"].is_f64());
    }

    // Kinds filtering restricts results cleanly.
    clock.advance(10);
    let ask = own(r#"/tool look_up {"query":"no emojis","kinds":["friends"],"limit":5}"#);
    d.run_turn(&ask, &SyntheticModel).unwrap();
    let (f_raw, f_err) = last_tool_result_for_session(&root, "cli_mem");
    assert!(!f_err, "{f_raw}");
    let f_parsed: Value = serde_json::from_str(&f_raw).unwrap();
    let f_hits = f_parsed["hits"].as_array().unwrap();
    assert_eq!(f_hits.len(), 1, "{f_parsed}");
    assert_eq!(f_hits[0]["kind"], "friends");
    assert_eq!(f_hits[0]["id"], "ari");

    // Everyone below that is refused.
    for trust in [Trust::Stranger, Trust::Friend] {
        clock.advance(10);
        let mut low = own(r#"/tool look_up {"query":"FTS5"}"#);
        low.trust = trust;
        let denied = d.run_turn(&low, &SyntheticModel).unwrap().text;
        assert!(denied.contains("needs Own or Family trust"), "{denied}");
    }
}

#[test]
fn web_search_tool_is_registered_and_trust_gated_in_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_with_synthetic(dir.path());
    let d = Daemon::open(&root).unwrap();

    // Stranger is blocked by policy/trust gate without making any network request.
    let mut stranger = TurnRequest::new("stranger:ws", r#"/tool web_search {"query":"rust 2024"}"#);
    stranger.trust = Trust::Stranger;
    let out = d.run_turn(&stranger, &SyntheticModel).unwrap();
    assert!(
        out.text.contains("friend trust") || out.text.contains("Friend or Family trust"),
        "{}",
        out.text
    );

    // Friend trust reaches the tool and triggers clean input validation (still zero network).
    let mut friend = TurnRequest::new("friend:ws", r#"/tool web_search {"query":"   "}"#);
    friend.trust = Trust::Friend;
    let out_friend = d.run_turn(&friend, &SyntheticModel).unwrap();
    assert_eq!(out_friend.status, "completed");
    let (raw, is_err) = last_tool_result_for_session(&root, "friend_ws");
    assert!(is_err);
    assert!(raw.contains("`query`"), "{raw}");
}

#[test]
fn friend_context_auto_surfaces_in_turn_context_without_breaking_prompt_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_with_synthetic(dir.path());
    write(
        &root,
        "friends/friend-ari.json",
        &json!({
            "id": "friend-ari",
            "name": "Ari Mendelow",
            "relationship": "creator",
            "trustLevel": "family",
            "preferences": ["no emojis", "concise status"]
        })
        .to_string(),
    );
    write(
        &root,
        "desk/_record/notes/friend-ari.md",
        "- Prefers Rust v2 updates with concrete test counts\n",
    );

    let clock = Arc::new(ManualClock::new(1_796_860_800_000));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn ouro_core::Clock>),
    );
    daemon.redactor().add_vault_value("leak-me-not-555");

    let store = daemon.arc_store().unwrap();
    store
        .put_record(
            KIND_OBLIGATIONS,
            "obl-1",
            &json!({
                "friendId": "friend-ari",
                "title": "Follow up with Ari on search benchmarks (secret check: leak-me-not-555)",
                "status": "open",
                "dueAt": "2026-12-11"
            }),
        )
        .unwrap();

    let model = CapturingSynthetic::new();
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );

    // Turn 1: inbound iMessage from friend-ari.
    let sense_req_ari = SenseTurnRequest {
        session_id: "imessage:chat-ari".into(),
        text: "status?".into(),
        sender: BoundSender {
            transport: "imessage".into(),
            external_id: "+15551234567".into(),
            friend_id: Some("friend-ari".into()),
            display_name: Some("Ari".into()),
            friend_trust: Trust::Family,
            ceiling: Trust::Family,
            effective: Trust::Family,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: None,
        clean_context: false,
        answers: None,
        owed: Vec::new(),
        inbound_key: None,
    };
    let reply1 = runner.run(&sense_req_ari, &mut |_| {});
    assert!(matches!(reply1, TurnReply::Text(_)));

    // Turn 2: inbound iMessage from a different sender with no friend record.
    clock.advance(5_000);
    let sense_req_other = SenseTurnRequest {
        session_id: "imessage:chat-other".into(),
        text: "hi".into(),
        sender: BoundSender {
            transport: "imessage".into(),
            external_id: "+15559999999".into(),
            friend_id: None,
            display_name: Some("Guest".into()),
            friend_trust: Trust::Friend,
            ceiling: Trust::Friend,
            effective: Trust::Friend,
        },
        attempt: 1,
        cancel: CancelToken::new(),
        media: Vec::new(),
        group: None,
        reply_to: None,
        clean_context: false,
        answers: None,
        owed: Vec::new(),
        inbound_key: None,
    };
    let reply2 = runner.run(&sense_req_other, &mut |_| {});
    assert!(matches!(reply2, TurnReply::Text(_)));

    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);

    // Breakpoint 1 (the one system block, cached) is 100% identical across both turns and NEVER
    // contains per-friend volatile context!
    assert_eq!(seen[0].system.len(), 1);
    assert!(seen[0].system[0].cache_control.is_some());
    assert_eq!(seen[0].system, seen[1].system);
    assert!(!seen[0].system[0].text.contains("friend_context:"));
    assert!(!seen[0].system[0].text.contains("no emojis"));

    // The current user turn's turn context carries the friend context for Ari, redacted &
    // bounded!
    let volatile_ari = turn_context(&seen[0]);
    assert!(volatile_ari.contains("friend_context:"), "{volatile_ari}");
    assert!(volatile_ari.contains("Ari Mendelow"), "{volatile_ari}");
    for injected in ["no emojis", "Prefers Rust v2 updates"] {
        assert!(!volatile_ari.contains(injected), "{volatile_ari}");
    }
    assert!(
        volatile_ari.contains("- promises due soon or with nothing keeping them: 1. "),
        "{volatile_ari}"
    );
    assert!(
        !volatile_ari.contains("leak-me-not-555"),
        "secret leaked into volatile friend context: {volatile_ari}"
    );
    // The promise is behind the call beside the count, and its secret is taken out there too.
    let mut ask = TurnRequest::new("cli:ari", r#"/tool track_promise {"action":"list"}"#);
    ask.trust = Trust::Family;
    daemon.run_turn(&ask, &SyntheticModel).unwrap();
    let (listed, _) = last_tool_result_for_session(&root, "cli_ari");
    assert!(
        listed.contains("nothing is set to keep it: Follow up with Ari on search benchmarks"),
        "{listed}"
    );
    assert!(
        listed.contains("[REDACTED:vault]") && !listed.contains("leak-me-not-555"),
        "{listed}"
    );

    // Turn 2 (no friend_id) does NOT contain Ari's friend context.
    let volatile_other = turn_context(&seen[1]);
    assert!(
        !volatile_other.contains("friend_context:"),
        "{volatile_other}"
    );
    assert!(!volatile_other.contains("no emojis"), "{volatile_other}");
}

/// The passphrase here is made up.
#[test]
fn look_up_shows_no_part_of_a_secret_it_cut() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle_with_synthetic(dir.path());
    let d = Daemon::open(&root).unwrap();
    d.redactor().add_vault_value("zebra quartz 77-kelp");
    let store = d.arc_store().unwrap();
    // Short words, which no cut leaves out.
    let cut = |limit: usize| format!("{}xxx zebra quartz 77-kelp", "xxxx ".repeat(limit / 5 - 3));
    let promise = json!({
        "title": cut(180),
        "status": cut(120),
        "dueAt": cut(64),
        "friendId": cut(120),
        "zz": format!("lantern {}", cut(312)),
    });
    store
        .put_record(KIND_OBLIGATIONS, "obl-lantern", &promise)
        .unwrap();
    let mut turn = TurnRequest::new("cli:cut", r#"/tool look_up {"query":"lantern"}"#);
    turn.trust = Trust::Own;
    d.run_turn(&turn, &SyntheticModel).unwrap();
    let (reply, is_err) = last_tool_result_for_session(&root, "cli_cut");
    assert!(!is_err, "{reply}");
    assert!(reply.contains("obl-lantern"), "{reply}");
    let close = r#"/tool track_promise {"action":"close","id":"obl-lantern","outcome":"moot"}"#;
    let mut turn = TurnRequest::new("cli:close", close);
    turn.trust = Trust::Own;
    d.run_turn(&turn, &SyntheticModel).unwrap();
    let (closed, is_err) = last_tool_result_for_session(&root, "cli_close");
    assert!(
        !is_err && closed.contains("xxx [REDACTED:vault]"),
        "{closed}"
    );
    for piece in ["zeb", "quar", "77-"] {
        assert!(!reply.contains(piece), "{piece}: {reply}");
        assert!(!closed.contains(piece), "{piece}: {closed}");
    }
}
