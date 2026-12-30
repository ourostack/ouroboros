//! Handed-off jobs end to end: `hand_off` moves a job out of the chat, and that chat is woken once
//! each when the job ends, asks something or goes quiet.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, TASK_WATCHING};
use ouro_core::{
    Clock, ContentBlock, ManualClock, Message, ModelError, ModelExecutor, ModelRequest, Role, Trust,
};
use ouro_daemon::heart::monitors::scan;
use ouro_daemon::{BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest};
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

const WORDS: &str = "  Compare the two trams —\n\n\t\"really\" compare, fares too 🙂  ";
const MINUTE: u64 = 60_000;

struct World {
    teams: Option<TeamsSense>,
    scheduler: BackgroundScheduler,
    model: Arc<ScriptedModel>,
    daemon: Arc<Daemon>,
    clock: Arc<ManualClock>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

/// A model that does the jobs with `job`, given how many turns of a job have begun and the request,
/// and that in a wake sends all it was told, with the arguments it was given.
fn model(job: impl Fn(&str, &ModelRequest) -> Reply + Send + Sync + 'static) -> Arc<ScriptedModel> {
    ScriptedModel::new(move |_, request| {
        let prompt = newest_prompt(request);
        let Some((_, told)) = prompt.split_once("[Scheduled Task: A job you handed off") else {
            return job(&prompt, request);
        };
        if has_result(request) {
            return Ok(say("Told them."));
        }
        let (_, to) = told.split_once("plus `text`: ").unwrap();
        let mut input: Value = serde_json::from_str(to.lines().next().unwrap()).unwrap();
        input["text"] = json!(told);
        Ok(call("send", "send_message", input))
    })
}

/// The text of the newest message that isn't a tool's result.
fn newest_prompt(request: &ModelRequest) -> String {
    let mut texts = request.messages.iter().rev();
    texts
        .find_map(|m| Some(m.text()).filter(|t| m.role == Role::User && !t.is_empty()))
        .unwrap_or_default()
}

/// Whether the request answers a tool call rather than opening a turn.
fn has_result(request: &ModelRequest) -> bool {
    request.messages.last().is_some_and(|m| {
        m.content
            .iter()
            .any(|b| matches!(b, ouro_core::ContentBlock::ToolResult { .. }))
    })
}

fn world(model: Arc<ScriptedModel>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "handy", json!({}));
    let clock = Arc::new(ManualClock::new(ms("2026-12-27T17:00:00Z")));
    let (daemon, scheduler) = open(&root, &clock, &model);
    let teams = Some(TeamsSense::connect(&daemon, &root));
    World {
        teams,
        scheduler,
        model,
        daemon,
        clock,
        root,
        _dir: dir,
    }
}

fn open(
    root: &Path,
    clock: &Arc<ManualClock>,
    model: &Arc<ScriptedModel>,
) -> (Arc<Daemon>, BackgroundScheduler) {
    let daemon = Arc::new(Daemon::open(root).unwrap().with_clock(clock.clone()));
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&daemon),
        Arc::clone(model) as Arc<dyn ModelExecutor>,
        SchedulerConfig::default(),
    );
    (daemon, scheduler)
}

fn comparison() -> Value {
    json!({
        "job": "Compare tram A and tram B.",
        "done_when": "Every fare is in the table.",
        "words": WORDS,
        "answer_to": {"sense": "teams", "conversation_id": "conv-nora", "in_reply_to": "msg-7"},
    })
}

impl World {
    fn arc(&self) -> ArcStore {
        self.daemon.arc_store().unwrap()
    }

    /// Calls `hand_off` from a turn of the chat, and returns its result and whether it's an error.
    fn hand_off_as(&self, trust: Trust, input: &Value) -> (String, bool) {
        self.tool(trust, "hand_off", input)
    }

    fn tool(&self, trust: Trust, tool: &str, input: &Value) -> (String, bool) {
        self.clock.advance(1_000);
        let mut req = TurnRequest::new("cli", &format!("/tool {tool} {input}"));
        req.trust = trust;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let path = self.root.join("state/sessions/cli.history.json");
        let history: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let blocks = history.iter().rev().flat_map(|m| {
            let blocks = m["content"].as_array().cloned();
            blocks.unwrap_or_default()
        });
        let result = blocks
            .into_iter()
            .find(|b| b["type"] == "tool_result")
            .unwrap();
        let text = result["content"].as_str().unwrap().to_string();
        (text, result["is_error"].as_bool().unwrap_or(false))
    }

    /// Hands `input` off and returns the jobs' ids.
    fn hand_off(&self, input: &Value) -> Vec<String> {
        let (text, is_error) = self.hand_off_as(Trust::Family, input);
        assert!(!is_error, "{text}");
        let result: Value = serde_json::from_str(&text).unwrap();
        serde_json::from_value(result["handed_off"].clone()).unwrap()
    }

    fn heard(&self, transport: &str, sense: &str, mut params: Value) {
        self.clock.advance(1_000);
        let now = self.clock.now_ms();
        params["transport"] = json!(transport);
        self.arc()
            .record_inbound(
                &ouro_arc::InboundEvent {
                    transport,
                    idempotency_key: &format!("heard:{now}"),
                    payload: &json!({"sense_id": sense, "params": params}),
                },
                now,
            )
            .unwrap();
    }

    fn saved_address(&self, sense: &str, chat: &str, id: &str) -> Value {
        let mut job = comparison();
        job["answer_to"] = json!({"sense": sense, "conversation_id": chat, "in_reply_to": id});
        let key = self.hand_off(&job).remove(0);
        let record = self
            .arc()
            .get_record(ouro_arc::KIND_HAND_OFFS, &key)
            .unwrap()
            .unwrap();
        record.body["answer_to"].clone()
    }

    fn say(&self, id: &str, words: &str) {
        let (text, is_error) = self.hand_off_as(Trust::Family, &json!({"id": id, "say": words}));
        assert!(!is_error, "{text}");
    }

    /// Lets the scheduler do all that is due now.
    fn settle(&self) {
        for _ in 0..6 {
            self.clock.advance(1_000);
            let report = self.scheduler.tick();
            assert!(
                report.errors.iter().all(|e| e.contains("the tram site")),
                "{:?}",
                report.errors
            );
        }
    }

    /// What was sent to Nora's chat.
    fn sent(&self) -> Vec<String> {
        let sent = self.teams.as_ref().unwrap().sent();
        sent.iter()
            .map(|p| {
                assert_eq!(p.conversation_id, "conv-nora");
                assert_eq!(p.in_reply_to.as_deref(), Some("msg-7"));
                p.text.clone()
            })
            .collect()
    }

    fn status(&self, id: &str) -> String {
        self.arc()
            .get_scheduled_task(id)
            .unwrap()
            .unwrap()
            .body
            .status
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(teams) = self.teams.take() {
            teams.close(&self.daemon);
        }
    }
}

#[test]
fn a_finished_strand_wakes_the_chat_that_asked() {
    let w = world(model(|_, _| Ok(say("Tram A is 2 euros cheaper."))));
    w.hand_off(&comparison());
    assert_eq!(
        w.model.requests().len(),
        0,
        "the chat's own turn didn't do it"
    );
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in [
        "It finished, and says:\nTram A is 2 euros cheaper.",
        "Done means: Every fare is in the table.",
    ] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
}

#[test]
fn a_job_in_the_main_chat_does_not_start_a_thread_under_the_request() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let mut req = text_from_nora("teams", Trust::Family, WORDS);
    req.reply_to.as_mut().unwrap().message_id = Some("msg-7".into());
    let chat = ScriptedModel::new(|step, _| {
        Ok(match step {
            0 => call("off", "hand_off", comparison()),
            _ => say("On it."),
        })
    });
    w.daemon.run_turn_arc(&req, chat).unwrap();
    w.settle();
    let sent = w.teams.as_ref().unwrap().sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].conversation_id, "conv-nora");
    assert!(sent[0].text.contains("Tram A."));
    assert_eq!(sent[0].in_reply_to, None);
}

#[test]
fn a_handoff_keeps_only_existing_threads_in_the_named_chat() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let heard = |chat: &str, id: &str, thread: Option<&str>, reply: Option<&str>| {
        w.heard(
            "imessage",
            "imessage",
            json!({
                "conversation_id": chat, "thread_id": thread,
                "transport_meta": {"message_id": id, "reply_to": {"message_id": reply}},
                "content_blocks": [{"kind": "text", "text": WORDS}]
            }),
        );
    };
    let address = |id: &str| w.saved_address("imessage", "chat", id);
    heard("chat", "BLUEBIRD-one", None, None);
    heard("other", "elsewhere", Some("BLUEBIRD-one"), None);
    w.heard(
        "imessage",
        "imessage",
        json!({
            "conversation_id": "chat",
            "transport_meta": {"message_guid": "BLUEBIRD-two", "brought_by": "another copy"}
        }),
    );
    heard("chat", "threaded", Some("root"), None);
    heard("chat", "quoted", None, Some("root"));
    let main = json!({"sense": "imessage", "conversation_id": "chat"});
    assert_eq!(address("BLUEBIRD-two"), main);
    w.heard(
        "imessage",
        "imessage",
        json!({
            "conversation_id": "chat", "thread_id": "BLUEBIRD-two",
            "transport_meta": {"message_guid": "another", "brought_by": "another copy"}
        }),
    );
    assert_eq!(address("BLUEBIRD-two")["in_reply_to"], "BLUEBIRD-two");
    for id in ["BLUEBIRD-one", "bluebird-one", "bluebird"] {
        assert_eq!(address(id), main, "{id}");
    }
    for id in ["threaded", "quoted", "unseen"] {
        assert_eq!(address(id)["in_reply_to"], id);
    }
    let saved = address("THREA");
    let parent = address("roo");
    heard("chat", "threaded-too", None, None);
    heard("chat", "room", None, None);
    assert_eq!(saved["in_reply_to"], "threaded");
    assert_eq!(parent["in_reply_to"], "root");
    heard("chat", "later", Some("BLUEBIRD-one"), None);
    assert_eq!(address("bluebird")["in_reply_to"], "BLUEBIRD-one");
    heard("chat", "red-one", None, None);
    heard("chat", "red-two", None, None);
    assert_eq!(address("red")["in_reply_to"], "red");
    heard("chat", "red", None, None);
    assert_eq!(address("red"), main);
}

#[test]
fn a_short_acknowledgement_only_starts_a_thread_under_its_original_target() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let heard = |id: &str| {
        w.heard(
            "imessage",
            "imessage",
            json!({
                "conversation_id": "chat", "transport_meta": {"message_id": id}
            }),
        );
    };
    let address = |id: &str| w.saved_address("imessage", "chat", id);
    let main = json!({"sense": "imessage", "conversation_id": "chat"});
    let arc = w.arc();
    let ack = |key: &str, prefix: &str| {
        arc.begin_side_effect_with_payload(
            &ouro_arc::SideEffectAttempt {
                idempotency_key: key,
                action: "sense.outbound",
                digest: "d",
                supports_idempotency: true,
                can_reconcile: false,
            },
            &json!({"transport": "imessage", "conversation_id": "chat", "in_reply_to": prefix}),
            None,
            w.clock.now_ms(),
        )
        .unwrap();
    };
    let delivered = |key: &str| {
        arc.record_receipt(key, &json!({"external_message_id": key}), w.clock.now_ms())
            .unwrap();
    };
    ack("earlier", "silver");
    delivered("earlier");
    heard("SILVER-new");
    assert_eq!(address("SILVER-new"), main);

    heard("GOLD-one");
    ack("ack", "gold");
    assert_eq!(address("GOLD-one"), main);
    delivered("ack");
    heard("GOLD-two");
    heard("gold");
    assert_eq!(address("GOLD-one")["in_reply_to"], "GOLD-one");
    assert_eq!(address("GOLD-two"), main);
    assert_eq!(address("gold"), main);
    w.heard(
        "imessage",
        "imessage",
        json!({
            "conversation_id": "chat", "thread_id": "earlier",
            "transport_meta": {"message_guid": "forwarded", "brought_by": "another copy"}
        }),
    );
    assert_eq!(address("forwarded")["in_reply_to"], "earlier");
    let root = address("earl");
    heard("early");
    assert_eq!(root["in_reply_to"], "earlier");
}

#[test]
fn a_reaction_with_the_requests_id_does_not_move_its_answer() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    for (sense, id) in [("teams", json!("msg-7")), ("telegram", json!(42))] {
        let target = if sense == "teams" { "msg-7" } else { "42" };
        for (chat, parent) in [("conv-nora", Some("first")), ("main", None)] {
            w.heard(
                sense,
                sense,
                json!({
                    "conversation_id": chat,
                    "transport_meta": {"message_id": id, "reply_to": {"message_id": parent}},
                    "content_blocks": [{"kind": "text", "text": WORDS}]
                }),
            );
            w.heard(sense, sense, json!({
                "conversation_id": chat, "transport_meta": {"message_id": id},
                "content_blocks": [{"kind": "reaction", "name": "like", "target_external_id": target}]
            }));
            let to = w.saved_address(sense, chat, target);
            assert_eq!(to["in_reply_to"].as_str(), parent.map(|_| target), "{to}");
        }
    }
}

#[test]
fn a_handoff_uses_the_transport_that_will_send_the_answer() {
    use ouro_sense_host::config::{SenseBinding, TransportBinding};
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let transports = ["chat-dm", "chat-public"].map(|transport| TransportBinding {
        transport: transport.into(),
        trust_ceiling: Trust::Family,
    });
    let host = ouro_daemon::build_sense_host(
        Arc::clone(&w.daemon),
        Arc::new(SyntheticModel),
        ouro_mind::LaneName::Outward,
        vec![SenseBinding::new("chat", "test", transports.into(), true)],
    )
    .unwrap();
    w.daemon.attach_sense_host(host.clone());
    for (chat, thread) in [("a", true), ("b", false)] {
        for transport in ["chat-dm", "chat-public"] {
            let parent = ((transport == "chat-dm") == thread).then_some("root");
            w.heard(transport, "chat", json!({
                "conversation_id": chat, "transport_meta": {"message_id": "same", "reply_to": {"message_id": parent}},
                "content_blocks": [{"kind": "text", "text": WORDS}]
            }));
        }
        let to = w.saved_address("chat", chat, "same");
        assert_eq!(to["in_reply_to"].as_str(), thread.then_some("same"));
    }
    host.shutdown();
}

#[test]
fn a_handoff_can_follow_the_agents_earlier_reply_into_a_thread() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let mut req = text_from_nora("teams", Trust::Family, WORDS);
    req.reply_to.as_mut().unwrap().message_id = Some("msg-7".into());
    let chat = ScriptedModel::new(|step, _| {
        Ok(match step {
            0 => {
                let mut to = comparison()["answer_to"].clone();
                to["text"] = json!("On it.");
                call("ack", "send_message", to)
            }
            1 => call("off", "hand_off", comparison()),
            _ => say("Started."),
        })
    });
    w.daemon.run_turn_arc(&req, chat).unwrap();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("Tram A."));
}

#[test]
fn a_less_trusted_turn_neither_reads_nor_cancels_the_wake() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let id = w.hand_off(&comparison()).remove(0);
    let wake = json!({"id": format!("wake-{id}-1")});
    w.settle();
    let (text, _) = w.tool(Trust::Family, "list_scheduled_tasks", &wake);
    assert!(text.contains("Tram A."), "{text}");
    let (text, _) = w.tool(Trust::Friend, "list_scheduled_tasks", &wake);
    assert!(!text.contains("Tram A."), "{text}");
    let (text, is_error) = w.tool(Trust::Friend, "cancel_scheduled_task", &wake);
    assert!(is_error, "{text}");
}

#[test]
fn the_words_arrive_exactly() {
    let w = world(model(|_, _| Ok(say("Done."))));
    w.hand_off(&comparison());
    w.settle();
    let prompts = w.model.prompts();
    let words = format!("in their words:\n{WORDS}\n");
    assert!(prompts[0].contains(&words), "the job: {}", prompts[0]);
    assert!(prompts[1].contains(&words), "the wake: {}", prompts[1]);
}

/// On 2026-12-29 a job started beside the plan that already covered it. The turn that handed it off
/// had seen a link to that plan and never opened it, and nothing asked.
#[test]
fn a_job_starts_from_the_plan_it_is_part_of() {
    let w = world(model(|_, _| Ok(say("Tram A is 2 euros cheaper."))));
    let mut placed = comparison();
    placed["part_of"] = json!("trips/lisbon, getting about");
    let (text, _) = w.hand_off_as(Trust::Family, &placed);
    assert!(!text.contains("which plan"), "{text}");
    w.settle();
    let prompts = w.model.prompts();
    let told = "Part of: trips/lisbon, getting about\nIf that names a plan, read it first";
    assert!(prompts[0].contains(told), "the job: {}", prompts[0]);
    let told = "Part of: trips/lisbon, getting about\n";
    assert!(prompts[1].contains(told), "the wake: {}", prompts[1]);

    // Without one it starts all the same, and the turn that handed it off is asked to look.
    let (text, is_error) = w.hand_off_as(Trust::Family, &comparison());
    assert!(!is_error && text.contains("which plan"), "{text}");
    w.settle();
    assert_eq!(w.sent().len(), 2);
}

#[test]
fn a_strand_that_asks_wakes_it_too() {
    let w = world(model(|prompt, request| {
        Ok(if prompt.contains("word 1)\n2024, please") {
            say("The 2024 fares are in the table.")
        } else if has_result(request) {
            say("The table is ready but for the year.")
        } else {
            call("ask", "hand_off", json!({"ask": "Which year?"}))
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("It asks: Which year?"), "{}", sent[0]);
    assert_eq!(w.status(&id), TASK_WATCHING);
    let (listed, _) = w.tool(Trust::Family, "list_scheduled_tasks", &json!({}));
    assert!(listed.contains("Which year?"), "{listed}");

    w.say(&id, "2024, please");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("The 2024 fares are in the table."));
    // It went on in the session it asked in.
    let requests = w.model.requests();
    let went_on = requests
        .iter()
        .find(|r| newest_prompt(r).contains("2024, please"))
        .unwrap();
    let before: Vec<String> = went_on.messages.iter().map(|m| m.text()).collect();
    assert!(before.iter().any(|t| t.contains("ready but for the year")));
}

#[test]
fn one_that_goes_quiet_wakes_it() {
    let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>)>::new());
    let seen = Arc::clone(&running);
    let w = world(model(move |_, _| {
        let (daemon, clock) = seen.get().unwrap();
        let look = |minutes: u64| {
            clock.advance(minutes * MINUTE);
            let found = scan(daemon, clock.now_ms());
            assert!(found.errors.is_empty(), "{:?}", found.errors);
            found.fired.len()
        };
        // A step this long: nothing at first, then one wake, and no second.
        assert_eq!((look(14), look(2), look(30)), (0, 1, 0));
        Ok(say("Here at last."))
    }));
    let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock)));
    w.hand_off(&comparison());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    let quiet = "no step finished for 16 minutes";
    assert!(sent.iter().any(|t| t.contains(quiet)), "{sent:#?}");
    assert!(sent.iter().any(|t| t.contains("Here at last.")));
}

const VAULT_VALUE: &str = "two\nlines \"quoted\"";

/// What the asker is told of a job that goes quiet with `history` as its saved history, by its own
/// turn or by an earlier one that was noticed `before_ms` before its own began.
fn told_of_quiet(history: &[Message], before_ms: Option<u64>) -> String {
    let w = world(model(|_, _| Ok(say("Not run here."))));
    w.daemon.redactor().add_vault_value(VAULT_VALUE);
    let id = w.hand_off(&comparison()).remove(0);
    let scan = || {
        w.clock.advance(1_000);
        let found = scan(&w.daemon, w.clock.now_ms());
        assert!(found.errors.is_empty(), "{:?}", found.errors);
        found.fired
    };
    scan();
    let arc = w.arc();
    let claim = || {
        let claimed = arc.claim_due_scheduled_task(w.clock.now_ms(), "test", true, &[]);
        assert_eq!(claimed.unwrap().unwrap().task.id, id);
    };
    if before_ms.is_none() {
        claim();
    }
    let saved = serde_json::to_string(history).unwrap();
    let session = format!("scheduled:{id}");
    let put = arc.put_session_history_blob_cas(&session, &saved, 0);
    assert!(put.unwrap().is_some());
    scan();
    if let Some(ms) = before_ms {
        w.clock.advance(ms);
        claim();
    }
    w.clock.advance(16 * MINUTE);
    let wake = scan().remove(0);
    arc.get_scheduled_task(&wake).unwrap().unwrap().body.prompt
}

fn shell(id: &str, command: &str) -> ContentBlock {
    ContentBlock::tool_use(id, "shell", json!({"command": command}))
}

#[test]
fn a_quiet_one_names_the_call_it_is_in() {
    let told = told_of_quiet(
        &[
            Message::user_text("Compare the trams."),
            Message::assistant(vec![shell("a", "ls fares")]),
            Message::user(vec![ContentBlock::tool_result("a", "a.csv", false)]),
            Message::assistant(vec![
                ContentBlock::text("Restarting it properly."),
                shell("b", "sleep 591; grep -c done batch.log"),
            ]),
        ],
        None,
    );
    assert!(
        told.contains("`shell`: sleep 591; grep -c done batch.log"),
        "{told}"
    );
    assert!(told.contains("Restarting it properly."), "{told}");
    assert!(!told.contains("ls fares"), "{told}");
    assert!(!told.contains("waiting for the model"), "{told}");
}

#[test]
fn a_quiet_one_lists_its_open_calls_short_and_without_secrets() {
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let long = format!("curl -H 'Authorization: {secret}' {}", "x".repeat(400));
    let told = told_of_quiet(
        &[
            Message::user_text("Compare the trams."),
            Message::assistant(vec![
                shell("a", "sleep 60"),
                shell("b", &long),
                ContentBlock::tool_use(
                    "c",
                    "read_file",
                    json!({"limit": 9, "path": "fares/b.csv"}),
                ),
            ]),
            Message::user(vec![ContentBlock::tool_result("a", "", false)]),
        ],
        None,
    );
    assert!(told.contains("`shell`: curl"), "{told}");
    assert!(told.contains("`read_file`: fares/b.csv"), "{told}");
    assert!(told.contains("can't tell which"), "{told}");
    assert!(!told.contains("sleep 60"), "{told}");
    assert!(!told.contains(&secret[..12]), "{told}");
    assert!(!told.contains(&"x".repeat(200)), "{told}");
}

#[test]
fn a_quiet_one_with_no_open_call_waits_for_the_model() {
    let told = told_of_quiet(
        &[
            Message::user_text("Compare the trams."),
            Message::assistant(vec![shell("a", "ls fares")]),
            Message::user(vec![ContentBlock::tool_result("a", "a.csv", false)]),
        ],
        None,
    );
    assert!(told.contains("waiting for the model"), "{told}");
    assert!(!told.contains("ls fares"), "{told}");
}

#[test]
fn a_call_of_a_turn_that_died_is_not_what_the_next_one_is_in() {
    let died = [
        Message::user_text("Compare the trams."),
        Message::assistant(vec![shell("a", "sleep 591")]),
    ];
    for before_ms in [1_000, 0] {
        let told = told_of_quiet(&died, Some(before_ms));
        assert!(told.contains("waiting for the model"), "{told}");
        assert!(!told.contains("sleep 591"), "{told}");
    }
}

#[test]
fn a_quiet_ones_calls_hide_secrets_known_by_their_key_or_the_vault() {
    let key = "aB3/".repeat(10);
    let told = told_of_quiet(
        &[
            Message::user_text("Compare the trams."),
            Message::assistant(vec![
                ContentBlock::tool_use("a", "sign_in", json!({"aws_secret_access_key": key})),
                ContentBlock::tool_use("b", "fill_in", json!({"fields": [VAULT_VALUE]})),
            ]),
        ],
        None,
    );
    assert!(told.contains("`sign_in`"), "{told}");
    assert!(told.contains("`fill_in`"), "{told}");
    assert!(!told.contains(&key[..12]), "{told}");
    assert!(!told.contains("quoted"), "{told}");
}

#[test]
fn a_retry_that_goes_quiet_is_not_said_to_be_still_to_come() {
    let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>)>::new());
    let seen = Arc::clone(&running);
    let tries = AtomicUsize::new(0);
    let w = world(model(move |_, _| {
        if tries.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        let (daemon, clock) = seen.get().unwrap();
        clock.advance(16 * MINUTE);
        assert_eq!(scan(daemon, clock.now_ms()).fired.len(), 1);
        Ok(say("Here at last."))
    }));
    let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock)));
    w.hand_off(&comparison());
    for _ in 0..3 {
        w.settle();
        w.clock.advance(6 * MINUTE);
    }
    let sent = w.sent();
    let quiet = sent.iter().find(|t| t.contains("gone quiet"));
    let quiet = quiet.unwrap_or_else(|| panic!("{sent:#?}"));
    assert!(quiet.contains("the tram site is down"), "{quiet}");
    assert!(quiet.contains("waiting for the model"), "{quiet}");
    assert!(!quiet.contains("will be tried again"), "{quiet}");
}

#[test]
fn nobody_is_woken_twice_when_a_wait_is_running() {
    let w = world(model(|_, _| Ok(say("Tram A it is."))));
    // Its turn hands the job off and goes on until the job has ended.
    let scheduler = Arc::new(open(&w.root, &w.clock, &w.model));
    let (inside, clock) = (Arc::clone(&scheduler), Arc::clone(&w.clock));
    let chat = ScriptedModel::new(move |step, _| {
        Ok(match step {
            0 => call("off", "hand_off", comparison()),
            1 => {
                for _ in 0..3 {
                    clock.advance(1_000);
                    let ran = inside.1.tick().tasks_ran;
                    assert!(!ran.iter().any(|id| id.starts_with("wake-")), "{ran:?}");
                }
                call("look", "list_scheduled_tasks", json!({}))
            }
            _ => say("Tram A."),
        })
    });
    let mut req = TurnRequest::new("cli", "Which tram?");
    req.trust = Trust::Family;
    w.daemon
        .run_turn_arc(&req, Arc::clone(&chat) as Arc<dyn ModelExecutor>)
        .unwrap();
    let last = chat.requests().pop().unwrap();
    let heard: Vec<String> = last.messages.iter().map(|m| m.text()).collect();
    let news = heard.iter().filter(|t| t.contains("Tram A it is.")).count();
    assert_eq!(news, 1, "{heard:#?}");
    w.settle();
    assert_eq!(w.sent(), Vec::<String>::new());
}

#[test]
fn a_job_told_more_before_its_result_was_heard_hands_the_result_over_then() {
    let w = world(model(|_, _| Ok(say("Tram A it is."))));
    let inside = open(&w.root, &w.clock, &w.model);
    let (clock, arc) = (Arc::clone(&w.clock), w.arc());
    let chat = ScriptedModel::new(move |step, _| {
        Ok(match step {
            0 => call("off", "hand_off", comparison()),
            1 => {
                for _ in 0..3 {
                    clock.advance(1_000);
                    inside.1.tick();
                }
                let tasks = arc.list_scheduled_tasks().unwrap();
                let job = tasks.iter().find(|t| t.id.starts_with("handoff-")).unwrap();
                let more = json!({"id": job.id, "say": "And tram C?"});
                call("more", "hand_off", more)
            }
            _ => say("Tram A so far."),
        })
    });
    let mut req = TurnRequest::new("cli", "Which tram?");
    req.trust = Trust::Family;
    w.daemon
        .run_turn_arc(&req, Arc::clone(&chat) as Arc<dyn ModelExecutor>)
        .unwrap();
    let last = chat.requests().pop().unwrap();
    let heard = serde_json::to_string(&last.messages).unwrap();
    assert!(heard.contains("until_now"), "{heard}");
    assert_eq!(heard.matches("Tram A it is.").count(), 1, "{heard}");
}

#[test]
fn a_promise_can_rest_on_a_job_until_it_is_over() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let promise = json!({"content": "Tell Nora which tram", "status": "pending"});
    w.arc()
        .put_record(KIND_OBLIGATIONS, "nora-tram", &promise)
        .unwrap();
    let link = |id: &str| {
        let link = json!({"action": "link", "id": "nora-tram", "kept_by": id});
        w.tool(Trust::Family, "track_promise", &link)
    };
    let cancelled = w.hand_off(&comparison()).remove(0);
    let (text, is_error) = link(&cancelled);
    assert!(!is_error, "{text}");
    w.tool(
        Trust::Family,
        "cancel_scheduled_task",
        &json!({"id": cancelled}),
    );
    let (text, is_error) = link(&cancelled);
    assert!(is_error && text.contains("was cancelled"), "{text}");

    let finished = w.hand_off(&comparison()).remove(0);
    w.settle();
    let (text, is_error) = link(&finished);
    assert!(is_error && text.contains("yours to give"), "{text}");
}

#[test]
fn an_ask_that_rests_on_a_job_waiting_for_an_answer_is_not_called_idle() {
    let w = world(model(|prompt, request| {
        Ok(if has_result(request) || prompt.contains("What is open?") {
            say("Looked.")
        } else {
            call("ask", "hand_off", json!({"ask": "Which year?"}))
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    assert_eq!(w.status(&id), TASK_WATCHING);
    let ask = json!({"status": "asked", "words": "compare the trams", "keptBy": id,
        "createdAt": "2026-12-27T16:59:00Z", "origin": {"friendId": "friend-nora"}});
    w.arc().put_record(KIND_OBLIGATIONS, "trams", &ask).unwrap();
    let mut req = TurnRequest::new("cli:board", "What is open?");
    req.trust = Trust::Family;
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&req, model).unwrap();
    let request = w.model.requests().pop().unwrap();
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    let seen = texts.join("\n");
    assert!(seen.contains(&format!("- on {id} (")), "{seen}");
    assert!(!seen.contains("nothing I can see"), "{seen}");
}

#[test]
fn a_job_stays_with_the_machine_it_was_handed_off_on() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    w.arc().set_machine("mini").unwrap();
    let id = w.hand_off(&comparison()).remove(0);
    w.arc().set_machine("laptop").unwrap();
    w.settle();
    assert_eq!(w.model.requests().len(), 0);
    let (text, is_error) = w.hand_off_as(Trust::Family, &json!({"id": id, "say": "Go on"}));
    assert!(
        is_error && text.contains("another of your machines"),
        "{text}"
    );
    let list = json!({"id": id});
    let (text, is_error) = w.tool(Trust::Family, "cancel_scheduled_task", &list);
    assert!(is_error && text.contains("cancel it there"), "{text}");
    assert_eq!(w.status(&id), TASK_WATCHING);
}

#[test]
fn a_handed_off_job_survives_a_restart() {
    let mut w = world(model(|_, _| Ok(say("Tram B, after all."))));
    let id = w.hand_off(&comparison()).remove(0);
    let now = w.clock.now_ms();
    assert_eq!(scan(&w.daemon, now).fired, std::slice::from_ref(&id));
    // The daemon goes down in the middle of the job's turn.
    let claimed = w
        .arc()
        .claim_due_scheduled_task(now, "cut-off", false, &[])
        .unwrap();
    assert!(claimed.is_some());
    w.teams.take().unwrap().close(&w.daemon);
    (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Tram B, after all."));
}

#[test]
fn what_it_was_told_is_not_lost_with_a_turn_cut_off_after_its_last_step() {
    let w = world(model(|prompt, _| {
        Ok(say(if prompt.contains("Fares in kronor") {
            "In kronor."
        } else {
            "In euros."
        }))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.say(&id, "Fares in kronor");
    // The turn that had ended is claimed again, as when the daemon went down before saying so.
    let arc = w.arc();
    let rec = arc.get_scheduled_task(&id).unwrap().unwrap();
    let mut task = rec.body;
    (task.status, task.enabled) = ("active".into(), true);
    task.next_run_ms = task.last_run_ms;
    let task = serde_json::to_value(task).unwrap();
    arc.cas_update(ouro_arc::KIND_SCHEDULED_TASKS, &id, rec.generation, &task)
        .unwrap();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("In kronor."), "{}", sent[1]);
}

#[test]
fn a_job_that_cannot_take_in_what_it_is_told_says_so_and_does_not_start_over() {
    let w = world(model(|_, _| Ok(say("In euros."))));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.say(&id, "Fares in kronor");
    // From now on a hook stops each turn before the model is asked.
    std::fs::write(
        w.root.join("hooks.json"),
        r#"{"hooks":[{"event":"turnStart","action":{"decision":"block","reason":"paused"}}]}"#,
    )
    .unwrap();
    w.settle();
    w.settle();
    let ran = w.arc().list_habit_receipts(Some(&id)).unwrap().len();
    assert_eq!(ran, 3, "once at first, then twice for what it was told");
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let lost = "it didn't get to \"Fares in kronor\"";
    let wakes = tasks.iter().filter(|t| t.prompt.contains(lost)).count();
    assert_eq!(wakes, 1, "{tasks:#?}");
}

#[test]
fn words_it_could_not_take_in_are_reported_with_those_that_came_after() {
    let w = world(model(|_, _| Ok(say("In euros."))));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let ran = || w.arc().list_habit_receipts(Some(&id)).unwrap().len();
    let hooks = w.root.join("hooks.json");
    let block =
        r#"{"hooks":[{"event":"turnStart","action":{"decision":"block","reason":"paused"}}]}"#;
    w.say(&id, "Fares in kronor");
    std::fs::write(&hooks, block).unwrap();
    for _ in 0..6 {
        if ran() < 2 {
            w.clock.advance(1_000);
            w.scheduler.tick();
        }
    }
    assert_eq!(ran(), 2);
    std::fs::remove_file(&hooks).unwrap();
    w.say(&id, "And tram C");
    std::fs::write(&hooks, block).unwrap();
    w.settle();
    w.settle();
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let lost = ["Fares in kronor", "And tram C"].map(|s| format!("it didn't get to \"{s}\""));
    let told = |t: &ouro_arc::ScheduledTask| lost.iter().all(|l| t.prompt.contains(l));
    assert_eq!(tasks.iter().filter(|t| told(t)).count(), 1, "{tasks:#?}");
}

#[test]
fn three_tries_come_back_side_by_side() {
    let w = world(model(|prompt, _| {
        let nth = (1..=3).find(|n| prompt.contains(&format!("This is try {n} of 3")));
        Ok(say(&format!("Result number {}.", nth.unwrap())))
    }));
    let mut job = comparison();
    job["tries"] = json!(3);
    assert_eq!(w.hand_off(&job).len(), 3);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for n in 1..=3 {
        assert!(
            sent[0].contains(&format!("Result number {n}.")),
            "{}",
            sent[0]
        );
    }
}

#[test]
fn one_that_stops_early_says_why_and_can_go_on() {
    let w = world(model(|prompt, request| {
        if prompt.contains("word 1)\nThe site is back") {
            return Ok(say("All fares are in."));
        }
        if has_result(request) {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        let mut step = call("look", "list_scheduled_tasks", json!({}));
        step.insert(
            0,
            ouro_core::ModelEvent::TextDelta("Tram A is done; B is next.".into()),
        );
        Ok(step)
    }));
    let id = w.hand_off(&comparison()).remove(0);
    for _ in 0..4 {
        w.settle();
        w.clock.advance(6 * MINUTE);
    }
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in ["It stopped early", "the tram site is down", "B is next"] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
    w.say(&id, "The site is back");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("All fares are in."));
}

#[test]
fn a_cancelled_job_wakes_nobody() {
    let w = world(model(|_, _| Ok(say("Never read."))));
    let id = w.hand_off(&comparison()).remove(0);
    let (text, is_error) = w.tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}));
    assert!(!is_error, "{text}");
    w.settle();
    assert_eq!(w.model.requests().len(), 0);
    assert_eq!(w.sent(), Vec::<String>::new());
    let (text, is_error) = w.hand_off_as(Trust::Family, &json!({"id": id, "say": "Go on"}));
    assert!(is_error && text.contains("was cancelled"), "{text}");
}

#[test]
fn a_hand_off_it_cannot_carry_is_refused_with_why() {
    let w = world(model(|_, _| Ok(say("Done."))));
    let id = w.hand_off(&comparison()).remove(0);
    let without = |key: &str| {
        let mut job = comparison();
        job.as_object_mut().unwrap().remove(key);
        job
    };
    for (trust, input, why) in [
        (Trust::Stranger, comparison(), "hand_off"),
        (
            Trust::Friend,
            json!({"id": id, "say": "Stop"}),
            "more trust",
        ),
        (
            Trust::Family,
            json!({"id": "nope", "say": "Stop"}),
            "no job `nope`",
        ),
        (
            Trust::Family,
            json!({"ask": "Which year?"}),
            "put the question in your reply",
        ),
        (Trust::Family, json!({}), "pass one of these"),
        (Trust::Family, without("words"), "`words` is required"),
        (
            Trust::Family,
            without("done_when"),
            "`done_when` is required",
        ),
    ] {
        let (text, is_error) = w.hand_off_as(trust, &input);
        assert!(is_error && text.contains(why), "{input}: {text}");
    }
    let list = json!({"id": id});
    let (seen, _) = w.tool(Trust::Friend, "list_scheduled_tasks", &list);
    assert!(!seen.contains("tram A"), "{seen}");
    let (text, is_error) = w.tool(Trust::Friend, "cancel_scheduled_task", &list);
    assert!(is_error, "{text}");
    assert_eq!(w.status(&id), TASK_WATCHING);
}

/// A message from Nora in her chat on `sense`.
fn text_from_nora(sense: &str, trust: Trust, text: &str) -> TurnRequest {
    let mut req = TurnRequest::new(&format!("{sense}:conv-nora"), text);
    req.trust = trust;
    req.transport = Some(sense.into());
    req.sender_name = Some("Nora".into());
    req.reply_to = Some(ReplyTo {
        sense: sense.into(),
        conversation_id: "conv-nora".into(),
        message_id: None,
        in_reply_to: None,
    });
    req
}

#[test]
fn a_chats_turn_holds_looks_records_talk_and_hand_off() {
    let w = world(model(|_, _| Ok(say("Hi."))));
    let holds = |sense: &str, trust: Trust| {
        let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
        let req = text_from_nora(sense, trust, "hello");
        w.daemon.run_turn_arc(&req, model).unwrap();
        let request = w.model.requests().pop().unwrap();
        let told = newest_prompt(&request).contains("start it with hand_off");
        let tools: Vec<String> = request.tools.into_iter().map(|t| t.name).collect();
        (tools, told)
    };
    let work = [
        "shell",
        "write_file",
        "append_file",
        "edit_file",
        "apply_patch",
        "voice_call",
        "run_habit_now",
        "subagent_spawn",
        "subagent_wait",
    ];
    for trust in [Trust::Friend, Trust::Family] {
        // The same everywhere, so the provider's cache of them holds from one chat to the next.
        let (everywhere, _) = holds("imessage", trust);
        for sense in ["imessage", "teams", "telegram"] {
            let (tools, told) = holds(sense, trust);
            assert!(told, "{sense}");
            assert_eq!(tools, everywhere, "{sense}");
            for name in [
                "hand_off",
                "cancel_scheduled_task",
                "send_message",
                "rest",
                "track_promise",
                "schedule_task",
                "read_file",
                "grep",
                "web_search",
                "fetch_url",
                "job_status",
                "job_kill",
            ] {
                assert!(tools.iter().any(|t| t == name), "{sense}: {name}");
            }
            let held: Vec<_> = work
                .iter()
                .filter(|n| tools.iter().any(|t| t == *n))
                .collect();
            assert!(held.is_empty(), "{sense}: {held:?}");
        }
    }
    // A turn beside a busy one leaves the work to that one.
    for takes in [true, false] {
        w.clock.advance(1_000);
        let mut req = text_from_nora("imessage", Trust::Family, "are you there?");
        req.session = format!("imessage:conv-nora#side-{takes}");
        req.beside = Some(takes);
        let model = ScriptedModel::new(|_, _| Ok(say("Yes.")));
        let asked = Arc::clone(&model) as Arc<dyn ModelExecutor>;
        w.daemon.run_turn_arc(&req, asked).unwrap();
        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        let prompt = newest_prompt(&requests[0]);
        assert!(!prompt.contains("start it with hand_off"), "{prompt}");
    }
    // Nobody's next message waits there, or the turn couldn't hand anything off.
    for (sense, trust) in [
        ("cli", Trust::Family),
        ("mail", Trust::Family),
        ("a2a", Trust::Family),
        ("voice", Trust::Family),
        ("teams", Trust::Acquaintance),
    ] {
        let (tools, told) = holds(sense, trust);
        assert!(!told, "{sense}");
        for name in work {
            assert!(tools.iter().any(|t| t == name), "{sense}: {name}");
        }
    }
}

#[test]
fn a_text_during_a_long_job_is_answered_by_the_chats_own_turn() {
    let running = Arc::new(OnceLock::<Arc<Daemon>>::new());
    let answered = Arc::new(OnceLock::<String>::new());
    let (daemon, heard) = (Arc::clone(&running), Arc::clone(&answered));
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let command = format!("touch '{}'", ran.display());
    let tried = AtomicBool::new(false);
    let w = world(model(move |prompt, request| {
        if prompt.contains("This job was handed to you") {
            // The job is at work, and Nora writes.
            let req = text_from_nora("teams", Trust::Family, "what time is the van?");
            let chat = ScriptedModel::new(|_, _| Ok(say("At nine.")));
            let report = daemon.get().unwrap().run_turn_arc(&req, chat).unwrap();
            heard.set(report.text).unwrap();
            return Ok(say("Tram A is 2 euros cheaper."));
        }
        // It tries to do the work itself first.
        Ok(if !has_result(request) {
            call("own", "shell", json!({"command": command}))
        } else if !tried.swap(true, Ordering::SeqCst) {
            call("off", "hand_off", comparison())
        } else {
            say("On it.")
        })
    }));
    let _ = running.set(Arc::clone(&w.daemon));
    let req = text_from_nora("teams", Trust::Family, "compare the trams");
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    let first = w.daemon.run_turn_arc(&req, model).unwrap();
    assert_eq!(first.text, "On it.");
    assert!(!ran.exists(), "the chat did the work itself");
    assert!(answered.get().is_none());
    w.settle();
    assert_eq!(answered.get().map(String::as_str), Some("At nine."));
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Tram A is 2 euros cheaper."));
}

#[test]
fn a_habit_a_job_makes_says_who_asked_for_the_job() {
    let habit = "---\ncadence: 1h\n---\nCheck the tide.";
    let file = json!({"path": "habits/tide.md", "content": habit});
    let w = world(model(move |prompt, request| {
        Ok(
            match (
                prompt.contains("This job was handed to you"),
                has_result(request),
            ) {
                (true, false) => call("make", "write_file", file.clone()),
                (true, true) => say("It is made."),
                (false, false) => call("off", "hand_off", comparison()),
                (false, true) => say("On it."),
            },
        )
    }));
    let mut req = text_from_nora("teams", Trust::Family, "check the tide every hour");
    req.friend_id = Some("friend-nora".into());
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&req, model).unwrap();
    w.settle();
    let made = std::fs::read_to_string(w.root.join("habits/tide.md")).unwrap();
    let origin = made.lines().find(|l| l.starts_with("habit_origin:"));
    let origin = origin.unwrap();
    assert!(
        origin.contains("Nora (friend_id: friend-nora)") && origin.contains("teams:conv-nora"),
        "{origin}"
    );
}
