//! Personal continuity while awake: exact friend resolution and recall, through the memory tools
//! and the friend context.

use ouro_arc::{ArcStore, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
    ToolCall, ToolContext, ToolExecutor, Trust,
};
use ouro_daemon::friend_context::build_friend_context;
use ouro_daemon::{Daemon, MemoryTools, SyntheticModel, TurnRequest};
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
    redactor: Arc<SecretRedactor>,
    tools: MemoryTools,
}

impl Harness {
    fn new(dir: &Path) -> Self {
        let root = bundle(dir);
        let store = Arc::new(ArcStore::open_bundle(&root).unwrap());
        let clock = Arc::new(ManualClock::new(NOW));
        let redactor = Arc::new(SecretRedactor::new());
        let tools = MemoryTools::new(
            root.clone(),
            Arc::clone(&store),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&redactor),
        );
        Self {
            root,
            store,
            clock,
            redactor,
            tools,
        }
    }

    fn call(&self, name: &str, input: Value) -> Result<Value, String> {
        self.call_until(name, input, &CancelToken::new())
    }

    fn call_until(&self, name: &str, input: Value, stop: &CancelToken) -> Result<Value, String> {
        self.call_in("imessage:chat-jordan", name, input, stop)
    }

    fn call_in(
        &self,
        session: &str,
        name: &str,
        input: Value,
        stop: &CancelToken,
    ) -> Result<Value, String> {
        self.clock.advance(1_000);
        let outcome = self.tools.execute_cancellable(
            &ToolCall {
                id: "call-1".into(),
                name: name.into(),
                input,
            },
            &ToolContext {
                bundle_id: "continuity-agent".into(),
                session_id: session.into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: session.matches("/sub-").count().try_into().unwrap(),
                action_key: None,
                room_bytes: None,
            },
            stop,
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

    /// A promise an older version kept, still open, and how it is cited.
    fn promise(&self, id: &str, promise: &str) -> String {
        let body = json!({"content": promise, "status": "pending",
            "createdAt": "2026-12-09T00:00:00Z", "origin": {"friendId": "friend-jordan"}});
        self.store.put_record(KIND_OBLIGATIONS, id, &body).unwrap();
        format!("[obligation:{id} status=pending]")
    }

    fn context(&self, friend_id: &str) -> String {
        build_friend_context(&self.root, friend_id).unwrap_or_default()
    }
}

#[test]
fn a_note_made_in_a_chat_belongs_to_that_chat() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let tools =
        ouro_daemon::DaemonTools::new(h.root.clone(), h.clock.clone()).with_store(h.store.clone());
    h.store.set_machine("mini").unwrap();
    let write = |tool: &str, text: &str, session: &str, subagent_depth: u32| {
        let result = tools.execute(
            &ToolCall {
                id: "write".into(),
                name: tool.into(),
                input: json!({"friend": "sam-lee", "text": text}),
            },
            &ToolContext {
                session_id: session.into(),
                subagent_depth,
                ..ouro_mind::testing::tool_context()
            },
        );
        assert!(!result.is_error, "{}", result.content);
        assert!(!result.content.contains("room"), "{}", result.content);
    };
    let from = |line: &str| {
        let desk = ouro_mind::DeskRecord::new(&h.root);
        let kinds = [ouro_mind::DeskKind::Diary, ouro_mind::DeskKind::Notes];
        let files = kinds.map(|kind| desk.entries(kind).unwrap()).concat();
        let lines = files.iter().flat_map(|f| f.content.lines());
        h.store.line_source(line, lines).unwrap()
    };
    let room = ouro_arc::Place::Chat("teams:room".into());
    write("friend_note_write", "likes maps", "teams:room/sub-1", 1);
    write("desk_record_write", "One.\n\n  Two.", "teams:room", 0);
    let notes = std::fs::read_to_string(h.root.join("desk/_record/notes/friend-sam-lee.md"));
    let notes = notes.unwrap();
    assert_eq!(notes.lines().count(), 1, "{notes}");
    for line in [notes.lines().next().unwrap(), "One.", "Two."] {
        let source = from(line);
        assert_eq!(
            (source.place, source.at_ms),
            (room.clone(), Some(NOW)),
            "{line}"
        );
        assert_eq!(source.said_by, None, "whom a note is about didn't say it");
    }
    // Words there twice may be from either time.
    write("desk_record_write", "One.", "teams:room", 0);
    assert_eq!(from("One."), ouro_arc::Source::default());
    // So may words from before places were kept, or that somebody typed in.
    let old = h.root.join("desk/_record/diary/2026-01-01.md");
    std::fs::write(&old, "From before.\n").unwrap();
    assert_eq!(from("From before."), ouro_arc::Source::default());
    write("desk_record_write", "From before.", "teams:room", 0);
    assert_eq!(from("From before."), ouro_arc::Source::default());
    assert_eq!(tools.search("teams:room")["matches"], json!([]));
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
fn friend_context_never_injects_old_promises_or_notes() {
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

    let kept = h.promise("flight", "Send Jordan the flight confirmation");
    let ctx = h.context("friend-jordan");
    assert!(!ctx.contains(&kept), "{ctx}");
    assert_eq!(ctx.lines().count(), 1, "{ctx}");
    for injected in ["preferences:", "notes:", "Jordan's week", "verbose profile"] {
        assert!(!ctx.contains(injected), "`{injected}` injected:\n{ctx}");
    }
}

#[test]
fn legacy_promises_keep_links_only_in_the_originating_chat_and_its_helpers() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    for (maker, channel, reader, whole) in [
        ("imessage:chat-jordan", None, "imessage:chat-jordan", true),
        (
            "imessage:chat-jordan",
            None,
            "imessage:chat-jordan#side",
            true,
        ),
        (
            "imessage:chat-jordan#side/sub-1",
            None,
            "imessage:chat-jordan",
            true,
        ),
        ("imessage:chat-jordan", None, "imessage:chat-jordan2", false),
        ("imessage:chat-jordan2", None, "imessage:chat-jordan", false),
        (
            "chat-jordan",
            Some("imessage"),
            "imessage:chat-jordan",
            true,
        ),
        (
            "chat-jordan",
            Some("imessage"),
            "imessage:chat-jordan#side/sub-1",
            true,
        ),
        (
            "chat-jordan#side",
            Some("imessage"),
            "imessage:chat-jordan",
            true,
        ),
        (
            "chat-jordan",
            Some("imessage"),
            "imessage:chat-jordan2",
            false,
        ),
        ("chat-jordan", Some("imessage"), "teams:chat-jordan", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let h = Harness::new(dir.path());
        h.store
            .put_record(
                KIND_OBLIGATIONS,
                "plan",
                &json!({
                    "content": format!("Update {link}"), "status": "pending",
                    "origin": {"key": maker, "channel": channel},
                }),
            )
            .unwrap();
        let seen = h
            .call_in(
                reader,
                "look_up",
                json!({"kinds": ["obligations"]}),
                &CancelToken::new(),
            )
            .unwrap();
        let text = seen.to_string();
        assert_eq!(text.contains(link), whole, "{maker} {reader}: {seen}");
        if !whole {
            assert!(!text.contains("q7Zt0VbX3nLr"), "{seen}");
            assert!(
                seen["hidden"]
                    .as_str()
                    .unwrap()
                    .contains("obligations --show"),
                "{seen}"
            );
        }
    }
    h.store.put_record(KIND_OBLIGATIONS, "plan", &json!({
        "content": format!("Update {link}"), "status": "pending",
        "origin": {"key": "imessage:chat-jordan"}, "note": format!("Another chat added {link}"),
    })).unwrap();
    let seen = h.ok("look_up", json!({"kinds": ["obligations"]}));
    assert!(!seen.to_string().contains("q7Zt0VbX3nLr"), "{seen}");
}

#[test]
fn memory_search_hides_record_links_without_exposing_a_truncated_key() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let link = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";
    for before in (100..200).step_by(5) {
        let words = format!(
            "plan{before} {} {link} {}",
            "x".repeat(before),
            "later ".repeat(80)
        );
        h.store
            .put_record(
                "episodes",
                &format!("plan{before}"),
                &json!({"summary": words}),
            )
            .unwrap();
        let seen = h.ok(
            "look_up",
            json!({"query": format!("plan{before}"), "kinds": ["episodes"]}),
        );
        assert!(seen["hit_count"].as_u64() > Some(0), "{seen}");
        assert!(!seen.to_string().contains("/s/q"), "{seen}");
    }
    h.store
        .put_record(
            "episodes",
            "whole-plan",
            &json!({"summary": format!("The plan is at {link}")}),
        )
        .unwrap();
    let seen = h.ok("look_up", json!({"query": "plan", "kinds": ["episodes"]}));
    assert!(
        seen.to_string().contains("/s/[REDACTED:link-key]"),
        "{seen}"
    );
    assert!(
        seen["hidden"]
            .as_str()
            .unwrap()
            .contains("sessions --message"),
        "{seen}"
    );
    write(
        &h.root,
        "desk/_record/diary/2026-12-10.md",
        &format!("2026-12-10: The plan is at {link}\n"),
    );
    let own = h.ok("look_up", json!({"query": "plan", "kinds": ["diary"]}));
    assert!(own.to_string().contains(link), "{own}");
}

#[test]
fn recall_reads_the_promises_older_versions_kept_as_open_or_closed() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let still_open = h.promise("kayak", "Share the kayak photos");
    let put = |kind: &str, id: &str, body: Value| h.store.put_record(kind, id, &body).unwrap();
    for (id, status, content) in [
        ("flight", "kept", "Send Jordan the flight confirmation"),
        ("dinner", "moot", "Book the Friday dinner"),
    ] {
        let body = json!({"content": content, "status": status,
            "closedAt": "2026-12-09T00:00:00Z", "origin": {"friendId": "friend-jordan"}});
        put(KIND_OBLIGATIONS, id, body);
    }

    // Records closed outside the tools: a closure time without a status change, a dismissed
    // intention.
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
        KIND_OBLIGATIONS_INNER,
        "int-dismissed",
        json!({"content": "Ask Jordan about the old project", "status": "dismissed", "relatedFriendId": "friend-jordan"}),
    );

    let open = h.ok("look_up", json!({"friend": "Jordan", "status": "open"}));
    assert_eq!(hit_cites(&open), vec![still_open.clone()]);
    let closed = h.ok(
        "look_up",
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
        "look_up",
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
        json!({"person": "Sam", "label": "Return the borrowed ladder", "status": "pending"}),
    );
    put(
        KIND_OBLIGATIONS,
        "park-deck",
        json!({"friendId": "sam-park", "label": "Send the pitch deck", "status": "pending"}),
    );
    put(
        KIND_OBLIGATIONS,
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

    // A bare first name or a display name is never an identity.
    assert!(build_friend_context(&h.root, "Sam").is_none());
    assert!(build_friend_context(&h.root, "imessage:+15550000000").is_none());

    // Tools refuse the ambiguous name and say which ids to pass.
    let err = h.call("look_up", json!({"friend": "Sam"})).unwrap_err();
    assert!(err.contains("more than one friend"), "{err}");
    assert!(err.contains("`sam-lee` (Sam Lee)"), "{err}");
    assert!(err.contains("`sam-park` (Sam Park)"), "{err}");
    let unknown = h.call("look_up", json!({"friend": "Robin"})).unwrap_err();
    assert!(unknown.contains("no friend matches `Robin`"), "{unknown}");
    assert!(
        unknown.contains("`friend-jordan` (Jordan Rivera)"),
        "{unknown}"
    );

    // Recall by the full name finds only that Sam's records.
    let recalled = h.ok("look_up", json!({"friend": "Sam Park"}));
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
fn a_recall_stops_at_thirty_unless_its_caller_lists_records_for_a_person() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = Harness::new(dir.path());
    for n in 0..35 {
        let id = format!("ep-{n}");
        h.store
            .put_record(
                "episodes",
                &id,
                &json!({"id": id, "timestamp": "2026-11-02T16:00:00Z", "summary": "Kayak trip"}),
            )
            .unwrap();
    }
    let hits = |h: &Harness| {
        let reply = h.ok("look_up", json!({"query": "kayak", "limit": 200}));
        reply["hits"].as_array().unwrap().len()
    };
    assert_eq!(hits(&h), 30);
    h.tools = h.tools.with_most_hits(33);
    assert_eq!(hits(&h), 33);
}

#[test]
fn episodes_are_recalled_on_request_with_provenance_and_never_injected() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    // Episodes already in the store, as v1 and earlier v2 builds wrote them.
    let n = std::cell::Cell::new(0);
    let record = |friend: &str, summary: &str, when: &str| {
        n.set(n.get() + 1);
        let id = format!("ep-{}", n.get());
        let timestamp = if when.len() == 10 {
            format!("{when}T00:00:00Z")
        } else {
            when.to_string()
        };
        h.store
            .put_record(
                "episodes",
                &id,
                &json!({
                    "id": id,
                    "timestamp": timestamp,
                    "summary": summary,
                    "whyItMattered": "shared history",
                    "relatedEntities": [friend],
                    "friendIds": [friend],
                }),
            )
            .unwrap();
        format!("[episode:{id} {}]", &when[..10])
    };
    let kayak = record(
        "friend-jordan",
        "Kayak trip on Tomales Bay; Jordan capsized and laughed it off",
        "2026-11-02T16:00:00Z",
    );
    let thanksgiving = record(
        "friend-jordan",
        "Jordan's sister visited for Thanksgiving",
        "2026-11-27",
    );
    let cutover = record(
        "friend-jordan",
        "Planned the v2 engine cutover together",
        "2026-12-05",
    );
    let lee_kayak = record(
        "sam-lee",
        "Sam Lee wants to try kayaking next spring",
        "2026-12-01",
    );
    assert!(
        kayak.starts_with("[episode:ep-") && kayak.ends_with(" 2026-11-02]"),
        "{kayak}"
    );

    // Episodes are recalled on request, never injected into the friend's context.
    let ctx = h.context("friend-jordan");
    for cite in [&kayak, &thanksgiving, &cutover, &lee_kayak] {
        assert!(!ctx.contains(cite.as_str()));
    }

    // look_up: by words, by friend and date window, newest first.
    let by_words = h.ok("look_up", json!({"query": "kayak", "friend": "Jordan"}));
    assert_eq!(hit_cites(&by_words), vec![kayak.clone()]);
    assert_eq!(by_words["order"], "newest first");
    assert_eq!(by_words["hits"][0]["when"], "2026-11-02");
    assert!(
        by_words["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("kayak"),
        "{by_words}"
    );
    assert!(by_words["searched"].as_str().unwrap().contains("`also`"));
    let other_words = h.ok(
        "look_up",
        json!({"query": "paddling", "also": ["canoe", "kayak"], "friend": "Jordan"}),
    );
    assert_eq!(hit_cites(&other_words), vec![kayak.clone()]);
    assert_eq!(other_words["hits"][0]["found_as"], "close");
    assert_eq!(other_words["searched"], Value::Null);
    let this_month = h.ok(
        "look_up",
        json!({"friend": "Jordan", "kinds": ["episodes", ""], "since": "2026-11-20"}),
    );
    assert_eq!(this_month["order"], "newest first");
    assert_eq!(
        hit_cites(&this_month),
        vec![cutover.clone(), thanksgiving.clone()]
    );
    let first_days = h.ok(
        "look_up",
        json!({"friend": "Jordan", "kinds": ["episodes"], "since": "2026-11-01", "until": "2026-11-02"}),
    );
    assert_eq!(hit_cites(&first_days), vec![kayak]);
    let backwards = h
        .call(
            "look_up",
            json!({"since": "2026-12-02", "until": "2026-12-01"}),
        )
        .unwrap_err();
    assert!(
        backwards.contains("`since` is after `until`"),
        "{backwards}"
    );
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

/// A model that reads memories: it answers with the numbers of the lines that have `wanted`, with
/// an empty list when that is empty, or fails, and keeps what it was asked.
struct Reader {
    wanted: Option<&'static str>,
    takes: std::time::Duration,
    asked: Mutex<Vec<String>>,
    /// A secret somebody saves while it reads.
    saved: Mutex<Option<(Arc<SecretRedactor>, &'static str)>>,
}

impl ModelExecutor for Reader {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        std::thread::sleep(self.takes);
        if let Some((redactor, secret)) = self.saved.lock().unwrap().take() {
            redactor.add_vault_value(secret);
        }
        let asked = request.messages[0].text();
        let wanted = self
            .wanted
            .ok_or(ModelError::Unavailable("no network".into()));
        let answer = wanted.map(|wanted| {
            if wanted.is_empty() {
                return "Only repeated words.\nPICKS []".to_string();
            }
            let numbers = asked.lines().filter(|line| line.contains(wanted));
            let numbers: Vec<_> = numbers.filter_map(|l| l.split(' ').next()).collect();
            // Models sometimes repeat a number, or name one that isn't there.
            format!("PICKS [{0}, {0}, 90210]", numbers.join(", "))
        });
        self.asked.lock().unwrap().push(asked);
        Ok(Box::new(
            [Ok(ouro_core::ModelEvent::TextDelta(answer?))].into_iter(),
        ))
    }
}

/// A diary where 40 lines have a word of the question and one says what matters in other words.
fn reading(dir: &Path, wanted: Option<&'static str>) -> (Harness, Arc<Reader>) {
    let (h, model, _) = reading_for(dir, wanted, std::time::Duration::ZERO);
    (h, model)
}

/// [`reading`], where the model takes a while to answer, and what is logged of it.
fn reading_for(
    dir: &Path,
    wanted: Option<&'static str>,
    takes: std::time::Duration,
) -> (Harness, Arc<Reader>, Arc<ouro_core::telemetry::MemorySink>) {
    let mut h = Harness::new(dir);
    let mut diary: Vec<String> = (0..40)
        .map(|n| format!("- Cedric liked interview {n} on the radio"))
        .collect();
    diary.push("- Cedric takes the little one across town and never gets in before ten".into());
    diary.push(format!(
        "- Cedric's key is sk-ant-api03-{}",
        "a1B2".repeat(20)
    ));
    write(
        &h.root,
        "desk/_record/diary/2026-11-02.md",
        &diary.join("\n"),
    );
    let model = Arc::new(Reader {
        wanted,
        takes,
        asked: Mutex::default(),
        saved: Mutex::default(),
    });
    let lanes = ouro_daemon::providers::LaneExecutorRegistry::new(Arc::clone(&model) as _);
    let lanes = Arc::new(Mutex::new(Some(lanes)));
    let sampler = ouro_daemon::sampling::LaneSampler::new(lanes, "synthetic-1");
    let sink = Arc::new(ouro_core::telemetry::MemorySink::default());
    let reader = ouro_daemon::hands::memory_reader::MemoryReader::new(
        Arc::new(sampler),
        Arc::clone(&sink) as _,
    );
    h.tools = h.tools.with_reader(Some(Arc::new(reader)));
    (h, model, sink)
}

#[test]
fn a_model_reads_past_the_first_hits_and_puts_what_matters_first() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("look_up", search);
    let hits = found["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 5, "{found}");
    assert!(
        hits[0]["snippet"].as_str().unwrap().contains("before ten"),
        "{found}"
    );
    // The newest entry with every word asked for still has its place.
    assert!(
        hits.iter().any(|hit| hit["found_as"] == Value::Null),
        "{found}"
    );
    assert_eq!(found["searched"], Value::Null, "{found}");
    assert!(
        found["order"]
            .as_str()
            .unwrap()
            .contains("what matters most")
    );

    let asked = model.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].contains("\"Cedric interview\". Today is 2026-12-10."),
        "{}",
        asked[0]
    );
    assert!(!asked[0].contains("sk-ant-api03-a1B2"), "{}", asked[0]);
}

/// The passphrases here are made up.
#[test]
fn a_model_reads_no_part_of_a_secret_and_one_saved_meanwhile_is_hidden_from_the_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("copper..."));
    let line = |n: usize, secret: &str| {
        let before = "xxxx ".repeat(45) + &"x".repeat(n);
        format!("- Cedric's interview number {n} {before} {secret}")
    };
    let lines = (1..48).flat_map(|n| {
        let known = line(n, "zebra quartz 77-kelp");
        [known, line(n, "copper kettle 31-moss")]
    });
    let lines: Vec<String> = lines.collect();
    write(
        &h.root,
        "desk/_record/diary/2026-11-03.md",
        &lines.join("\n"),
    );
    h.redactor.add_vault_value("zebra quartz 77-kelp");
    *model.saved.lock().unwrap() = Some((Arc::clone(&h.redactor), "copper kettle 31-moss"));

    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("look_up", search).to_string();
    let asked = model.asked.lock().unwrap();
    assert!(asked[0].contains("[REDACTED:vault]..."), "{}", asked[0]);
    for piece in ["zebra", "quartz", "77-"] {
        assert!(!asked[0].contains(piece), "{piece}: {}", asked[0]);
    }
    // It was cut inside the other one before anybody had saved that.
    assert!(asked[0].contains("copper..."), "{}", asked[0]);
    assert!(found.contains("[REDACTED:vault]..."), "{found}");
    for piece in ["zebra", "copper", "kettle", "31-"] {
        assert!(!found.contains(piece), "{piece}: {found}");
    }
}

#[test]
fn a_search_whose_model_is_away_says_it_is_the_lesser_one() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = reading(dir.path(), None);
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("look_up", search);
    let why = found["searched"].as_str().unwrap();
    assert!(
        why.contains("matching words alone") && why.contains("no network"),
        "{why}"
    );
    assert_eq!(found["hit_count"], 5);
    assert!(
        found["order"].as_str().unwrap().starts_with("newest first"),
        "{found}"
    );
}

#[test]
fn a_model_that_names_nothing_leaves_the_order_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = reading(dir.path(), Some("no line says this"));
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("look_up", search);
    let why = found["searched"].as_str().unwrap();
    // The number it made up is not a line, and never becomes one.
    assert!(why.contains("named none of them"), "{why}");
    assert_eq!(found["hit_count"], 5);
}

#[test]
fn a_model_that_says_none_matters_is_quoted_with_the_order_it_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = reading(dir.path(), Some(""));
    write(
        &h.root,
        "desk/_record/diary/2026-10-01.md",
        "- Cedric is allergic to latex",
    );
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("look_up", search);
    let why = found["searched"].as_str().unwrap();
    assert!(why.contains("none that matters"), "{why}");
    let order = found["order"].as_str().unwrap();
    assert!(order.contains("then warnings, then the rest"), "{order}");
    assert_eq!(found["hits"][0]["found_as"], Value::Null, "{found}");
    // "Allergic", and the "never" of the line about ten.
    assert_eq!(found["hits"][1]["found_as"], "warning", "{found}");
    assert_eq!(found["hits"][2]["found_as"], "warning", "{found}");
    assert_eq!(found["hits"][3]["found_as"], "close", "{found}");
    let marks = &found["marks"];
    let warning = marks["warning"].as_str().unwrap();
    assert!(warning.contains("read it whatever"), "{found}");
    assert!(marks["close"].is_string(), "{found}");
    let every_word = h.ok("look_up", json!({"query": "allergic latex"}));
    assert!(every_word["marks"]["warning"].is_string(), "{every_word}");
    assert_eq!(every_word["marks"]["close"], Value::Null, "{every_word}");
}

#[test]
fn a_search_while_the_model_rests_owns_up_only_when_something_was_left_out() {
    let dir = tempfile::tempdir().unwrap();
    // It rests for five times what it took, longer than the searches after it.
    let takes = std::time::Duration::from_secs(3);
    let (h, model, sink) = reading_for(dir.path(), None, takes);
    for day in 1..=6 {
        write(
            &h.root,
            &format!("desk/_record/diary/2026-10-0{day}.md"),
            &format!("The dog came back.\nShe is allergic to food number {day}.\n"),
        );
    }
    let search = |limit| {
        let input = json!({"query": "dog", "also": ["pet"], "limit": limit});
        h.ok("look_up", input)
    };
    let skipped = || {
        let events = sink.events();
        let skipped = events.iter().filter(|e| e.attrs.contains_key("skipped"));
        skipped.count()
    };
    let asked = || model.asked.lock().unwrap().len();
    // It fails, and says so.
    let found = search(10);
    let why = found["searched"].as_str().unwrap();
    assert!(
        why.contains("no network") && !why.contains("not asked"),
        "{why}"
    );
    assert_eq!(skipped(), 0);
    let once = asked();
    // Shown whole, there is nothing for a model to choose, so nothing was missed.
    let whole = search(12);
    assert_eq!(whole["hit_count"], 12, "{whole}");
    assert_eq!(whole["searched"], Value::Null, "{whole}");
    assert_eq!(skipped(), 0);
    let found = search(10);
    let why = found["searched"].as_str().unwrap();
    assert!(
        why.contains("not asked") && why.contains("no network"),
        "{why}"
    );
    assert_eq!((skipped(), asked()), (1, once));
}

#[test]
fn no_model_is_asked_when_every_memory_found_fits() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), None);
    let found = h.ok("look_up", json!({"query": "before ten", "limit": 30}));
    assert!(found["hit_count"].as_u64().unwrap() > 0, "{found}");
    // Nor does the reply say one chose.
    assert!(
        found["order"].as_str().unwrap().starts_with("newest first"),
        "{found}"
    );
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn a_stopped_turn_ends_the_search_without_waiting_for_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let stopped = CancelToken::new();
    stopped.cancel();
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.call_until("look_up", search, &stopped).unwrap();
    assert!(
        found["searched"]
            .as_str()
            .unwrap()
            .contains("the turn was stopped"),
        "{found}"
    );
    assert!(model.asked.lock().unwrap().len() <= 1);
}

#[test]
fn a_model_reads_only_what_the_filters_let_through() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    write(
        &h.root,
        "desk/_record/diary/2026-08-01.md",
        "- Cedric hides an interview cake before ten",
    );
    let found = h.ok(
        "look_up",
        json!({"query": "Cedric interview", "also": ["late"], "limit": 5, "since": "2026-11-01"}),
    );
    assert!(found["order"].as_str().unwrap().contains("reading"));
    assert!(!found.to_string().contains("cake"), "{found}");
    let asked = model.asked.lock().unwrap();
    assert!(asked[0].contains("before ten") && !asked[0].contains("cake"));
}

#[test]
fn a_guests_search_never_reaches_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let outcome = h.tools.execute(
        &ToolCall {
            id: "call-1".into(),
            name: "look_up".into(),
            input: json!({"query": "Cedric interview", "also": ["late"], "limit": 5}),
        },
        &ToolContext {
            bundle_id: "continuity-agent".into(),
            session_id: "imessage:chat-sam".into(),
            trust: Trust::Friend,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        },
    );
    // It searched what was kept from its own chat, where nothing was, and not the diary.
    let found: Value = serde_json::from_str(&outcome.content).unwrap();
    assert_eq!(found["hit_count"], 0, "{found}");
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn a_search_with_one_place_says_nothing_was_read() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 1});
    let found = h.ok("look_up", search);
    assert_eq!(found["hit_count"], 1);
    let why = found["searched"].as_str().unwrap();
    assert!(why.contains("matching words alone"), "{why}");
    // The line about ten warns, and isn't shown.
    assert!(why.contains("may be warnings were left out"), "{why}");
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn a_daemons_own_turn_has_its_inner_model_read() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let other = h.root.join("desk/_record/diary/2026-12-05.md");
    std::fs::write(other, "Mira has the torque tool until spring.\n").unwrap();
    let daemon = Daemon::open(&h.root)
        .unwrap()
        .with_clock(Arc::clone(&h.clock) as Arc<dyn Clock>);
    let lanes = ouro_daemon::providers::LaneExecutorRegistry::new(Arc::new(SyntheticModel));
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(&model) as _));
    let mut turn = TurnRequest::new(
        "cli:owner",
        r#"/tool look_up {"query":"Cedric interview","also":["late"],"limit":5}"#,
    );
    turn.trust = Trust::Own;
    let report = daemon.run_turn(&turn, &SyntheticModel).unwrap();
    assert_eq!(report.status, "completed");
    let (raw, is_err) = last_tool_result(&h.root, "cli_owner");
    assert!(!is_err, "{raw}");
    let found: Value = serde_json::from_str(&raw).unwrap();
    let asked = model.asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "{found}");
    // It reads for what the turn was told, not only for the words searched for.
    assert!(
        asked[0].contains("<message>\n/tool look_up"),
        "{}",
        asked[0]
    );
    // A line with a word of the message, and none of the search, is among what it reads.
    assert!(asked[0].contains("torque"), "{}", asked[0]);
    let first = found["hits"][0]["snippet"].as_str().unwrap();
    assert!(first.contains("before ten"), "{found}");
}

#[test]
fn a_search_of_some_kinds_says_where_else_it_would_have_found_something() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = reading(dir.path(), Some("before ten"));
    let hint = |query| {
        let found = h.ok("look_up", json!({"query": query, "kinds": ["friends"]}));
        assert_eq!(found["hit_count"], 0, "{found}");
        found["hint"].as_str().unwrap().to_string()
    };
    let elsewhere = hint("Cedric interview");
    assert!(
        elsewhere.contains("`diary`") && elsewhere.contains("without `kinds`"),
        "{elsewhere}"
    );
    assert!(hint("zeppelin").contains("drop a filter"));
}

#[test]
fn look_up_and_its_reader_hide_the_three_documented_memory_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("essential"));
    let ordinary: Vec<_> = (0..40)
        .map(|n| format!("lantern ordinary entry {n}"))
        .collect();
    write(
        &h.root,
        "desk/_record/diary/2026-11-02.md",
        &ordinary.join("\n"),
    );
    let key = "Zq7".repeat(13) + "Z";
    let literal = "zebra [...] quartz 77-kelp";
    let id = format!("willow {} copper", "moss ".repeat(40));
    write(
        &h.root,
        "desk/_record/notes/attic.md",
        &format!(
            "# Attic\naws_secret_access_key = \"\n \t\n{key} lantern essential-label\n\
             lantern essential-literal {} {literal}\n",
            "xxxx ".repeat(54),
        ),
    );
    h.store
        .put_record(
            KIND_OBLIGATIONS,
            &id,
            &json!({"zz": "lantern essential-id inert-vaulttoy"}),
        )
        .unwrap();
    let daemon = Daemon::open(&h.root)
        .unwrap()
        .with_clock(Arc::clone(&h.clock) as Arc<dyn Clock>);
    for secret in [literal, &id, "inert-vaulttoy"] {
        daemon.redactor().add_vault_value(secret);
    }
    let lanes = ouro_daemon::providers::LaneExecutorRegistry::new(Arc::new(SyntheticModel));
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(&model) as _));
    let mut turn = TurnRequest::new(
        "cli:memory-gaps",
        r#"/tool look_up {"query":"lantern","also":["essential"],"limit":4}"#,
    );
    turn.trust = Trust::Own;
    let report = daemon.run_turn(&turn, &SyntheticModel).unwrap();
    assert_eq!(report.status, "completed");
    let (reply, is_err) = last_tool_result(&h.root, "cli_memory-gaps");
    assert!(!is_err, "{reply}");
    let found: Value = serde_json::from_str(&reply).unwrap();
    let asked = model.asked.lock().unwrap();
    assert_eq!(asked.len(), 1, "{found}");
    for text in [&reply, &asked[0]] {
        for piece in [
            "Zq7",
            "zebra",
            "quartz",
            "77-kelp",
            "willow",
            "moss",
            "copper",
            "inert-vaulttoy",
        ] {
            assert!(!text.contains(piece), "{piece}: {text}");
        }
        assert!(text.contains("[REDACTED:aws]"), "{text}");
        assert!(text.contains("[REDACTED:vault]"), "{text}");
        for record in ["essential-label", "essential-literal", "essential-id"] {
            assert!(text.contains(record), "{record}: {text}");
        }
    }
    assert_eq!(found["hit_count"], 4);
    let hits = found["hits"].as_array().unwrap();
    let record = hits
        .iter()
        .find(|hit| hit["kind"] == KIND_OBLIGATIONS)
        .unwrap();
    assert_eq!(record["id"], "[REDACTED:vault]");
    assert!(
        record["title"]
            .as_str()
            .unwrap()
            .contains("[REDACTED:vault]")
    );
}
