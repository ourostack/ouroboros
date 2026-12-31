use super::*;
use ouro_core::{ToolCall, ToolContext, ToolExecutor};
use ouro_daemon::MemoryTools;
use serde_json::Value;

const IDEA: &str = "Been thinking we could do click and collect. What would that look like?";
const STEPS: [&str; 4] = ["catalogue", "basket", "collection", "delivery"];

struct Chat {
    _dir: tempfile::TempDir,
    daemon: Daemon,
    tools: MemoryTools,
    clock: Arc<ManualClock>,
}

impl Chat {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        write(
            &root,
            "friends/friend-nora.json",
            &json!({
                "id":"friend-nora", "name":"Nora", "kind":"human", "trustLevel":"acquaintance",
                "externalIds":[{"provider":"imessage","externalId":"+15550100300"}]
            })
            .to_string(),
        );
        let clock = Arc::new(ManualClock::new(T1430));
        let daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
        let tools = MemoryTools::new(
            root,
            Arc::new(daemon.arc_store().unwrap()),
            clock.clone(),
            Arc::new(ouro_core::redact::SecretRedactor::new()),
        );
        Self {
            _dir: dir,
            daemon,
            tools,
            clock,
        }
    }

    fn nora(&self, key: &str, text: &str) {
        self.clock.advance(MIN);
        inbound(&self.daemon, key, "shop", "+15550100300", None, text);
    }

    fn track(&self, input: Value) -> Result<Value, String> {
        let out = self.tools.execute(
            &ToolCall {
                id: "call".into(),
                name: "track_promise".into(),
                input,
            },
            &ToolContext {
                bundle_id: "agent".into(),
                session_id: "imessage:shop".into(),
                trust: Trust::Own,
                approved: false,
                subagent_depth: 0,
                action_key: None,
            },
        );
        if out.is_error {
            Err(out.content)
        } else {
            Ok(serde_json::from_str(&out.content).unwrap())
        }
    }

    fn idea(&self) -> Value {
        self.nora("idea", IDEA);
        self.track(
            json!({"action":"open", "friend":"Nora", "words":IDEA, "steps":STEPS,
            "why":"shorter queues", "owners":["Nora"], "due":"2026-12-20"}),
        )
        .unwrap()["id"]
            .clone()
    }

    fn next_turn(&self) -> String {
        self.clock.advance(MIN);
        let model = Recording(Mutex::new(Vec::new()));
        habit_turn(&self.daemon, &model)
    }
}

#[test]
fn an_idea_being_talked_through_says_so_to_the_next_strand() {
    let c = Chat::new();
    let id = c.idea();
    write(
        c.daemon.bundle().root(),
        "desk/shop/catalogue/task.md",
        "---\nstatus: processing\n---\n",
    );
    c.track(json!({"action":"link","id":id,"kept_by":"shop/catalogue"}))
        .unwrap();
    delivered(&c.daemon, "result", "elsewhere", "The catalogue is ready");
    let board = c.next_turn();
    assert!(
        board.contains("still talking: proposal only; no go to start work")
            && board.contains("Discussion scope: answering questions and explaining the proposal")
            && board.contains("are permitted without a go")
            && board.contains("shorter queues"),
        "{board}"
    );
    assert!(
        !board.contains("left: catalogue") && !board.contains("coming due: promise"),
        "{board}"
    );
    assert!(
        board.contains("on shop/catalogue [")
            && !board.contains("shop/catalogue (last update unknown)"),
        "{board}"
    );
    assert!(
        c.track(json!({"action":"step","id":id,"step":"catalogue","note":"result arrived"}))
            .is_err()
    );
    assert!(
        c.track(json!({"action":"close","id":id,"outcome":"kept"}))
            .is_err()
    );
    let saved = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
    assert_eq!(saved["state"], "talking");
    assert_eq!(saved["covers"], json!([]));
    assert_eq!(saved["record"]["status"], "asked");
    let lookup = c.track(json!({"action":"ask","id":id})).unwrap();
    assert_eq!(lookup["state"], saved["state"]);
    assert_eq!(lookup["covers"], saved["covers"]);
    assert_eq!(lookup["decision"], saved["decision"]);
    c.nora("next", "Check the prices.");
    c.track(json!({"action":"open","friend":"Nora","words":"Check the prices.",
        "state":"go","owners":["Nora"],"steps":["prices"],"covers":["prices"],"kept_by":"shop/catalogue"})).unwrap();
    let shared = c.next_turn();
    assert!(
        shared.contains("shop/catalogue (last update unknown)"),
        "{shared}"
    );
}

#[test]
fn answering_a_discussion_is_not_permission_to_build_or_an_instruction_on_closed_history() {
    let guidance = "Discussion scope: answering questions and explaining the proposal are permitted without a go";
    let explanation = "An explanation says what people would do and what would happen";
    for (state, words, sourced) in [
        ("talking", IDEA, true),
        ("talking", "my inference about the shop", false),
        ("go", "Build the catalogue.", true),
        ("later", "Later.", true),
        ("stopped", "Stop.", true),
    ] {
        let c = Chat::new();
        if sourced {
            c.nora("request", words);
        }
        let mut input = json!({"action":"open","friend":"Nora","words":words,
            "state":state,"owners":["Nora"],"steps":["catalogue"]});
        if state == "go" {
            input["covers"] = json!(["catalogue"]);
        }
        let opened = c.track(input).unwrap();
        let id = &opened["id"];
        let expected = state == "talking" && sourced;
        let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
        let lookup = c.track(json!({"action":"ask","id":id})).unwrap();
        assert_eq!(opened["state"], state);
        assert_eq!(
            opened["covers"],
            if state == "go" {
                json!(["catalogue"])
            } else {
                json!([])
            }
        );
        assert_eq!(lookup["decision"], detail["decision"]);
        assert_eq!(lookup["decision"], opened["decision"]);
        let board = c.next_turn();
        assert_eq!(board.contains(guidance), expected);
        assert_eq!(board.contains(explanation), expected);
        assert_eq!(
            detail["decision"].as_str().unwrap().contains(explanation),
            expected
        );
        assert_eq!(
            detail["decision"].as_str().unwrap().starts_with(guidance),
            expected,
            "{detail}"
        );
        if expected {
            assert!(
                detail["decision"]
                    .as_str()
                    .unwrap()
                    .contains("still talking: proposal only; no go to start work"),
                "{detail}"
            );
        }
        c.track(json!({"action":"close","id":id,"outcome":"moot"}))
            .unwrap();
        let closed = c.track(json!({"action":"ask","id":id})).unwrap();
        assert_eq!(closed["state"], "closed");
        assert_eq!(closed["covers"], json!([]));
        assert!(!closed["decision"].as_str().unwrap().contains(guidance));
        assert!(!closed["decision"].as_str().unwrap().contains(explanation));
    }
}

#[test]
fn a_discussion_result_does_not_reopen_prior_work_or_assert_another_reply_is_owed() {
    for history in ["prior-go", "partly-done", "already-answered"] {
        let c = Chat::new();
        let id = c.idea();
        if history != "already-answered" {
            c.nora("go", "Build the catalogue.");
            c.track(json!({"action":"decide","id":id,"state":"go",
                "words":"Build the catalogue.","covers":["catalogue"]}))
                .unwrap();
            if history == "partly-done" {
                c.track(json!({"action":"step","id":id,"step":"catalogue","note":"built"}))
                    .unwrap();
            }
        }
        c.nora("talk", IDEA);
        c.track(json!({"action":"decide","id":id,"state":"talking","words":IDEA}))
            .unwrap();
        if history == "already-answered" {
            delivered(
                &c.daemon,
                "discussion-answer",
                "shop",
                "A catalogue, a basket, and collection at the shop. Nothing built.",
            );
        }
        let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
        let lookup = c.track(json!({"action":"ask","id":id})).unwrap();
        assert_eq!(detail["state"], "talking", "{history}: {detail}");
        assert_eq!(detail["covers"], json!([]), "{history}: {detail}");
        assert_eq!(lookup["decision"], detail["decision"]);
        let line = detail["decision"].as_str().unwrap();
        assert!(
            line.starts_with("Discussion scope: answering questions and explaining the proposal"),
            "{history}: {line}"
        );
        assert!(
            line.contains(if history == "already-answered" {
                "still talking: proposal only; no go to start work"
            } else {
                "still talking: no current go for more work"
            }),
            "{history}: {line}"
        );
        assert!(
            !line.contains("unanswered") && !line.contains("reply again"),
            "{history}: {line}"
        );
        assert!(c.next_turn().contains(line), "{history}: {line}");
        assert!(
            c.track(json!({"action":"step","id":id,"step":"basket","note":"not agreed"}))
                .is_err(),
            "{history}"
        );
        let after = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
        assert_eq!(after["record"], detail["record"], "{history}");
    }
}

#[test]
fn do_it_is_a_go() {
    let c = Chat::new();
    let id = c.idea();
    c.nora("yes", "Do it.");
    let saved = c
        .track(
            json!({"action":"decide","id":id,"state":"go","words":"Do it.",
        "covers":["catalogue","basket","collection"]}),
        )
        .unwrap();
    assert_eq!(saved["state"], "go");
    let board = c.next_turn();
    for part in [
        "friend-nora",
        "Do it.",
        "imessage:imessage:bb:msg:yes",
        "imessage:shop",
        "2026-12-20T14:32:00Z",
        "covers: catalogue; basket; collection",
    ] {
        assert!(board.contains(part), "missing {part}: {board}");
    }
    assert!(!board.contains("collection; delivery"), "{board}");
    let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
    assert_eq!(detail["covers"], json!(&STEPS[..3]));
    assert_eq!(detail["record"]["words"], IDEA);
    let hits = c.tools.execute(
        &ToolCall {
            id: "search".into(),
            name: "recall_memory".into(),
            input: json!({"kinds":["obligations"]}),
        },
        &ToolContext {
            bundle_id: "agent".into(),
            session_id: "other".into(),
            trust: Trust::Own,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
    );
    assert_eq!(
        serde_json::from_str::<Value>(&hits.content).unwrap()["hits"][0]["decision"],
        detail["decision"]
    );
}

#[test]
fn a_yes_covers_only_what_it_names() {
    let c = Chat::new();
    c.nora("direct", "Build the basket only.");
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Build the basket only.",
        "state":"go","owners":["Nora"],"steps":STEPS,"covers":["basket"]}),
        )
        .unwrap();
    assert_eq!(opened["state"], "go");
    let id = &opened["id"];
    let step = |name| c.track(json!({"action":"step","id":id,"step":name,"note":"built"}));
    assert!(step("delivery").is_err());
    assert!(
        c.track(json!({"action":"step","id":id,"step_number":4,"note":"built"}))
            .is_err()
    );
    let before = c.next_turn();
    assert!(before.contains("nobody linked: #2 basket"), "{before}");
    let progress = step("basket").unwrap();
    assert_eq!(progress["status"], "asked");
    assert_eq!(progress["covers"], json!([]));
    assert_eq!(progress["step_number"], 2);
    let board = c.next_turn();
    assert!(
        board.contains("agreed work done: basket")
            && board.contains("no go for the remaining steps"),
        "{board}"
    );
    assert!(
        !board.contains("covers: basket") && !board.contains("left: delivery"),
        "{board}"
    );
    assert!(
        c.track(json!({"action":"close","outcome":"kept","id":id}))
            .is_err()
    );
    for covers in [json!([]), json!(["other"]), json!(["delivery"])] {
        assert!(c.track(json!({"action":"decide","id":id,"state":"go","words":"Build the basket only.","covers":covers})).is_err());
    }
}

#[test]
fn a_rocket_with_nothing_agreed_is_not_a_go() {
    let c = Chat::new();
    c.nora("rocket", "🚀");
    let saved = c
        .track(
            json!({"action":"open","friend":"Nora","words":"🚀","owners":["Nora"],
        "state":"go","steps":["launch"],"covers":["launch"]}),
        )
        .unwrap();
    assert_eq!(saved["state"], "talking");
    let id = &saved["id"];
    assert!(c.track(json!({"action":"decide","id":id,"state":"go","message":"imessage:imessage:bb:msg:rocket","covers":["launch"]})).is_err());
}

#[test]
fn later_waits_and_says_so() {
    let c = Chat::new();
    let id = c.idea();
    for (key, words, state) in [
        ("yes", "Do it", "go"),
        ("wait", "Later", "later"),
        ("end", "Stop", "stopped"),
    ] {
        c.nora(key, words);
        let mut decision = json!({"action":"decide","state":state,"id":id,"words":words});
        if state == "go" {
            decision["covers"] = json!(STEPS);
        }
        let changed = c.track(decision).unwrap();
        assert_eq!(changed["state"], state);
        if state != "go" {
            let board = c.next_turn();
            assert!(
                board.contains(state) && !board.contains("left: catalogue"),
                "{board}"
            );
            assert!(
                c.track(
                    json!({"action":"decide","id":id,"state":"go","words":"Do it",
                "message":"imessage:imessage:bb:msg:yes","covers":STEPS,"standing":true})
                )
                .is_err()
            );
        }
    }
}

#[test]
fn a_yes_from_somebody_whose_thing_it_isnt_is_not_a_go() {
    let c = Chat::new();
    let id = c.idea();
    inbound(&c.daemon, "pat", OWNER_CHAT, OWNER, None, "Go ahead");
    for owners in [Value::Null, json!(["Pat"])] {
        let err = c.track(json!({"action":"decide","id":id,"state":"go","who":"Pat",
            "words":"Go ahead","message":"imessage:imessage:bb:msg:pat","owners":owners,"covers":STEPS})).unwrap_err();
        assert!(err.contains("owner"), "{err}");
    }
    assert_eq!(
        c.tools.promise(id.as_str().unwrap()).unwrap().unwrap()["state"],
        "talking"
    );
}

#[test]
fn a_standing_yes_from_a_co_owner_keeps_its_own_source_and_the_original_return_chat() {
    let c = Chat::new();
    inbound(
        &c.daemon,
        "standing",
        "sam",
        SAM,
        None,
        "You can always edit our catalogue.",
    );
    c.nora("shop", IDEA);
    let opened = c
        .track(json!({"action":"open","friend":"Nora","words":IDEA,
        "owners":["Nora","Sam"],"reversible":true,"steps":STEPS}))
        .unwrap();
    let id = &opened["id"];
    let saved = c
        .track(json!({"action":"decide","id":id,"state":"go","who":"Sam",
        "standing":true,"words":"You can always edit our catalogue.",
        "message":"imessage:imessage:bb:msg:standing","covers":["catalogue"]}))
        .unwrap();
    assert_eq!(saved["covers"], json!(["catalogue"]));
    let board = c.next_turn();
    assert!(
        board.contains("imessage:sam")
            && board.contains("imessage:shop")
            && board.contains("standing"),
        "{board}"
    );
    let mut req = TurnRequest::new("imessage:shop", "hi");
    req.friend_id = Some("friend-nora".into());
    req.trust = Trust::Acquaintance;
    let model = Recording(Mutex::new(Vec::new()));
    c.daemon.run_turn(&req, &model).unwrap();
    let private = turn_context(&model.0.lock().unwrap()[0]);
    assert!(
        !private.contains("always edit") && !private.contains("imessage:sam"),
        "{private}"
    );
    let words = "Let's discuss the private supplier price.";
    inbound(&c.daemon, "private-talk", "sam", SAM, None, words);
    c.track(json!({"action":"decide","id":id,"state":"talking","who":"Sam",
        "words":words,"message":"imessage:imessage:bb:msg:private-talk",
        "needs":[{"question":"Which private supplier?","of":"Sam","by":"Friday","if_no_answer":"wait"}]}))
        .unwrap();
    let family = c.next_turn();
    let model = Recording(Mutex::new(Vec::new()));
    c.daemon.run_turn(&req, &model).unwrap();
    let limited = turn_context(&model.0.lock().unwrap()[0]);
    for board in [&family, &limited] {
        assert!(
            board.contains("Discussion scope: answering questions and explaining the proposal")
                && board.contains("still talking: no current go for more work"),
            "{board}"
        );
    }
    for private in [
        words,
        "msg:private-talk",
        "imessage:sam",
        "Which private supplier?",
    ] {
        assert!(family.contains(private), "{family}");
        assert!(!limited.contains(private), "{limited}");
    }
}

#[test]
fn a_reference_or_part_of_a_message_is_only_my_reading() {
    let c = Chat::new();
    c.nora("no", "Don't build it.");
    for words in ["build it", "uild it", "Do it", "!!"] {
        let opened = c.track(json!({"action":"open","friend":"Nora","state":"go","owners":["Nora"],
            "message":"imessage:imessage:bb:msg:no","words":words,"steps":["build"],"covers":["build"]})).unwrap();
        assert_eq!(opened["state"], "talking");
        let detail = c
            .tools
            .promise(opened["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert!(detail["record"]["words"].is_null());
        assert!(detail["decision"].as_str().unwrap().contains("my reading"));
    }
    let board = c.next_turn();
    assert!(!board.contains("Nora asked: \"build it\""), "{board}");
}

#[test]
fn an_exact_quote_from_another_chat_keeps_no_authority_here() {
    let c = Chat::new();
    inbound(
        &c.daemon,
        "elsewhere",
        "other-shop",
        "+15550100300",
        None,
        "Do it.",
    );
    let opened = c
        .track(json!({"action":"open","friend":"Nora","words":"Do it.",
            "state":"go","owners":["Nora"],"steps":["order"],"covers":["order"]}))
        .unwrap();
    assert_eq!(opened["state"], "talking");
    assert!(!opened.to_string().contains("other-shop"));
    assert!(
        c.track(json!({"action":"step","id":opened["id"],"step":"order","note":"built"}))
            .is_err()
    );
}

#[test]
fn a_named_message_must_be_the_owners_own_and_unambiguous() {
    let c = Chat::new();
    c.nora("old", "Do it.");
    c.nora("new", "Wait.");
    inbound(&c.daemon, "other", "sam", SAM, None, "Do it.");
    for message in [Value::Null, json!("imessage:imessage:bb:msg:other")] {
        let saved = c
            .track(json!({"action":"open","friend":"Nora","words":"Do it.",
            "state":"go","owners":["Nora"],"message":message,"steps":["order"],"covers":["order"]}))
            .unwrap();
        assert_eq!(saved["state"], "talking");
    }
    let arc = c.daemon.arc_store().unwrap();
    for (key, chat) in [("a", "shop"), ("b", "other")] {
        arc.record_inbound(&InboundEvent { transport:"imessage", idempotency_key:key,
            payload:&json!({"params":{"conversation_id":chat,"transport":"imessage",
                "sender_external_id":"+15550100300","content_blocks":[{"kind":"text","text":"Do it."}],
                "transport_meta":{"message_id":"42"}}})}, c.clock.now_ms()).unwrap();
    }
    let ambiguous = c
        .track(json!({"action":"open","friend":"Nora","words":"Do it.",
        "state":"go","owners":["Nora"],"message":"42","steps":["order"],"covers":["order"]}))
        .unwrap_err();
    assert!(ambiguous.contains("several messages"), "{ambiguous}");
}

#[test]
fn the_first_verified_request_supplies_the_return_chat_and_the_only_quote() {
    let c = Chat::new();
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"private inference",
        "steps":["basket"],"owners":["Nora","Sam"],"reversible":true}),
        )
        .unwrap();
    let id = &opened["id"];
    c.clock.advance(MIN);
    inbound(&c.daemon, "sam", "sam-chat", SAM, None, "Yes.");
    assert!(
        c.track(
            json!({"action":"decide","id":id,"who":"Sam","state":"go","words":"Yes.",
        "message":"imessage:imessage:bb:msg:sam","covers":["basket"]})
        )
        .is_err()
    );
    c.clock.advance(MIN);
    inbound(
        &c.daemon,
        "real",
        "return-here",
        "+15550100300",
        None,
        "Build the basket.",
    );
    c.track(
        json!({"action":"decide","id":id,"state":"go","words":"Build the basket.",
        "message":"imessage:imessage:bb:msg:real","covers":["basket"]}),
    )
    .unwrap();
    let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
    assert_eq!(detail["record"]["origin"]["key"], "imessage:return-here");
    assert_eq!(detail["record"]["words"], "Build the basket.");
    assert!(detail["record"]["ask"]["decisions"][0]["source"].is_null());
    c.clock.advance(MIN);
    delivered(&c.daemon, "wrong", "shop", "wrong chat");
    delivered_at(&c.daemon, "early", "return-here", "old answer", T1430 + MIN);
    let step = c
        .track(json!({"action":"step","id":id,"step":"basket","note":"built","told":"wrong"}))
        .unwrap();
    assert!(step["told"]["you_sent"].is_null());
    assert!(step["told"]["last_sent"].is_null());
    let stale = c
        .track(json!({"action":"close","id":id,"outcome":"kept","told":"early"}))
        .unwrap();
    assert!(stale["told"]["you_sent"].is_null());
    let mut req = TurnRequest::new("imessage:return-here", "hi");
    req.friend_id = Some("friend-nora".into());
    req.trust = Trust::Acquaintance;
    let model = Recording(Mutex::new(Vec::new()));
    c.daemon.run_turn(&req, &model).unwrap();
    let board = turn_context(&model.0.lock().unwrap()[0]);
    assert!(
        board.contains("Build the basket.") && !board.contains("private inference"),
        "{board}"
    );
    c.clock.advance(MIN);
    delivered(&c.daemon, "right", "return-here", "built it");
    let closed = c
        .track(json!({"action":"close","id":id,"outcome":"kept","told":"right"}))
        .unwrap();
    assert_eq!(closed["told"]["you_sent"], "built it");
}

#[test]
fn questions_wait_for_answers_and_lookup_does_not_send_or_grant_anything() {
    let c = Chat::new();
    let arc = c.daemon.arc_store().unwrap();
    arc.put_record(
        ouro_arc::KIND_OBLIGATIONS,
        "try",
        &json!({
            "content":"Catalogue failed on empty rows", "status":"not_kept"
        }),
    )
    .unwrap();
    c.nora("start", "Import the catalogue.");
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Import the catalogue.",
        "owners":["Nora"],"steps":["import"],"state":"go","covers":["import"],
        "needs":[{"question":"Which file?","of":"Nora","by":"Friday","if_no_answer":"wait"}]}),
        )
        .unwrap();
    let id = &opened["id"];
    let step = || {
        c.track(
            json!({"action":"step","id":id,"step":"import","note":"imported","told":"not needed"}),
        )
    };
    let before = arc.timeline(&ouro_arc::Span::default()).unwrap();
    let reply = c.track(json!({"action":"ask","id":id})).unwrap();
    assert_eq!(reply["needs"][0]["question"], "Which file?");
    assert!(
        reply["related"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| &h["id"] != id)
    );
    assert!(
        reply["related"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["id"] == "try"),
        "{reply}"
    );
    assert_eq!(arc.timeline(&ouro_arc::Span::default()).unwrap(), before);
    assert!(step().is_err());
    c.track(json!({"action":"decide","id":id,"needs":[]}))
        .unwrap();
    assert_eq!(step().unwrap()["status"], "kept");
}

#[test]
fn an_agreed_step_compares_original_chat_promises_without_granting_other_steps() {
    let c = Chat::new();
    c.nora("start", "Build the basket.");
    c.clock.advance(MIN);
    let promised = "The basket from the old agreement.";
    delivered(&c.daemon, "old", "shop", promised);
    c.clock.advance(MIN);
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Build the basket.",
            "owners":["Nora"],"state":"go","covers":["basket"],"steps":["basket","collection"]}),
        )
        .unwrap();
    let id = &opened["id"];
    c.nora("again", "Build the basket.");
    c.track(json!({"action":"decide","id":id,"state":"go",
        "words":"Build the basket.","covers":["basket"]}))
        .unwrap();
    c.clock.advance(MIN);
    inbound(
        &c.daemon,
        "other-chat",
        "elsewhere",
        "+15550100300",
        None,
        "Hello.",
    );
    delivered(&c.daemon, "wrong", "elsewhere", "A different basket.");
    c.clock.advance(MIN);
    let fresh = "Your basket is ready in the agreed place.";
    delivered(&c.daemon, "fresh", "shop", fresh);
    let step = || c.track(json!({"action":"step","id":id,"step":"basket","note":"built"}));
    let held = step().unwrap();
    assert_eq!(held["still_open"], "basket", "{held}");
    let told = held["you_told_them"].as_array().unwrap();
    assert_eq!(told.len(), 2, "{held}");
    assert_eq!(told[0]["text"], promised);
    assert_eq!(told[1]["text"], fresh);
    let same_time = "The basket also includes a collection option.";
    delivered(&c.daemon, "same-time", "shop", same_time);
    let held_again = step().unwrap();
    assert_eq!(held_again["still_open"], "basket", "{held_again}");
    assert!(
        held_again["you_told_them"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == same_time),
        "{held_again}"
    );
    let done = step().unwrap();
    assert_eq!(done["done"], "basket", "{done}");
    assert_eq!(done["status"], "asked");
    assert_eq!(done["left"], 1);
    assert!(
        c.track(json!({"action":"step","id":id,"step":"collection","note":"not agreed"}))
            .is_err()
    );
}

#[test]
fn a_step_compares_every_receipt_in_bounded_batches() {
    let c = Chat::new();
    c.nora("start", "Build the basket.");
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Build the basket.",
            "owners":["Nora"],"state":"go","covers":["basket"],"steps":["basket","collection"]}),
        )
        .unwrap();
    let id = &opened["id"];
    for n in 1..=6 {
        c.clock.advance(MIN);
        delivered(
            &c.daemon,
            &format!("basket-{n}"),
            "shop",
            &format!("Basket promise {n}."),
        );
    }
    let step = || {
        c.track(json!({"action":"step","id":id,"step":"basket","note":"built"}))
            .unwrap()
    };
    let first = step();
    assert_eq!(first["still_open"], "basket", "{first}");
    let shown = first["you_told_them"].as_array().unwrap();
    assert_eq!(shown.len(), 5);
    assert!(shown.iter().all(|m| m["text"] != "Basket promise 1."));
    let second = step();
    assert_eq!(second["still_open"], "basket", "{second}");
    let shown = second["you_told_them"].as_array().unwrap();
    assert!(shown.len() <= 5, "{second}");
    assert!(
        shown.iter().any(|m| m["text"] == "Basket promise 1."),
        "{second}"
    );
    let done = step();
    assert_eq!(done["done"], "basket", "{done}");
    assert_eq!(done["status"], "asked");
    assert_eq!(done["left"], 1);
}

#[test]
fn short_step_names_compare_prior_receipts_without_erasing_the_label() {
    for (label, promised) in [
        ("tax", "Step 'tax' will include the agreed details."),
        ("pay", "Step 'pay' will include the agreed details."),
        ("SMS", "Step 'SMS' will include the agreed details."),
        ("A", "Step 'A' will include the agreed details."),
        ("A", "Variant A's export includes all rows."),
        ("A", "Variant A\u{2019}s export includes all rows."),
        ("tax", "Your taxes will include the agreed details."),
        ("pay", "Your payment will include the agreed details."),
        ("tell Don", "Don's order will include the agreed details."),
    ] {
        let c = Chat::new();
        let words = format!("Please finish {label}.");
        c.nora("start", &words);
        c.clock.advance(MIN);
        delivered(&c.daemon, "prior", "shop", promised);
        c.clock.advance(MIN);
        let opened = c
            .track(json!({"action":"open","friend":"Nora","words":words,
                "owners":["Nora"],"state":"go","covers":[label],
                "steps":[label,"tidy the garage"]}))
            .unwrap();
        let id = &opened["id"];
        let step = || c.track(json!({"action":"step","id":id,"step":label,"note":"finished"}));
        let held = step().unwrap();
        assert_eq!(held["still_open"], label, "{held}");
        assert_eq!(held["you_told_them"].as_array().unwrap().len(), 1);
        assert_eq!(held["you_told_them"][0]["text"], promised);
        let done = step().unwrap();
        assert_eq!(done["done"], label, "{done}");
        assert_eq!(done["status"], "asked");
        assert_eq!(done["left"], 1);
        assert!(
            c.track(json!({"action":"step","id":id,"step":"tidy the garage",
                "note":"not agreed"}))
                .is_err()
        );
    }
}

#[test]
fn contractions_in_unrelated_receipts_do_not_hold_short_steps() {
    for (label, text) in [
        ("tax", "I don't have garage news."),
        ("tax", "I don\u{2019}t have garage news."),
        ("SMS", "Nora's photo arrived."),
        ("SMS", "Nora\u{2019}s photo arrived."),
        ("tell Don", "I don't have garage news."),
        ("tell Don", "I don\u{2019}t have garage news."),
        ("tax", "The taxi is outside."),
        ("pay", "The payload was accepted."),
        ("tell Don", "The donation arrived."),
    ] {
        let c = Chat::new();
        let words = format!("Please finish {label}.");
        c.nora("start", &words);
        c.clock.advance(MIN);
        delivered(&c.daemon, "unrelated", "shop", text);
        let opened = c
            .track(json!({"action":"open","friend":"Nora","words":words,
                "owners":["Nora"],"state":"go","covers":[label],
                "steps":[label,"tidy the garage"]}))
            .unwrap();
        let id = &opened["id"];
        let done = c
            .track(json!({"action":"step","id":id,"step":label,"note":"finished"}))
            .unwrap();
        assert_eq!(done["done"], label, "{done}");
        assert_eq!(done["status"], "asked");
        assert_eq!(done["left"], 1);
        assert!(
            c.track(json!({"action":"step","id":id,"step":"tidy the garage",
                "note":"not agreed"}))
                .is_err()
        );
    }
}

#[test]
fn names_with_either_apostrophe_style_compare_the_same_receipt() {
    for (label, name) in [("O'Brien", "O\u{2019}Brien"), ("O\u{2019}Brien", "O'Brien")] {
        let c = Chat::new();
        let words = format!("Finish the {label} order.");
        c.nora("start", &words);
        c.clock.advance(MIN);
        let text = format!("The {name} order includes express packaging.");
        delivered(&c.daemon, "prior", "shop", &text);
        let opened = c
            .track(json!({"action":"open","friend":"Nora","words":words,
                "owners":["Nora"],"state":"go","covers":[label],"steps":[label,"garage"]}))
            .unwrap();
        let id = &opened["id"];
        let step = || {
            c.track(json!({"action":"step","id":id,"step":label,"note":"finished"}))
                .unwrap()
        };
        let held = step();
        assert_eq!(held["still_open"], label, "{held}");
        assert_eq!(held["you_told_them"][0]["text"], text);
        let done = step();
        assert_eq!(done["done"], label, "{done}");
        assert_eq!(done["left"], 1);
        assert!(
            c.track(json!({"action":"step","id":id,"step":"garage","note":"not agreed"}))
                .is_err()
        );
    }
}

#[test]
fn a_send_attempted_before_the_request_compares_its_later_verified_delivery() {
    let c = Chat::new();
    let arc = c.daemon.arc_store().unwrap();
    let key = "late-confirmation";
    let text = "The basket will include the agreed options.";
    let attempted = c.clock.now_ms();
    arc.begin_side_effect_with_payload(
        &SideEffectAttempt {
            idempotency_key: key,
            action: "sense.outbound",
            digest: "d",
            supports_idempotency: true,
            can_reconcile: false,
        },
        &json!({"transport":"imessage","conversation_id":"shop","text":text,"kind":"message"}),
        None,
        attempted,
    )
    .unwrap();
    arc.unconfirmed_send(key, "Awaiting confirmation.", false, attempted)
        .unwrap();
    c.nora("start", "Build the basket.");
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Build the basket.",
            "owners":["Nora"],"state":"go","covers":["basket"],"steps":["basket"]}),
        )
        .unwrap();
    let id = &opened["id"];
    c.clock.advance(MIN);
    let delivered = c.clock.now_ms();
    c.clock.advance(MIN);
    arc.record_receipt(
        key,
        &json!({"delivered_at":delivered,"external_message_id":key}),
        c.clock.now_ms(),
    )
    .unwrap();
    let moment = arc
        .timeline(&ouro_arc::Span {
            session: Some("imessage:shop"),
            own: true,
            ..ouro_arc::Span::default()
        })
        .unwrap()
        .into_iter()
        .find(|m| m.key == key)
        .unwrap();
    assert_eq!(moment.at_ms, attempted);
    let step = || {
        c.track(json!({"action":"step","id":id,"step":"basket","note":"built","told":key}))
            .unwrap()
    };
    let held = step();
    assert_eq!(held["still_open"], "basket", "{held}");
    assert_eq!(held["you_told_them"].as_array().unwrap().len(), 1);
    assert_eq!(held["you_told_them"][0]["text"], text);
    assert_eq!(
        held["you_told_them"][0]["at"],
        ouro_arc::format_iso8601_utc(delivered)
    );
    let done = step();
    assert_eq!(done["done"], "basket", "{done}");
    assert_eq!(done["status"], "kept");
    assert_eq!(done["left"], 0);
    assert_eq!(done["told"]["you_sent"], text);
    assert_eq!(
        arc.get_record(ouro_arc::KIND_OBLIGATIONS, id.as_str().unwrap())
            .unwrap()
            .unwrap()
            .body["told"],
        key
    );
}

#[test]
fn recovered_receipts_keep_actual_delivery_dates_and_newest_context() {
    let c = Chat::new();
    c.nora("start", "Build the basket.");
    let opened = c
        .track(
            json!({"action":"open","friend":"Nora","words":"Build the basket.",
            "owners":["Nora"],"state":"go","covers":["basket"],"steps":["basket","collection"]}),
        )
        .unwrap();
    let id = &opened["id"];
    let start = c.clock.now_ms();
    c.clock.advance(10 * MIN);
    let latest = "The basket now includes the agreed options.";
    let mut expected = std::collections::BTreeMap::from([(latest.to_owned(), c.clock.now_ms())]);
    delivered(&c.daemon, "latest", "shop", latest);
    c.clock.advance(10 * MIN);
    for n in 2..=7 {
        let text = format!("The basket previously included option {n}.");
        let at = start + n * MIN;
        delivered_at(&c.daemon, &format!("recovered-{n}"), "shop", &text, at);
        expected.insert(text, at);
        c.clock.advance(MIN);
    }
    let step = || {
        c.track(json!({"action":"step","id":id,"step":"basket","note":"built"}))
            .unwrap()
    };
    let mut compared = std::collections::BTreeSet::new();
    for batch in 0..2 {
        let held = step();
        assert_eq!(held["still_open"], "basket", "{held}");
        let shown = held["you_told_them"].as_array().unwrap();
        assert!(shown.len() <= 5, "{held}");
        if batch == 0 {
            assert_eq!(shown.len(), 5);
        }
        assert!(shown.iter().any(|m| m["text"] == latest), "{held}");
        for message in shown {
            let text = message["text"].as_str().unwrap();
            assert_eq!(
                message["at"],
                ouro_arc::format_iso8601_utc(expected[text]),
                "{message}"
            );
            compared.insert(text.to_owned());
        }
    }
    assert_eq!(compared.len(), expected.len());
    let done = step();
    assert_eq!(done["done"], "basket", "{done}");
    assert_eq!(done["status"], "asked");
    assert_eq!(done["left"], 1);
    assert!(
        c.track(json!({"action":"step","id":id,"step":"collection","note":"not agreed"}))
            .is_err()
    );
}

#[test]
fn card_rows_preserve_agreed_scope_and_do_not_count_blocked_steps_as_done() {
    let c = Chat::new();
    let rows = STEPS
        .iter()
        .map(|step| format!("| {step} | - | - | pending | {step} evidence |\n"))
        .collect::<String>();
    write(
        c.daemon.bundle().root(),
        "desk/shops/demo/task.md",
        &format!(
            "---\nstatus: processing\n---\n## Steps\n\
            | Step | Depends on | Repo | State | Evidence |\n|---|---|---|---|---|\n{rows}"
        ),
    );
    let id = c.idea();
    c.track(json!({"action":"link","id":id,"kept_by":"shops/demo"}))
        .unwrap();
    let talking = c.next_turn();
    assert!(!talking.contains("shops/demo#catalogue:"), "{talking}");
    c.nora("go", "Build the catalogue.");
    c.track(json!({"action":"decide","id":id,"state":"go",
        "words":"Build the catalogue.","covers":["catalogue"]}))
        .unwrap();
    let ready = c.next_turn();
    assert!(ready.contains("0 done"), "{ready}");
    assert!(ready.contains("shops/demo#catalogue: pending"), "{ready}");
    for step in ["basket", "collection", "delivery"] {
        assert!(!ready.contains(&format!("shops/demo#{step}:")), "{ready}");
    }
}

#[test]
fn shared_irreversible_work_needs_each_owners_words_for_the_same_step() {
    let c = Chat::new();
    c.nora("order", "Buy both.");
    let opened = c
        .track(json!({"action":"open","friend":"Nora","words":"Buy both.",
        "owners":["Sam","Nora"],"state":"go","steps":["bread","milk"],"covers":["bread","milk"]}))
        .unwrap();
    assert_eq!(opened["state"], "talking");
    c.clock.advance(MIN);
    inbound(&c.daemon, "sam", "shop", SAM, None, "Just bread.");
    let changed = c
        .track(json!({"action":"decide","id":opened["id"],"who":"Sam",
        "state":"go","words":"Just bread.","covers":["bread"]}))
        .unwrap();
    assert_eq!(changed["covers"], json!(["bread"]));
}

#[test]
fn a_task_result_while_talking_cannot_keep_the_ask_after_a_later_go() {
    let c = Chat::new();
    let arc = c.daemon.arc_store().unwrap();
    c.nora("old", "Always build the shop.");
    let id = c.idea();
    let task = json!({"id":"result","title":"result","prompt":"report","schedule":"once",
        "enabled":true,"one_shot":true,"status":"active","target_sense":"imessage",
        "target_conversation_id":"shop","next_run_ms":T1430 + 2*MIN});
    arc.put_record(ouro_arc::KIND_SCHEDULED_TASKS, "result", &task)
        .unwrap();
    c.track(json!({"action":"link","id":id,"kept_by":"result"}))
        .unwrap();
    let done = |chat: &str| {
        let old = arc
            .get_record(ouro_arc::KIND_SCHEDULED_TASKS, "result")
            .unwrap()
            .unwrap();
        let mut task = old.body;
        c.clock.advance(MIN);
        task["status"] = json!("completed");
        task["target_conversation_id"] = json!(chat);
        task["last_run_ms"] = json!(c.clock.now_ms());
        arc.cas_update(
            ouro_arc::KIND_SCHEDULED_TASKS,
            "result",
            old.generation,
            &task,
        )
        .unwrap();
    };
    let sweep = || {
        ouro_daemon::heart::obligations::sweep(&arc, c.daemon.bundle().root(), c.clock.now_ms())
            .kept
    };
    done("shop");
    delivered(
        &c.daemon,
        "tool:send_message:scheduled:result:first:digest",
        "shop",
        "the early result",
    );
    assert!(sweep().is_empty());
    c.clock.advance(MIN);
    c.track(
        json!({"action":"decide","id":id,"state":"go","words":"Always build the shop.",
        "message":"imessage:imessage:bb:msg:old","standing":true,"covers":STEPS}),
    )
    .unwrap();
    assert!(sweep().is_empty());
    c.track(json!({"action":"decide","id":id,
        "needs":[{"question":"Which colour?","of":"Nora","by":"Friday","if_no_answer":"wait"}]}))
        .unwrap();
    done("shop");
    let parked = c.clock.now_ms();
    c.clock.advance(MIN);
    c.track(json!({"action":"decide","id":id,"needs":[]}))
        .unwrap();
    assert!(sweep().is_empty());
    assert_eq!(
        c.track(json!({"action":"link","id":id,"kept_by":"result"}))
            .unwrap()["linked"],
        id
    );
    let before = c.next_turn();
    assert!(
        before.contains("the task didn't cover this agreement in the original chat"),
        "{before}"
    );
    done("elsewhere");
    delivered(
        &c.daemon,
        "tool:send_message:scheduled:result:second:digest",
        "elsewhere",
        "wrong chat",
    );
    assert!(sweep().is_empty());
    done("shop");
    // A fresh claim can settle from a much older send. Neither the new run time,
    // the journal resolution time nor another task's delivery proves this one.
    let replay = "tool:send_message:scheduled:result:replayed:digest";
    delivered_at(&c.daemon, replay, "shop", "old result recovered", parked);
    delivered(
        &c.daemon,
        "tool:send_message:scheduled:result:other:call:digest",
        "shop",
        "another task",
    );
    assert!(sweep().is_empty());
    assert_eq!(
        c.track(json!({"action":"link","id":id,"kept_by":"result"}))
            .unwrap()["linked"],
        id
    );
    let recovered = c.next_turn();
    assert!(
        recovered.contains("the task didn't cover this agreement in the original chat"),
        "{recovered}"
    );
    delivered(
        &c.daemon,
        "tool:send_message:scheduled:result:final:digest",
        "shop",
        "finished",
    );
    assert!(sweep().is_empty());
    let final_board = c.next_turn();
    assert!(
        final_board.contains("scheduled task result delivered; check the steps left")
            && !final_board.contains("the task didn't cover this agreement"),
        "{final_board}"
    );
    assert_eq!(
        arc.get_record(ouro_arc::KIND_OBLIGATIONS, id.as_str().unwrap())
            .unwrap()
            .unwrap()
            .body["status"],
        "asked"
    );
}

#[test]
fn promise_details_and_both_boards_require_the_same_fresh_original_chat_receipt() {
    for receipt in [
        "missing",
        "stale",
        "wrong-chat",
        "fresh",
        "checked-fresh",
        "checked-stale",
        "checked-wrong-chat",
        "checked-wrong-task",
    ] {
        let c = Chat::new();
        let arc = c.daemon.arc_store().unwrap();
        let send = if receipt == "checked-wrong-task" {
            "tool:send_message:scheduled:another:final:digest"
        } else {
            "tool:send_message:scheduled:result:final:digest"
        };
        let checked = receipt.starts_with("checked-");
        let attempted = c.clock.now_ms();
        if checked {
            let chat = if receipt == "checked-wrong-chat" {
                "elsewhere"
            } else {
                "shop"
            };
            arc.begin_side_effect_with_payload(
                &SideEffectAttempt {
                    idempotency_key: send,
                    action: "sense.outbound",
                    digest: "d",
                    supports_idempotency: true,
                    can_reconcile: false,
                },
                &json!({"transport":"imessage","conversation_id":chat,
                    "text":"built it","kind":"message"}),
                None,
                attempted,
            )
            .unwrap();
            arc.unconfirmed_send(send, "Awaiting confirmation.", false, attempted)
                .unwrap();
        }
        c.nora("request", "Build the basket.");
        let opened = c
            .track(json!({
                "action":"open", "friend":"Nora", "words":"Build the basket.",
                "state":"go", "owners":["Nora"], "steps":["basket"], "covers":["basket"]
            }))
            .unwrap();
        let id = &opened["id"];
        let agreed_at = c.clock.now_ms();
        c.clock.advance(MIN);
        arc.put_record(
            ouro_arc::KIND_SCHEDULED_TASKS,
            "result",
            &json!({
                "id":"result", "title":"result", "prompt":"report", "schedule":"once",
                "enabled":true, "one_shot":true, "status":"completed",
                "target_sense":"imessage", "target_conversation_id":"shop",
                "last_run_ms":c.clock.now_ms()
            }),
        )
        .unwrap();
        match receipt {
            "missing" => {}
            "stale" => delivered_at(&c.daemon, send, "shop", "built it", agreed_at),
            "wrong-chat" => delivered(&c.daemon, send, "elsewhere", "built it"),
            "fresh" => delivered(&c.daemon, send, "shop", "built it"),
            _ if checked => {
                let at = if receipt == "checked-stale" {
                    agreed_at
                } else {
                    c.clock.now_ms()
                };
                c.clock.advance(MIN);
                arc.record_receipt(
                    send,
                    &json!({"delivered_at":at,"external_message_id":send}),
                    c.clock.now_ms(),
                )
                .unwrap();
                let moment = arc
                    .timeline(&ouro_arc::Span {
                        own: true,
                        ..ouro_arc::Span::default()
                    })
                    .unwrap()
                    .into_iter()
                    .find(|m| m.key == send)
                    .unwrap();
                assert_eq!(moment.at_ms, attempted);
            }
            _ => unreachable!(),
        }
        let fresh = matches!(receipt, "fresh" | "checked-fresh");
        assert_eq!(
            c.track(json!({"action":"link","id":id,"kept_by":"result"}))
                .unwrap()["linked"],
            *id
        );
        assert!(
            ouro_daemon::heart::obligations::sweep(
                &arc,
                c.daemon.bundle().root(),
                c.clock.now_ms()
            )
            .kept
            .is_empty()
        );
        let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
        assert_eq!(
            detail["kept_by"]["state"],
            if fresh { "told" } else { "done" }
        );
        assert_eq!(detail["record"]["status"], "asked");
        assert!(detail["record"]["steps"][0]["done"].is_null());
        assert_eq!(detail["covers"], json!(["basket"]));
        let family = c.next_turn();
        let mut req = TurnRequest::new("imessage:shop", "Check the saved ask.");
        req.friend_id = Some("friend-nora".into());
        req.trust = Trust::Acquaintance;
        let model = Recording(Mutex::new(Vec::new()));
        c.daemon.run_turn(&req, &model).unwrap();
        let direct = turn_context(&model.0.lock().unwrap()[0]);
        if fresh {
            assert!(
                family.contains("scheduled task result delivered; check the steps left"),
                "{family}"
            );
            assert!(direct.contains("on result ["), "{direct}");
        }
        for board in [&family, &direct] {
            if fresh {
                assert!(
                    !board.contains("the task didn't cover this agreement"),
                    "{board}"
                );
            } else {
                assert!(
                    board.contains(detail["kept_by"]["how"].as_str().unwrap()),
                    "{board}"
                );
                assert!(
                    !board.contains("scheduled task result delivered"),
                    "{board}"
                );
            }
        }
        assert!(direct.contains("left: basket"), "{direct}");
        assert!(family.contains("#1 basket"), "{family}");
        println!(
            "receipt={receipt}; details={}; direct and Family agree; step remains open",
            detail["kept_by"]
        );
    }
}

#[test]
fn a_closed_asks_go_is_history_not_current_scope_in_lookup_and_details() {
    for outcome in ["moot", "not_kept", "unknown", "kept"] {
        let c = Chat::new();
        c.nora("request", "Build the basket.");
        let opened = c
            .track(json!({
                "action":"open", "friend":"Nora", "words":"Build the basket.",
                "state":"go", "owners":["Nora"], "steps":["basket"], "covers":["basket"]
            }))
            .unwrap();
        let id = &opened["id"];
        let active = c.track(json!({"action":"ask","id":id})).unwrap();
        assert_eq!(active["state"], "go");
        assert_eq!(active["covers"], json!(["basket"]));
        assert_eq!(
            active["next"],
            "Check these references and what's already been tried before asking. Nothing was sent."
        );
        if outcome == "kept" {
            c.track(json!({"action":"step","id":id,"step":"basket","note":"built"}))
                .unwrap();
        } else {
            c.track(json!({"action":"decide","id":id,
                "needs":[{"question":"Which colour?","of":"Nora","by":"Friday","if_no_answer":"wait"}]}))
                .unwrap();
        }
        c.clock.advance(MIN);
        c.track(json!({"action":"close","id":id,"outcome":outcome,"note":"finished reviewing"}))
            .unwrap();
        let lookup = c.track(json!({"action":"ask","id":id})).unwrap();
        let detail = c.tools.promise(id.as_str().unwrap()).unwrap().unwrap();
        assert_eq!(
            lookup["next"],
            "Closed ask: these steps and questions are historical, not work to resume. Check related references for context. Nothing was sent."
        );
        for view in [&lookup, &detail] {
            assert_eq!(view["state"], "closed");
            assert_eq!(view["covers"], json!([]));
            let line = view["decision"].as_str().unwrap();
            assert!(
                line.starts_with(&format!("closed as {outcome} at ")),
                "{line}"
            );
            assert!(
                line.contains("historical decision:") && line.ends_with("no current scope"),
                "{line}"
            );
            assert!(line.contains("Build the basket."), "{line}");
            if outcome != "kept" {
                assert!(line.contains("historical covers: basket"), "{line}");
                assert!(line.contains("unanswered questions at closure"), "{line}");
                assert!(!line.contains("wait for answers before starting"), "{line}");
                assert_eq!(lookup["needs"][0]["question"], "Which colour?");
            }
        }
        assert_eq!(lookup["decision"], detail["decision"]);
        assert_eq!(detail["open"], false);
        assert_eq!(detail["record"]["status"], outcome);
        assert_eq!(
            detail["record"]["steps"][0]["done"].is_null(),
            outcome != "kept"
        );
        assert!(
            c.track(json!({"action":"step","id":id,"step":"basket","note":"resume"}))
                .is_err()
        );
        println!("outcome={outcome}; {}", detail["decision"]);
        let store = c.daemon.arc_store().unwrap();
        let record = store
            .get_record("obligations", id.as_str().unwrap())
            .unwrap()
            .unwrap();
        let mut body = record.body;
        body["ask"] = json!({"unreadable":true});
        store
            .cas_update(
                "obligations",
                id.as_str().unwrap(),
                record.generation,
                &body,
            )
            .unwrap();
        let unreadable = c.track(json!({"action":"ask","id":id})).unwrap();
        assert_eq!(unreadable["state"], "closed");
        assert_eq!(unreadable["covers"], json!([]));
        assert!(
            unreadable["decision"]
                .as_str()
                .unwrap()
                .contains("unreadable historical decision")
        );
        assert_eq!(unreadable["next"], lookup["next"]);
    }
}
