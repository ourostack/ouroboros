//! Personal continuity while awake: exact friend resolution, promise tracking and episodic
//! recall, end to end through the memory tools, the friend context and daemon turns.

use ouro_arc::{ArcStore, KIND_EPISODES, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, ModelStream,
    ToolCall, ToolContext, ToolExecutor, Trust,
};
use ouro_daemon::friend_context::build_friend_context;
use ouro_daemon::{Daemon, DaemonTurnRunner, MemoryTools, SyntheticModel, TurnRequest};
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
        self.clock.advance(1_000);
        let outcome = self.tools.execute_cancellable(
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
                action_key: None,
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

    fn promise(&self, friend: &str, promise: &str, due: Option<&str>) -> String {
        let mut input = json!({"action": "open", "friend": friend, "promise": promise});
        if let Some(due) = due {
            input["due"] = json!(due);
        }
        let opened = self.ok("track_promise", input);
        opened["opened"].as_str().unwrap().to_string()
    }

    fn context(&self, friend_id: &str) -> String {
        build_friend_context(&self.root, friend_id).unwrap_or_default()
    }
}

#[test]
fn an_unconfirmed_account_is_nobody_i_know() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    friend(
        &h.root,
        "unverified",
        json!({
            "id":"unverified", "name":"Pat", "trustLevel":"friend", "admissionState":"unverified"
        }),
    );
    // The same words again in one chat still came from there; in another, from either.
    for (key, chat) in [("1", "red"), ("2", "red"), ("3", "blue")] {
        h.store
            .record_inbound(
                &ouro_arc::InboundEvent {
                    idempotency_key: key,
                    transport: "teams",
                    payload: &json!({"friend_id":"unverified","params":{
                        "transport":"teams","conversation_id":chat,
                        "content_blocks":[{"kind":"text","text":"pack the atlas"}]
                    }}),
                },
                NOW,
            )
            .unwrap();
        let opened = h.ok(
            "track_promise",
            json!({"action":"open","friend":"Pat","words":"pack the atlas"}),
        );
        let source = h
            .store
            .record_source(KIND_OBLIGATIONS, opened["id"].as_str().unwrap())
            .unwrap();
        assert!(source.said_by.is_none());
        assert_eq!(
            source.place,
            if chat == "red" {
                ouro_arc::Place::Chat("teams:red".into())
            } else {
                ouro_arc::Place::Unknown
            }
        );
    }
}

#[test]
fn a_promise_in_my_own_words_belongs_to_the_chat_i_made_it_in() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let opened = h.ok(
        "track_promise",
        json!({"action": "open", "friend": "Jordan", "promise": "send the plan"}),
    );
    let id = opened["id"].as_str().unwrap();
    let source = h.store.record_source(KIND_OBLIGATIONS, id).unwrap();
    let chat = ouro_arc::Place::Chat("imessage:chat-jordan".into());
    assert_eq!(source.place, chat);
    assert_eq!(source.at_ms, Some(h.clock.now_ms()));
    assert_eq!(source.said_by, None, "whom it is owed to didn't say it");
}

#[test]
fn a_speaker_is_named_only_when_let_in_and_the_account_is_theirs_alone() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let person = |id: &str, name: &str, state: &str| {
        let account = json!([{"provider": "imessage", "externalId": "+15550123"}]);
        let body = json!({"id": id, "name": name, "trustLevel": "friend",
            "admissionState": state, "externalIds": account});
        friend(&h.root, id, body);
    };
    let message = json!({"params": {
        "transport": "imessage", "conversation_id": "home", "sender_external_id": "+15550123",
        "content_blocks": [{"kind": "text", "text": "pack the atlas"}]
    }});
    let event = ouro_arc::InboundEvent {
        idempotency_key: "one",
        transport: "imessage",
        payload: &message,
    };
    h.store.record_inbound(&event, NOW).unwrap();
    let said_by = || {
        let ask = json!({"action": "open", "friend": "Robin", "words": "pack the atlas"});
        let opened = h.ok("track_promise", ask);
        let id = opened["id"].as_str().unwrap();
        let source = h.store.record_source(KIND_OBLIGATIONS, id).unwrap();
        assert_eq!(source.place, ouro_arc::Place::Chat("imessage:home".into()));
        source.said_by
    };
    person("robin", "Robin", "unverified");
    assert_eq!(said_by(), None);
    person("robin", "Robin", "active");
    assert_eq!(said_by().as_deref(), Some("robin"));
    // Two people on one phone: it may have been either.
    person("kim", "Kim", "active");
    assert_eq!(said_by(), None);
}

#[test]
fn a_quoted_promise_keeps_the_speaking_chat_across_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    h.store
        .record_inbound(
            &ouro_arc::InboundEvent {
                idempotency_key: "teams:one",
                transport: "teams",
                payload: &json!({"friend_id":"friend-jordan","params":{
                    "transport":"teams","conversation_id":"source:room","thread_id":"one",
                    "transport_meta":{"tenant_id":"example-org"},
                    "content_blocks":[{"kind":"text","text":"pack the atlas"}]
                }}),
            },
            NOW - 1,
        )
        .unwrap();
    let opened = h.ok(
        "track_promise",
        json!({"action":"open","friend":"Jordan","words":"pack the atlas"}),
    );
    let id = opened["id"].as_str().unwrap();
    let source = h.store.record_source(KIND_OBLIGATIONS, id).unwrap();
    assert_eq!(
        source.place,
        ouro_arc::Place::Chat("teams:source:room#one".into())
    );
    assert_eq!(source.tenant.as_deref(), Some("example-org"));
    assert_eq!(source.at_ms, Some(NOW - 1));
    assert!(!opened.to_string().contains("source:room"));
    assert_eq!(
        h.ok("recall_memory", json!({"query":"example-org"}))["hit_count"],
        0
    );
    ouro_arc::export_snapshots(&h.store, &h.root).unwrap();
    let other = ArcStore::open(&dir.path().join("other.db")).unwrap();
    ouro_arc::rebuild_from_snapshots(&h.root, &other).unwrap();
    assert_eq!(other.record_source(KIND_OBLIGATIONS, id).unwrap(), source);
}

fn hit_cites(result: &Value) -> Vec<String> {
    result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["cite"].as_str().unwrap().to_string())
        .collect()
}

/// Made-up asks kept by one card, whose parts are touched through `track_promise`.
struct Asks<'a>(&'a Harness);

impl Asks<'_> {
    const CARD: &'static str = "desk/site/launch/task.md";

    fn card(&self, path: &str, status: &str, rows: &[(&str, &str)]) {
        let rows: String = rows
            .iter()
            .map(|(id, state)| format!("| {id} | - | - | {state} | - |\n"))
            .collect();
        let table =
            "## Steps\n\n| Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n";
        let table = if rows.is_empty() { "" } else { table };
        let text = format!("---\nstatus: {status}\n---\n\n{table}{rows}");
        write(&self.0.root, path, &text);
    }

    fn put(&self, id: &str, steps: Value) {
        let ask = json!({"status":"asked", "origin":{"friendId":"friend-jordan"},
            "words":"private request", "keptBy":"site/launch", "steps":steps});
        self.0.store.put_record(KIND_OBLIGATIONS, id, &ask).unwrap();
    }

    /// A task that only wakes the agent, so it can't hold rows.
    fn task(&self) {
        let task = json!({"id":"later", "title":"Later", "prompt":"Look", "schedule":"once",
            "status":"active", "enabled":true, "one_shot":true, "next_run_ms": NOW + 60_000});
        let kind = ouro_arc::KIND_SCHEDULED_TASKS;
        self.0.store.put_record(kind, "later", &task).unwrap();
    }

    fn tick(&self, id: &str, n: u64) -> Value {
        let input = json!({"action":"step", "id":id, "step_number":n, "note":"looked"});
        self.0.ok("track_promise", input)
    }

    fn link(&self, id: &str, kept_by: &str) -> Value {
        let input = json!({"action":"link", "id":id, "kept_by":kept_by});
        self.0.ok("track_promise", input)
    }

    fn link_step(&self, id: &str, n: u64, row: &str) -> Value {
        let input = json!({"action":"link", "id":id, "step_number":n, "kept_by":row});
        self.0.ok("track_promise", input)
    }

    /// The row each step is linked to, `-` for none.
    fn rows(&self, id: &str) -> Vec<String> {
        let saved = self.0.store.get_record(KIND_OBLIGATIONS, id);
        let body = saved.unwrap().unwrap().body;
        let steps = body["steps"].as_array().unwrap().iter();
        steps
            .map(|s| s["keptBy"].as_str().unwrap_or("-").to_string())
            .collect()
    }
}

fn added(reply: &Value) -> Vec<&str> {
    let updates = reply["card_updates"].as_array().unwrap().iter();
    updates
        .filter_map(|u| u["input"]["step"]["id"].as_str())
        .collect()
}

/// On 2026-12-30 one agent had 223 unfinished parts of 108 asks, all in words, so its board could
/// show no part's row (#4022).
#[test]
fn a_part_in_words_gets_a_row_of_its_own_and_never_borrows_one() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    let card = |rows: &[(&str, &str)]| asks.card(Asks::CARD, "processing", rows);
    // `tell-sam` and `fix-page` are from asks that are over.
    let rows = [
        ("tell-sam", "delivered"),
        ("fix-page", "delivered"),
        ("taken", "pending"),
        ("book-boat", "in progress"),
        ("mine", "pending"),
    ];
    card(&rows);
    asks.put("other", json!([{"step":"taken"}, {"step":"publish"}]));
    asks.put(
        "page",
        json!([{"step":"look around"}, {"step":"Tell Sam"}, {"step":"Fix page"}, {"step":"tell sam"},
            {"step":"publish"}, {"step":"taken"}, {"step":"mine"}, {"step":"book-boat"},
            {"step":"new-row"}, {"step":"send it", "keptBy":"site/launch#sent"}]),
    );
    let ticked = asks.tick("page", 1);
    let named = [
        "-",
        "site/launch#tell-sam-2",
        "site/launch#fix-page-2",
        "site/launch#tell-sam-3",
        "site/launch#publish-2",
        // It has been reading this row, so it keeps it.
        "site/launch#taken",
        "site/launch#mine",
        "-",
        "-",
        "site/launch#sent",
    ];
    assert_eq!(asks.rows("page"), named);
    assert_eq!(
        ticked["new_rows"][0],
        json!({"step_number":2, "row":"site/launch#tell-sam-2"})
    );
    assert_eq!(ticked["new_rows"].as_array().unwrap().len(), 4);
    assert_eq!(
        added(&ticked),
        [
            "tell-sam-2",
            "fix-page-2",
            "tell-sam-3",
            "publish-2",
            "new-row",
            "sent"
        ]
    );
    // Rows that may already be a part are shown, finished ones too. One that an open ask has isn't.
    assert_eq!(
        ticked["other_rows"],
        json!([{"row":"site/launch#fix-page", "state":"delivered"},
            {"row":"site/launch#tell-sam", "state":"delivered"}])
    );
    let next = ticked["next"].as_str().unwrap();
    assert!(
        next.find("other_rows") < next.find("Run the card_updates"),
        "{next}"
    );
    assert!(
        next.contains("Another open ask has site/launch#taken too"),
        "{next}"
    );
    assert!(!ticked.to_string().contains("private request"), "{ticked}");

    // Doing what it says leaves one row for the part that is already there.
    let linked = asks.link_step("page", 3, "site/launch#fix-page");
    assert!(!added(&linked).contains(&"fix-page-2"), "{linked}");
    assert!(
        linked["new_rows"].is_null(),
        "a name never changes: {linked}"
    );
    assert_eq!(asks.rows("page")[1], "site/launch#tell-sam-2");
}

#[test]
fn a_new_rows_name_is_one_desk_takes_whatever_the_words() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.card(Asks::CARD, "processing", &[]);
    let long = "x".repeat(2_000);
    let words = [
        "Sam's page loads: on his phone, and fast, too",
        "Investigate notification delivery failures affecting production customers",
        long.as_str(),
        "https://example.com/a/very/long/path/that/goes/on/and/on/for/ever",
        "Réserver l'hôtel pour Sam",
        "写",
        "---",
    ];
    let steps: Vec<_> = [&["look around"][..], &words, &words]
        .concat()
        .iter()
        .map(|w| json!({"step": w}))
        .collect();
    asks.put("page", json!(steps));
    let ticked = asks.tick("page", 1);
    let rows = asks.rows("page");
    let ids: Vec<_> = rows[1..]
        .iter()
        .map(|r| r.strip_prefix("site/launch#").unwrap())
        .collect();
    assert_eq!(ids[0], "sams-page-loads-on-his-phone-and");
    assert_eq!(ids[1], "investigate-notification-delivery");
    assert_eq!(ids[4], "pour-sam");
    assert_eq!(ids[5], "part-7");
    assert_eq!(ids[7], "sams-page-loads-on-his-phone-and-2");
    for id in &ids {
        // Desk's own rule: kebab-case, at most 40 characters.
        assert!(id.len() <= 40, "{id}");
        let word = |w: &str| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        };
        assert!(id.split('-').all(word), "{id}");
    }
    let all: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(all.len(), ids.len(), "{ids:?}");
    assert_eq!(added(&ticked), ids);
}

#[test]
fn a_parts_link_changes_only_when_its_ask_moves_to_a_card_that_can_hold_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    let rows = [("done-row", "in progress")];
    asks.card(Asks::CARD, "processing", &rows);
    asks.card(
        "desk/site/next/task.md",
        "processing",
        &[("notify", "pending")],
    );
    asks.card("desk/site/over/task.md", "done", &[]);
    asks.put(
        "page",
        json!([{"step":"send a note", "keptBy":"site/launch#notify"},
            {"step":"on the card", "keptBy":"site/launch#done-row"},
            {"step":"elsewhere", "keptBy":"site/far#away"}]),
    );
    let before = asks.rows("page");
    for same in ["site/launch", "site/over"] {
        let linked = asks.link("page", same);
        assert_eq!(asks.rows("page"), before, "{same}");
        assert!(linked["new_rows"].is_null(), "{linked}");
        asks.link("page", "site/launch");
    }
    let moved = asks.link("page", "site/next");
    let there = [
        "site/next#notify-2",
        "site/launch#done-row",
        "site/far#away",
    ];
    assert_eq!(asks.rows("page"), there);
    assert_eq!(
        moved["new_rows"],
        json!([{"step_number":1, "row":"site/next#notify-2"}])
    );
    assert_eq!(
        moved["other_rows"],
        json!([{"row":"site/next#notify", "state":"pending"}])
    );
    let next = moved["next"].as_str().unwrap();
    assert!(
        next.contains("Step 2 stays on site/launch#done-row"),
        "{next}"
    );
    assert!(!next.contains("site/far"), "{next}");

    // By way of a finished card and a task, neither of which can hold rows.
    asks.task();
    asks.put(
        "round",
        json!([{"step":"send a note", "keptBy":"site/launch#notify"}]),
    );
    asks.link("round", "site/over");
    asks.link("round", "later");
    assert_eq!(asks.rows("round"), ["site/launch#notify"]);
    asks.link("round", "site/next");
    assert_eq!(asks.rows("round"), ["site/next#notify-3"]);

    // No row on a cancelled or deleted card can be read, so all of its parts come along.
    for (id, cancelled) in [("cancelled", true), ("deleted", false)] {
        asks.card(Asks::CARD, "processing", &rows);
        let steps = json!([{"step":"look around"}, {"step":"on the card", "keptBy":"site/launch#done-row"},
            {"step":"send a note", "keptBy":"site/launch#notify"}]);
        asks.put(id, steps);
        if cancelled {
            asks.card(Asks::CARD, "cancelled", &rows);
        } else {
            std::fs::remove_file(h.root.join(Asks::CARD)).unwrap();
        }
        let next = format!("site/{id}");
        asks.card(&format!("desk/{next}/task.md"), "processing", &[]);
        let moved = asks.link(id, &next);
        assert_eq!(
            asks.rows(id),
            ["look-around", "done-row", "notify"].map(|row| format!("{next}#{row}"))
        );
        assert_eq!(added(&moved), ["look-around", "done-row", "notify"]);
    }

    // A table that can't be read, or a finished card, gets no names.
    let broken = "---\nstatus: processing\n---\n## Steps\n| Step |\n|---|\n";
    for (id, text) in [("broken", broken), ("finished", "---\nstatus: done\n---\n")] {
        write(&h.root, Asks::CARD, text);
        asks.put(id, json!([{"step":"look around"}, {"step":"Tell Kim"}]));
        asks.tick(id, 1);
        assert_eq!(asks.rows(id), ["-", "-"], "{id}");
    }
}

#[test]
fn a_part_keeps_its_row_and_says_when_the_row_is_shared_or_was_already_finished() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    let card = |publish| {
        let rows = [
            ("publish", publish),
            ("tell-sam", "delivered"),
            ("old", "delivered"),
        ];
        asks.card(Asks::CARD, "processing", &rows);
    };
    card("pending");
    asks.put(
        "page",
        json!([{"step":"publish"}, {"step":"announce it"}, {"step":"tell everyone"}]),
    );
    // Its row is delivered before anything else touches the ask.
    card("delivered");
    asks.tick("page", 2);
    assert_eq!(asks.rows("page")[0], "site/launch#publish");
    // Another ask that is already there and uses the row doesn't take it away.
    asks.put(
        "later",
        json!([{"step":"look around"}, {"step":"x", "keptBy":"site/launch#publish"}]),
    );
    let again = asks.link("page", "site/launch");
    assert_eq!(asks.rows("page")[0], "site/launch#publish");
    let next = again["next"].as_str().unwrap();
    assert!(
        next.contains("Another open ask has site/launch#publish too"),
        "{next}"
    );

    // An ask that has just come to the card doesn't take a finished row for one short word, and is
    // told about the one it names.
    let new = json!({"status":"asked", "origin":{"friendId":"friend-jordan"}, "words":"private request",
        "steps":[{"step":"old"}, {"step":"publish"}, {"step":"tell-sam"}, {"step":"follow-up"}]});
    for id in ["new", "newer"] {
        h.store.put_record(KIND_OBLIGATIONS, id, &new).unwrap();
    }
    let linked = asks.link("new", "site/launch");
    assert_eq!(
        asks.rows("new")[..2],
        ["site/launch#old-2", "site/launch#publish-2"]
    );
    let next = linked["next"].as_str().unwrap();
    assert!(
        next.contains("site/launch#tell-sam is finished already"),
        "{next}"
    );
    assert!(!next.contains("Another open ask"), "{next}");
    let linked = asks.link("newer", "site/launch");
    let next = linked["next"].as_str().unwrap();
    assert!(
        next.contains("Another open ask has site/launch#follow-up too"),
        "{next}"
    );
}

#[test]
fn a_reply_that_would_put_an_asks_words_on_a_card_says_so_every_time() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.card(Asks::CARD, "processing", &[]);
    asks.put(
        "page",
        json!([{"step":"look around"}, {"step":"look again"}, {"step":"Tell Sam his result"}]),
    );
    let warns = |reply: &Value| {
        let next = reply["next"].as_str().unwrap_or_default();
        next.contains("named after your words")
    };
    for n in [1, 2] {
        let ticked = asks.tick("page", n);
        assert!(warns(&ticked), "{ticked}");
        assert!(added(&ticked).contains(&"tell-sam-his-result"), "{ticked}");
    }
    let linked = asks.link_step("page", 3, "site/launch#tell-sam");
    assert!(!warns(&linked), "{linked}");
    assert_eq!(added(&linked), ["tell-sam"]);
    assert!(!linked.to_string().contains("his-result"), "{linked}");

    // Desk refuses a new row with a longer name than this.
    let name = |n| format!("site/launch#{}", "x".repeat(n));
    assert_eq!(added(&asks.link_step("page", 3, &name(40))).len(), 1);
    let input = json!({"action":"link", "id":"page", "step_number":3, "kept_by":name(41)});
    let refused = h.call("track_promise", input).unwrap_err();
    assert!(refused.contains("at most 40"), "{refused}");
    assert_eq!(asks.rows("page")[2], name(40));

    // The card still gets the row after its ask has moved to a task.
    asks.task();
    asks.put(
        "away",
        json!([{"step":"look around"}, {"step":"Tell Kim her result"}]),
    );
    asks.tick("away", 1);
    let away = asks.link("away", "later");
    assert_eq!(added(&away), ["tell-kim-her-result"]);
    assert!(warns(&away), "{away}");

    // One word is words too, and so is a name that had to be numbered again on another card.
    asks.put("word", json!([{"step":"chemotherapy"}]));
    let word = asks.link("word", "site/launch");
    assert_eq!(added(&word), ["chemotherapy"]);
    assert!(warns(&word), "{word}");
    let there = [("notify-sam", "delivered"), ("notify-sam-2", "delivered")];
    asks.card("desk/site/next/task.md", "processing", &there);
    asks.put(
        "again",
        json!([{"step":"Notify Sam", "keptBy":"site/launch#notify-sam-2"}]),
    );
    let again = asks.link("again", "site/next");
    assert_eq!(added(&again), ["notify-sam-3"]);
    assert!(warns(&again), "{again}");

    // A name without the words in it, an id the agent wrote, and a row that is there need no warning.
    asks.card(Asks::CARD, "processing", &[("tell-lee", "pending")]);
    asks.put(
        "plain",
        json!([{"step":"写"}, {"step":"book-boat"}, {"step":"Tell Lee", "keptBy":"site/launch#tell-lee"}]),
    );
    let plain = asks.link("plain", "site/launch");
    assert_eq!(added(&plain), ["part-1", "book-boat"]);
    assert!(!warns(&plain), "{plain}");
}

/// The step's text alone says which row it has, so the ask's next card would change its meaning.
#[test]
fn a_part_that_has_a_row_by_its_text_keeps_it_when_its_ask_moves() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.task();
    let steps = json!([{"step":"publish"}, {"step":"book-boat"}, {"step":"later-row"}]);
    let cases = [
        ("going", "in progress", "processing", false),
        ("finished", "delivered", "processing", false),
        ("by-task", "delivered", "processing", true),
        ("cancelled", "in progress", "cancelled", false),
    ];
    for (id, state, status, by_task) in cases {
        let rows = [("publish", state), ("book-boat", state)];
        asks.card(Asks::CARD, status, &rows);
        let next = format!("site/{id}");
        asks.card(&format!("desk/{next}/task.md"), "processing", &[]);
        asks.put(id, steps.clone());
        if by_task {
            asks.link(id, "later");
        }
        let moved = asks.link(id, &next);
        let says = moved["next"].as_str().unwrap();
        if status == "cancelled" {
            assert_eq!(
                asks.rows(id),
                [format!("{next}#publish").as_str(), "-", "-"]
            );
            assert_eq!(added(&moved), ["publish", "book-boat", "later-row"]);
            assert!(!says.contains("stays on"), "{says}");
            continue;
        }
        let kept = ["site/launch#publish", "site/launch#book-boat", "-"];
        assert_eq!(asks.rows(id), kept, "{id}");
        assert_eq!(added(&moved), ["later-row"], "{id}");
        for stays in [
            "Step 1 stays on site/launch#publish",
            "Step 2 stays on site/launch#book-boat",
        ] {
            assert!(says.contains(stays), "{id}: {says}");
        }
        let ticked = asks.tick(id, 2);
        let says = ticked["next"].as_str().unwrap_or_default();
        let open = says.contains("site/launch#book-boat still says `in progress`");
        assert_eq!(open, state == "in progress", "{id}: {says}");
    }
}

/// A row that can't be read may still exist, so a new one could repeat its work.
#[test]
fn a_part_stays_on_a_card_whose_table_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    let broken = "---\nstatus: processing\n---\n## Steps\n| Step |\n|---|\n";
    write(&h.root, Asks::CARD, broken);
    asks.card("desk/site/next/task.md", "processing", &[]);
    asks.put(
        "page",
        json!([{"step":"publish"}, {"step":"book-boat"}, {"step":"Tell Sam"},
            {"step":"send a note", "keptBy":"site/launch#notify"}]),
    );
    let moved = asks.link("page", "site/next");
    let there = [
        "site/launch#publish",
        "site/launch#book-boat",
        "site/next#tell-sam",
        "site/launch#notify",
    ];
    assert_eq!(asks.rows("page"), there);
    assert_eq!(added(&moved), ["tell-sam"]);
    let next = moved["next"].as_str().unwrap();
    for n in [1, 2, 4] {
        let stays = format!("Step {n} stays on {}, though", there[n - 1]);
        assert!(next.contains(&stays), "{next}");
    }

    // A promise with no parts has nothing to bring along, so it keeps no list of old cards.
    let plain = json!({"status":"pending", "origin":{"friendId":"friend-jordan"},
        "content":"Send it", "keptBy":"site/launch"});
    h.store
        .put_record(KIND_OBLIGATIONS, "plain", &plain)
        .unwrap();
    asks.link("plain", "site/next");
    let saved = h.store.get_record(KIND_OBLIGATIONS, "plain");
    assert!(saved.unwrap().unwrap().body["movedFrom"].is_null());
}

#[test]
fn an_ask_that_comes_from_a_task_is_as_new_to_its_first_card_as_any_other() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.task();
    let rows = [("publish", "delivered"), ("tell-sam", "delivered")];
    asks.card(Asks::CARD, "processing", &rows);
    let ask = json!({"status":"asked", "origin":{"friendId":"friend-jordan"}, "words":"private request",
        "keptBy":"later", "steps":[{"step":"publish"}, {"step":"tell-sam"}]});
    h.store.put_record(KIND_OBLIGATIONS, "page", &ask).unwrap();
    let linked = asks.link("page", "site/launch");
    assert_eq!(asks.rows("page"), ["site/launch#publish-2", "-"]);
    let next = linked["next"].as_str().unwrap();
    assert!(
        next.contains("site/launch#tell-sam is finished already"),
        "{next}"
    );

    // Away and back again, it has the same rows.
    asks.link("page", "later");
    let back = asks.link("page", "site/launch");
    let same = ["site/launch#publish-2", "site/launch#tell-sam"];
    assert_eq!(asks.rows("page"), same);
    assert!(back["new_rows"].is_null(), "{back}");
    assert_eq!(added(&back), ["publish-2"]);
}

/// The same row name on another card is another row.
#[test]
fn a_row_on_another_card_does_not_hide_one_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.card(Asks::CARD, "processing", &[("tell-sam", "pending")]);
    asks.put(
        "page",
        json!([{"step":"Tell Sam", "keptBy":"site/far#tell-sam"}, {"step":"look around"}]),
    );
    let linked = asks.link("page", "site/launch");
    let there = json!([{"row":"site/launch#tell-sam", "state":"pending"}]);
    assert_eq!(linked["other_rows"], there);
}

#[test]
fn finishing_a_part_says_when_its_row_still_shows_it_unfinished() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let asks = Asks(&h);
    asks.card(
        Asks::CARD,
        "processing",
        &[
            ("tell-sam", "pending"),
            ("tell-kim", "delivered"),
            ("tell-lee", "in review"),
        ],
    );
    asks.put(
        "page",
        json!([{"step":"tell-sam"}, {"step":"tell-kim"}, {"step":"tell-ann"}, {"step":"tell-lee"}]),
    );
    let says = |reply: &Value| reply["next"].as_str().unwrap_or_default().to_string();
    let sam = says(&asks.tick("page", 1));
    assert!(
        sam.starts_with("site/launch#tell-sam still says `pending`"),
        "{sam}"
    );
    for n in [2, 3] {
        let next = says(&asks.tick("page", n));
        assert!(!next.contains("still says"), "{next}");
    }
    // The last one closes the ask, and its row is still open.
    let last = asks.tick("page", 4);
    assert_eq!(last["left"], 0);
    assert!(
        says(&last).contains("site/launch#tell-lee still says `in review`"),
        "{last}"
    );
}

#[test]
fn linking_a_step_leaves_the_card_to_desk_and_only_an_explicit_tick_finishes_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let card = "desk/site/launch/task.md";
    let before = "---\nstatus: processing\n---\n\n## Steps\n\n\
                  | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n\
                  | publish | - | - | delivered | release-7 |\n";
    write(&h.root, card, before);
    let ask = json!({"status":"asked", "origin":{"friendId":"friend-jordan"},
        "words":"private request", "steps":[{"step":"first", "done":"checked"},
        {"step":"publish the page"}, {"step":"send a note"}]});
    h.store.put_record(KIND_OBLIGATIONS, "page", &ask).unwrap();
    let track = |input| h.ok("track_promise", input);
    let link = |n, row: &str| {
        track(json!({"action":"link", "id":"page",
        "step_number":n, "kept_by":format!("site/launch#{row}")}))
    };
    let linked = link(2, "publish");
    let update = &linked["card_updates"][0];
    assert_eq!(update["tool"], "mcp__desk__task_update");
    assert_eq!(update["input"]["track"], "site");
    assert_eq!(update["input"]["slug"], "launch");
    assert!(update["input"]["step"].is_null(), "keep the existing row");
    let notice = update["input"]["body_append"].as_str().unwrap();
    assert!(
        notice.contains("person asked") && notice.contains("publish") && notice.contains("tell")
    );
    assert!(!notice.contains("private request"));
    assert_eq!(std::fs::read_to_string(h.root.join(card)).unwrap(), before);
    write(&h.root, card, &before.replace("processing", "done"));
    let closed = link(2, "publish");
    assert_eq!(closed["card_updates"], json!([]));
    assert!(
        closed["next"]
            .as_str()
            .unwrap()
            .contains("site/launch is done")
    );
    write(&h.root, card, &format!("{before}\n{notice}\n"));
    assert_eq!(link(2, "publish")["card_updates"], json!([]));
    let add = link(3, "notify");
    assert_eq!(
        add["card_updates"][0]["input"]["step"],
        json!({"id":"notify"})
    );
    let saved = || {
        h.store
            .get_record(KIND_OBLIGATIONS, "page")
            .unwrap()
            .unwrap()
            .body
    };
    assert_eq!(saved()["steps"][1]["keptBy"], "site/launch#publish");
    assert_eq!(saved()["steps"][2]["keptBy"], "site/launch#notify");
    assert!(saved()["steps"][1]["done"].is_null());

    let task = json!({"id":"sent", "title":"Reminder", "prompt":"Tell them", "schedule":"once",
        "enabled":true, "one_shot":true, "status":"completed", "last_run_ms":NOW,
        "target_sense":"imessage", "target_conversation_id":"chat-jordan"});
    h.store
        .put_record(ouro_arc::KIND_SCHEDULED_TASKS, "sent", &task)
        .unwrap();
    track(json!({"action":"link", "id":"page", "kept_by":"sent"}));
    ouro_daemon::heart::obligations::sweep(&h.store, &h.root, NOW);
    assert_eq!(saved()["status"], "asked");
    let done =
        track(json!({"action":"step", "id":"page", "step_number":2, "note":"checked the page"}));
    assert_eq!(done["left"], 1);
    assert!(saved()["steps"][2]["done"].is_null());
}

#[test]
fn friend_context_leaves_promises_to_the_board_and_never_injects_notes() {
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
    for cite in [&later, &soon, &undated] {
        assert!(!ctx.contains(cite.as_str()), "{ctx}");
    }
    assert_eq!(ctx.lines().count(), 1, "{ctx}");
    for injected in ["preferences:", "notes:", "Jordan's week", "verbose profile"] {
        assert!(!ctx.contains(injected), "`{injected}` injected:\n{ctx}");
    }
}

#[test]
fn a_promise_linked_to_a_card_stays_open_when_the_card_is_done_until_they_are_told() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let card = |status: &str| {
        let dir = h.root.join("desk/site/launch");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("task.md"),
            format!("---\nstatus: {status}\nupdated: 2026-12-10\n---\n"),
        )
        .unwrap();
    };
    card("processing");
    let open = |kept_by: Value| {
        json!({"action": "open", "friend": "Jordan", "promise": "Say when the site is live",
               "kept_by": kept_by})
    };
    let bare = h.ok("track_promise", open(Value::Null));
    assert!(bare["kept_by"].as_str().unwrap().contains("`link`"));
    assert_eq!(
        h.ok("track_promise", open(json!("site/launch")))["kept_by"],
        "site/launch"
    );
    let refused = h
        .call("track_promise", open(json!("site/lunch")))
        .unwrap_err();
    assert!(
        refused.contains("site/lunch is not a card on any of my desks")
            && refused.contains("list_scheduled_tasks"),
        "{refused}"
    );

    let link = |id: &Value| json!({"action": "link", "id": id, "kept_by": "site/launch"});
    let id = &bare["id"];
    assert_eq!(h.ok("track_promise", link(id))["kept_by"], "site/launch");
    let stored = |id: &Value| {
        h.store
            .get_record(KIND_OBLIGATIONS, id.as_str().unwrap())
            .unwrap()
            .unwrap()
            .body
    };
    assert_eq!(stored(id)["keptBy"], "site/launch");
    assert_eq!(stored(id)["status"], "pending");

    // A done card shows the work is finished, not that Jordan knows.
    card("done");
    assert_eq!(
        h.ok("track_promise", link(id))["next"],
        "card site/launch done, updated 2026-12-10: tell them if you haven't, then `close` it"
    );
    assert_eq!(stored(id)["status"], "pending");
    h.ok(
        "track_promise",
        json!({"action": "close", "id": id, "outcome": "kept"}),
    );
    assert_eq!(stored(id)["status"], "kept");
    let closed = h.call("track_promise", link(id)).unwrap_err();
    assert!(
        closed.contains("is closed, and `link` is for open ones"),
        "{closed}"
    );
    // Work done before the promise was made cannot be what keeps it.
    let late = h
        .call("track_promise", open(json!("site/launch")))
        .unwrap_err();
    assert!(late.contains("before this promise was made"), "{late}");
}

#[test]
fn a_promise_can_wait_on_a_reminder_that_wakes_only_me_and_its_run_never_closes_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let reminder = |status: &str| {
        let task = json!({"id": "task-noon", "title": "Noon", "prompt": "Text Jordan",
            "schedule": "1h", "enabled": true, "one_shot": true, "status": status,
            "last_run_ms": 1_000, "next_run_ms": null});
        let kind = "scheduled_tasks";
        match h.store.get_record(kind, "task-noon").unwrap() {
            Some(old) => h.store.cas_update(kind, "task-noon", old.generation, &task),
            None => h.store.put_record(kind, "task-noon", &task),
        }
        .unwrap();
    };
    reminder("active");
    let id = h.promise("Jordan", "Text Jordan the flight options", None);
    let link = json!({"action": "link", "id": id, "kept_by": "task-noon"});
    let linked = h.ok("track_promise", link.clone());
    assert_eq!(linked["kept_by"], "task-noon");
    assert_eq!(linked["next"], Value::Null);

    reminder("completed");
    let next = h.ok("track_promise", link)["next"].clone();
    assert!(
        next.as_str()
            .unwrap()
            .ends_with("tell them if you haven't, then `close` it"),
        "{next}"
    );
    let id = id
        .trim_start_matches("[obligation:")
        .split_whitespace()
        .next()
        .unwrap();
    let stored = h.store.get_record(KIND_OBLIGATIONS, id).unwrap().unwrap();
    assert_eq!(stored.body["status"], "pending");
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
        json!({"action": "close", "outcome": "kept", "id": kept, "note": "sent by email"}),
    );
    assert_eq!(done["outcome"], "kept");
    assert_eq!(done["was"], Value::Null);
    assert!(
        done["closed"].as_str().unwrap().ends_with("status=kept]"),
        "{done}"
    );
    let id = dropped
        .trim_start_matches("[obligation:")
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    h.ok(
        "track_promise",
        json!({"action": "close", "outcome": "moot", "id": id, "note": "Jordan booked it already"}),
    );

    // The record holds the outcome it was closed with, never `fulfilled` for a promise not kept.
    let rec = h.store.get_record(KIND_OBLIGATIONS, &id).unwrap().unwrap();
    assert_eq!(rec.body["status"], "moot");
    assert_eq!(rec.body["latestNote"], "Jordan booked it already");
    for old in ["done", "cancel"] {
        let refused = h
            .call("track_promise", json!({"action": old, "id": id}))
            .unwrap_err();
        assert!(
            refused.contains("is now `close` with an `outcome`: kept, not_kept, moot, unknown"),
            "{refused}"
        );
    }
    let refused = h
        .call(
            "track_promise",
            json!({"action": "close", "outcome": "fine", "id": id}),
        )
        .unwrap_err();
    assert!(refused.contains("not `fine`"), "{refused}");
    assert_eq!(rec.body["origin"]["friendId"], "friend-jordan");

    // An inner-lane promise closes the same way, by id or by its citation.
    let inner = |id: &str| {
        h.store
            .put_record(
                KIND_OBLIGATIONS_INNER,
                id,
                &json!({"content": "Close the report lane", "status": "pending",
                        "createdAt": "2026-12-01T00:00:00Z", "dueAt": "2026-12-02"}),
            )
            .unwrap();
    };
    inner("close-lane");
    inner("check-deploy");
    let closed = h.ok(
        "track_promise",
        json!({"action": "close", "outcome": "not_kept", "id": "close-lane", "note": "lane died"}),
    );
    assert!(
        closed["closed"]
            .as_str()
            .unwrap()
            .starts_with("[inner-obligation:close-lane"),
        "{closed}"
    );
    h.ok(
        "track_promise",
        json!({"action": "close", "outcome": "unknown", "note": "no log", "id": "[inner-obligation:check-deploy status=pending]"}),
    );
    for (id, outcome) in [("close-lane", "not_kept"), ("check-deploy", "unknown")] {
        let rec = h
            .store
            .get_record(KIND_OBLIGATIONS_INNER, id)
            .unwrap()
            .unwrap();
        assert_eq!(rec.body["status"], outcome, "{id}");
        assert!(rec.body["closedAt"].is_string(), "{id}");
    }

    // Closing a closed promise corrects its outcome and says what it replaced.
    let again = h.ok(
        "track_promise",
        json!({"action": "close", "outcome": "unknown", "id": kept}),
    );
    assert_eq!(again["was"], "kept", "{again}");
    let corrected = h
        .store
        .get_record(KIND_OBLIGATIONS, again["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(corrected.body["latestNote"], "was kept: sent by email");
    assert!(
        again["closed"]
            .as_str()
            .unwrap()
            .ends_with("status=unknown]"),
        "{again}"
    );

    // Records closed outside the tools: a closure time without a status change, a dismissed
    // intention.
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
        KIND_OBLIGATIONS_INNER,
        "int-dismissed",
        json!({"content": "Ask Jordan about the old project", "status": "dismissed", "relatedFriendId": "friend-jordan"}),
    );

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
    for (tool, input) in [
        ("recall_memory", json!({"friend": "Sam"})),
        (
            "track_promise",
            json!({"action": "open", "friend": "sam", "promise": "Call back"}),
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

    // recall_memory: by words, by friend and date window, newest first.
    let by_words = h.ok(
        "recall_memory",
        json!({"query": "kayak", "friend": "Jordan"}),
    );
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
        "recall_memory",
        json!({"query": "paddling", "also": ["canoe", "kayak"], "friend": "Jordan"}),
    );
    assert_eq!(hit_cites(&other_words), vec![kayak.clone()]);
    assert_eq!(other_words["hits"][0]["found_as"], "close");
    assert_eq!(other_words["searched"], Value::Null);
    let this_month = h.ok(
        "recall_memory",
        json!({"friend": "Jordan", "kinds": ["episodes", ""], "since": "2026-11-20"}),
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
        let mut turn = TurnRequest::new("cli:owner", line);
        turn.trust = Trust::Own;
        let report = daemon.run_turn(&turn, &SyntheticModel).unwrap();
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
                clean_context: false,
                inbound_key: None,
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
        volatile.contains(
            "- promise due 2026-12-12, nothing is set to keep it: Send Jordan the flight confirmation ["
        ),
        "{volatile}"
    );

    let closed = tool_turn(&format!(
        r#"/tool track_promise {{"action":"close","outcome":"kept","told":"not needed","id":"{}"}}"#,
        cite.replace('"', "\\\"")
    ));
    assert!(
        closed["closed"]
            .as_str()
            .is_some_and(|c| c.contains("status=kept")),
        "{closed}"
    );
    let volatile = ari_turn("thanks!");
    assert!(
        volatile.contains("friend_context: Jordan Rivera [friend:friend-jordan]"),
        "{volatile}"
    );
    assert!(!volatile.contains("flight confirmation"), "{volatile}");
}

/// A model that reads memories: it answers with the numbers of the lines that have `wanted`, with
/// an empty list when that is empty, or fails, and keeps what it was asked.
struct Reader {
    wanted: Option<&'static str>,
    takes: std::time::Duration,
    asked: Mutex<Vec<String>>,
    /// Saves a secret while it reads.
    saves: Mutex<Option<(Arc<SecretRedactor>, &'static str)>>,
}

impl ModelExecutor for Reader {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        std::thread::sleep(self.takes);
        if let Some((redactor, secret)) = &*self.saves.lock().unwrap() {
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
        saves: Mutex::default(),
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
    let found = h.ok("recall_memory", search);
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

/// Whether a text gives away part of a secret: two of a phrase's words in a row, or eight of a
/// token's characters.
fn gives_away(text: &str, secret: &str) -> bool {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let words: Vec<&str> = secret.split_whitespace().collect();
    if words.len() > 1 {
        return words.windows(2).any(|pair| text.contains(&pair.join(" ")));
    }
    (0..=secret.len() - 8).any(|at| text.contains(&secret[at..at + 8]))
}

/// A snippet can start or end anywhere, so each secret is put at every distance from the word
/// asked about, and in every place a memory's words are cut to length.
#[test]
fn no_part_of_a_secret_is_read_or_shown_wherever_a_memory_is_cut() {
    let filler = |n: usize| "and then on ".chars().cycle().take(n).collect::<String>();
    for (label, secret) in [
        (
            "Authorization: Bearer",
            "q7ZtR2mXv9KcB4nLwP8sYd3HfG6jTa1EuQ5oViMx",
        ),
        (
            "aws_secret_access_key =",
            "Wj4RkT9bNz2QhXc7VmL5pFs8YdG3aKe6UoB1iZqE",
        ),
        ("The door opens to", "copper violin meadow lantern"),
        ("The safe opens to", "quartz  ribbon saddle  plum"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, model) = reading(dir.path(), Some("thermostat"));
        if secret.contains(' ') {
            h.redactor.add_vault_value(secret);
        }
        let hidden = format!("{label} {secret}");
        let start = (0..100).map(|n| {
            let (far, near) = (filler(170), filler(n));
            format!("- {far} {hidden} {near} thermostat {n} broke")
        });
        let end =
            (230..330).map(|n| format!("- thermostat {n} broke {} {hidden} again", filler(n)));
        let diary: Vec<String> = start.chain(end).collect();
        write(
            &h.root,
            "desk/_record/diary/2026-11-03.md",
            &diary.join("\n"),
        );
        let above = (40..120).map(|n| {
            let far = filler(n);
            format!("- {far} {hidden} Cedric rang\n- She says the thermostat 1{n:03} broke")
        });
        let above: Vec<String> = above.collect();
        write(
            &h.root,
            "desk/_record/diary/2026-11-04.md",
            &above.join("\n"),
        );
        for n in 60..180 {
            let record = json!({
                "text": format!("{} {hidden} thermostat {n} broke", filler(n)),
                "status": format!("{} {hidden}", filler(n - 60)),
                "dueAt": format!("{} {hidden}", filler(n - 60)),
            });
            h.store
                .put_record(KIND_EPISODES, &format!("e{n}"), &record)
                .unwrap();
        }

        let lines = json!({"query": "Cedric thermostat", "also": ["heating"], "kinds": ["diary"], "limit": 30});
        let records = json!({"query": "thermostat", "also": ["heating"], "kinds": [KIND_EPISODES], "limit": 30});
        let mut replies = vec![
            h.ok("recall_memory", lines.clone()),
            h.ok("recall_memory", records.clone()),
        ];
        h.tools = h.tools.with_reader(None);
        replies.push(h.ok("recall_memory", lines));
        replies.push(h.ok("recall_memory", records));
        replies.push(h.ok(
            "recall_memory",
            json!({"kinds": [KIND_EPISODES], "limit": 30}),
        ));
        for reply in &replies {
            assert!(!gives_away(&reply.to_string(), secret), "{label}: {reply}");
        }

        let asked = model.asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "{label}");
        for asked in asked.iter() {
            let leak = asked.lines().find(|line| gives_away(line, secret));
            assert_eq!(leak, None, "{label}");
        }
        // The word asked about stays in view, and so does what is around a secret.
        let above = (40..120).map(|n| 1000 + n);
        for n in (0..100).chain(230..330).chain(above) {
            let said = format!("thermostat {n} broke");
            assert!(asked[0].contains(&said), "{label}: {said}");
        }
        for n in 60..180 {
            let said = format!("thermostat {n} broke");
            assert!(asked[1].contains(&said), "{label}: {said}");
        }
        let above = |line: &str| line.contains("[REDACTED") && line.contains(" / - She says");
        assert!(asked[0].lines().any(above), "{label}");
    }
}

#[test]
fn a_word_that_is_only_in_a_hidden_secrets_label_finds_nothing() {
    const PHRASE: &str = "copper violin meadow lantern";
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    h.redactor.add_vault_value(PHRASE);
    let door = format!("- The door opens to {PHRASE}");
    let day = |day: &str, lines: &[&str]| {
        let path = format!("desk/_record/diary/{day}.md");
        write(&h.root, &path, &lines.join("\n"));
    };
    day("2026-11-03", &["- The vault is behind the painting", &door]);
    day("2026-11-04", &[&door]);
    let far = "and then on ".repeat(35);
    let record = json!({"text": format!("{door}. {far} The vault is behind the painting")});
    h.store.put_record(KIND_EPISODES, "vault", &record).unwrap();

    for kind in ["diary", KIND_EPISODES] {
        let search = json!({"query": "vault", "kinds": [kind], "limit": 5});
        let found = h.ok("recall_memory", search);
        assert_eq!(found["hit_count"], 1, "{found}");
        let hit = &found["hits"][0];
        let snippet = hit["snippet"].as_str().unwrap();
        assert!(snippet.contains("vault is behind the painting"), "{found}");
        assert_eq!(hit["newer_entry"], Value::Null, "{found}");
        assert!(!gives_away(&found.to_string(), PHRASE), "{found}");
    }
    let found = h.ok(
        "recall_memory",
        json!({"query": "door", "kinds": ["diary"]}),
    );
    assert_eq!(
        found["hits"][0]["snippet"],
        "- The door opens to [REDACTED:vault]"
    );
}

#[test]
fn a_secret_among_a_records_friends_is_hidden_and_its_friends_still_find_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    let secrets = [
        "quartz  ribbon saddle  plum",
        "copper violin meadow lantern",
    ];
    for secret in secrets {
        h.redactor.add_vault_value(secret);
    }
    for n in 80..120 {
        let long = format!("{} {}", "x".repeat(n), secrets[1]);
        let record = json!({
            "text": "The thermostat broke",
            "friendId": secrets[0],
            "relatedFriendIds": ["friend-jordan", long],
        });
        h.store
            .put_record(KIND_EPISODES, &format!("e{n}"), &record)
            .unwrap();
    }
    for query in [json!("thermostat"), Value::Null] {
        let search = json!({"query": query, "kinds": [KIND_EPISODES], "friend": "friend-jordan", "limit": 30});
        let found = h.ok("recall_memory", search);
        assert_eq!(found["hit_count"], 30, "{found}");
        for secret in secrets {
            assert!(!gives_away(&found.to_string(), secret), "{found}");
        }
        let friends = found["hits"][0]["friend_ids"].as_array().unwrap();
        assert!(friends.contains(&json!("friend-jordan")), "{found}");
    }
}

#[test]
fn a_line_keeps_its_day_after_a_line_that_ends_in_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new(dir.path());
    write(
        &h.root,
        "desk/_record/notes/house.md",
        "2026-06-01 Priya was ring bearer\n2026-11-03 The dentist moved to Elm Street",
    );
    let search = |bound: &str, day: &str| {
        let search = json!({"query": "dentist", "kinds": ["notes"], bound: day});
        h.ok("recall_memory", search)
    };
    let found = search("since", "2026-10-01");
    assert_eq!(found["hits"][0]["when"], "2026-11-03", "{found}");
    let found = search("until", "2026-07-01");
    assert_eq!(found["hit_count"], 0, "{found}");
}

#[test]
fn a_secret_saved_while_the_model_reads_is_hidden_from_the_reply() {
    const PHRASE: &str = "copper violin meadow lantern";
    for wanted in [Some("thermostat"), None] {
        let dir = tempfile::tempdir().unwrap();
        let (h, model) = reading(dir.path(), wanted);
        *model.saves.lock().unwrap() = Some((Arc::clone(&h.redactor), PHRASE));
        let lines = (200..300).map(|n| {
            let far: String = "and then on ".chars().cycle().take(n).collect();
            format!("- thermostat {n} broke {far} {PHRASE} again")
        });
        let lines: Vec<String> = lines.collect();
        write(
            &h.root,
            "desk/_record/diary/2026-11-03.md",
            &lines.join("\n"),
        );
        let search = json!({"query": "thermostat Cedric", "also": ["heating"], "limit": 30});
        let found = h.ok("recall_memory", search);
        assert_eq!(model.asked.lock().unwrap().len(), 1);
        assert_eq!(found["hit_count"], 30, "{found}");
        assert!(!gives_away(&found.to_string(), PHRASE), "{found}");
        let why = found["searched"].as_str().unwrap();
        let said = wanted.map_or("no network", |_| "a secret was saved while it read");
        assert!(why.contains(said), "{why}");
    }
}

#[test]
fn a_search_whose_model_is_away_says_it_is_the_lesser_one() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = reading(dir.path(), None);
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 5});
    let found = h.ok("recall_memory", search);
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
    let found = h.ok("recall_memory", search);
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
    let found = h.ok("recall_memory", search);
    let why = found["searched"].as_str().unwrap();
    assert!(why.contains("none that matters"), "{why}");
    let order = found["order"].as_str().unwrap();
    assert!(order.contains("then warnings, then the rest"), "{order}");
    assert_eq!(found["hits"][0]["found_as"], Value::Null, "{found}");
    // "Allergic", and the "never" of the line about ten.
    assert_eq!(found["hits"][1]["found_as"], "warning", "{found}");
    assert_eq!(found["hits"][2]["found_as"], "warning", "{found}");
    assert_eq!(found["hits"][3]["found_as"], "close", "{found}");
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
        h.ok("recall_memory", input)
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
    let found = h.ok("recall_memory", json!({"query": "before ten", "limit": 30}));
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
    let found = h.call_until("recall_memory", search, &stopped).unwrap();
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
        "recall_memory",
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
            name: "recall_memory".into(),
            input: json!({"query": "Cedric interview", "also": ["late"], "limit": 5}),
        },
        &ToolContext {
            bundle_id: "continuity-agent".into(),
            session_id: "imessage:chat-sam".into(),
            trust: Trust::Friend,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
    );
    assert!(outcome.is_error, "{}", outcome.content);
    assert!(model.asked.lock().unwrap().is_empty());
}

#[test]
fn a_search_with_one_place_says_nothing_was_read() {
    let dir = tempfile::tempdir().unwrap();
    let (h, model) = reading(dir.path(), Some("before ten"));
    let search = json!({"query": "Cedric interview", "also": ["late"], "limit": 1});
    let found = h.ok("recall_memory", search);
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
    let daemon = Daemon::open(&h.root)
        .unwrap()
        .with_clock(Arc::clone(&h.clock) as Arc<dyn Clock>);
    let lanes = ouro_daemon::providers::LaneExecutorRegistry::new(Arc::new(SyntheticModel));
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(&model) as _));
    let mut turn = TurnRequest::new(
        "cli:owner",
        r#"/tool recall_memory {"query":"Cedric interview","also":["late"],"limit":5}"#,
    );
    turn.trust = Trust::Own;
    let report = daemon.run_turn(&turn, &SyntheticModel).unwrap();
    assert_eq!(report.status, "completed");
    let (raw, is_err) = last_tool_result(&h.root, "cli_owner");
    assert!(!is_err, "{raw}");
    let found: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(model.asked.lock().unwrap().len(), 1, "{found}");
    let first = found["hits"][0]["snippet"].as_str().unwrap();
    assert!(first.contains("before ten"), "{found}");
}
