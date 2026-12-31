//! The now board of an agent with over a hundred open asks (#5659): short enough to leave room for
//! the chat, with every ask still counted and the ones nobody has in full.

use crate::many_asks_agent::{ASKS, fill};
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, ModelError, ModelExecutor, ModelRequest,
    ModelStream, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use ouro_mind::prompt::{TURN_CONTEXT_CLOSE, turn_context_of};
use ouro_sense_host::identity::{GroupChat, Participant};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// 2026-12-20T14:30:00Z.
const NOW: u64 = 1_797_777_000_000;
const CHAT: &str = "cli:home";

struct Recording(Mutex<Vec<ModelRequest>>);

impl ModelExecutor for Recording {
    fn complete(&self, r: &ModelRequest, c: &CancelToken) -> Result<ModelStream, ModelError> {
        self.0.lock().unwrap().push(r.clone());
        SyntheticModel.complete(r, c)
    }
}

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("agent.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::create_dir_all(root.join("friends")).unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "agent", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Answer people.").unwrap();
    for (id, name, phone) in [
        ("pat", "Pat", "+15550100100"),
        ("sam", "Sam", "+15550100200"),
    ] {
        let friend = json!({"id": id, "name": name, "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": phone}]});
        std::fs::write(root.join(format!("friends/{id}.json")), friend.to_string()).unwrap();
    }
    root
}

/// The board a turn there starts with, and what its call returned.
fn turn(d: &Daemon, session: &str, trust: Trust, text: &str) -> (String, String) {
    let model = Recording(Mutex::new(Vec::new()));
    let mut req = TurnRequest::new(session, text);
    req.trust = trust;
    static SENT: AtomicUsize = AtomicUsize::new(0);
    req.inbound_key = Some(format!("in-{}", SENT.fetch_add(1, Ordering::SeqCst)));
    d.run_turn(&req, &model).unwrap();
    let seen = model.0.into_inner().unwrap();
    let context = seen[0].messages.iter().rev().find_map(turn_context_of);
    let context = context.unwrap().strip_suffix(TURN_CONTEXT_CLOSE).unwrap();
    let board = context.find("\nnow (").map_or("", |at| &context[at..]);
    let out = seen.last().unwrap().messages.last().unwrap();
    let out = out.content.iter().find_map(|b| match b {
        ContentBlock::ToolResult { content, .. } => Some(content.clone()),
        _ => None,
    });
    (board.to_string(), out.unwrap_or_default())
}

fn list(d: &Daemon, session: &str, trust: Trust, friend: Value) -> String {
    let call = json!({"action": "list", "friend": friend});
    turn(d, session, trust, &format!("/tool track_promise {call}")).1
}

#[test]
fn a_board_with_over_a_hundred_asks_is_short_and_loses_none_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let arc = d.arc_store().unwrap();
    let asks = fill(&arc, &root, "pat", CHAT, clock.now_ms());
    assert_eq!(asks.len(), ASKS);

    let (board, _) = turn(&d, CHAT, Trust::Family, "hi");
    let whole = list(&d, CHAT, Trust::Family, Value::Null);
    println!(
        "board: {} characters, all of it: {}",
        board.len(),
        whole.len()
    );

    // Everything the board used to say is one call away.
    for ask in &asks {
        assert!(
            whole.contains(&format!("\"{}\"", ask.words)),
            "{}: {whole}",
            ask.id
        );
        assert!(whole.contains(&format!("[{}]", ask.id)), "{}", ask.id);
    }
    assert_eq!(whole.matches("evidence: ").count(), 2 * ASKS);
    let wakes = asks
        .iter()
        .map(|a| if a.unheld { 1 } else { 2 })
        .sum::<usize>();
    assert_eq!(whole.matches("\" wakes me in ").count(), wakes);

    // An ask with a step nobody has is there in full, whichever chat it came from.
    for ask in asks.iter().filter(|a| a.unheld) {
        assert!(board.contains(&ask.words), "{}: {board}", ask.id);
        let n = ask.id.trim_start_matches("ask-");
        assert!(
            board.contains(&format!("#tell-{n}: in progress; nobody linked")),
            "{}: {board}",
            ask.id
        );
        assert!(
            !board.contains(&format!("#book-{n}: ")),
            "{}: {board}",
            ask.id
        );
    }
    // One asked here keeps their words. The others are counted, with the call that lists them.
    let held = asks.iter().filter(|a| !a.unheld);
    let (here, elsewhere): (Vec<_>, Vec<_>) = held.partition(|a| a.here);
    for ask in &here {
        assert!(
            board.contains(&format!("[{}]", ask.id)),
            "{}: {board}",
            ask.id
        );
        assert!(board.contains(&ask.words), "{}: {board}", ask.id);
    }
    for ask in &elsewhere {
        assert!(
            !board.contains(&format!("[{}]", ask.id)),
            "{}: {board}",
            ask.id
        );
    }
    assert!(
        board.contains(&format!(
            "{} more asks with live work on every step (Pat {0})",
            elsewhere.len()
        )),
        "{board}"
    );
    assert!(
        board.contains(r#"`track_promise {"action":"list"}`"#),
        "{board}"
    );
    assert!(
        board.len() * 2 < whole.len(),
        "{} of {}",
        board.len(),
        whole.len()
    );

    // One person's.
    let sams = json!({"status": "asked", "words": "water the ferns", "keptBy": null,
        "origin": {"friendId": "sam", "key": "cli:sam"}, "steps": [{"step": "water"}]});
    arc.put_record(ouro_arc::KIND_OBLIGATIONS, "ferns", &sams)
        .unwrap();
    let kept = json!({"status": "pending", "content": "Send Sam the photos", "keptBy": "home/room-1",
        "dueAt": "2027-03-01", "origin": {"friendId": "sam", "key": "cli:sam"}});
    arc.put_record(ouro_arc::KIND_OBLIGATIONS, "photos", &kept)
        .unwrap();
    let sam = list(&d, CHAT, Trust::Family, json!("Sam"));
    assert!(
        sam.contains("water the ferns") && sam.contains("Send Sam the photos"),
        "{sam}"
    );
    assert!(!sam.contains("Pat asked"), "{sam}");
    assert!(
        turn(&d, CHAT, Trust::Family, "hi")
            .0
            .contains("water the ferns")
    );
}

#[test]
fn an_ask_that_loses_its_worker_or_comes_due_is_back_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let arc = d.arc_store().unwrap();
    fill(&arc, &root, "pat", "cli:other", clock.now_ms());
    let board = || turn(&d, CHAT, Trust::Family, "hi").0;
    let seen = board();
    assert!(
        !seen.contains("[ask-0]") && !seen.contains("[ask-3]"),
        "{seen}"
    );

    let task = arc.get_record(ouro_arc::KIND_SCHEDULED_TASKS, "look-0-2");
    let task = task.unwrap().unwrap();
    arc.delete_record(ouro_arc::KIND_SCHEDULED_TASKS, "look-0-2", task.generation)
        .unwrap();
    let ask = arc.get_record(ouro_arc::KIND_OBLIGATIONS, "ask-3");
    let mut ask = ask.unwrap().unwrap();
    ask.body["dueAt"] = json!("2026-12-21");
    arc.cas_update(
        ouro_arc::KIND_OBLIGATIONS,
        "ask-3",
        ask.generation,
        &ask.body,
    )
    .unwrap();
    let seen = board();
    assert!(
        seen.contains("#tell-0: in progress; nobody linked"),
        "{seen}"
    );
    assert!(
        seen.contains("due 2026-12-21; on home/room-3 [ask-3]"),
        "{seen}"
    );
    assert!(
        seen.contains("#book-3: in progress; task look-3-1"),
        "{seen}"
    );
}

#[test]
fn a_chat_somebody_below_family_reads_cannot_list_everyones_promises() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let arc = d.arc_store().unwrap();
    fill(&arc, &root, "pat", CHAT, clock.now_ms());
    // A Family sender is let in, but someone else reads the group.
    let group = GroupChat {
        name: Some("Street party".into()),
        participants: vec![
            Participant {
                handle: "+15550100100".into(),
                friend: Some(("Pat".into(), "pat".into())),
            },
            Participant {
                handle: "+15550100300".into(),
                friend: None,
            },
        ],
    };
    let model = Recording(Mutex::new(Vec::new()));
    let call = r#"/tool track_promise {"action":"list"}"#;
    let mut req = TurnRequest::new("telegram:party", call);
    req.trust = Trust::Family;
    req.group = Some(group);
    d.run_turn(&req, &model).unwrap();
    let seen = serde_json::to_string(&model.0.into_inner().unwrap()).unwrap();
    assert!(seen.contains("nobody below Family reads"), "{seen}");
    assert!(!seen.contains("repaired before the summer"), "{seen}");
}

/// Nine open asks, so covered ones are counted. Those nobody agreed to in full say so everywhere.
#[test]
fn a_busy_board_and_the_list_keep_the_decision_of_every_ask_not_agreed_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let clock = Arc::new(ManualClock::new(NOW));
    let d = Daemon::open(&root).unwrap().with_clock(clock.clone());
    let arc = d.arc_store().unwrap();
    for card in ["shed", "garden"] {
        let dir = root.join(format!("desk/home/{card}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    }
    let put = |id: &str, card: &str, ask: Value| {
        let body = json!({"status": "asked", "words": format!("about the {id} one"),
            "keptBy": card, "dueAt": null, "origin": {"friendId": "pat", "key": "cli:elsewhere"},
            "steps": [{"step": "measure", "done": null}, {"step": "varnish", "done": null}],
            "ask": ask});
        arc.put_record(ouro_arc::KIND_OBLIGATIONS, id, &body)
            .unwrap();
    };
    let decided = |state: &str, covers: Value, needs: Value| {
        json!({"owners": ["pat"], "reversible": false, "why": null, "needs": needs,
            "ready_since_ms": null, "decisions": [{"state": state, "words": "as we said",
                "source": {"who": "pat", "message": "m1", "session": "cli:elsewhere", "at_ms": NOW - 1000},
                "covers": covers, "standing": false}]})
    };
    let both = json!(["measure", "varnish"]);
    let question =
        json!([{"question": "which colour", "of": "Pat", "by": "Friday", "if_no_answer": "wait"}]);
    let parked = [
        ("talking", "no go to start work"),
        ("later", "later: wait for a new go"),
        ("stopped", "stopped: don't resume on a result"),
        (
            "question",
            "covers: measure; varnish; wait for answers before starting; Pat by Friday: which colour",
        ),
        ("unreadable", "unreadable decision: no go"),
    ];
    for state in ["talking", "later", "stopped"] {
        put(state, "home/shed", decided(state, json!([]), json!([])));
    }
    put(
        "question",
        "home/shed",
        decided("go", both.clone(), question),
    );
    put("unreadable", "home/shed", json!({"owners": 1}));
    for id in ["partial", "gap"] {
        put(
            id,
            "home/garden",
            decided("go", json!(["measure"]), json!([])),
        );
    }
    put("agreed", "home/garden", decided("go", both, json!([])));
    put("older", "home/garden", Value::Null);
    for (id, steps) in [
        ("partial", &[1][..]),
        ("agreed", &[1, 2][..]),
        ("older", &[1, 2][..]),
    ] {
        for step in steps {
            let task = format!("look-{id}-{step}");
            let body = json!({"id": task, "title": "Look", "status": "active", "enabled": true,
                "prompt": format!("Look.\nPromise-Step: {id}#{step}"), "schedule": "once",
                "one_shot": true, "next_run_ms": NOW + 86_400_000});
            arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, &task, &body)
                .unwrap();
        }
    }

    let views = || {
        [
            turn(&d, CHAT, Trust::Family, "hi").0,
            list(&d, CHAT, Trust::Family, Value::Null),
        ]
    };
    let line = |text: &str, id: &str| {
        let end = format!("[{id}]");
        let found = text.lines().find(|l| l.ends_with(&end));
        found
            .unwrap_or_else(|| panic!("no {id}: {text}"))
            .to_string()
    };
    let [board, whole] = views();
    for text in [&board, &whole] {
        for (id, decision) in parked {
            let line = line(text, id);
            assert!(line.contains(&format!("\"about the {id} one\"")), "{line}");
            assert!(line.contains(decision), "{line}");
            assert!(
                !line.contains("nobody linked") && !line.contains(" done"),
                "{line}"
            );
        }
        for id in ["partial", "gap"] {
            let line = line(text, id);
            assert!(line.contains("covers: measure;"), "{line}");
            assert!(!line.contains("varnish"), "{line}");
        }
        assert!(line(text, "gap").contains("nobody linked: "), "{text}");
        // Only undecided work uses this card.
        assert!(!text.contains("home/shed (last update"), "{text}");
    }
    assert!(
        line(&board, "partial").contains("0 done, 1 covered"),
        "{board}"
    );
    assert!(
        line(&whole, "partial").contains("task look-partial-1"),
        "{whole}"
    );
    assert!(
        board.contains("2 more asks with live work on every step (Pat 2)")
            && !board.contains("[agreed]")
            && !board.contains("[older]"),
        "{board}"
    );
    assert!(
        line(&whole, "agreed").contains("covers: measure; varnish"),
        "{whole}"
    );
    line(&whole, "older");

    let promise = json!({"status": "pending", "content": "Send Sam the photos",
        "keptBy": "home/shed", "dueAt": "2027-03-01",
        "origin": {"friendId": "sam", "key": "cli:sam"}});
    arc.put_record(ouro_arc::KIND_OBLIGATIONS, "photos", &promise)
        .unwrap();
    for text in views() {
        assert!(text.contains("home/shed (last update unknown)"), "{text}");
    }
}
