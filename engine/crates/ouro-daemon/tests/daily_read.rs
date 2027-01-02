//! The day is read back once: what was missed in the moment is kept in the person's own words,
//! checked against them, and shown only where its chat may be. Every person and message is made up.

use ouro_arc::{ArcStore, InboundEvent, KIND_HAND_OFFS, KIND_KEPT_WORDS, Record};
use ouro_core::{
    Clock, ManualClock, Message, ModelError, ModelEvent, ModelRequest, StopReason, Trust,
};
use ouro_daemon::heart::daily::{KIND_DAILY_READ, KIND_JOINED_CHATS, MARK};
use ouro_daemon::providers::LaneExecutorRegistry;
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use ouro_mind::testing::ScriptedModel;
use ouro_sense_host::identity::{GroupChat, Participant};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const NOW: u64 = 1_796_860_800_000; // 2026-12-10T00:00:00Z
const HOUR: u64 = 60 * 60 * 1000;
const DAY: u64 = 24 * HOUR;
const KIT: &str = "imessage:kit";
const MEMO: &str = "Keep the orchard memo, Frank asked for it because the lease ends in May.";

struct World {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// An agent that knows Kit, Nora and Newsbot, and has had its first look at the clock.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("daily.ouro");
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({
        "name": "daily", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true},
            "work": {"enabled": false, "transport": "teams"}},
    });
    write(&root, ".gitignore", "state/\n");
    write(&root, "agent.json", &agent.to_string());
    write(&root, "psyche/SOUL.md", "Keep promises.");
    for (id, name, kind) in [
        ("kit", "Kit", "human"),
        ("nora", "Nora", "human"),
        ("newsbot", "Newsbot", "agent"),
    ] {
        let friend = json!({
            "id": id, "name": name, "kind": kind, "trustLevel": "friend",
            "externalIds": [{"provider": "imessage-handle", "externalId": id}],
        });
        write(&root, &format!("friends/{id}.json"), &friend.to_string());
    }
    let clock = Arc::new(ManualClock::new(NOW));
    let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let world = World {
        _dir: dir,
        clock,
        daemon: Arc::new(daemon),
    };
    world.arc();
    world.ticks(&Arc::new(answers(json!([]), json!([]), json!([]))), 1);
    world
}

impl World {
    fn arc(&self) -> ArcStore {
        self.daemon.arc_store().unwrap()
    }

    /// `from` writes `text` in `chat`, an hour after the last thing that happened.
    fn hears(&self, from: &str, chat: &str, text: &str) {
        self.clock.advance(HOUR);
        let now = self.clock.now_ms();
        let payload = json!({"sense_id": "imessage", "params": {
            "conversation_id": chat, "transport": "imessage", "sender_external_id": from,
            "content_blocks": [{"kind": "text", "text": text}],
            "transport_meta": {"message_id": format!("m{now}")},
        }});
        let key = format!("imessage:imessage:bb:msg:{now}");
        let event = InboundEvent {
            transport: "imessage",
            idempotency_key: &key,
            payload: &payload,
        };
        self.arc().record_inbound(&event, now).unwrap();
    }

    fn ticks(&self, model: &Arc<ScriptedModel>, times: usize) {
        let config = SchedulerConfig::default();
        let scheduler = BackgroundScheduler::new(self.daemon.clone(), model.clone(), config);
        for _ in 0..times {
            scheduler.tick();
        }
    }

    /// The day ends and `model` reads it back, with more ticks than there are steps.
    fn reads_the_day(&self, model: ScriptedModel) -> Arc<ScriptedModel> {
        let model = Arc::new(model);
        self.clock.advance(DAY);
        self.ticks(&model, 6);
        model
    }

    fn lines(&self) -> Vec<Record> {
        self.arc().list(KIND_KEPT_WORDS).unwrap()
    }

    fn recall(&self, session: &str, trust: Trust, input: Value) -> String {
        self.recall_in(session, trust, input, None)
    }

    fn recall_in(
        &self,
        session: &str,
        trust: Trust,
        input: Value,
        group: Option<GroupChat>,
    ) -> String {
        let mut turn = TurnRequest::new(session, &format!("/tool look_up {input}"));
        turn.trust = trust;
        turn.group = group;
        self.clock.advance(10);
        self.daemon.run_turn(&turn, &SyntheticModel).unwrap();
        let saved = self.arc().session_history_blob(session).unwrap().unwrap();
        let history: Vec<Value> = serde_json::from_str(&saved).unwrap();
        let blocks = history.iter().rev().filter_map(|m| m["content"].as_array());
        let result = blocks.flatten().find(|b| b["type"] == "tool_result");
        result.unwrap()["content"].as_str().unwrap().into()
    }
}

fn input(request: &ModelRequest) -> Value {
    let Some(Message { content, .. }) = request.messages.first() else {
        panic!("no message")
    };
    let text = serde_json::to_value(content).unwrap()[0]["text"].clone();
    serde_json::from_str(text.as_str().unwrap()).unwrap_or(Value::Null)
}

/// Which of the three requests of a day this is, if it is one.
fn step(request: &ModelRequest) -> &'static str {
    let system = request.system.first().map_or("", |s| s.text.as_str());
    if system.starts_with("You read one person's") {
        "read"
    } else if system.starts_with("You check notes") {
        "check"
    } else if system.starts_with("You look over") {
        "join"
    } else {
        "turn"
    }
}

fn say(answer: String) -> Result<Vec<ModelEvent>, ModelError> {
    Ok(vec![
        ModelEvent::TextDelta(answer),
        ModelEvent::Stop(StopReason::EndTurn),
    ])
}

/// A model that finds `found` (`[text in the message, words, why]`) and answers the check and the
/// joining with these.
fn answers(found: Value, verdicts: Value, joined: Value) -> ScriptedModel {
    ScriptedModel::new(Box::new(move |request, _| {
        assert!(request.tools.is_empty() || step(request) == "turn");
        say(match step(request) {
            "read" => {
                let chats = input(request)["chats"].as_array().unwrap().clone();
                let messages = chats.iter().flat_map(|c| c["messages"].as_array().unwrap());
                let mut lines = Vec::new();
                for message in messages.filter(|m| m["n"].is_u64()) {
                    for line in found.as_array().unwrap() {
                        if message["text"]
                            .as_str()
                            .unwrap()
                            .contains(line[0].as_str().unwrap())
                        {
                            lines
                                .push(json!({"n": message["n"], "words": line[1], "why": line[2]}));
                        }
                    }
                }
                json!({ "lines": lines }).to_string()
            }
            "check" => {
                let count = input(request)["lines"].as_array().unwrap().len();
                let ok = |n| json!({"line": n, "verdict": "ok"});
                let said = verdicts.as_array().unwrap();
                let all: Vec<_> = (1..=count)
                    .map(|n| {
                        said.iter()
                            .find(|v| v["line"] == n)
                            .cloned()
                            .unwrap_or(ok(n))
                    })
                    .collect();
                // In a fence, as some models answer.
                format!("```json\n{}\n```", json!({ "lines": all }))
            }
            "join" => json!({ "joined": joined }).to_string(),
            _ => "Fine.".into(),
        })
    }))
}

fn memo() -> ScriptedModel {
    let line = json!([[
        "orchard memo",
        MEMO,
        "Kit said Frank asked to keep the orchard memo."
    ]]);
    answers(line, json!([]), json!([]))
}

#[test]
fn a_thing_missed_in_the_day_is_saved_with_its_words() {
    let w = world();
    w.hears("kit", "kit", "Morning!");
    w.hears("kit", "kit", MEMO);
    let said_at = w.clock.now_ms();
    let model = w.reads_the_day(memo());

    let lines = w.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0].body;
    assert_eq!(line["who"], "Kit");
    assert_eq!(line["words"], MEMO);
    assert_eq!(line["session"], KIT);
    assert_eq!(line["createdAt"], ouro_arc::format_iso8601_utc(said_at));
    assert_eq!(
        line["title"],
        "Kit said Frank asked to keep the orchard memo."
    );

    // The second request is new, and holds the line and its message but not the rest of the day.
    let requests = model.requests();
    let check = requests.iter().find(|r| step(r) == "check").unwrap();
    assert_eq!(check.messages.len(), 1);
    assert_eq!(input(check)["lines"][0]["message"], MEMO);
    assert!(input(check).get("chats").is_none());
    let spent = w.arc().spent_since(0).unwrap();
    let read = spent.iter().filter(|s| s.job == "daily_read");
    let asked = requests.iter().filter(|r| step(r) != "turn").count();
    assert_eq!(read.map(|s| s.calls).sum::<u64>(), asked as u64);

    // The chat itself has nothing left of it, so only the line can answer.
    let own = w.recall("cli:main", Trust::Family, json!({"query": "orchard memo"}));
    for part in [
        "Kit",
        "Frank asked for it because the lease ends in May",
        "2026-12-10T02",
    ] {
        assert!(own.contains(part), "{part} in {own}");
    }
    let other_words = w.recall(
        "cli:main",
        Trust::Family,
        json!({"query": "document", "also": ["orchard", "memo"]}),
    );
    let other_words: Value = serde_json::from_str(&other_words).unwrap();
    assert_eq!(other_words["hits"][0]["words"], MEMO);
    assert_eq!(other_words["hits"][0]["found_as"], "close");
    assert_eq!(other_words["searched"], Value::Null);
}

#[test]
fn a_line_that_says_more_than_the_person_did_is_fixed() {
    let w = world();
    w.hears("kit", "kit", "I might go to Lisbon in June, not sure yet.");
    w.hears("kit", "kit", "Honestly the green one is fine.");
    let found = json!([
        [
            "Lisbon",
            "I might go to Lisbon in June",
            "Kit is moving to Lisbon in June."
        ],
        ["green one", "Kit loves green", "Kit loves green."],
    ]);
    let checked = json!([
        {"line": 1, "verdict": "fixed", "why": "Kit might go to Lisbon in June and isn't sure."},
        {"line": 2, "verdict": "drop"},
    ]);
    let model = w.reads_the_day(answers(found, checked, json!([])));

    let lines = w.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        lines[0].body["title"],
        "Kit might go to Lisbon in June and isn't sure."
    );
    // Words the person never wrote are replaced by the message before anyone reads the line.
    let requests = model.requests();
    let check = requests.iter().find(|r| step(r) == "check").unwrap();
    assert_eq!(
        input(check)["lines"][1]["words"],
        "Honestly the green one is fine."
    );
}

#[test]
fn a_day_already_read_saves_nothing_twice() {
    let w = world();
    w.hears("kit", "kit", MEMO);
    w.hears("nora", "nora", "The spare key is with Frank.");
    let model = Arc::new(answers(
        json!([
            ["orchard memo", MEMO, "Kit's memo."],
            ["spare key", "with Frank", "Nora's key."]
        ]),
        json!([]),
        json!([]),
    ));
    w.clock.advance(DAY);
    // Each tick is a scheduler of its own, as after a restart.
    for _ in 0..8 {
        w.ticks(&model, 1);
    }
    assert_eq!(w.lines().len(), 2);
    let asked = |what| model.requests().iter().filter(|r| step(r) == what).count();
    assert_eq!((asked("read"), asked("check"), asked("join")), (2, 2, 1));
}

#[test]
fn a_line_keeps_the_chat_it_came_from() {
    let w = world();
    w.hears("kit", "kit", MEMO);
    w.hears("nora", "nora", "Frank's lease on the orchard ends in May.");
    let found = json!([
        [
            "orchard memo",
            MEMO,
            "Kit said Frank asked to keep the orchard memo."
        ],
        [
            "ends in May",
            "Frank's lease on the orchard ends in May",
            "Nora said when it ends."
        ],
    ]);
    // The second group names one chat only, so it is none.
    let joined = json!([
        {"lines": [1, 2], "about": "the orchard lease"},
        {"lines": [1], "about": "one memo"},
    ]);
    let model = w.reads_the_day(answers(found, json!([]), joined));

    let mut chats: Vec<_> = w
        .lines()
        .iter()
        .map(|l| l.body["session"].clone())
        .collect();
    chats.sort_by_key(Value::to_string);
    assert_eq!(chats, [KIT, "imessage:nora"]);

    // The agent is told once that the two chats are about one thing, with each line's chat.
    assert_eq!(w.arc().list(KIND_JOINED_CHATS).unwrap().len(), 1);
    let turns: Vec<_> = model
        .requests()
        .into_iter()
        .filter(|r| step(r) == "turn")
        .collect();
    let told = turns
        .iter()
        .map(|r| serde_json::to_string(&r.messages).unwrap());
    assert_eq!(told.filter(|t| t.contains("the orchard lease")).count(), 1);

    // Kit's own chat gets Kit's words back, and never Nora's or the agent's note on them.
    for trust in [Trust::Friend, Trust::Acquaintance] {
        let kits = w.recall(KIT, trust, json!({"query": "orchard"}));
        assert!(kits.contains("lease ends in May"), "{kits}");
        assert!(
            !kits.contains("Nora") && !kits.contains("ends in May\""),
            "{kits}"
        );
        assert!(!kits.contains("asked to keep"), "{kits}");
        // So does a turn that answers Kit beside a busy one.
        let beside = w.recall(&format!("{KIT}#side"), trust, json!({"query": "orchard"}));
        assert!(beside.contains("lease ends in May"), "{beside}");
        assert!(!beside.contains("Nora"), "{beside}");
        let elsewhere = w.recall("imessage:frank", trust, json!({"query": "orchard"}));
        assert!(!elsewhere.contains("lease"), "{elsewhere}");
        for input in [json!({"kinds": ["diary"]}), json!({"friend": "nora"})] {
            let refused = w.recall(KIT, trust, input);
            assert!(refused.contains("needs Own or Family trust"), "{refused}");
        }
        // A word only the note holds, or the middle of one of Kit's, finds the line no more than a
        // word nobody wrote.
        for word in ["said", "chard", "zeppelin"] {
            for input in [
                json!({"query": word}),
                json!({"query": word, "also": ["said", "Nora", "orchard"]}),
            ] {
                let probed = w.recall(KIT, trust, input);
                assert!(probed.contains("\"hit_count\":0"), "{word}: {probed}");
            }
        }
    }

    // Family sees every chat's lines, but not in a room where Kit reads the answer.
    write(
        w.daemon.bundle().root(),
        "friends/frank.json",
        &json!({"id": "frank", "name": "Frank", "kind": "human", "trustLevel": "family"})
            .to_string(),
    );
    let room = |people: &[&str]| {
        let person = |id: &&str| Participant {
            handle: (*id).into(),
            friend: Some(((*id).into(), (*id).into())),
            saved: None,
        };
        Some(GroupChat {
            name: None,
            participants: people.iter().map(person).collect(),
        })
    };
    let ask = json!({"query": "orchard"});
    let mixed = room(&["frank", "kit"]);
    let mixed = w.recall_in("teams:room", Trust::Family, ask.clone(), mixed);
    let limited = "isn't known to stay among Family";
    assert!(mixed.contains(limited), "{mixed}");
    let family = w.recall_in("teams:home", Trust::Family, ask.clone(), room(&["frank"]));
    let sees_all = |said: &str| said.contains("Nora") && said.contains("Kit");
    assert!(sees_all(&family), "{family}");

    // A job is as open as the chat it was made in and the one it writes to, and so is a job of
    // that job.
    let job = |id: &str, made_in: &str, to: Option<&str>, trust: Trust| {
        let now = w.clock.now_ms();
        let (title, prompt) = ("a job".to_string(), "look it up".to_string());
        let mut task = w
            .arc()
            .wake_task(id.into(), title, prompt, trust.as_str(), now);
        task.created_by_session = Some(made_in.into());
        task.target_sense = to.map(|_| "teams".into());
        task.target_conversation_id = to.map(Into::into);
        w.arc().create_local_task(&task, None).unwrap();
        if id.starts_with("answers") {
            // `work` is a sense whose chats go by the name of its transport.
            let (sense, chat) = match id {
                "answers-renamed" => ("work", "home"),
                _ => ("teams", "room"),
            };
            let to = json!({"sense": sense, "conversation_id": chat});
            let job = json!({"asker": made_in, "answer_to": to});
            w.arc().put_record(KIND_HAND_OFFS, id, &job).unwrap();
        }
        w.recall(&format!("scheduled:{id}"), trust, ask.clone())
    };
    let kits = job("handoff-kit", KIT, None, Trust::Friend);
    assert!(kits.contains("lease ends in May"), "{kits}");
    assert!(
        !kits.contains("Nora") && !kits.contains("asked to keep"),
        "{kits}"
    );
    // The only turn in the den so far was in a thread, and all who read it are Family.
    let thread = "teams:den#t1";
    let den = w.recall_in(thread, Trust::Family, ask.clone(), room(&["frank"]));
    assert!(sees_all(&den), "{den}");
    for (id, made_in, to) in [
        ("handoff-room", "teams:room", None),
        ("wake-room", "teams:home", Some("room")),
        ("of-a-job", "scheduled:handoff-room-family", None),
        ("of-a-side-turn", "teams:room#side", None),
        ("of-a-helper", "teams:room/sub-1", None),
        ("answers-room", "teams:home", None),
        // Nobody knows who reads these.
        ("to-a-new-chat", "teams:home", Some("new")),
        ("to-another-thread", "teams:home", Some("den")),
        ("of-a-lost-task", "scheduled:gone", None),
    ] {
        for trust in [Trust::Family, Trust::Own] {
            let said = job(&format!("{id}-{}", trust.as_str()), made_in, to, trust);
            assert!(said.contains(limited), "{id}: {said}");
        }
    }
    // A guest's job for another chat carries nothing there.
    let carried = job("kits-to-room", KIT, Some("room"), Trust::Friend);
    assert!(!carried.contains("lease"), "{carried}");
    for (id, made_in, to, trust) in [
        ("handoff-home", "teams:home", None, Trust::Family),
        ("wake-home", "teams:home", Some("home"), Trust::Family),
        ("handoff-den", thread, Some("den"), Trust::Family),
        ("answers-renamed", "teams:home", None, Trust::Family),
        ("own", "mcp:local", None, Trust::Own),
        ("own-to-home", "mcp:local", Some("home"), Trust::Own),
    ] {
        let said = job(id, made_in, to, trust);
        assert!(sees_all(&said), "{id}: {said}");
    }
    // One thread shows that others read the whole room.
    for (id, room_of, made_in) in [
        ("late-den", "den", thread),
        ("late-home", "home", "teams:home"),
    ] {
        let other = format!("teams:{room_of}#t2");
        w.recall_in(&other, Trust::Family, ask.clone(), room(&["frank", "kit"]));
        let said = job(id, made_in, Some(room_of), Trust::Family);
        assert!(said.contains(limited), "{id}: {said}");
    }
    // So does a side turn, until a newer turn in the chat shows that only Family reads it.
    let pat = "imessage:pat";
    for (id, side_is_newer) in [("pat-now", false), ("pat-then", true)] {
        let side = format!("{pat}#side");
        for (session, trust) in match side_is_newer {
            true => [(pat, Trust::Family), (side.as_str(), Trust::Friend)],
            false => [(side.as_str(), Trust::Friend), (pat, Trust::Family)],
        } {
            w.clock.advance(HOUR);
            w.recall(session, trust, ask.clone());
        }
        // What this machine starts there says nothing of who reads it.
        w.clock.advance(HOUR);
        w.recall(pat, Trust::Own, ask.clone());
        let said = job(id, pat, None, Trust::Family);
        assert_eq!(said.contains(limited), side_is_newer, "{id}: {said}");
        assert_eq!(sees_all(&said), !side_is_newer, "{id}: {said}");
    }
}

#[test]
fn a_restricted_recall_cannot_search_the_private_note() {
    let w = world();
    w.hears("kit", "kit", MEMO);
    w.reads_the_day(memo());
    let group = Some(GroupChat {
        name: None,
        participants: vec![Participant {
            handle: "kit".into(),
            friend: Some(("kit".into(), "Kit".into())),
            saved: None,
        }],
    });
    let recall = |input| {
        let said = w.recall_in(KIT, Trust::Family, input, group.clone());
        serde_json::from_str::<Value>(&said).unwrap()
    };
    for input in [
        json!({"query": "said"}),
        json!({"query": "zeppelin", "also": ["said"]}),
    ] {
        let said = recall(input);
        assert_eq!(said["hit_count"], 0, "{said}");
    }
    let public = recall(json!({"query": "orchard"}));
    let probed = recall(json!({"query": "orchard said"}));
    assert_eq!(public["hits"], probed["hits"]);
    assert_eq!(public["hits"][0]["words"], MEMO);
    let alternate = recall(json!({"query": "document", "also": ["orchard"]}));
    assert_eq!(alternate["hits"][0]["words"], MEMO);
    assert_eq!(alternate["hits"][0]["found_as"], "close");

    let mut task = w.arc().wake_task(
        "mixed".into(),
        "a job".into(),
        "recall".into(),
        "own",
        w.clock.now_ms(),
    );
    task.created_by_session = Some(KIT.into());
    w.arc().create_local_task(&task, None).unwrap();
    let said = w.recall("scheduled:mixed", Trust::Own, json!({"query": "said"}));
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["hit_count"], 0, "{said}");
}

#[test]
fn a_model_picking_for_a_mixed_chat_reads_its_words_and_never_the_private_note() {
    let w = world();
    w.hears("kit", "kit", MEMO);
    w.hears("nora", "nora", "My orchard memo is about pears.");
    let found = json!([
        ["lease ends", MEMO, "Kit sounded worried."],
        [
            "pears",
            "My orchard memo is about pears.",
            "Nora grows them."
        ]
    ]);
    w.reads_the_day(answers(found, json!([]), json!([])));
    assert_eq!(w.lines().len(), 2);
    let diary: Vec<String> = (0..40)
        .map(|n| format!("- orchard memo draft {n} went out"))
        .collect();
    write(
        w.daemon.bundle().root(),
        "desk/_record/diary/2026-12-10.md",
        &diary.join("\n"),
    );
    let reader = Arc::new(ScriptedModel::new(Box::new(|request, _| {
        let asked = request.messages[0].text();
        let line = asked.lines().find(|line| line.contains("lease ends"));
        let number = line.and_then(|line| line.split(' ').next());
        say(format!("PICKS [{}]", number.unwrap_or_default()))
    })));
    w.daemon
        .set_lane_executors(LaneExecutorRegistry::new(reader.clone()).with_inner(reader.clone()));
    let person = |id: &str| Participant {
        handle: id.into(),
        friend: Some((id.into(), id.into())),
        saved: None,
    };
    let mixed = Some(GroupChat {
        name: None,
        participants: vec![person("kit")],
    });
    let ask = json!({"query": "orchard memo", "also": ["draft"], "limit": 3});
    let said = w.recall_in(KIT, Trust::Family, ask.clone(), mixed);
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["hits"][0]["words"], MEMO, "{said}");
    let requests = reader.requests();
    assert_eq!(requests.len(), 1);
    let asked = requests[0].messages[0].text();
    assert!(asked.contains("lease ends"), "{asked}");
    for private in ["Kit sounded worried", "pears"] {
        assert!(!asked.contains(private), "{asked}");
        assert!(!said.to_string().contains(private), "{said}");
    }

    // A guest's own search asks no model.
    let said = w.recall(KIT, Trust::Friend, ask);
    assert!(said.contains(MEMO) && !said.contains("draft 1"), "{said}");
    assert_eq!(reader.requests().len(), 1);
}

#[test]
fn a_day_with_nothing_in_it_saves_nothing_and_asks_nothing() {
    let w = world();
    // Agents and people the agent doesn't know aren't read.
    w.hears("newsbot", "newsbot", MEMO);
    w.hears("+15550100", "+15550100", MEMO);
    // Neither is someone whose record says stranger, or who was shut out.
    for (id, trust, state) in [("sam", "stranger", "active"), ("rex", "friend", "revoked")] {
        let friend = json!({
            "id": id, "name": id, "kind": "human", "trustLevel": trust, "admissionState": state,
            "externalIds": [{"provider": "imessage-handle", "externalId": id}],
        });
        let path = format!("friends/{id}.json");
        write(w.daemon.bundle().root(), &path, &friend.to_string());
        w.hears(id, id, MEMO);
    }
    // Another session's words, handed to Kit's chat in Kit's name, aren't Kit's.
    let handed = ouro_sense_host::relay::Handed {
        from: "cli:main",
        text: MEMO,
        in_reply_to: None,
        key: "k",
    }
    .framed();
    w.hears("kit", "kit", &handed);
    // Neither is what a program sends over the terminal known to be the owner's.
    let mut turn = TurnRequest::new("release-watch", MEMO);
    turn.trust = Trust::Own;
    w.daemon.run_turn(&turn, &SyntheticModel).unwrap();
    let model = w.reads_the_day(memo());
    assert!(w.lines().is_empty());
    assert!(model.requests().iter().all(|r| step(r) == "turn"));

    w.hears("kit", "kit", "Morning!");
    w.reads_the_day(memo());
    assert!(w.lines().is_empty());
}

#[test]
fn a_reading_that_fails_is_tried_again_and_holds_up_nobody_else() {
    let w = world();
    w.hears("kit", "kit", MEMO);
    w.hears("nora", "nora", "The spare key is with Frank.");
    let good = answers(
        json!([
            ["orchard memo", MEMO, "Kit's memo."],
            ["spare key", "with Frank", "Nora's key."]
        ]),
        json!([]),
        json!([]),
    );
    let failed = AtomicBool::new(false);
    let handler = move |request: &ModelRequest, _: usize| {
        if step(request) == "read" && !failed.swap(true, Ordering::SeqCst) {
            return say("I couldn't find anything of note.".into());
        }
        let mut events = Vec::new();
        for event in ouro_core::ModelExecutor::complete(&good, request, &Default::default())? {
            events.push(event?);
        }
        Ok(events)
    };
    let model = Arc::new(ScriptedModel::new(Box::new(handler)));
    let config = SchedulerConfig::default();
    let scheduler = BackgroundScheduler::new(w.daemon.clone(), model.clone(), config);
    w.clock.advance(DAY);
    for _ in 0..5 {
        scheduler.tick();
    }
    let kept: Vec<_> = w.lines().iter().map(|l| l.body["who"].clone()).collect();
    assert_eq!(kept, ["Nora"]);
    w.clock.advance(HOUR);
    for _ in 0..3 {
        scheduler.tick();
    }
    assert_eq!(w.lines().len(), 2);
    let mark = w.arc().get_record(KIND_DAILY_READ, MARK).unwrap().unwrap();
    assert_eq!(mark.body["throughMs"], NOW + DAY);
}

#[test]
fn an_outage_loses_no_day_and_a_useless_answer_holds_up_none() {
    let w = world();
    let day = |w: &World, answer: fn() -> Result<Vec<ModelEvent>, ModelError>| {
        let model = Arc::new(ScriptedModel::new(Box::new(move |_, _| answer())));
        for _ in 0..30 {
            w.clock.advance(HOUR);
            w.ticks(&model, 1);
        }
    };
    let through = |w: &World| {
        let mark = w.arc().get_record(KIND_DAILY_READ, MARK).unwrap().unwrap();
        mark.body["throughMs"].as_u64().unwrap()
    };
    w.hears("kit", "kit", MEMO);
    w.clock.advance(DAY);
    day(&w, || Err(ModelError::Unavailable("down".into())));
    assert_eq!(through(&w), NOW);
    w.ticks(&Arc::new(memo()), 2);
    assert_eq!((through(&w), w.lines().len()), (NOW + DAY, 1));

    w.hears("kit", "kit", MEMO);
    day(&w, || say("Nothing of note.".into()));
    assert!(through(&w) > NOW + DAY);
    assert_eq!(w.lines().len(), 1);
}

#[test]
fn chats_on_different_days_are_joined() {
    let w = world();
    let both = || {
        answers(
            json!([
                ["orchard memo", MEMO, "Kit said why the memo is kept."],
                [
                    "ends in May",
                    "Frank's lease on the orchard ends in May",
                    "Nora said when it ends."
                ],
            ]),
            json!([]),
            json!([{"lines": [1, 2], "about": "the orchard lease"}]),
        )
    };
    w.hears("kit", "kit", MEMO);
    w.reads_the_day(both());
    assert!(w.arc().list(KIND_JOINED_CHATS).unwrap().is_empty());
    w.hears("nora", "nora", "Frank's lease on the orchard ends in May.");
    w.reads_the_day(both());
    assert_eq!(w.arc().list(KIND_JOINED_CHATS).unwrap().len(), 1);

    // One more line about it, in a chat that was told of already, wakes nobody again.
    w.hears("kit", "kit", &format!("As I said: {MEMO}"));
    let again = answers(
        json!([["As I said", MEMO, "Kit said it again."]]),
        json!([]),
        json!([{"lines": [1, 2, 3], "about": "the orchard lease, again"}]),
    );
    let model = w.reads_the_day(again);
    assert_eq!(w.lines().len(), 3);
    assert!(model.requests().iter().any(|r| step(r) == "join"));
    assert_eq!(w.arc().list(KIND_JOINED_CHATS).unwrap().len(), 1);

    // A week on, the lines it was told of are too old to be shown, and it still knows the thing by
    // the line that carried it on.
    w.clock.advance(5 * DAY);
    w.ticks(&Arc::new(memo()), 30);
    w.hears("nora", "nora", "Frank's lease on the orchard ends in May.");
    let model = w.reads_the_day(both());
    let shown = model
        .requests()
        .iter()
        .find(|r| step(r) == "join")
        .map(input);
    let shown = shown.unwrap()["lines"].as_array().unwrap().clone();
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert_eq!(w.arc().list(KIND_JOINED_CHATS).unwrap().len(), 1);
}

#[test]
fn every_record_of_a_thing_keeps_up_with_it() {
    let w = world();
    let frank = json!({
        "id": "frank", "name": "Frank", "kind": "human", "trustLevel": "friend",
        "externalIds": [{"provider": "imessage-handle", "externalId": "frank"}],
    });
    let root = w.daemon.bundle().root();
    write(root, "friends/frank.json", &frank.to_string());
    let day = |from: &str, text: &str, lines: Value| {
        w.hears(from, from, text);
        let found = json!([["orchard", text, "It is about the orchard lease."]]);
        let joined = json!([{"lines": lines, "about": "the orchard lease"}]);
        w.reads_the_day(answers(found, json!([]), joined));
    };
    let told = || w.arc().list(KIND_JOINED_CHATS).unwrap();
    day("kit", "Kit's first line on the orchard.", json!([1]));
    day("nora", "Nora's line on the orchard.", json!([1, 2]));
    day("frank", "Frank's line on the orchard.", json!([1, 2, 3]));
    assert_eq!(told().len(), 2);

    // Both records are about chats Kit and Nora write in, so both get Kit's new line.
    w.hears("kit", "kit", "Two things.\nPlan the orchard.");
    let model = ScriptedModel::new(Box::new(|request, _| {
        let shown = input(request);
        say(match step(request) {
            "read" => {
                let n = &shown["chats"][0]["messages"][0]["n"];
                json!({"lines": [{"n": n, "words": "", "why": "Kit went on about it."}]})
            }
            "check" => json!({"lines": [{"line": 1, "verdict": "ok"}]}),
            _ => {
                let all = shown["lines"].as_array().unwrap().iter();
                let two = all.filter(|l| l["person"] != "Frank");
                let two: Vec<_> = two.map(|l| l["line"].clone()).collect();
                json!({"joined": [{"lines": two, "about": "the orchard lease"}]})
            }
        }
        .to_string())
    }));
    w.reads_the_day(model);
    let lines = w.lines();
    let new = lines
        .iter()
        .find(|l| l.body["title"] == "Kit went on about it.");
    let new = json!(new.unwrap().id);
    assert_eq!(told().len(), 2);
    for record in told() {
        assert!(record.body["lines"].as_array().unwrap().contains(&new));
    }

    // The first word after a line break is found like any other.
    let found = w.recall(KIT, Trust::Friend, json!({"query": "plan"}));
    assert!(found.contains("Plan the orchard"), "{found}");
}

#[test]
fn an_answer_cut_off_still_knows_what_is_saved() {
    let w = world();
    for n in 0..4 {
        w.hears("kit", "kit", &format!("Message {n}. {MEMO}"));
    }
    let good = memo();
    let model = w.reads_the_day(ScriptedModel::new(Box::new(move |request, _| {
        let chats = input(request)["chats"].clone();
        if step(request) == "read" && chats[0]["messages"].as_array().unwrap().len() > 1 {
            return Ok(vec![
                ModelEvent::TextDelta("{\"lines\": [{\"n\": 0, \"wo".into()),
                ModelEvent::Stop(StopReason::MaxTokens),
            ]);
        }
        ouro_core::ModelExecutor::complete(&good, request, &Default::default())?.collect()
    })));
    assert_eq!(w.lines().len(), 4);
    for request in model.requests().iter().filter(|r| step(r) == "read") {
        assert!(!input(request)["already_saved"].is_null());
    }
}

#[test]
fn a_day_too_long_for_the_model_is_read_in_parts() {
    let w = world();
    for n in 0..5 {
        w.hears("kit", "kit", &format!("Message {n}. {MEMO}"));
    }
    let good = memo();
    let handler = move |request: &ModelRequest, _: usize| {
        let messages = input(request)["chats"][0]["messages"]
            .as_array()
            .map(Vec::len);
        if step(request) == "read" && messages > Some(3) {
            return Err(ModelError::ContextOverflow("too long".into()));
        }
        if step(request) == "read" && messages > Some(1) {
            return Ok(vec![
                ModelEvent::TextDelta("{\"lines\": [{\"n\": 0, \"wo".into()),
                ModelEvent::Stop(StopReason::MaxTokens),
            ]);
        }
        let mut events = Vec::new();
        for event in ouro_core::ModelExecutor::complete(&good, request, &Default::default())? {
            events.push(event?);
        }
        Ok(events)
    };
    w.reads_the_day(ScriptedModel::new(Box::new(handler)));
    assert_eq!(w.lines().len(), 5);
}

#[test]
fn a_sealed_chat_is_joined_with_no_other() {
    let w = world();
    let root = w.daemon.bundle().root();
    let mut agent: Value =
        serde_json::from_slice(&std::fs::read(root.join("agent.json")).unwrap()).unwrap();
    agent["sealed"] = json!({"noras": ["imessage:nora"]});
    write(root, "agent.json", &agent.to_string());
    w.hears("kit", "kit", MEMO);
    w.hears("nora", "nora", "Frank's lease on the orchard ends in May.");
    let model = w.reads_the_day(answers(
        json!([
            ["orchard memo", MEMO, "Kit said why the memo is kept."],
            [
                "ends in May",
                "Frank's lease on the orchard ends in May",
                "Nora said when it ends."
            ],
        ]),
        json!([]),
        json!([{"lines": [1, 2], "about": "the orchard lease"}]),
    ));
    assert_eq!(w.lines().len(), 2);
    assert!(model.requests().iter().all(|r| step(r) != "join"));
    assert!(w.arc().list(KIND_JOINED_CHATS).unwrap().is_empty());
}

#[test]
fn a_sealed_chat_is_read_back_by_itself() {
    let w = world();
    let root = w.daemon.bundle().root();
    write(
        root,
        "desk/_record/notes/friend-kit.md",
        "The ledger is late.",
    );
    let mut agent: Value =
        serde_json::from_slice(&std::fs::read(root.join("agent.json")).unwrap()).unwrap();
    agent["sealed"] = json!({"client": ["imessage:ledger"]});
    write(root, "agent.json", &agent.to_string());
    for _ in 0..2 {
        w.hears("kit", "kit", MEMO);
        w.hears("kit", "ledger", "The ledger is due on Friday.");
        let model = w.reads_the_day(memo());
        let read: Vec<_> = model
            .requests()
            .iter()
            .map(|r| input(r).to_string())
            .collect();
        for about in ["orchard", "ledger"] {
            assert!(read.iter().any(|r| r.contains(about)), "{read:?}");
        }
        let both = |r: &String| r.contains("orchard") && r.contains("ledger");
        assert!(!read.iter().any(both), "{read:?}");
    }
}
