//! Personal continuity while awake: exact friend resolution, promise tracking and episodic
//! recall, end to end through the memory tools, the friend context and daemon turns.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_arc::{ArcStore, KIND_CARES, KIND_INTENTIONS, KIND_OBLIGATIONS};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
    ToolCall, ToolContext, ToolExecutor, Trust,
};
use ouro_daemon::friend_context::{build_friend_context, build_turn_continuity_context};
use ouro_daemon::{
    Daemon, DaemonTurnRunner, MAX_FRIEND_CONTEXT_CHARS, MemoryTools, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::turn_context_of;
use ouro_sense_host::identity::BoundSender;
use ouro_sense_host::runner::{TurnReply, TurnRequest as SenseTurnRequest, TurnRunner};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_796_860_800_000; // 2026-12-10T00:00:00Z

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn friend(root: &Path, id: &str, body: Value) {
    write(root, &format!("friends/{id}.json"), &body.to_string());
}

/// A synthetic-model bundle with three friends: Jordan Rivera, and two different Sams.
fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("continuity-agent.ouro");
    write(&root, ".gitignore", "state/\n");
    write(
        &root,
        "agent.json",
        &json!({
            "name": "continuity-agent",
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
    friend(
        &root,
        "friend-jordan",
        json!({
            "id": "friend-jordan",
            "name": "Jordan Rivera",
            "relationship": "creator",
            "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": "+15551234567"}],
            "preferences": ["no emojis"]
        }),
    );
    friend(
        &root,
        "sam-lee",
        json!({"id": "sam-lee", "name": "Sam Lee", "trustLevel": "friend"}),
    );
    friend(
        &root,
        "sam-park",
        json!({"id": "sam-park", "name": "Sam Park", "trustLevel": "friend"}),
    );
    root
}

struct Harness {
    root: PathBuf,
    store: Arc<ArcStore>,
    clock: Arc<ManualClock>,
    tools: MemoryTools,
}

impl Harness {
    fn new(dir: &Path) -> Self {
        let root = bundle(dir);
        let store = Arc::new(ArcStore::open_bundle(&root).unwrap());
        let clock = Arc::new(ManualClock::new(NOW));
        let tools = MemoryTools::new(
            root.clone(),
            Arc::clone(&store),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(SecretRedactor::new()),
        );
        Self {
            root,
            store,
            clock,
            tools,
        }
    }

    fn call(&self, name: &str, input: Value) -> Result<Value, String> {
        self.clock.advance(1_000);
        let outcome = self.tools.execute(
            &ToolCall {
                id: "call-1".into(),
                name: name.into(),
                input,
            },
            &ToolContext {
                bundle_id: "continuity-agent".into(),
                session_id: "imessage:chat-jordan".into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
            },
        );
        if outcome.is_error {
            Err(outcome.content)
        } else {
            Ok(serde_json::from_str(&outcome.content).unwrap())
        }
    }

    fn ok(&self, name: &str, input: Value) -> Value {
        self.call(name, input.clone())
            .unwrap_or_else(|e| panic!("{name} {input} failed: {e}"))
    }

    fn promise(&self, friend: &str, promise: &str, due: Option<&str>) -> String {
        let mut input = json!({"action": "open", "friend": friend, "promise": promise});
        if let Some(due) = due {
            input["due"] = json!(due);
        }
        let opened = self.ok("track_promise", input);
        opened["opened"].as_str().unwrap().to_string()
    }

    fn context(&self, friend_id: &str) -> String {
        build_friend_context(&self.root, Some(&self.store), friend_id, None).unwrap_or_default()
    }
}

fn hit_cites(result: &Value) -> Vec<String> {
    result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["cite"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn open_promises_lead_the_friend_context_and_verbose_notes_never_cut_them() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    friend(
        &h.root,
        "friend-jordan",
        json!({
            "id": "friend-jordan",
            "name": "Jordan Rivera",
            "relationship": "creator",
            "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": "+15551234567"}],
            "preferences": "prefers long detailed context ".repeat(200),
            "notes": "a very verbose profile note ".repeat(200)
        }),
    );
    write(
        &h.root,
        "desk/_record/notes/friend-jordan.md",
        &"- another long situated observation about Jordan's week\n".repeat(300),
    );

    let later = h.promise(
        "Jordan",
        "Review the v2 cutover checklist",
        Some("2026-12-20"),
    );
    let soon = h.promise(
        "friend-jordan",
        "Send Jordan the flight confirmation",
        Some("2026-12-12"),
    );
    let undated = h.promise(
        "imessage:+15551234567",
        "Find the kayak rental receipt",
        None,
    );
    assert!(
        soon.starts_with("[obligation:") && soon.ends_with(" status=pending]"),
        "{soon}"
    );

    let ctx = h.context("friend-jordan");
    assert!(ctx.chars().count() <= MAX_FRIEND_CONTEXT_CHARS, "{ctx}");
    let at = |needle: &str| {
        ctx.find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}` in:\n{ctx}"))
    };
    assert!(at("open_items (3, soonest due first):") < at(&soon));
    assert!(at(&soon) < at(&later), "soonest due first:\n{ctx}");
    assert!(at(&later) < at(&undated), "undated last:\n{ctx}");
    assert!(
        at(&undated) < at("preferences:"),
        "promises before notes:\n{ctx}"
    );
    assert!(ctx.contains(
        "- [obligation] Send Jordan the flight confirmation (due: 2026-12-12) [obligation:"
    ));

    let continuity = |max_chars: usize| {
        let out = build_turn_continuity_context(
            &h.root,
            Some(&h.store),
            "friend-jordan",
            None,
            NOW,
            max_chars,
        )
        .unwrap();
        assert!(out.chars().count() <= max_chars, "{out}");
        out
    };

    // On the turn, with a clock: the promise due within two days, then a pointer to the two
    // due later (the undated one is due 14 days after it was made), then the notes.
    let shown = continuity(MAX_FRIEND_CONTEXT_CHARS);
    assert!(shown.contains(soon.as_str()), "{shown}");
    for cite in [&later, &undated] {
        assert!(!shown.contains(cite.as_str()), "{shown}");
    }
    let pointer = "- 2 more open, the rest not due yet: recall_memory with friend `friend-jordan` and status `open` lists them";
    let pointer_at = shown
        .find(pointer)
        .unwrap_or_else(|| panic!("no pointer in:\n{shown}"));
    assert!(pointer_at < shown.find("preferences:").unwrap(), "{shown}");

    // Room for the promise and its pointer only: no note at all.
    let tight = continuity(shown[..pointer_at + pointer.len()].chars().count() + 10);
    assert!(tight.contains(soon.as_str()), "{tight}");
    assert!(tight.contains(pointer), "{tight}");
    for section in ["preferences:", "notes:", "episodes:"] {
        assert!(
            !tight.contains(section),
            "`{section}` shown with no room:\n{tight}"
        );
    }
}

#[test]
fn closed_promises_and_concerns_never_resurface_as_open() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let kept = h.promise(
        "Jordan",
        "Send Jordan the flight confirmation",
        Some("2026-12-12"),
    );
    let dropped = h.promise("Jordan", "Book the Friday dinner", None);
    let still_open = h.promise("Jordan", "Share the kayak photos", None);

    let done = h.ok(
        "track_promise",
        json!({"action": "done", "id": kept, "note": "sent by email"}),
    );
    assert_eq!(done["as"], "done");
    assert!(
        done["closed"]
            .as_str()
            .unwrap()
            .ends_with("status=fulfilled]"),
        "{done}"
    );
    let id = dropped
        .trim_start_matches("[obligation:")
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let cancelled = h.ok(
        "track_promise",
        json!({"action": "cancel", "id": id, "note": "Jordan booked it already"}),
    );
    assert_eq!(cancelled["as"], "cancelled");

    // The record keeps the v1 shape, so v1 also reads it as closed.
    let rec = h.store.get_record(KIND_OBLIGATIONS, &id).unwrap().unwrap();
    assert_eq!(rec.body["status"], "fulfilled");
    assert!(rec.body["cancelledAt"].is_string());
    assert_eq!(
        rec.body["latestNote"],
        "cancelled: Jordan booked it already"
    );
    assert_eq!(rec.body["origin"]["friendId"], "friend-jordan");

    // Closing again changes nothing and says so.
    let again = h.ok("track_promise", json!({"action": "done", "id": kept}));
    assert!(
        again["already"]
            .as_str()
            .unwrap()
            .contains("status=fulfilled"),
        "{again}"
    );

    // Records closed outside the tools: a closure time without a status change, a resolved
    // care, a dismissed intention.
    let put = |kind: &str, id: &str, body: Value| h.store.put_record(kind, id, &body).unwrap();
    put(
        KIND_OBLIGATIONS,
        "v1-closed",
        json!({
            "origin": {"friendId": "friend-jordan", "channel": "imessage", "key": "chat"},
            "content": "Old v1 promise that was fulfilled",
            "status": "pending",
            "fulfilledAt": "2026-11-30T12:00:00Z"
        }),
    );
    put(
        KIND_CARES,
        "care-done",
        json!({"label": "Jordan's knee recovery", "status": "resolved", "relatedFriendIds": ["friend-jordan"]}),
    );
    put(
        KIND_INTENTIONS,
        "int-dismissed",
        json!({"content": "Ask Jordan about the old project", "status": "dismissed", "relatedFriendId": "friend-jordan"}),
    );

    let ctx = h.context("friend-jordan");
    assert!(ctx.contains("open_items (1, soonest due first):"), "{ctx}");
    assert!(ctx.contains("Share the kayak photos"), "{ctx}");
    for closed in [
        "flight confirmation",
        "Friday dinner",
        "Old v1 promise",
        "knee recovery",
        "old project",
    ] {
        assert!(
            !ctx.contains(closed),
            "closed `{closed}` resurfaced:\n{ctx}"
        );
    }

    let open = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "status": "open"}),
    );
    assert_eq!(hit_cites(&open), vec![still_open.clone()]);
    let closed = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "status": "closed", "kinds": ["obligations"]}),
    );
    assert_eq!(closed["hit_count"], 3, "{closed}");
    assert!(
        closed["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hit| hit["open"] == false),
        "{closed}"
    );
    let none = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "status": "open", "query": "flight confirmation"}),
    );
    assert_eq!(none["hit_count"], 0, "{none}");
    assert!(none["hint"].is_string(), "{none}");
}

#[test]
fn shared_first_names_never_leak_another_friends_context() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let put = |kind: &str, id: &str, body: Value| h.store.put_record(kind, id, &body).unwrap();
    put(
        KIND_OBLIGATIONS,
        "ambiguous",
        json!({"person": "Sam", "content": "Return the borrowed ladder", "status": "pending"}),
    );
    put(
        KIND_OBLIGATIONS,
        "park-deck",
        json!({"friendId": "sam-park", "content": "Send the pitch deck", "status": "pending"}),
    );
    put(
        KIND_CARES,
        "lee-recovery",
        json!({"person": "Sam Lee", "label": "Surgery recovery check-ins", "status": "active"}),
    );
    write(
        &h.root,
        "desk/_record/notes/friend-sam.md",
        "- Likes late-night jazz\n",
    );
    write(
        &h.root,
        "desk/_record/notes/friend-sam-park.md",
        "- Prefers email over calls\n",
    );

    let lee = h.context("sam-lee");
    assert!(lee.contains("Surgery recovery check-ins"), "{lee}");
    let park = h.context("sam-park");
    assert!(park.contains("Send the pitch deck"), "{park}");
    assert!(park.contains("Prefers email over calls"), "{park}");
    for (ctx, foreign) in [
        (&lee, "borrowed ladder"),
        (&lee, "jazz"),
        (&lee, "pitch deck"),
        (&lee, "email over calls"),
        (&park, "borrowed ladder"),
        (&park, "jazz"),
        (&park, "Surgery recovery"),
    ] {
        assert!(!ctx.contains(foreign), "`{foreign}` leaked into:\n{ctx}");
    }

    // A bare first name or a display name is never an identity.
    assert!(build_friend_context(&h.root, Some(&h.store), "Sam", Some("Sam")).is_none());
    assert!(
        build_friend_context(
            &h.root,
            Some(&h.store),
            "imessage:+15550000000",
            Some("Sam Lee")
        )
        .is_none()
    );

    // Tools refuse the ambiguous name and say which ids to pass.
    for (tool, input) in [
        ("recall_memory", json!({"friend": "Sam"})),
        (
            "track_promise",
            json!({"action": "open", "friend": "sam", "promise": "Call back"}),
        ),
        (
            "record_episode",
            json!({"friend": "SAM", "summary": "Coffee"}),
        ),
    ] {
        let err = h.call(tool, input).unwrap_err();
        assert!(err.contains("more than one friend"), "{tool}: {err}");
        assert!(err.contains("`sam-lee` (Sam Lee)"), "{tool}: {err}");
        assert!(err.contains("`sam-park` (Sam Park)"), "{tool}: {err}");
    }
    let unknown = h
        .call("recall_memory", json!({"friend": "Robin"}))
        .unwrap_err();
    assert!(unknown.contains("no friend matches `Robin`"), "{unknown}");
    assert!(
        unknown.contains("`friend-jordan` (Jordan Rivera)"),
        "{unknown}"
    );

    // Recall by the full name finds only that Sam's records.
    let recalled = h.ok("recall_memory", json!({"friend": "Sam Park"}));
    let cites = hit_cites(&recalled);
    assert!(
        cites.contains(&"[obligation:park-deck status=pending]".to_string()),
        "{cites:?}"
    );
    assert!(
        !cites
            .iter()
            .any(|c| c.contains("ambiguous") || c.contains("lee-recovery")),
        "{cites:?}"
    );
}

#[test]
fn episodic_recall_surfaces_relevant_past_episodes_with_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let record = |friend: &str, summary: &str, when: &str| {
        let out = h.ok(
            "record_episode",
            json!({
                "friend": friend,
                "summary": summary,
                "why_it_mattered": "shared history",
                "when": when
            }),
        );
        out["recorded"].as_str().unwrap().to_string()
    };
    let kayak = record(
        "Jordan",
        "Kayak trip on Tomales Bay; Jordan capsized and laughed it off",
        "2026-11-02T16:00:00Z",
    );
    let thanksgiving = record(
        "Jordan",
        "Jordan's sister visited for Thanksgiving",
        "2026-11-27",
    );
    let cutover = record(
        "friend-jordan",
        "Planned the v2 engine cutover together",
        "2026-12-05",
    );
    let lee_kayak = record(
        "Sam Lee",
        "Sam Lee wants to try kayaking next spring",
        "2026-12-01",
    );
    assert!(
        kayak.starts_with("[episode:ep-") && kayak.ends_with(" 2026-11-02]"),
        "{kayak}"
    );

    // The turn's own words pick the relevant episode, cited, and only Jordan's.
    let ctx = build_turn_continuity_context(
        &h.root,
        Some(&h.store),
        "friend-jordan",
        Some("how did the kayak trip go?"),
        NOW,
        MAX_FRIEND_CONTEXT_CHARS,
    )
    .unwrap();
    assert!(ctx.contains("relevant_episodes:"), "{ctx}");
    assert!(
        ctx.contains(&format!(
            "- Kayak trip on Tomales Bay; Jordan capsized and laughed it off {kayak}"
        )),
        "{ctx}"
    );
    assert!(
        !ctx.contains(&lee_kayak),
        "another friend's episode leaked:\n{ctx}"
    );
    assert!(!ctx.contains("Sam Lee wants"), "{ctx}");

    // Without matching words, the most recent episodes stand in, newest first.
    let recent = build_friend_context(&h.root, Some(&h.store), "friend-jordan", None).unwrap();
    let at = |needle: &str| {
        recent
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}:\n{recent}"))
    };
    assert!(at("recent_episodes:") < at(&cutover), "{recent}");
    assert!(at(&cutover) < at(&thanksgiving), "{recent}");
    assert!(at(&thanksgiving) < at(&kayak), "{recent}");

    // recall_memory: by words, by friend and date window, newest first.
    let by_words = h.ok(
        "recall_memory",
        json!({"query": "kayak", "friend": "Jordan"}),
    );
    assert_eq!(hit_cites(&by_words), vec![kayak.clone()]);
    assert_eq!(by_words["order"], "relevance");
    assert_eq!(by_words["hits"][0]["when"], "2026-11-02");
    assert!(
        by_words["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("kayak"),
        "{by_words}"
    );
    let this_month = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "kinds": ["episodes"], "since": "2026-11-20"}),
    );
    assert_eq!(this_month["order"], "newest first");
    assert_eq!(
        hit_cites(&this_month),
        vec![cutover.clone(), thanksgiving.clone()]
    );
    let first_days = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "kinds": ["episodes"], "since": "2026-11-01", "until": "2026-11-02"}),
    );
    assert_eq!(hit_cites(&first_days), vec![kayak]);
    let backwards = h
        .call(
            "recall_memory",
            json!({"since": "2026-12-02", "until": "2026-12-01"}),
        )
        .unwrap_err();
    assert!(
        backwards.contains("`since` is after `until`"),
        "{backwards}"
    );
    let bad_date = h
        .call(
            "record_episode",
            json!({"summary": "x", "when": "yesterday"}),
        )
        .unwrap_err();
    assert!(bad_date.contains("ISO date like 2026-12-01"), "{bad_date}");
}

struct CapturingSynthetic {
    seen: Mutex<Vec<ModelRequest>>,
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

fn last_tool_result(root: &Path, session_prefix: &str) -> (String, bool) {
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
        let msgs: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for m in msgs.iter().rev() {
            for block in m["content"].as_array().into_iter().flatten().rev() {
                if block["type"] == "tool_result" {
                    return (
                        block["content"].as_str().unwrap_or("").to_string(),
                        block["is_error"].as_bool().unwrap_or(false),
                    );
                }
            }
        }
    }
    panic!(
        "no tool_result under {} for `{session_prefix}`",
        dir.display()
    );
}

#[test]
fn daemon_turns_route_the_tools_and_carry_open_promises_until_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let daemon = Arc::new(
        Daemon::open(&root)
            .unwrap()
            .with_clock(Arc::clone(&clock) as Arc<dyn Clock>),
    );

    let tool_turn = |line: &str| {
        clock.advance(1_000);
        let report = daemon
            .run_turn(&TurnRequest::new("cli:owner", line), &SyntheticModel)
            .unwrap();
        assert_eq!(report.status, "completed", "{line}");
        let (raw, is_err) = last_tool_result(&root, "cli_owner");
        assert!(!is_err, "{line}: {raw}");
        serde_json::from_str::<Value>(&raw).unwrap()
    };
    let opened = tool_turn(
        r#"/tool track_promise {"action":"open","friend":"Jordan","promise":"Send Jordan the flight confirmation","due":"2026-12-12"}"#,
    );
    let cite = opened["opened"].as_str().unwrap().to_string();

    let model = Arc::new(CapturingSynthetic {
        seen: Mutex::new(Vec::new()),
    });
    let runner = DaemonTurnRunner::new(
        Arc::clone(&daemon),
        Arc::clone(&model) as Arc<dyn ModelExecutor>,
        LaneName::Outward,
    );
    let ari_turn = |text: &str| {
        clock.advance(1_000);
        let reply = runner.run(
            &SenseTurnRequest {
                session_id: "imessage:chat-jordan".into(),
                text: text.into(),
                sender: BoundSender {
                    transport: "imessage".into(),
                    external_id: "+15551234567".into(),
                    friend_id: Some("friend-jordan".into()),
                    display_name: Some("Jordan Rivera".into()),
                    friend_trust: Trust::Family,
                    ceiling: Trust::Family,
                    effective: Trust::Family,
                },
                attempt: 1,
                cancel: CancelToken::new(),
                media: Vec::new(),
                group: None,
                reply_to: None,
            },
            &mut |_| {},
        );
        assert!(matches!(reply, TurnReply::Text(_)));
        let seen = model.seen.lock().unwrap();
        let req = seen.last().unwrap();
        assert_eq!(req.system.len(), 1);
        assert!(
            !req.system[0].text.contains("friend_context:"),
            "cached block stays stable"
        );
        turn_context_of(req.messages.last().unwrap())
            .expect("the current user turn carries its turn context")
            .to_string()
    };

    let volatile = ari_turn("did you send the confirmation?");
    assert!(
        volatile.contains(&format!(
            "- [obligation] Send Jordan the flight confirmation (due: 2026-12-12) {cite}"
        )),
        "{volatile}"
    );

    let closed = tool_turn(&format!(
        r#"/tool track_promise {{"action":"done","id":"{}"}}"#,
        cite.replace('"', "\\\"")
    ));
    assert_eq!(closed["as"], "done", "{closed}");
    let volatile = ari_turn("thanks!");
    assert!(
        volatile.contains("friend_context: Jordan Rivera [friend:friend-jordan]"),
        "{volatile}"
    );
    assert!(!volatile.contains("flight confirmation"), "{volatile}");

    let episode = tool_turn(
        r#"/tool record_episode {"friend":"friend-jordan","summary":"Jordan confirmed the trip dates","salience":"high"}"#,
    );
    assert!(
        episode["recorded"]
            .as_str()
            .unwrap()
            .starts_with("[episode:ep-"),
        "{episode}"
    );
    let volatile = ari_turn("what's next?");
    assert!(
        volatile.contains("Jordan confirmed the trip dates"),
        "{volatile}"
    );
}
