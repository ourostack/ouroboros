#![allow(clippy::unwrap_used)]

use super::*;
use crate::DaemonTools;
use ouro_arc::InboundEvent;
use ouro_core::{ManualClock, ToolCall, ToolExecutor, Trust};
use std::sync::Arc;

const NOON: u64 = 1_798_372_800_000; // 2026-12-27T12:00:00Z
const STORY: &str = "i'd never change prices without asking";
const QUEUE: &str = "no texts while the queue's out the door";

struct Pip {
    root: tempfile::TempDir,
    store: Arc<ArcStore>,
    tools: DaemonTools,
}

impl Pip {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "state/\n").unwrap();
        let friends = root.path().join("friends");
        std::fs::create_dir(&friends).unwrap();
        for name in ["nora", "kit"] {
            let record = json!({
                "id":name, "name":name, "kind":"human", "trustLevel":"family",
                "externalIds":[{"provider":"imessage","externalId":format!("{name}@example.test")},
                    {"provider":"teams","externalId":name}]
            });
            std::fs::write(friends.join(format!("{name}.json")), record.to_string()).unwrap();
        }
        let store = Arc::new(ArcStore::open_bundle(root.path()).unwrap());
        let tools = DaemonTools::new(root.path().to_owned(), Arc::new(ManualClock::new(NOON)))
            .with_store(Arc::clone(&store));
        Self { root, store, tools }
    }

    fn said(&self, chat: &str, who: &str, id: &str, words: &str, at: u64, mut meta: Value) {
        meta["message_id"] = json!(id);
        let key = format!("imessage:imessage:{chat}-{who}-{id}");
        self.store.record_inbound(&InboundEvent {
            transport: "imessage",
            idempotency_key: &key,
            payload: &json!({"params":{
                "transport":"imessage", "conversation_id":chat, "sender_external_id":format!("{who}@example.test"),
                "content_blocks":[{"kind":"text","text":words}], "transport_meta":meta,
                "sent_at":at, "idempotency_key":key
            }}),
        }, at).unwrap();
    }

    fn call(&self, chat: &str, input: Value) -> Result<Value, String> {
        self.in_session(&format!("imessage:{chat}"), input)
    }

    fn in_session(&self, session: &str, input: Value) -> Result<Value, String> {
        let result = self.tools.execute(
            &ToolCall {
                name: "record_feedback".into(),
                id: "a".into(),
                input,
            },
            &ToolContext {
                bundle_id: "pip".into(),
                session_id: session.into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            },
        );
        if result.is_error {
            Err(result.content)
        } else {
            Ok(serde_json::from_str(&result.content).unwrap())
        }
    }

    fn read(&self, path: &Value) -> Value {
        let path = self.root.path().join(path.as_str().unwrap());
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }
}

#[test]
fn a_correction_names_one_thing() {
    let pip = Pip::new();
    pip.said("story", "nora", "1", STORY, NOON, json!({}));
    let mut input = json!({"kind":"correction","message":"1","did":"Wrote that Nora raised the prices","lasts":"once"});
    for invalid in [
        json!(" "),
        json!(["story", "price policy"]),
        json!("story\nprice policy"),
    ] {
        input["about"] = invalid;
        assert!(
            pip.call("story", input.clone())
                .unwrap_err()
                .contains("about")
        );
    }
    assert!(!pip.root.path().join("desk/_friction").exists());
    assert!(!pip.root.path().join("state/lessons").exists());
    input["about"] = json!("The price line in the story");
    let receipt = pip.call("story", input.clone()).unwrap();
    let kept = pip.read(&receipt["saved"]);
    assert!(
        receipt["saved"]
            .as_str()
            .unwrap()
            .starts_with("state/lessons/")
    );
    assert_eq!(kept["about"], input["about"]);
    assert_eq!(kept["said"], STORY);
    assert_eq!(kept["message"], "1");
    assert_eq!(kept["at_ms"], NOON);
    assert_eq!(kept["did"], input["did"]);
    assert_eq!(kept["lasts"], "once");
    assert!(receipt["issue"].is_null() && kept["line"].is_null());
    assert!(!pip.root.path().join("desk/_friction").exists());
    assert_eq!(
        pip.call("story", input.clone()).unwrap()["saved"],
        receipt["saved"]
    );
    input["lasts"] = json!("always");
    assert!(pip.call("story", input).is_err());
    assert_eq!(pip.read(&receipt["saved"]), kept);
    assert!(!pip.root.path().join("psyche/TACIT.md").exists());
}

#[test]
fn a_slip_leaves_no_lesson() {
    let pip = Pip::new();
    pip.said("story", "nora", "1", STORY, NOON, json!({}));
    let result = pip
        .call(
            "story",
            json!({
                "about":"The price line in the story", "kind":"slip", "message":"1",
                "did":"Wrote that Nora raised prices on her own"
            }),
        )
        .unwrap();
    assert_eq!(result["about"], "The price line in the story");
    assert!(result["saved"].is_null() && result["issue"].is_null());
    assert!(!pip.root.path().join("desk/_friction").exists());
    assert!(!pip.root.path().join("state/lessons").exists());
}

#[test]
fn one_persons_correction_is_not_a_rule_for_another() {
    let pip = Pip::new();
    pip.said("counter", "nora", "1", QUEUE, NOON, json!({}));
    pip.said(
        "private",
        "kit",
        "1",
        "  Keep me posted!\n",
        NOON,
        json!({}),
    );
    let mut input = json!({
        "kind":"correction", "about":"Texting Nora during today's lunch queue",
        "message":"1", "did":"Texted Nora mid-rush", "tool":"send_message",
        "lasts":"until 2026-12-27T15:00:00Z"
    });
    assert!(pip.call("elsewhere", input.clone()).is_err());
    for lasts in ["", "until yesterday", "until 2026-12-27T12:00:00Z"] {
        let mut bad = input.clone();
        bad["lasts"] = json!(lasts);
        assert!(pip.call("counter", bad).is_err());
    }
    let receipt = pip.call("counter", input.clone()).unwrap();
    assert_eq!(receipt["said_at"], "2026-12-27T12:00:00Z");
    assert_eq!(receipt["lasts"], "until 2026-12-27T15:00:00Z");
    let kept = pip.read(&receipt["saved"]);
    assert_eq!(kept["said"], QUEUE);
    assert_eq!(kept["place"], "imessage:counter");
    assert_eq!(kept["applies"]["person"], json!(["nora"]));
    assert_eq!(kept["applies"]["tool"], json!(["send_message"]));
    assert_eq!(kept["until_ms"], NOON + 3 * 3_600_000);
    assert!(kept["until_ms"].as_u64().unwrap() < NOON + 4 * 3_600_000);
    assert!(!receipt.to_string().contains(QUEUE));
    input["person"] = json!("nora");
    assert!(pip.call("private", input).is_err());
    let kit = pip
        .call(
            "private",
            json!({
                "kind":"praise", "message":"1", "about":"Updates on the queue",
                "did":"Kept Kit posted", "lasts":"once"
            }),
        )
        .unwrap();
    let private = pip.read(&kit["saved"]);
    assert_eq!(private["said"], "  Keep me posted!\n");
    assert_eq!(private["applies"]["person"], json!(["kit"]));
}

#[test]
fn an_unrelated_edit_leaves_what_nora_loved_alone() {
    let pip = Pip::new();
    let group = json!({"is_group":true,"participant_count":2,
        "participants":["nora@example.test","kit@example.test"]});
    pip.said(
        "kitchen",
        "nora",
        "1",
        "I love that Kit named the big mixer Doris!",
        NOON - 21 * 86_400_000,
        group,
    );
    let first = pip
        .call(
            "kitchen",
            json!({
                "kind":"praise", "message":"1", "about":"The big mixer's name",
                "did":"Called the big mixer Doris", "lasts":"always"
            }),
        )
        .unwrap();
    assert!(first["issue"].is_null());
    let loved = pip.read(&first["saved"]);
    assert_eq!(loved["kind"], "praise");
    assert_eq!(loved["readers"], json!(["kit", "nora"]));
    assert_eq!(loved["applies"]["person"], json!(["nora"]));
    pip.said(
        "page",
        "nora",
        "2",
        "This line on the page is confusing",
        NOON,
        json!({}),
    );
    let edit = pip
        .call(
            "page",
            json!({
                "kind":"slip","message":"2","about":"The pickup line on the menu page",
                "did":"Wrote an unclear pickup time"
            }),
        )
        .unwrap();
    assert!(edit["saved"].is_null());
    assert_eq!(pip.read(&first["saved"]), loved);
    assert_eq!(
        std::fs::read_dir(pip.root.path().join("state/lessons"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn a_repair_goes_to_the_local_issue_queue_instead_of_lesson_memory() {
    let pip = Pip::new();
    for kind in ["tool", "default", "check"] {
        pip.said("menu", "nora", kind, "That total is wrong", NOON, json!({}));
        let result = pip
            .call(
                "menu",
                json!({
                    "message":kind, "kind":kind, "about":"The bill total", "did":"Rounded twice",
                    "fault":"The bill calculator rounds once per item and again for the total."
                }),
            )
            .unwrap();
        assert!(result["saved"].is_null());
        let issue = pip.read(&result["issue"]);
        assert_eq!(issue["status"], "open");
        assert!(!issue.to_string().contains("That total is wrong"));
        assert!(!issue.to_string().contains("imessage:menu"));
        assert!(!issue.to_string().contains("rounds once per item"));
        let detail = pip.read(&issue["evidence"][0]);
        assert!(
            detail["fault"]
                .as_str()
                .unwrap()
                .contains("rounds once per item")
        );
    }
    assert!(!pip.root.path().join("state/lessons").exists());
}

#[test]
fn an_ambiguous_relay_or_secret_cannot_become_a_persons_words() {
    let pip = Pip::new();
    let keep = |id| {
        pip.call(
            "menu",
            json!({
                "message":id, "kind":"praise", "about":"The menu",
                "did":"Sent a new menu", "lasts":"once"
            }),
        )
    };
    for who in ["kit", "nora"] {
        pip.said("menu", who, "1", "Looks nice", NOON, json!({}));
    }
    pip.said(
        "menu",
        "kit",
        "2",
        "Nora liked it",
        NOON,
        json!({"relay":{}}),
    );
    pip.said(
        "menu",
        "kit",
        "3",
        "sk-ant-abcdefghijklmnopqrstuvwxyz0123456789",
        NOON,
        json!({}),
    );
    pip.said(
        "menu",
        "kit",
        "4",
        "Looks nice",
        NOON,
        json!({
            "is_group":true, "participant_count":2, "participants":["kit@example.test"]
        }),
    );
    for id in ["1", "2", "3", "4"] {
        assert!(keep(id).is_err(), "{id}");
    }
    assert!(!pip.root.path().join("state/lessons").exists());
}

#[test]
fn a_wrong_fact_stays_open_until_every_copy_is_put_right() {
    let pip = Pip::new();
    pip.said("hours", "nora", "1", "I close at six", NOON, json!({}));
    let notes = ouro_mind::DeskRecord::new(pip.root.path());
    let wrong = "Nora closes at seven";
    let check = || {
        pip.call(
            "hours",
            json!({
                "message":"1", "kind":"fact", "about":"Nora's closing time",
                "wrong":wrong, "did":"Gave the wrong time"
            }),
        )
    };
    let diary = notes
        .append(ouro_mind::DeskKind::Diary, "2026-12-20", wrong)
        .unwrap();
    let profile = notes
        .append(ouro_mind::DeskKind::Notes, "friend-nora", wrong)
        .unwrap();
    let kit = notes
        .append(ouro_mind::DeskKind::Notes, "friend-kit", wrong)
        .unwrap();
    let nora = pip.root.path().join("friends/nora.json");
    let mut record = pip.read(&json!("friends/nora.json"));
    record["notes"] = json!(wrong);
    std::fs::write(&nora, record.to_string()).unwrap();
    assert!(check().is_err());
    std::fs::write(&diary, "Nora closes at six").unwrap();
    assert!(check().is_err());
    std::fs::write(&profile, "Nora closes at six").unwrap();
    assert!(check().is_err());
    record["notes"] = json!("Nora closes at six");
    std::fs::write(&nora, record.to_string()).unwrap();
    assert!(check().unwrap()["saved"].is_null());
    assert_eq!(std::fs::read_to_string(kit).unwrap().trim(), wrong);
    assert!(!pip.root.path().join("state/lessons").exists());
}

#[test]
fn a_blocked_issue_leaves_no_repair_and_retries_cleanly() {
    let pip = Pip::new();
    pip.said("rush", "nora", "1", QUEUE, NOON, json!({}));
    let input = json!({
        "message":"1", "kind":"check", "about":"Texting during the lunch queue",
        "did":"Texted during lunch", "fault":"Nothing checks the hour before a text"
    });
    let desk = pip.root.path().join("desk");
    std::fs::create_dir_all(&desk).unwrap();
    let queue = desk.join("_friction");
    std::fs::write(&queue, "not a directory").unwrap();
    assert!(
        pip.call("rush", input.clone())
            .unwrap_err()
            .contains("local issue")
    );
    assert!(!pip.root.path().join("state/feedback-repairs").exists());
    std::fs::rename(&queue, desk.join("obstruction")).unwrap();
    let result = pip.call("rush", input).unwrap();
    assert_eq!(pip.read(&result["issue"])["occurrences"], 1);
}

#[test]
fn a_correction_keeps_its_end_words_and_replay() {
    let pip = Pip::new();
    pip.said("rush", "nora", "1", QUEUE, NOON, json!({}));
    let input = json!({
        "message":"1", "kind":"correction", "about":"Texting during the lunch queue",
        "lasts":"until 2026-12-28", "did":"Texted during lunch", "words":["queue"], "replay":"lunch"
    });
    let lesson = pip.read(&pip.call("rush", input).unwrap()["saved"]);
    assert_eq!(lesson["until_ms"], NOON + 12 * 3_600_000);
    assert_eq!(lesson["applies"]["words"], json!(["queue"]));
    assert_eq!(lesson["replay"], "replays/lunch.json");
}

#[test]
fn a_bundle_sync_cannot_pick_up_feedback() {
    let pip = Pip::new();
    let root = pip.root.path();
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    git(&["init", "--quiet"]);
    ouro_arc::assert_state_ignored(root).unwrap();
    pip.said("menu", "nora", "note", STORY, NOON, json!({}));
    let note = pip
        .call(
            "menu",
            json!({
                "about":"The price line", "kind":"correction", "message":"note",
                "did":"Wrote a sensitive draft", "lasts":"once"
            }),
        )
        .unwrap();
    pip.said("menu", "nora", "repair", "Total was off", NOON, json!({}));
    let repair = pip
        .call(
            "menu",
            json!({
                "about":"The bill", "kind":"check", "message":"repair",
                "did":"Rounded twice", "fault":"Rounding the private total"
            }),
        )
        .unwrap();
    git(&["add", "-A", "--", "."]);
    let staged = git(&["ls-files"]);
    assert!(staged.contains(repair["issue"].as_str().unwrap()));
    assert!(!staged.contains(note["saved"].as_str().unwrap()));
    assert!(!staged.contains("state/"));
    let diff = git(&["diff", "--cached"]);
    for private in [STORY, "sensitive draft", "private total", "imessage:menu"] {
        assert!(!diff.contains(private), "{private}");
    }
}

#[test]
fn the_first_kind_of_feedback_wins_in_either_order() {
    for (first, second) in [
        ("check", "correction"),
        ("correction", "check"),
        ("praise", "check"),
        ("check", "praise"),
    ] {
        let pip = Pip::new();
        pip.said("menu", "nora", "1", STORY, NOON, json!({}));
        let call = |kind: &str| {
            pip.call(
                "menu",
                json!({
                    "message":"1","kind":kind,"about":"Price line","did":"Changed it",
                    "fault":"Missing price check","lasts":"once"
                }),
            )
        };
        let receipt = call(first).unwrap();
        assert!(call(second).is_err(), "{first} then {second}");
        assert_eq!(call(first).unwrap(), receipt);
        assert_eq!(
            pip.root.path().join("state/lessons").exists(),
            first != "check"
        );
        assert_eq!(
            pip.root.path().join("state/feedback-repairs").exists(),
            first == "check"
        );
        if first == "check" {
            assert_eq!(pip.read(&receipt["issue"])["occurrences"], 1);
        } else {
            assert!(receipt["issue"].is_null());
        }
    }
}

#[test]
fn generated_attachment_text_is_not_feedback() {
    let pip = Pip::new();
    let file = json!({"handle":"attachment:teams:file-1","mime":"image/png","bytes":42});
    for (id, text, attachments, mut meta) in [
        ("file", "[attachment]", json!([file]), json!({})),
        (
            "error",
            "[attachment could not be fetched]",
            json!([]),
            json!({"attachment_errors":[{"reason":"offline"}]}),
        ),
        (
            "late",
            "[what is in the video they sent earlier]",
            json!([file]),
            json!({"late_transcript":true}),
        ),
        ("caption", "I like this cover", json!([file]), json!({})),
    ] {
        meta["message_id"] = json!(id);
        meta["conversation_type"] = json!("personal");
        let payload = json!({
            "params":{"idempotency_key":id,"transport":"teams","conversation_id":"book",
                "sender_external_id":"nora","sent_at":NOON,"content_blocks":[{"kind":"text","text":text}],
                "transport_meta":meta,"attachments":attachments}
        });
        pip.store
            .record_inbound(
                &InboundEvent {
                    idempotency_key: id,
                    transport: "teams",
                    payload: &payload,
                },
                NOON,
            )
            .unwrap();
        let feedback = json!({
            "kind":"praise","about":"Book cover","did":"Made the cover","message":id,"lasts":"once"
        });
        let result = pip.in_session("teams:book", feedback);
        assert_eq!(result.is_ok(), id == "caption", "{id}: {result:?}");
    }
    let errors =
        json!({"attachment_errors":[{"guid":"file-2","name":"cover.png","reason":"offline"}]});
    for (id, words) in [
        ("failed-photo", "[attachment could not be fetched]"),
        ("pending-photo", "[a file that is still on its way]"),
        ("captioned-photo", "I love the cover"),
    ] {
        pip.said("book", "nora", id, words, NOON, errors.clone());
        let result = pip.call(
            "book",
            json!({
                "kind":"praise", "about":"Book cover", "did":"Made the cover",
                "message":id, "lasts":"once"
            }),
        );
        if id == "captioned-photo" {
            assert_eq!(pip.read(&result.unwrap()["saved"])["said"], words);
        } else {
            assert!(result.is_err());
        }
    }
}

#[test]
fn a_side_turn_and_its_chat_save_the_original_message_once() {
    let pip = Pip::new();
    let key = "imessage:imessage:cover";
    let back = format!("back:{key}");
    let mut payload = json!({"params":{
        "transport":"imessage", "conversation_id":"book", "sender_external_id":"nora@example.test",
        "content_blocks":[{"kind":"text","text":"I love this cover"}],
        "transport_meta":{"message_id":"photo"}, "sent_at":NOON, "idempotency_key":"cover"
    }});
    for (id, at) in [(key, NOON), (back.as_str(), NOON + 30_000)] {
        if id == back {
            payload["side_turn"] = json!(format!("side:{key}"));
        }
        pip.store
            .record_inbound(
                &InboundEvent {
                    idempotency_key: id,
                    transport: "imessage",
                    payload: &payload,
                },
                at,
            )
            .unwrap();
    }
    let input = json!({
        "kind":"praise", "about":"Book cover", "did":"Made the cover",
        "message":"photo", "lasts":"once"
    });
    let receipt = pip.in_session("imessage:book#side", input.clone()).unwrap();
    let kept = pip.read(&receipt["saved"]);
    assert_eq!(kept["key"], key);
    assert_eq!(kept["place"], "imessage:book");
    assert_eq!(kept["received_ms"], NOON);
    assert_eq!(pip.call("book", input.clone()).unwrap(), receipt);
    pip.store
        .refuse_turn(
            &back,
            "safety",
            None,
            &[],
            &Default::default(),
            NOON + 31_000,
        )
        .unwrap();
    assert_eq!(pip.call("book", input.clone()).unwrap(), receipt);
    pip.store
        .refuse_turn(key, "safety", None, &[], &Default::default(), NOON + 32_000)
        .unwrap();
    assert!(pip.call("book", input.clone()).is_err());
    let mut copy = input;
    copy["message"] = json!(back);
    assert!(pip.call("book", copy).is_err());
}

#[test]
fn late_file_notices_share_the_message_id_but_are_not_the_caption() {
    let pip = Pip::new();
    let caption = "I like this cover";
    pip.said("book", "nora", "photo", caption, NOON, json!({}));
    let ask = |id: &str| {
        let input = json!({
            "kind":"praise", "about":"Book cover", "did":"Made the cover",
            "message":id, "lasts":"once"
        });
        pip.call("book", input)
    };
    for (key, text) in [
        (
            "late-file:bb:msg:photo:0",
            "[the file from their earlier message, here now]",
        ),
        (
            "late-file:bb:msg:photo:1",
            "[the file from their earlier message never came; tell them, so they can send it again]",
        ),
        ("heard:video", "[what is in the video they sent earlier]"),
    ] {
        let journal = format!("imessage:imessage:{key}");
        let mut meta = json!({"message_id":"photo"});
        if key == "heard:video" {
            meta["late_transcript"] = json!(true);
        }
        let payload = json!({"params":{
            "transport":"imessage", "conversation_id":"book", "sender_external_id":"nora@example.test",
            "content_blocks":[{"kind":"text","text":text}], "transport_meta":meta,
            "sent_at":NOON, "idempotency_key":key
        }});
        pip.store
            .record_inbound(
                &InboundEvent {
                    idempotency_key: &journal,
                    transport: "imessage",
                    payload: &payload,
                },
                NOON,
            )
            .unwrap();
        assert!(ask(&journal).is_err());
        assert_eq!(pip.read(&ask("photo").unwrap()["saved"])["said"], caption);
        pip.store
            .refuse_turn(&journal, "safety", None, &[], &Default::default(), NOON)
            .unwrap();
    }
    let receipt = ask("photo").unwrap();
    assert_eq!(pip.read(&receipt["saved"])["said"], caption);
}

#[test]
fn a_fact_check_counts_only_the_speakers_active_impressions() {
    let pip = Pip::new();
    pip.said("hours", "nora", "1", "I close at six", NOON, json!({}));
    let dir = pip.root.path().join("friends/_impressions");
    std::fs::create_dir(&dir).unwrap();
    let name = format!("{:x}", Sha256::digest(b"person:nora"));
    let path = dir.join(format!("{}.jsonl", &name[..32]));
    let feedback = json!({
        "message":"1", "kind":"fact", "about":"Closing time",
        "wrong":"closes at seven", "did":"Gave the wrong time"
    });
    let check = || pip.call("hours", feedback.clone());
    let old = json!({"id":"old","kind":"works_on","text":"Nora closes at seven","lastConfirmedAt":"2026-12-10T01:00:00Z"});
    std::fs::write(&path, json!([old]).to_string()).unwrap();
    assert!(check().unwrap_err().contains("impression"));
    std::fs::write(&path, "[").unwrap();
    assert!(check().is_err());
    std::fs::write(
        &path,
        json!([old,{"id":"old","forgotten":true}]).to_string(),
    )
    .unwrap();
    assert!(check().is_ok());
}
