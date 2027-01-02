//! Handed-off jobs end to end: `hand_off` moves a job out of the chat, and that chat is woken once
//! each when the job ends, asks something or goes quiet.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use crate::mcp_pays_once::shop_server;
use crate::quiet_looks::QuietLooks;
use ouro_arc::{ArcStore, KIND_HAND_OFFS, KIND_OBLIGATIONS, KIND_SCHEDULED_TASKS, TASK_WATCHING};
use ouro_core::outside::unmarked;
use ouro_core::{
    Clock, ContentBlock, Effect, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, Role, SystemClock, ToolCall, ToolContext, ToolDescriptor, ToolExecutor,
    ToolOutcome, Trust,
};
use ouro_daemon::heart::monitors::scan;
use ouro_daemon::{
    BackgroundScheduler, Daemon, LaneExecutorRegistry, SchedulerConfig, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use ouro_providers::{FailoverChain, FailoverEntry};
use ouro_sense_host::runner::ReplyTo;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const WORDS: &str = "  Compare the two trams —\n\n\t\"really\" compare, fares too 🙂  ";
const MINUTE: u64 = 60_000;
/// Made up: it opens nothing.
const OTHER_LINK: &str = "https://plans.example/s/Xw4nB8rKq1TzYc6JmD0gVh3PsLe9UaFoR5iQ7tN2b";
const LINK: &str = "https://plans.example/s/q7Zt0VbX3nLrK9dYwP2mHs5GfTcJ8uEaR4iNoB1xQ";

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
    ScriptedModel::new(move |_, request| replies(&job, request))
}

fn replies(job: &dyn Fn(&str, &ModelRequest) -> Reply, request: &ModelRequest) -> Reply {
    let prompt = newest_prompt(request);
    let Some((_, told)) = prompt.split_once("[Scheduled Task: A job you handed off") else {
        return job(&prompt, request);
    };
    if has_result(request) {
        return Ok(say("Told them."));
    }
    Ok(send(told, told))
}

/// Sends `text` with the arguments a wake's prompt gives.
fn send(prompt: &str, text: &str) -> Vec<ModelEvent> {
    let (_, to) = prompt.split_once("plus `text`: ").unwrap();
    let mut input: Value = serde_json::from_str(to.lines().next().unwrap()).unwrap();
    input["text"] = json!(text);
    call("send", "send_message", input)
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
    world_with(model, None, json!({}))
}

fn world_with_tool(
    model: Arc<ScriptedModel>,
    tool: Option<Arc<dyn ouro_core::ToolExecutor>>,
) -> World {
    world_with(model, tool, json!({}))
}

fn world_with(
    model: Arc<ScriptedModel>,
    tool: Option<Arc<dyn ouro_core::ToolExecutor>>,
    agent: Value,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "handy", agent);
    let clock = Arc::new(ManualClock::new(ms("2026-12-27T17:00:00Z")));
    let (daemon, scheduler) = open_with_tool(&root, &clock, &model, tool);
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
    open_with_tool(root, clock, model, None)
}

fn open_with_tool(
    root: &Path,
    clock: &Arc<ManualClock>,
    model: &Arc<ScriptedModel>,
    tool: Option<Arc<dyn ouro_core::ToolExecutor>>,
) -> (Arc<Daemon>, BackgroundScheduler) {
    let mut daemon = Daemon::open(root).unwrap().with_clock(clock.clone());
    if let Some(tool) = tool {
        daemon = daemon.with_extra_tools(tool);
    }
    let daemon = Arc::new(daemon);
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
        self.tool_in("cli", trust, tool, input)
    }

    /// Two turns of one session never run at once.
    fn tool_in(&self, session: &str, trust: Trust, tool: &str, input: &Value) -> (String, bool) {
        self.clock.advance(1_000);
        let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
        req.trust = trust;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let path = format!("state/sessions/{session}.history.json");
        let history: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(self.root.join(path)).unwrap()).unwrap();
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

    /// What job `id` wrote that the chat was shown with a key hidden, as the chat looks it up.
    fn wrote(&self, id: &str) -> Value {
        let (text, _) = self.tool(Trust::Family, "list_scheduled_tasks", &json!({"id": id}));
        let found: Value = serde_json::from_str(&text).unwrap();
        found["scheduled_tasks"][0]["wrote"].clone()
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
        self.settle_accepting("the tram site");
    }

    fn settle_accepting(&self, expected_error: &str) {
        for _ in 0..6 {
            self.clock.advance(1_000);
            let report = self.scheduler.tick();
            assert!(
                report.errors.iter().all(|e| e.contains(expected_error)),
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

/// A model that, opening a turn, hands off the tram job with `extra` added, then says it started.
fn hands_off_with(extra: Value) -> Arc<ScriptedModel> {
    model(move |prompt, request| {
        if prompt.contains("This job was handed to you") {
            return Ok(say("Tram A is cheaper."));
        }
        if has_result(request) {
            return Ok(say("I've started comparing the fares."));
        }
        let mut input = json!({
            "job": "Compare tram A and tram B.",
            "done_when": "Every fare is in the table.",
        });
        for (key, value) in extra.as_object().unwrap() {
            input[key] = value.clone();
        }
        Ok(call("start", "hand_off", input))
    })
}

/// Nora's message in thread `msg-7` of her Teams chat, as a turn.
fn noras_message(text: &str) -> TurnRequest {
    let mut req = TurnRequest::new("teams:conv-nora", text);
    req.transport = Some("teams".into());
    req.trust = Trust::Family;
    req.sender_name = Some("Nora".into());
    req.reply_to = Some(ReplyTo {
        sense: "teams".into(),
        conversation_id: "conv-nora".into(),
        message_id: Some("msg-8".into()),
        in_reply_to: Some("msg-7".into()),
    });
    req
}

impl World {
    /// Where the tram job that a turn handed off will send its news.
    fn trams_answer_to(&self) -> Value {
        let arc = self.arc();
        let mut jobs = arc.list_scheduled_tasks().unwrap().into_iter();
        let job = jobs
            .find(|task| task.title.contains("Compare tram A"))
            .expect("the hand-off was saved");
        let record = arc.get_record(ouro_arc::KIND_HAND_OFFS, &job.id);
        record.unwrap().unwrap().body["answer_to"].clone()
    }
}

#[test]
fn later_news_goes_back_to_the_thread_it_was_asked_in() {
    let w = world(hands_off_with(json!({})));
    w.daemon
        .run_turn_arc(
            &noras_message("Compare the two trams. Don't buy a ticket."),
            Arc::clone(&w.model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();

    assert_eq!(
        w.trams_answer_to(),
        json!({"sense": "teams", "conversation_id": "conv-nora", "in_reply_to": "msg-7"})
    );
    assert!(w.arc().list_scheduled_tasks().unwrap().iter().any(|job| {
        job.prompt
            .contains("Compare the two trams. Don't buy a ticket.")
    }));
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("Tram A is cheaper."));
}

#[test]
fn an_owed_request_and_its_correction_keep_their_words_and_dates() {
    let w = world(hands_off_with(json!({"part_of":"trips/lisbon"})));
    lisbon(&w);
    let arc = w.arc();
    let first = "Compare the fares. Don't buy anything.";
    let next = "Include the bus too.";
    let before = ms("2026-12-26T23:59:00Z");
    let after = before + MINUTE;
    for (key, words, at) in [("first", first, before), ("next", next, after)] {
        let payload = json!({"sense_id":"teams","params":{
            "idempotency_key":key, "transport":"teams","conversation_id":"conv-nora",
            "sender_external_id":"nora-ext","sent_at":at,
            "content_blocks":[{"kind":"text","text":words}],
            "transport_meta":{"message_id":key,"reply_to":{"message_id":"msg-7"}}
        }});
        arc.record_inbound(
            &ouro_arc::InboundEvent {
                transport: "teams",
                idempotency_key: key,
                payload: &payload,
            },
            at,
        )
        .unwrap();
    }
    let mut req = noras_message(next);
    req.answers = vec!["next".into(), "first".into()];
    w.daemon.run_turn_arc(&req, w.model.clone()).unwrap();
    let job = arc
        .list_scheduled_tasks()
        .unwrap()
        .into_iter()
        .find(|job| job.title.contains("Compare tram A"))
        .unwrap();
    let saved = arc.get_record(KIND_HAND_OFFS, &job.id).unwrap().unwrap();
    assert_eq!(saved.body["words"], format!("{first}\n{next}"));
    assert_eq!(
        saved.body["on_card"]["asked"],
        json!([[before, first], [after, next]])
    );
}

#[test]
fn a_taken_over_attachment_notice_is_not_the_persons_request() {
    use ouro_sense_host::host::Unfinished;

    for caption in [None, Some("Compare the fares. Don't buy.")] {
        let w = world(hands_off_with(json!({})));
        let key = "teams:teams:photo";
        let blocks = json!([{"kind":"text","text":caption.unwrap_or("[attachment]")}]);
        let left = Unfinished {
            key: key.into(),
            payload: json!({"sense_id":"teams","key":key,"params":{
                "idempotency_key":"photo","transport":"teams","conversation_id":"conv-nora",
                "sender_external_id":"nora-ext","sent_at":1,
                "transport_meta":{"message_id":"photo","attachment_placeholder":caption.is_none()},
                "content_blocks":blocks,
                "attachments":[{"handle":"file","mime":"image/png","name":"ticket.png","bytes":5}]
            }}),
            so_far: Default::default(),
        };
        let host = w.daemon.sense_host().unwrap();
        assert!(host.finish_for(left, "other", "Other").unwrap());
        w.teams().idle();
        let arc = w.arc();
        let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
        let received = arc.find_payload(sql, &[key]).unwrap().unwrap();
        let blocks = received["params"]["content_blocks"].as_array().unwrap();
        assert!(
            blocks.last().unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("ticket.png")
        );
        let mut req = noras_message("Hand off the comparison.");
        req.answers = vec![key.into()];
        w.daemon.run_turn_arc(&req, w.model.clone()).unwrap();
        let tasks = arc.list_scheduled_tasks().unwrap();
        let job = tasks
            .iter()
            .find(|t| t.title.contains("Compare tram A"))
            .unwrap();
        let saved = arc
            .get_record(ouro_arc::KIND_HAND_OFFS, &job.id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.body["words"], json!(caption));
        assert!(!job.prompt.contains("ticket.png"));
        assert_eq!(
            job.prompt.contains("Compare the fares. Don't buy."),
            caption.is_some()
        );
    }
}

#[test]
fn a_recovered_voice_request_keeps_its_thread_without_quoting_the_approval() {
    let w = world(hands_off_with(json!({})));
    let arc = w.arc();
    let params = ouro_sense_sdk::InboundParams {
        idempotency_key: "voice".into(),
        transport: "teams".into(),
        conversation_id: "conv-nora".into(),
        thread_id: None,
        sender_external_id: "nora-ext".into(),
        sent_at: 1,
        content_blocks: vec![],
        attachments: vec![ouro_sense_sdk::AttachmentRef {
            handle: "voice".into(),
            mime: "audio/mp4".into(),
            bytes: 100,
            name: None,
            path: None,
        }],
        transport_meta: json!({"message_id":"msg-8","reply_to":{"message_id":"msg-7"}}),
    };
    arc.record_inbound(
        &ouro_arc::InboundEvent {
            transport: "teams",
            idempotency_key: "voice",
            payload: &json!({"sense_id": "teams", "params": params}),
        },
        1,
    )
    .unwrap();
    let mut req = noras_message("The approval was already used.");
    req.answers = vec!["voice".into()];
    w.daemon.run_turn_arc(&req, w.model.clone()).unwrap();
    assert_eq!(w.trams_answer_to(), comparison()["answer_to"]);
    let tasks = arc.list_scheduled_tasks().unwrap();
    let job = tasks
        .iter()
        .find(|t| t.title.contains("Compare tram A"))
        .unwrap();
    assert!(!job.prompt.contains("The approval was already used."));
    assert!(!job.prompt.contains("What they asked, in their words:"));
}

#[test]
fn news_goes_where_the_hand_off_says_when_it_names_a_place() {
    let elsewhere = json!({"sense": "teams", "conversation_id": "conv-fares"});
    let w = world(hands_off_with(json!({"answer_to": elsewhere})));
    w.daemon
        .run_turn_arc(
            &noras_message("Compare the two trams, in the fares thread."),
            Arc::clone(&w.model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();

    assert_eq!(w.trams_answer_to(), elsewhere);
    w.settle();
    let sent = w.teams.as_ref().unwrap().sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].conversation_id, "conv-fares");
    assert_eq!(sent[0].in_reply_to, None);
}

/// [`Step`], offered in a chat's own turn.
struct ChatStep(Step);

impl ToolExecutor for ChatStep {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let steps = self.0.descriptors().into_iter();
        steps.map(ToolDescriptor::in_chat).collect()
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.0.execute(call, ctx)
    }
}

#[test]
fn news_of_a_job_handed_off_after_a_yes_goes_to_the_thread_that_asked() {
    after_approval(None);
    after_approval(Some(json!({"sense":"teams","conversation_id":"conv-nora"})));
    after_approval(Some(
        json!({"sense":"teams","conversation_id":"conv-fares","in_reply_to":"blue"}),
    ));
}

fn after_approval(destination: Option<Value>) {
    use ouro_core::policy::ApprovalAnswer;

    let effects = Arc::new(AtomicUsize::new(0));
    let w = world_with_tool(
        model(|prompt, request| {
            Ok(if prompt.contains("This job was handed to you") {
                say("Tram B is faster.")
            } else if has_result(request) {
                say("I'll ask first.")
            } else {
                call("step", "synthetic_step", json!({}))
            })
        }),
        Some(Arc::new(ChatStep(Step(Arc::clone(&effects))))),
    );
    w.daemon
        .run_turn_arc(
            &noras_message("File the step, then compare the two trams."),
            Arc::clone(&w.model) as Arc<dyn ModelExecutor>,
        )
        .unwrap();
    let approvals = w.daemon.approvals_snapshot().unwrap();
    let approval = &approvals["approvals"][0];
    let answer = ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    // The yes comes without a chat of its own, so only the saved opening knows the thread.
    let expected = destination
        .clone()
        .unwrap_or_else(|| comparison()["answer_to"].clone());
    let resumed = ScriptedModel::new(move |n, _| {
        Ok(if n == 0 {
            call(
                "start",
                "hand_off",
                json!({
                    "job": "Compare tram A and tram B.",
                    "done_when": "Every fare is in the table.",
                    "answer_to": destination,
                }),
            )
        } else {
            say("I've started comparing the fares.")
        })
    });
    w.daemon
        .decide_approval_arc(
            &answer,
            None,
            LaneName::Outward,
            Arc::clone(&resumed) as Arc<dyn ModelExecutor>,
        )
        .unwrap();

    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(w.trams_answer_to(), expected);
    assert!(w.arc().list_scheduled_tasks().unwrap().iter().any(|job| {
        job.prompt
            .contains("File the step, then compare the two trams.")
    }));
    w.settle();
    let sent = w.teams().sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].text.contains("Tram B is faster."));
    assert_eq!(sent[0].conversation_id, expected["conversation_id"]);
    assert_eq!(
        sent[0].in_reply_to.as_deref(),
        expected["in_reply_to"].as_str()
    );
}

fn progress_with_a_side_effect() -> Vec<ouro_core::ModelEvent> {
    let mut step = call(
        "follow-up",
        "schedule_task",
        json!({
            "title": "Synthetic follow-up",
            "prompt": "Check the fictional tram fares again.",
            "in_minutes": 60,
            "target_sense": "teams",
            "target_conversation_id": "conv-nora",
        }),
    );
    step.insert(
        0,
        ouro_core::ModelEvent::TextDelta("Tram A is done; B is next.".into()),
    );
    step
}

fn follow_ups(w: &World) -> usize {
    w.arc()
        .list_scheduled_tasks()
        .unwrap()
        .iter()
        .filter(|t| t.title == "Synthetic follow-up")
        .count()
}

#[test]
fn a_blank_job_is_asked_once_more_then_reports_no_result_and_why() {
    for progress in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let mut w = world(model(move |_, _| {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            Ok(if progress && n == 0 {
                progress_with_a_side_effect()
            } else {
                say(" \n ")
            })
        }));
        let id = w.hand_off(&comparison()).remove(0);
        w.settle_accepting("the model gave no result");
        w.clock.advance(24 * MINUTE);
        w.settle_accepting("the model gave no result");
        assert_eq!(calls.load(Ordering::SeqCst), 2 + usize::from(progress));
        assert_eq!(w.status(&id), "failed");
        assert_eq!(w.arc().list_habit_receipts(Some(&id)).unwrap().len(), 1);
        assert_eq!(follow_ups(&w), usize::from(progress));
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        for part in ["no result", "EndTurn"] {
            assert!(sent[0].contains(part), "{part}: {}", sent[0]);
        }
        assert!(!sent[0].contains("It finished"), "{}", sent[0]);
        if progress {
            assert!(
                sent[0].contains("The last thing it wrote:\nTram A is done; B is next."),
                "{}",
                sent[0]
            );
        }

        w.teams.take().unwrap().close(&w.daemon);
        (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
        w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
        w.settle();
        assert!(w.sent().is_empty(), "a restart must not tell it twice");
        assert_eq!(calls.load(Ordering::SeqCst), 2 + usize::from(progress));
        assert_eq!(follow_ups(&w), usize::from(progress));
    }
}

#[test]
fn the_one_extra_request_can_finish_without_repeating_the_jobs_tool() {
    for progress in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let w = world(model(move |_, request| {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            Ok(if progress && n == 0 {
                progress_with_a_side_effect()
            } else if n == usize::from(progress) {
                say("")
            } else {
                if progress {
                    assert!(has_result(request), "the retry keeps the tool's result");
                }
                say("Both tram fares are in the table.")
            })
        }));
        w.hand_off(&comparison());
        w.settle();
        assert_eq!(calls.load(Ordering::SeqCst), 2 + usize::from(progress));
        assert_eq!(follow_ups(&w), usize::from(progress));
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(
            sent[0].contains("It finished, and says:\nBoth tram fares are in the table."),
            "{}",
            sent[0]
        );
        assert!(!sent[0].contains("B is next"), "{}", sent[0]);
    }
}

#[test]
fn a_job_that_deliberately_rests_is_not_asked_for_another_result() {
    for marker in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let w = world(model(move |_, _| {
            let n = counted.fetch_add(1, Ordering::SeqCst);
            Ok(match n {
                0 => progress_with_a_side_effect(),
                1 if marker => say(ouro_core::SILENT_REPLY),
                1 => call(
                    "rest",
                    "rest",
                    json!({"reason": "The comparison is already filed."}),
                ),
                _ => panic!("a deliberate rest must not be retried"),
            })
        }));
        let id = w.hand_off(&comparison()).remove(0);
        w.settle();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(w.status(&id), "completed");
        assert_eq!(follow_ups(&w), 1);
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains(ouro_core::SILENT_REPLY), "{}", sent[0]);
        assert!(!sent[0].contains("It stopped early"), "{}", sent[0]);
        assert!(!sent[0].contains("B is next"), "{}", sent[0]);
    }
}

/// A step that needs a yes.
struct Step(Arc<AtomicUsize>);

impl ToolExecutor for Step {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "synthetic_step",
                "Record a fictional approved step",
                json!({"type": "object"}),
            )
            .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, _: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        assert!(ctx.approved);
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOutcome::ok("The fictional step was recorded.")
    }
}

#[test]
fn an_approved_job_still_owes_a_result_without_repeating_the_approved_effect() {
    use ouro_core::policy::ApprovalAnswer;

    for ending in ["blank", "answer", "rest"] {
        let effects = Arc::new(AtomicUsize::new(0));
        let w = world_with_tool(
            model(|_, _| Ok(call("step", "synthetic_step", json!({})))),
            Some(Arc::new(Step(Arc::clone(&effects)))),
        );
        w.hand_off(&comparison());
        w.settle();
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        let approvals = w.daemon.approvals_snapshot().unwrap();
        let approval = &approvals["approvals"][0];
        let answer = ApprovalAnswer {
            checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
            digest: approval["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        let resumed = ScriptedModel::new(move |n, request| {
            assert!(
                has_result(request),
                "the approved effect is already in history"
            );
            Ok(match ending {
                "rest" => call(
                    "rest",
                    "rest",
                    json!({"reason": "The step is already filed."}),
                ),
                "answer" if n > 0 => say("The approved step is complete."),
                _ => say(" \n "),
            })
        });
        let result = w.daemon.decide_approval_arc(
            &answer,
            None,
            LaneName::Outward,
            Arc::clone(&resumed) as Arc<dyn ModelExecutor>,
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(
            resumed.requests().len(),
            if ending == "rest" { 1 } else { 2 }
        );
        match ending {
            "blank" => {
                let why = result.unwrap_err().to_string();
                assert!(
                    why.contains("no result") && why.contains("EndTurn"),
                    "{why}"
                );
            }
            "answer" => assert_eq!(result.unwrap().text, "The approved step is complete."),
            _ => assert!(result.unwrap().rest.is_some()),
        }
    }
}

#[test]
fn a_job_is_told_to_report_what_a_tool_of_its_own_let_it_down_on() {
    let w = world(model(|prompt, _| {
        assert!(
            prompt.contains("report it with report_friction"),
            "{prompt}"
        );
        Ok(say("Tram A is 2 euros cheaper."))
    }));
    w.hand_off(&comparison());
    w.settle();
    assert!(w.sent()[0].contains("It finished"), "{:#?}", w.sent());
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
fn a_job_handed_off_keeps_its_place() {
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let arc = w.arc();
    let chat = arc.source_for_session("cli", None).unwrap().place;
    assert_ne!(chat, ouro_arc::Source::default().place);
    let wake = format!("wake-{id}-1");
    for (kind, id) in [
        (KIND_SCHEDULED_TASKS, &id),
        (KIND_HAND_OFFS, &id),
        (KIND_SCHEDULED_TASKS, &wake),
    ] {
        assert_eq!(arc.record_source(kind, id).unwrap().place, chat, "{kind}");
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
fn a_job_says_which_card_it_is_for_or_that_there_is_none() {
    let w = world(model(|_, _| Ok(say("Tram A is 2 euros cheaper."))));
    let card = w.root.join("desk/trips/lisbon");
    std::fs::create_dir_all(&card).unwrap();
    std::fs::write(card.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    let mut job = comparison();
    job["part_of"] = json!("trips/lisbon#getting-about");
    let (text, _) = w.hand_off_as(Trust::Family, &job);
    assert!(
        text.contains("the card it is for: `trips/lisbon`."),
        "{text}"
    );
    w.settle();
    for prompt in &w.model.prompts()[..2] {
        assert!(
            prompt.contains("Part of: trips/lisbon#getting-about\n"),
            "{prompt}"
        );
    }

    let mut no_card = |trust, part_of: Value| {
        job["part_of"] = part_of;
        let (text, is_error) = w.hand_off_as(trust, &job);
        assert!(!is_error, "{text}");
        text.contains("on no card yet")
    };
    assert!(no_card(Trust::Family, Value::Null));
    assert!(no_card(
        Trust::Family,
        json!("I looked at trips/porto; nothing covers it")
    ));
    assert!(!no_card(Trust::Friend, Value::Null));
    std::fs::write(card.join("task.md"), "---\nstatus: cancelled\n---\n").unwrap();
    assert!(no_card(Trust::Family, json!("trips/lisbon")));
}

/// A card in progress that a job can be part of.
fn lisbon(w: &World) {
    let card = w.root.join("desk/trips/lisbon");
    std::fs::create_dir_all(&card).unwrap();
    std::fs::write(card.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
}

/// On 2027-01-02 a follow-up ask handed off for a card was noted in its log only, so the card stood
/// 1,561st of 1,592 as one nobody had asked for.
#[test]
fn what_they_asked_goes_under_the_cards_asked_for_when_a_job_ends() {
    const LINE: &str = "\n- **2026-12-27 17:00 UTC, <their name>:** \"Compare the trams. And book one.\"\n  - [ ] ";
    const NEWS: &str = "[Scheduled Task: A job you handed off";
    let w = world(ScriptedModel::new(|_, request| {
        let prompt = newest_prompt(request);
        let ends = |how: &str| prompt.contains(how) && !prompt.contains(NEWS);
        match () {
            () if ends("Cut off") => Err(ModelError::Invalid("the tram site is down".into())),
            () if ends("Refuse") => Err(ModelError::Refused("cyber".into())),
            () => Ok(say("Tram A.")),
        }
    }));
    lisbon(&w);
    // How much of the news has the line. No job does: an open line has Desk start a worker on it.
    let told = |trust, change: Value| {
        let mut job = comparison();
        job["part_of"] = json!("trips/lisbon, getting about");
        job["words"] = json!("Compare the trams.\n\nAnd book one.");
        for (key, value) in change.as_object().unwrap() {
            job[key] = value.clone();
        }
        let before = w.model.prompts().len();
        let (text, is_error) = w.hand_off_as(trust, &job);
        assert!(!is_error, "{text}");
        w.settle_accepting("the ");
        if job["job"] == "Cut off" {
            // It is tried again first.
            for _ in 0..5 {
                w.clock.advance(30 * MINUTE);
                w.settle_accepting("the ");
            }
        }
        let prompts = w.model.prompts().split_off(before);
        let (news, jobs): (Vec<_>, Vec<_>) = prompts.into_iter().partition(|p| p.contains(NEWS));
        assert!(!news.is_empty() && !jobs.is_empty(), "{jobs:#?}\n{news:#?}");
        assert!(!jobs.iter().any(|p| p.contains(LINE)), "{jobs:#?}");
        news.iter().filter(|p| p.contains(LINE)).count()
    };
    assert_eq!(told(Trust::Family, json!({})), 1);
    assert_eq!(told(Trust::Family, json!({"tries": 2})), 1);
    // What a model refused isn't put to one again.
    assert_eq!(told(Trust::Family, json!({"job": "Refuse"})), 0);
    let news = w.model.prompts().pop().unwrap();
    let item = "\n- **2026-12-27 17:00 UTC, <their name>:** what they asked in job `handoff-";
    assert!(news.contains(item), "{news}");
    for (trust, change) in [
        (Trust::Friend, json!({})),
        (Trust::Family, json!({"part_of": "trips/porto"})),
        (Trust::Family, json!({"words": null, "answer_to": null})),
    ] {
        assert_eq!(told(trust, change.clone()), 0, "{change}");
    }
    // This model writes to nobody, so the news can come more than once.
    assert!(told(Trust::Family, json!({"job": "Cut off"})) > 0);
}

#[cfg(unix)]
#[test]
fn what_they_ask_of_a_coding_tool_later_goes_on_the_card_too() {
    let kit = Kit::new();
    lisbon(&kit.w);
    let mut job = kit.job();
    job["part_of"] = json!("trips/lisbon");
    job["words"] = json!("Compare the trams.");
    let id = kit.w.hand_off(&job).remove(0);
    let brief = kit.read(&id, "brief");
    assert!(!brief.contains("## Asked for"), "{brief}");
    let more = json!({"id": id, "say": "The metro too.", "words": "And the metro?"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(!is_error, "{text}");
    kit.shows(&id, &json!({"state": "stopped", "text": "Tram A."}));
    let news = kit.sent(1);
    for words in ["Compare the trams.", "And the metro?"] {
        let line = format!("\n- **2026-12-27 17:00 UTC, <their name>:** \"{words}\"\n  - [ ] ");
        assert!(news.contains(&line), "{news}");
    }
    // It goes on, so no worker should start on those beside it.
    let more = json!({"id": id, "say": "Trams B and C are missing."});
    let (text, _) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(text.contains("take it off while the job goes on"), "{text}");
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
fn a_question_whose_reminder_gave_up_is_asked_by_the_chats_next_turn() {
    let w = world(ScriptedModel::new(|_, request| {
        if newest_prompt(request).contains("A job you handed off") {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        Ok(if has_result(request) {
            say("The table is ready but for the year.")
        } else {
            call("ask", "hand_off", json!({"ask": "Which year?"}))
        })
    }));
    w.hand_off(&comparison());
    w.settle();
    let told = told_in_chat(&w.daemon, "Which year?");
    assert!(told.contains("don't ask them too"), "{told}");
    for _ in 0..3 {
        w.clock.advance(10 * MINUTE);
        w.settle();
    }
    let told = told_in_chat(&w.daemon, "otherwise ask them");
    assert!(told.contains("Which year?"), "{told}");
    assert_eq!(w.sent(), Vec::<String>::new());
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
    // Their time limits together are longer than the wait, and don't count for the next turn.
    let wait = json!({"command": "sleep 591", "timeout_ms": 600_000});
    let died = [
        Message::user_text("Compare the trams."),
        Message::assistant(vec![
            ContentBlock::tool_use("a", "shell", wait.clone()),
            ContentBlock::tool_use("b", "shell", wait),
        ]),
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

/// A job that waits: its first turn makes `tool`'s call and ends, and the turn told `news` is done.
fn waiter(tool: &'static str, input: Value, news: &'static str) -> Arc<ScriptedModel> {
    model(move |prompt, request| {
        Ok(match (prompt.contains(news), has_result(request)) {
            (true, _) => say("Merged."),
            (false, true) => say("Waiting for CI."),
            (false, false) => call("wait", tool, input.clone()),
        })
    })
}

/// A command that runs until the file `go` is made in `dir`, then does `then`.
#[cfg(unix)]
fn until_go(dir: &Path, then: &str) -> String {
    let go = dir.join("go");
    format!(
        "while [ ! -f '{}' ]; do sleep 0.1; done; {then}",
        go.display()
    )
}

#[cfg(unix)]
impl World {
    /// Lets the job end its first turn and checks that, long after, it only waits.
    fn waits(&self, id: &str, minutes: u64) {
        self.settle();
        for _ in 0..2 {
            assert_eq!(self.status(id), TASK_WATCHING);
            assert_eq!(
                self.sent(),
                Vec::<String>::new(),
                "it is neither over nor quiet"
            );
            self.clock.advance(minutes * MINUTE);
            self.settle();
        }
    }

    /// Lets the scheduler run until the asker is told the job is done.
    fn resumes(&self) -> Vec<String> {
        crate::patience::eventually(|| {
            self.settle();
            !self.sent().is_empty()
        });
        let sent = self.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains("Merged."), "{sent:#?}");
        let resumed = self.model.requests().into_iter();
        resumed
            .map(|r| newest_prompt(&r))
            .filter(|p| p.contains("This job was handed to you") && p.contains("woke you"))
            .collect()
    }
}

#[cfg(unix)]
#[test]
fn a_job_that_waits_for_its_watch_ends_its_turn_and_goes_on_when_it_fires() {
    let dir = tempfile::tempdir().unwrap();
    let watch = json!({"command": until_go(dir.path(), "echo CI green"), "wake_on": "exit"});
    let w = world(waiter("shell", watch, "CI green"));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 20);
    std::fs::write(dir.path().join("go"), "").unwrap();
    let resumed = w.resumes();
    assert!(resumed[0].contains("CI green"), "{resumed:#?}");
    let session = format!("scheduled:{id}");
    let history = w.arc().session_history_blob(&session).unwrap().unwrap();
    assert!(history.contains("Waiting for CI."), "in the same session");
}

/// Four queued `sleep 590` calls once kept a job from news that came with the first (#5307).
#[cfg(unix)]
#[test]
fn the_first_news_of_several_waits_reaches_the_job_while_the_others_still_run() {
    use ouro_core::{ModelEvent, StopReason};

    let dir = tempfile::tempdir().unwrap();
    let mut commands = vec!["sleep 590".to_string(); 3];
    commands.insert(0, until_go(dir.path(), "echo CI green"));
    let running = Arc::new(OnceLock::<Arc<Daemon>>::new());
    let seen = Arc::clone(&running);
    let w = world(model(move |prompt, request| {
        let step = |calls: Vec<Vec<ModelEvent>>| {
            let mut events: Vec<ModelEvent> = calls.into_iter().flatten().collect();
            events.retain(|e| !matches!(e, ModelEvent::Stop(_)));
            events.push(ModelEvent::Stop(StopReason::ToolUse));
            events
        };
        Ok(match (prompt.contains("CI green"), has_result(request)) {
            (false, false) => step(
                commands
                    .iter()
                    .enumerate()
                    .map(|(n, command)| {
                        let input = json!({"command": command, "wake_on": "exit"});
                        call(&format!("wait-{n}"), "shell", input)
                    })
                    .collect(),
            ),
            (false, true) => say("Waiting for CI."),
            (true, false) => {
                let tasks = seen.get().unwrap().arc_store().unwrap();
                let tasks = tasks.list_scheduled_tasks().unwrap();
                let left: Vec<_> = tasks
                    .iter()
                    .filter(|t| t.id.starts_with("watch-") && t.status == TASK_WATCHING)
                    .collect();
                assert_eq!(left.len(), 3, "the other waits still run: {tasks:#?}");
                step(
                    left.iter()
                        .map(|t| call(&t.id, "cancel_scheduled_task", json!({"id": t.id})))
                        .collect(),
                )
            }
            (true, true) => say("Merged."),
        })
    }));
    let _ = running.set(Arc::clone(&w.daemon));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 5);
    std::fs::write(dir.path().join("go"), "").unwrap();
    w.resumes();
    assert_eq!(w.status(&id), "completed");
    let turns = w.model.requests().len();
    w.clock.advance(60 * MINUTE);
    w.settle();
    assert_eq!(w.model.requests().len(), turns, "nothing wakes for nothing");
    assert_eq!(w.sent().len(), 1);
}

#[cfg(unix)]
#[test]
fn a_job_hears_that_the_watch_it_waits_for_expired() {
    let watch = json!({"command": "sleep 60", "wake_on": "exit", "expires_in_minutes": 60});
    let w = world(waiter("shell", watch, "it expired"));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 20);
    w.clock.advance(30 * MINUTE);
    w.resumes();
}

#[cfg(unix)]
#[test]
fn a_job_hears_that_the_watch_it_waits_for_died() {
    let dir = tempfile::tempdir().unwrap();
    let watch = json!({
        "command": until_go(dir.path(), "exit 3"), "wake_on": "line", "match": "^READY",
    });
    let w = world(waiter("shell", watch, "with code 3"));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 20);
    std::fs::write(dir.path().join("go"), "").unwrap();
    w.resumes();
}

/// The one watch there is, by its id.
#[cfg(unix)]
fn only_watch(w: &World) -> (String, ouro_arc::JobMonitor) {
    let mut watches = w.arc().list(ouro_arc::KIND_JOB_MONITORS).unwrap();
    assert_eq!(watches.len(), 1, "{watches:#?}");
    let watch = watches.remove(0);
    (watch.id, serde_json::from_value(watch.body).unwrap())
}

/// A job that watches the script `watch.sh` in `dir`, whose command ends with 143. Told that it can
/// restart the watch it does so, and it is done once it isn't told that, or the script is ready.
#[cfg(unix)]
fn restarter(dir: &Path, max_wakes: u32) -> Arc<ScriptedModel> {
    let watch = json!({
        "command": format!("cd '{}' && sh watch.sh", dir.display()), "wake_on": "line",
        "match": "^READY", "max_wakes": max_wakes, "expires_in_minutes": 600,
    });
    model(move |prompt, request| {
        if has_result(request) {
            return Ok(say("Waiting for CI."));
        }
        if !prompt.contains("with code 143") {
            return Ok(match prompt.contains("READY at last") {
                true => say("Merged."),
                false => call("wait", "shell", watch.clone()),
            });
        }
        let told = prompt.split_once("call `tune_watch` with id `");
        Ok(match told.and_then(|(_, rest)| rest.split_once('`')) {
            Some((id, _)) => {
                let input = json!({"id": id, "status": "restart"});
                call("again", "tune_watch", input)
            }
            None => say("Merged."),
        })
    })
}

/// #6185: the watch was already over when the job's turn was told to restart it.
#[cfg(unix)]
#[test]
fn a_job_restarts_its_ended_watch_as_its_wake_says() {
    for (daemon_restarts, by_sub_agent) in [(false, false), (true, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("watch.sh");
        std::fs::write(&script, until_go(dir.path(), "exit 143")).unwrap();
        let mut w = world(restarter(dir.path(), 2));
        let id = w.hand_off(&comparison()).remove(0);
        w.waits(&id, 20);
        let (watch, before) = only_watch(&w);
        if by_sub_agent {
            // Its wakes are the job's too.
            let arc = w.arc();
            let saved = arc.get_record(KIND_SCHEDULED_TASKS, &watch);
            let mut task = saved.unwrap().unwrap();
            task.body["created_by_session"] = json!(format!("scheduled:{id}/sub-1"));
            arc.cas_update(KIND_SCHEDULED_TASKS, &watch, task.generation, &task.body)
                .unwrap();
        }
        std::fs::write(dir.path().join("go"), "").unwrap();
        // Given to the job, whose turn hasn't begun.
        let turns = w.model.requests().len();
        crate::patience::until("the job is given the wake", || {
            w.clock.advance(1_000);
            w.scheduler.tick();
            w.status(&watch) == "completed"
        });
        assert_eq!(w.model.requests().len(), turns);
        std::fs::write(&script, "echo READY at last; sleep 60").unwrap();
        if daemon_restarts {
            w.teams.take().unwrap().close(&w.daemon);
            (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
            w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
        }
        let mut resumed = w.resumes();
        resumed.dedup();
        assert_eq!(resumed.len(), 2, "{resumed:#?}");
        assert!(resumed[0].contains("1 of 2 wakes used"), "{resumed:#?}");
        let (same, after) = only_watch(&w);
        assert_eq!(same, watch);
        assert_ne!(after.job_id, before.job_id);
        // That it is over again doesn't keep the job.
        assert_eq!((after.wakes, after.max_wakes, after.done), (2, 2, true));
        assert_eq!(after.expires_at_ms, before.expires_at_ms);

        // Nor does another session open the job again once it is over.
        let restart = json!({"id": watch, "status": "restart", "max_wakes": 9});
        let (text, is_error) = w.tool(Trust::Family, "tune_watch", &restart);
        assert!(is_error && text.contains("has ended"), "{text}");
        assert_eq!(w.status(&id), "completed");
    }
}

#[cfg(unix)]
#[test]
fn a_job_is_not_told_to_restart_a_watch_that_used_its_last_wake() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("watch.sh"),
        until_go(dir.path(), "exit 143"),
    )
    .unwrap();
    let w = world(restarter(dir.path(), 1));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 20);
    std::fs::write(dir.path().join("go"), "").unwrap();
    let resumed = w.resumes();
    assert_eq!(resumed.len(), 1, "{resumed:#?}");
    assert!(!resumed[0].contains("`tune_watch`"), "{resumed:#?}");
    assert!(only_watch(&w).1.done);
}

#[cfg(unix)]
#[test]
fn a_job_that_waits_for_its_one_time_task_goes_on_when_it_is_due() {
    let task = json!({"title": "Check CI", "prompt": "Look at the checks.", "in_minutes": 60});
    let w = world(waiter("schedule_task", task, "Look at the checks."));
    let id = w.hand_off(&comparison()).remove(0);
    w.waits(&id, 20);
    w.clock.advance(30 * MINUTE);
    let resumed = w.resumes();
    assert!(resumed[0].contains("Check CI"), "{resumed:#?}");
}

/// What the tool call in the job's first turn was answered.
fn answered_in_job(w: &World) -> String {
    w.hand_off(&comparison());
    w.settle();
    let requests = w.model.requests();
    let request = requests.iter().find(|r| has_result(r)).unwrap();
    serde_json::to_string(&request.messages).unwrap()
}

#[test]
fn a_job_is_told_whom_each_thing_it_schedules_will_wake() {
    let task = |more: Value| {
        let mut task = json!({"title": "Issue 7", "prompt": "Fix issue 7."});
        let fields = task.as_object_mut().unwrap();
        fields.extend(more.as_object().unwrap().clone());
        task
    };
    let chat =
        json!({"in_minutes": 5, "target_sense": "teams", "target_conversation_id": "conv-nora"});
    for (input, wakes) in [
        (json!({"in_minutes": 5}), "this handed-off job (`handoff-"),
        (
            json!({"on_event": "issue 7"}),
            "this handed-off job (`handoff-",
        ),
        (
            json!({"on_event": "issue 7", "max_wakes": 3}),
            "this handed-off job (`handoff-",
        ),
        (
            json!({"every_minutes": 5}),
            "a turn of its own, in session `scheduled:task-",
        ),
        (chat, "a turn of its own, in session `scheduled:task-"),
    ] {
        let w = world(waiter(
            "schedule_task",
            task(input.clone()),
            "nothing says this",
        ));
        let answer = answered_in_job(&w);
        assert!(answer.contains(wakes), "{input}: {answer}");
        let own = wakes.starts_with("this");
        assert_eq!(
            answer.contains("starts no separate work"),
            own,
            "{input}: {answer}"
        );
        if input.get("target_sense").is_some() {
            assert!(answer.contains("conv-nora"), "{answer}");
            assert!(answer.contains("teams"), "{answer}");
        }
    }
}

#[test]
fn a_chat_is_told_that_its_task_runs_on_its_own_and_reaches_nobody_by_itself() {
    let w = world(model(|_, _| Ok(say("unused"))));
    let task = json!({"title": "Look", "prompt": "Look.", "in_minutes": 5});
    let (text, is_error) = w.tool(Trust::Family, "schedule_task", &task);
    assert!(!is_error, "{text}");
    let made: Value = serde_json::from_str(&text).unwrap();
    let (wakes, id) = (
        made["wakes"].as_str().unwrap(),
        made["task"]["id"].as_str().unwrap(),
    );
    assert!(
        wakes.contains(&format!("a turn of its own, in session `scheduled:{id}`")),
        "{wakes}"
    );
    assert!(wakes.contains("reaches nobody"), "{wakes}");
}

#[test]
fn a_job_that_hands_off_another_hears_that_nothing_started_and_what_to_do() {
    let w = world(waiter("hand_off", comparison(), "nothing says this"));
    let answer = answered_in_job(&w);
    assert!(answer.contains("nothing was started"), "{answer}");
    assert!(
        answer.contains("List separate work in your result"),
        "{answer}"
    );
    assert!(answer.contains("Use a sub-agent"), "{answer}");
    assert!(answer.contains("not started"), "{answer}");
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let jobs = tasks
        .iter()
        .filter(|t| t.id.starts_with("handoff-"))
        .count();
    assert_eq!(jobs, 1);
}

#[cfg(unix)]
#[test]
fn a_friends_job_waits_for_its_one_time_task_too() {
    let task = json!({"title": "Check CI", "prompt": "Look at the checks.", "in_minutes": 60});
    let w = world(waiter("schedule_task", task, "Look at the checks."));
    let (made, is_error) = w.hand_off_as(Trust::Friend, &comparison());
    assert!(!is_error, "{made}");
    let made: Value = serde_json::from_str(&made).unwrap();
    let id = made["handed_off"][0].as_str().unwrap();
    w.settle();
    assert_eq!(w.status(id), TASK_WATCHING);
    w.clock.advance(61 * MINUTE);
    w.settle();
    let requests = w.model.requests();
    let resumed = requests
        .iter()
        .map(newest_prompt)
        .find(|p| p.contains("This job was handed to you") && p.contains("Look at the checks."));
    assert!(resumed.is_some(), "it goes on in the job");
}

/// What each list says that the job's task "Look" wakes, to a turn of the chat with `trust`: the
/// task list, its whole entry, and the alarms related to one more about the same issue.
#[cfg(unix)]
fn said_to_wake(w: &World, trust: Trust) -> [Value; 3] {
    let list = |input: Value| {
        let (text, is_error) = w.tool(trust, "list_scheduled_tasks", &input);
        assert!(!is_error, "{text}");
        let listed: Value = serde_json::from_str(&text).unwrap();
        let tasks = listed["scheduled_tasks"].as_array().unwrap();
        tasks.iter().find(|t| t["title"] == "Look").unwrap().clone()
    };
    let brief = list(json!({}));
    let whole = list(json!({"id": brief["id"]}));
    let mut said = [brief["wakes"].clone(), whole["wakes"].clone(), Value::Null];
    if trust >= Trust::Friend {
        let more = json!({"title": "More", "prompt": "boats/dock#7", "in_minutes": 600});
        let (text, _) = w.tool(trust, "schedule_task", &more);
        let set: Value = serde_json::from_str(&text).unwrap();
        let related = set["related_alarms"].as_array().unwrap();
        let task = related.iter().find(|t| t["id"] == brief["id"]).unwrap();
        said[2] = task["wakes"].clone();
    }
    said
}

#[cfg(unix)]
#[test]
fn a_task_that_only_wakes_its_job_says_so_in_every_list() {
    let once = json!({"title": "Look", "prompt": "Fix boats/dock#7.", "in_minutes": 60});
    let w = world(waiter("schedule_task", once.clone(), "nothing says this"));
    w.arc().set_machine("mini").unwrap();
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let job = format!("only handed-off job `{id}`, which goes on");
    for said in said_to_wake(&w, Trust::Family) {
        assert!(said.as_str().is_some_and(|s| s.contains(&job)), "{said}");
    }
    // Another machine has the tasks and no record of the job.
    let arc = w.arc();
    arc.set_machine("laptop").unwrap();
    let kind = ouro_arc::KIND_HAND_OFFS;
    let record = arc.get_record(kind, &id).unwrap().unwrap();
    arc.delete_record(kind, &id, record.generation).unwrap();
    for said in said_to_wake(&w, Trust::Family) {
        assert!(said.as_str().is_some_and(|s| s.contains(&job)), "{said}");
    }
    arc.cancel_scheduled_task(&id).unwrap();
    let nobody = format!("nobody: handed-off job `{id}` was cancelled");
    for said in said_to_wake(&w, Trust::Family) {
        assert!(said.as_str().is_some_and(|s| s.contains(&nobody)), "{said}");
    }

    let mut repeats = once.clone();
    repeats["in_minutes"] = Value::Null;
    repeats["every_minutes"] = json!(60);
    let mut reports = once;
    reports["target_sense"] = json!("teams");
    reports["target_conversation_id"] = json!("conv-nora");
    for input in [repeats, reports] {
        let w = world(waiter("schedule_task", input, "nothing says this"));
        w.hand_off(&comparison());
        w.settle();
        assert_eq!(
            said_to_wake(&w, Trust::Family),
            [Value::Null, Value::Null, Value::Null],
            "it runs a turn of its own"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_task_whose_job_stopped_early_is_not_said_to_wake_it() {
    let once = json!({"title": "Look", "prompt": "Fix boats/dock#7.", "in_minutes": 600});
    let w = world(model(move |_, request| {
        if has_result(request) {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        Ok(call("wait", "schedule_task", once.clone()))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    for _ in 0..5 {
        w.settle();
        w.clock.advance(30 * MINUTE);
    }
    assert_eq!(w.status(&id), "failed");
    let none = [Value::Null, Value::Null, Value::Null];
    assert_eq!(said_to_wake(&w, Trust::Family), none);
}

#[cfg(unix)]
#[test]
fn a_guest_is_told_which_job_a_task_wakes_only_when_it_may_see_the_job() {
    let once = json!({"title": "Look", "prompt": "Fix boats/dock#7.", "in_minutes": 60});
    let w = world(waiter("schedule_task", once, "nothing says this"));
    w.arc().set_machine("mini").unwrap();
    let (made, is_error) = w.hand_off_as(Trust::Friend, &comparison());
    assert!(!is_error, "{made}");
    let made: Value = serde_json::from_str(&made).unwrap();
    let id = made["handed_off"][0].as_str().unwrap();
    w.settle();
    for said in said_to_wake(&w, Trust::Friend) {
        assert!(said.as_str().is_some_and(|s| s.contains(id)), "{said}");
    }
    for said in &said_to_wake(&w, Trust::Acquaintance)[..2] {
        let said = said.as_str().unwrap();
        assert!(said.starts_with("only the handed-off job that set it"));
        assert!(!said.contains("handoff-"), "{said}");
    }
    // A copied database has the job's record, and a guest's task doesn't name the job's session.
    w.arc().set_machine("laptop").unwrap();
    for said in said_to_wake(&w, Trust::Family) {
        assert!(said.as_str().is_some_and(|s| s.contains(id)), "{said}");
    }
}

#[cfg(unix)]
#[test]
fn a_job_with_a_task_that_repeats_is_over_when_its_turn_ends() {
    let task = json!({"title": "Check CI", "prompt": "Look.", "every_minutes": 60});
    let w = world(waiter("schedule_task", task, "nothing says this"));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Waiting for CI."), "{sent:#?}");
    assert_eq!(w.status(&id), "completed");
}

#[cfg(unix)]
#[test]
fn a_job_whose_watch_is_cancelled_while_it_waits_is_over() {
    let watch = json!({"command": "sleep 60", "wake_on": "exit"});
    let w = world(waiter("shell", watch, "nothing says this"));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    assert_eq!(w.status(&id), TASK_WATCHING);
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let watch = tasks.iter().find(|t| t.id.starts_with("watch-")).unwrap();
    let (text, is_error) = w.tool(
        Trust::Family,
        "cancel_scheduled_task",
        &json!({"id": watch.id}),
    );
    assert!(!is_error, "{text}");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Waiting for CI."), "{sent:#?}");
    assert_eq!(w.status(&id), "completed");
}

#[cfg(unix)]
#[test]
fn cancelling_a_job_that_waits_cancels_what_it_waits_for() {
    let watch = json!({"command": "sleep 60", "wake_on": "exit", "expires_in_minutes": 60});
    let task = json!({"title": "Check CI", "prompt": "Look.", "in_minutes": 60});
    for (tool, input) in [("shell", watch), ("schedule_task", task)] {
        let w = world(waiter(tool, input, "nothing says this"));
        let id = w.hand_off(&comparison()).remove(0);
        w.settle();
        assert_eq!(w.status(&id), TASK_WATCHING);
        let turns = w.model.requests().len();
        let (text, is_error) = w.tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}));
        assert!(!is_error, "{text}");
        w.settle();
        let left = w.arc().list_scheduled_tasks().unwrap();
        assert!(left.iter().all(|t| t.status == "cancelled"), "{left:#?}");
        w.clock.advance(61 * MINUTE);
        w.settle();
        assert_eq!(w.model.requests().len(), turns, "{tool}: nothing goes on");
        assert_eq!(w.sent(), Vec::<String>::new());
    }
}

#[cfg(unix)]
#[test]
fn nothing_a_job_sets_up_after_it_was_cancelled_goes_on() {
    let watch = json!({"command": "sleep 60", "wake_on": "exit", "expires_in_minutes": 60});
    let task = json!({"title": "Check CI", "prompt": "Look.", "in_minutes": 60});
    for (tool, input) in [("shell", watch), ("schedule_task", task)] {
        let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>, String)>::new());
        let seen = Arc::clone(&running);
        let w = world(model(move |_, request| {
            if has_result(request) {
                return Ok(say("Waiting for CI."));
            }
            let (daemon, clock, id) = seen.get().unwrap();
            let arc = daemon.arc_store().unwrap();
            arc.cancel_scheduled_task(id).unwrap();
            let found = scan(daemon, clock.now_ms());
            assert!(found.errors.is_empty(), "{:?}", found.errors);
            Ok(call("wait", tool, input.clone()))
        }));
        let id = w.hand_off(&comparison()).remove(0);
        let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock), id.clone()));
        w.settle();
        let tasks = w.arc().list_scheduled_tasks().unwrap();
        // The call is skipped, or what it made in the same moment is cancelled.
        let live = tasks.iter().find(|t| t.status != "cancelled");
        assert!(live.is_none(), "{tool}: {live:#?}");
    }
}

#[cfg(unix)]
#[test]
fn a_job_still_at_work_reads_at_its_next_step_that_its_task_is_due() {
    const WOKE: &str = "what this job waited for woke it";
    let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>)>::new());
    let seen = Arc::clone(&running);
    let w = world(model(move |_, request| {
        Ok(
            if request.messages.iter().any(|m| m.text().contains(WOKE)) {
                say("Merged.")
            } else if !has_result(request) {
                let task = json!({"title": "Check CI", "prompt": "Look.", "in_minutes": 1});
                call("set", "schedule_task", task)
            } else {
                // It comes due while this turn goes on.
                let (daemon, clock) = seen.get().unwrap();
                clock.advance(2 * MINUTE);
                let idle = model(|_, _| Ok(say("A turn of its own.")));
                let config = SchedulerConfig::default();
                BackgroundScheduler::new(Arc::clone(daemon), idle, config).tick();
                call("on", "shell", json!({"command": "true"}))
            },
        )
    }));
    let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock)));
    w.hand_off(&comparison());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Merged."), "{sent:#?}");
    // Three steps of the job and two of the turn that tells of it: none for a turn of the task's.
    assert_eq!(w.model.requests().len(), 5);
}

/// Runs a job whose one step makes `limits.len()` shell calls with those time limits, and looks at
/// it after each of `minutes` more. Says how many times the chat was woken at each look.
#[cfg(unix)]
fn looks_at_a_step(limits: &[Option<u64>], minutes: &[u64]) -> Vec<usize> {
    let dir = tempfile::tempdir().unwrap();
    let command = until_go(dir.path(), "true");
    let calls: Vec<Value> = limits
        .iter()
        .map(|limit| match limit {
            Some(ms) => json!({"command": command, "timeout_ms": ms}),
            None => json!({"command": command}),
        })
        .collect();
    let w = world(model(move |_, request| {
        if has_result(request) {
            return Ok(say("Done."));
        }
        let mut events = Vec::new();
        for (n, input) in calls.iter().enumerate() {
            let mut one = call(&format!("run-{n}"), "shell", input.clone());
            one.truncate(1);
            events.append(&mut one);
        }
        events.extend(call("x", "shell", json!({})).into_iter().skip(1));
        Ok(events)
    }));
    let id = w.hand_off(&comparison()).remove(0);
    let session = format!("scheduled:{id}");
    std::thread::scope(|threads| {
        let job = threads.spawn(|| w.settle());
        let arc = w.arc();
        let began = std::time::Instant::now();
        while !arc
            .session_history_blob(&session)
            .unwrap()
            .is_some_and(|h| h.contains("run-0"))
        {
            assert!(began.elapsed().as_secs() < 20, "the step never began");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // The first look sees the step, which is when it begins to stand still.
        w.clock.advance(1_000);
        scan(&w.daemon, w.clock.now_ms());
        let woken = minutes
            .iter()
            .map(|more| {
                w.clock.advance(more * MINUTE);
                let found = scan(&w.daemon, w.clock.now_ms());
                assert!(found.errors.is_empty(), "{:?}", found.errors);
                found.fired.len()
            })
            .collect();
        std::fs::write(dir.path().join("go"), "").unwrap();
        job.join().unwrap();
        woken
    })
}

#[cfg(unix)]
#[test]
fn a_step_is_not_quiet_until_the_time_limits_of_its_commands_have_passed() {
    let ten = Some(600_000);
    // 20 minutes of limits: nothing at 16 or 19, one wake at 21.
    assert_eq!(looks_at_a_step(&[ten, ten], &[16, 3, 2]), [0, 0, 1]);
}

#[cfg(unix)]
#[test]
fn a_step_past_its_time_limits_is_quiet_after_15_minutes_as_before() {
    // The default limit and a short one are long past by then.
    assert_eq!(looks_at_a_step(&[None, Some(1_000)], &[14, 2]), [0, 1]);
}

#[test]
fn a_jobs_question_shows_other_sessions_no_links_key() {
    let ask = format!("May I send Sam {LINK}?");
    let asks = ask.clone();
    let w = world(model(move |_, request| {
        Ok(if has_result(request) {
            say("Waiting.")
        } else {
            call("ask", "hand_off", json!({"ask": asks}))
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    assert!(w.sent()[0].contains(&ask), "{:#?}", w.sent());
    let (own, _) = w.tool(Trust::Family, "list_scheduled_tasks", &json!({}));
    assert!(own.contains(&ask), "{own}");
    // Another session reads the list as the asker of a job nobody in it made.
    let arc = w.arc();
    let rec = arc.get_scheduled_task(&id).unwrap().unwrap();
    let mut task = rec.body;
    task.created_by_session = Some("cli:other".into());
    let body = serde_json::to_value(&task).unwrap();
    arc.cas_update(ouro_arc::KIND_SCHEDULED_TASKS, &id, rec.generation, &body)
        .unwrap();
    let (other, _) = w.tool(Trust::Family, "list_scheduled_tasks", &json!({}));
    let listed: Value = serde_json::from_str(&other).unwrap();
    let tasks = listed["scheduled_tasks"].as_array().unwrap();
    let job = tasks.iter().find(|t| t["id"] == json!(id)).unwrap();
    let shown = "May I send Sam https://plans.example/s/[REDACTED:link-key]?";
    assert_eq!(job["asks"], shown, "{other}");
    assert!(listed["hidden"].is_string(), "{other}");
}

#[test]
fn a_quiet_jobs_own_notes_show_no_links_key_and_its_result_does() {
    let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>)>::new());
    let seen = Arc::clone(&running);
    let w = world(model(move |_, request| {
        if !has_result(request) {
            let mut step = call("look", "list_scheduled_tasks", json!({}));
            let note = say(&format!("Found {LINK} so far.")).remove(0);
            step.insert(0, note);
            return Ok(step);
        }
        let (daemon, clock) = seen.get().unwrap();
        for minutes in [1, 16] {
            clock.advance(minutes * MINUTE);
            scan(daemon, clock.now_ms());
        }
        Ok(say(&format!("The plan: {OTHER_LINK}")))
    }));
    let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock)));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let sent = w.sent();
    // It has written more since, and what was quoted is still what the chat finds.
    let kept = w.wrote(&id);
    assert_eq!(kept.as_array().unwrap().len(), 1, "{kept}");
    let whole = format!("Found {LINK} so far.");
    assert!(kept[0].as_str().unwrap().ends_with(&whole), "{kept}");
    let quiet = sent.iter().find(|t| t.contains("gone quiet")).unwrap();
    let shown = "Found https://plans.example/s/[REDACTED:link-key] so far.";
    assert!(quiet.contains(shown) && !quiet.contains(LINK), "{quiet}");
    assert!(quiet.contains("whole in `wrote`"), "{quiet}");
    let result = format!("The plan: {OTHER_LINK}");
    assert!(sent.iter().any(|t| t.contains(&result)), "{sent:#?}");
    // A copied database on another machine has the job as it was, so it doesn't answer for it.
    w.arc().set_machine("mini").unwrap();
    w.arc().set_machine("laptop").unwrap();
    let there = w.wrote(&id);
    assert!(there.as_str().unwrap().contains("own `machine`"), "{there}");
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
    let mut news = heard.iter().filter(|t| t.contains("Tram A it is."));
    // It comes with the time it is now.
    let told = news.next().unwrap();
    assert!(told.contains("time_utc: 2026-12-27T17:00:03Z"), "{told}");
    assert_eq!(news.count(), 0, "{heard:#?}");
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

/// Older versions told the agent to put `Promise-Step` lines in a job. They are ordinary text now.
#[test]
fn a_job_with_an_older_versions_promise_step_line_runs_and_reports_as_any_other() {
    let w = world(model(|_, _| Ok(say("Tram A is cheaper."))));
    let ask = json!({"status": "asked", "words": "Compare the trams and book one",
        "steps": [{"step": "compare fares", "done": null}, {"step": "book seats", "done": null}],
        "createdAt": "2026-12-27T16:59:00Z", "origin": {"friendId": "friend-nora"}});
    w.arc().put_record(KIND_OBLIGATIONS, "trams", &ask).unwrap();
    let mut job = comparison();
    job["job"] = json!("Promise-Step: trams#1\nCompare the fares.");
    w.hand_off(&job);
    w.settle();
    let requests = serde_json::to_string(
        &w.model
            .requests()
            .iter()
            .map(|r| r.messages.clone())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(
        requests.contains("Promise-Step: trams#1\\nCompare the fares."),
        "{requests}"
    );
    assert!(
        requests.contains("Tram A is cheaper."),
        "the chat never heard: {requests}"
    );
    let after = w.arc().get_record(KIND_OBLIGATIONS, "trams").unwrap();
    assert_eq!(after.unwrap().body, ask);
}

#[test]
fn a_card_whose_job_waits_for_an_answer_is_not_called_idle() {
    let w = world(model(|prompt, request| {
        Ok(if has_result(request) || prompt.contains("What is open?") {
            say("Looked.")
        } else {
            call("ask", "hand_off", json!({"ask": "Which year?"}))
        })
    }));
    for card in ["trips/tram", "trips/boat"] {
        let at = w.root.join("desk").join(card);
        std::fs::create_dir_all(&at).unwrap();
        std::fs::write(at.join("task.md"), "---\nstatus: processing\n---\n").unwrap();
    }
    let mut job = comparison();
    job["job"] = json!("Card trips/tram: compare the fares.");
    let id = w.hand_off(&job).remove(0);
    w.settle();
    assert_eq!(w.status(&id), TASK_WATCHING);
    let mut req = TurnRequest::new("cli:board", "What is open?");
    req.trust = Trust::Family;
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&req, model).unwrap();
    let request = w.model.requests().pop().unwrap();
    let texts: Vec<String> = request.messages.iter().map(|m| m.text()).collect();
    let seen = texts.join("\n");
    // The boat's card alone.
    assert!(seen.contains("1 idle cards ("), "{seen}");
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
fn a_new_stretch_without_a_reply_does_not_report_the_previous_stretchs_answer() {
    let w = world(model(|_, _| Ok(say("The old comparison is complete."))));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.say(&id, "Compare tram C too.");
    std::fs::write(
        w.root.join("hooks.json"),
        r#"{"hooks":[{"event":"turnStart","action":{"decision":"block","reason":"paused"}}]}"#,
    )
    .unwrap();
    w.settle();
    std::fs::remove_file(w.root.join("hooks.json")).unwrap();
    w.clock.advance(MINUTE);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("It stopped early"), "{}", sent[1]);
    assert!(!sent[1].contains("It finished"), "{}", sent[1]);
    assert!(!sent[1].contains("The old comparison"), "{}", sent[1]);
}

#[test]
fn recovery_of_an_older_blank_completion_does_not_promote_progress_to_a_result() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let w = world(model(move |_, _| {
        Ok(if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            progress_with_a_side_effect()
        } else {
            say("")
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle_accepting("the model gave no result");
    let arc = w.arc();
    // An older build settled the task without keeping its terminal outcome.
    let rec = arc.get_scheduled_task(&id).unwrap().unwrap();
    let mut task = rec.body;
    task.status = "completed".into();
    arc.cas_update(
        ouro_arc::KIND_SCHEDULED_TASKS,
        &id,
        rec.generation,
        &serde_json::to_value(task).unwrap(),
    )
    .unwrap();
    let rec = arc
        .get_record(ouro_arc::KIND_HAND_OFFS, &id)
        .unwrap()
        .unwrap();
    let mut body = rec.body;
    body.as_object_mut().unwrap().remove("ended");
    body["done"] = json!(false);
    arc.cas_update(ouro_arc::KIND_HAND_OFFS, &id, rec.generation, &body)
        .unwrap();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("no result"), "{}", sent[1]);
    assert!(!sent[1].contains("It finished"), "{}", sent[1]);
    assert!(
        sent[1].contains("The last thing it wrote:\nTram A is done; B is next."),
        "{}",
        sent[1]
    );
    assert_eq!(follow_ups(&w), 1);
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

pub(crate) struct Reserve;

impl ouro_core::ToolExecutor for Reserve {
    fn descriptors(&self) -> Vec<ouro_core::ToolDescriptor> {
        vec![
            ouro_core::ToolDescriptor::new("reserve", "Reserve a seat", json!({"type": "object"}))
                .with_effect(ouro_core::Effect::Consequential, true)
                .in_chat(),
        ]
    }

    fn execute(
        &self,
        _: &ouro_core::ToolCall,
        ctx: &ouro_core::ToolContext,
    ) -> ouro_core::ToolOutcome {
        assert!(ctx.approved);
        ouro_core::ToolOutcome::ok("reserved")
    }
}

fn approval_world(m: Arc<ScriptedModel>) -> World {
    let mut w = world(m);
    w.teams.take().unwrap().close(&w.daemon);
    w.daemon = Arc::new(
        Daemon::open(&w.root)
            .unwrap()
            .with_clock(w.clock.clone())
            .with_extra_tools(Arc::new(Reserve)),
    );
    w.scheduler = BackgroundScheduler::new(
        w.daemon.clone(),
        w.model.clone(),
        SchedulerConfig::default(),
    );
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
    w
}

fn decide(w: &World, id: &str, approved: bool) -> ouro_daemon::TurnReport {
    use ouro_core::policy::ApprovalAnswer;

    let approvals = w.arc().list_approvals(None).unwrap();
    assert_eq!(approvals.len(), 1);
    let approval = &approvals[0];
    assert_eq!(approval.session_id, format!("scheduled:{id}"));
    let answer = ApprovalAnswer {
        checkpoint_id: approval.id.clone(),
        digest: approval.digest.clone(),
        approved,
        actor_trust: Trust::Family,
    };
    w.daemon
        .decide_approval(&answer, None, LaneName::Inner, w.model.as_ref())
        .unwrap()
}

#[test]
fn an_approved_job_reports_its_real_end_after_the_wait_was_reported() {
    let w = approval_world(model(|_, request| {
        if has_result(request) {
            Ok(say("The table is booked."))
        } else {
            Ok(call("reserve", "reserve", json!({})))
        }
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("waits for approval"), "{}", sent[0]);
    let resumed = decide(&w, &id, true);
    assert_eq!(resumed.status, "completed");
    assert_eq!(resumed.text, "The table is booked.");
    w.settle();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("The table is booked."), "{}", sent[1]);
}

#[test]
fn a_refused_job_reports_its_real_end_after_the_wait_was_reported() {
    let w = approval_world(model(|_, request| {
        if has_result(request) {
            Ok(say("No table was booked."))
        } else {
            Ok(call("reserve", "reserve", json!({})))
        }
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("waits for approval"), "{}", sent[0]);
    let resumed = decide(&w, &id, false);
    assert_eq!(resumed.status, "completed");
    assert_eq!(resumed.text, "No table was booked.");
    w.settle();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("No table was booked."), "{}", sent[1]);
}

#[test]
fn an_approval_finished_before_the_scheduler_settles_keeps_its_result() {
    for refused in [false, true] {
        let replies = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&replies);
        let mut w = approval_world(model(move |_, request| {
            if has_result(request) {
                counted.fetch_add(1, Ordering::SeqCst);
                match refused {
                    true => Err(ModelError::Refused("cyber".into())),
                    false => Ok(say("The table is booked.")),
                }
            } else {
                Ok(call("reserve", "reserve", json!({})))
            }
        }));
        let id = w.hand_off(&comparison()).remove(0);
        w.settle();
        let store = w.arc();
        let task = store.get_scheduled_task(&id).unwrap().unwrap();
        let settled = serde_json::to_value(&task.body).unwrap();
        let mut running = settled.clone();
        running["status"] = json!("running");
        store
            .cas_update(KIND_SCHEDULED_TASKS, &id, task.generation, &running)
            .unwrap();
        let result = decide(&w, &id, true);
        let job = store.get_record(KIND_HAND_OFFS, &id).unwrap().unwrap();
        let end = match refused {
            true => {
                assert_eq!(result.status, "refused");
                assert_eq!(job.body["ended"]["refused"], true);
                "the model refused its turn"
            }
            false => {
                assert_eq!(result.text, "The table is booked.");
                assert_eq!(job.body["ended"]["text"], "The table is booked.");
                "It finished, and says:\nThe table is booked."
            }
        };
        let task = store.get_scheduled_task(&id).unwrap().unwrap();
        store
            .cas_update(KIND_SCHEDULED_TASKS, &id, task.generation, &settled)
            .unwrap();
        w.teams.take().unwrap().close(&w.daemon);
        (w.daemon, w.scheduler) =
            open_with_tool(&w.root, &w.clock, &w.model, Some(Arc::new(Reserve)));
        w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
        w.settle();
        w.settle();
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains(end), "{sent:#?}");
        assert_eq!(
            replies.load(Ordering::SeqCst),
            1,
            "the finished turn was run again"
        );
        let history = store
            .session_history_blob(&format!("scheduled:{id}"))
            .unwrap()
            .unwrap();
        assert_eq!(history.matches("\"reserved\"").count(), 1, "{history}");
    }
}

#[test]
fn a_job_refused_after_a_yes_is_not_put_to_a_model_again() {
    let refusals = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&refusals);
    let w = approval_world(model(move |_, request| {
        if has_result(request) {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(ModelError::Refused(
                ouro_core::Refusal::from("cyber").saying("Whose table is this?"),
            ))
        } else {
            Ok(call("reserve", "reserve", json!({})))
        }
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.say(&id, "Mind the night fares.");
    assert_eq!(decide(&w, &id, true).status, "refused");
    w.settle();
    w.clock.advance(60 * MINUTE);
    w.settle();
    assert_eq!(refusals.load(Ordering::SeqCst), 1, "it started again");
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    for part in [
        "the model refused its turn",
        "its category `cyber`",
        "in its own words: “Whose table is this?”",
        "Finished in that turn: `reserve` (1).",
        "What it was told and didn't act on (1) is kept",
    ] {
        assert!(sent[1].contains(part), "{part}: {}", sent[1]);
    }
    // The lines of the chat it shows are the chat's own.
    let own = sent[1].lines().filter(|line| !line.starts_with("- "));
    let own = own.collect::<Vec<_>>().join("\n");
    assert!(!own.contains("Compare tram A"), "{own}");
}

#[test]
fn a_job_nobody_answers_in_time_is_told_of_as_stopped() {
    let w = approval_world(model(|_, _| Ok(call("reserve", "reserve", json!({})))));
    w.hand_off(&comparison());
    w.settle();
    for part in ["waits for approval to run `reserve`", "ouro-v2 approvals"] {
        assert!(w.sent()[0].contains(part), "{part}: {}", w.sent()[0]);
    }
    w.clock.advance(16 * MINUTE);
    w.settle();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    for part in ["It stopped early: the time for a yes ran out", "could run"] {
        assert!(sent[1].contains(part), "{part}: {}", sent[1]);
    }
}

/// Each thing it needs a yes for is told of, and none of them as its end.
#[test]
fn a_job_that_needs_a_second_yes_says_so_and_then_how_it_ends() {
    let w = approval_world(model(|_, request| {
        let results = request.messages.iter().flat_map(|m| &m.content);
        let results = results.filter(|b| matches!(b, ouro_core::ContentBlock::ToolResult { .. }));
        Ok(match results.count() {
            0 => call("first", "reserve", json!({"seat": 1})),
            1 => call("second", "reserve", json!({"seat": 2})),
            _ => say("Both seats are booked."),
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    assert_eq!(decide(&w, &id, true).status, "awaiting_approval");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    for told in &sent {
        assert!(told.contains("waits for approval"), "{told}");
    }
    assert_eq!(decide(&w, &id, true).text, "Both seats are booked.");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 3, "{sent:#?}");
    assert!(sent[2].contains("It finished, and says:\nBoth seats are booked."));
}

#[test]
fn an_approved_try_keeps_its_result_while_another_try_waits() {
    let w = approval_world(model(|prompt, request| {
        if request
            .messages
            .iter()
            .any(|message| message.text().contains("This is try 1 of 2"))
        {
            if has_result(request) {
                Ok(say("First table booked."))
            } else {
                Ok(call("reserve", "reserve", json!({})))
            }
        } else if prompt.contains("word 1)\nFriday") {
            Ok(say("Second table checked."))
        } else if has_result(request) {
            Ok(say("Waiting for the day."))
        } else {
            Ok(call("ask", "hand_off", json!({"ask": "Which day?"})))
        }
    }));
    let mut job = comparison();
    job["tries"] = json!(2);
    let ids = w.hand_off(&job);
    w.settle();
    assert!(w.sent().iter().any(|text| text.contains("Which day?")));
    let resumed = decide(&w, &ids[0], true);
    assert_eq!(resumed.status, "completed");
    assert_eq!(resumed.text, "First table booked.");
    w.say(&ids[1], "Friday");
    w.settle();
    w.settle();
    let sent = w.sent();
    let end = sent
        .iter()
        .find(|text| text.contains("All 2 tries are over."))
        .unwrap();
    assert!(end.contains("Second table checked."), "{end}");
    assert!(end.contains("First table booked."), "{end}");
}

#[test]
fn a_try_that_waits_for_a_yes_holds_up_no_other() {
    let w = approval_world(model(|_, request| {
        let first = |m: &ouro_core::Message| m.text().contains("This is try 1 of 2");
        if !request.messages.iter().any(first) {
            Ok(say("Second table checked."))
        } else if has_result(request) {
            Ok(say("First table booked."))
        } else {
            Ok(call("reserve", "reserve", json!({})))
        }
    }));
    let mut job = comparison();
    job["tries"] = json!(2);
    let ids = w.hand_off(&job);
    w.settle();
    let sent = w.sent().join("\n---\n");
    assert!(sent.contains("1 of 2 tries are over."), "{sent}");
    assert!(sent.contains("Try 1 (`"), "{sent}");
    assert!(sent.contains("It waits for a yes."), "{sent}");
    assert!(sent.contains("Second table checked."), "{sent}");
    decide(&w, &ids[0], true);
    w.settle();
    w.settle();
    let sent = w.sent().join("\n---\n");
    for part in ["Second table checked.", "First table booked."] {
        assert_eq!(sent.matches(part).count(), 1, "{part} in {sent}");
    }
}

/// The try that waits may still do the work, so a refusal beside it must not have it handed off anew,
/// and one that is refused after another gave its result leaves nothing undone.
#[test]
fn a_refused_try_says_whether_another_one_has_the_work() {
    for first_refused in [true, false] {
        let on_card = |text: &str| text.contains("has to stand on the card");
        let w = approval_world(model(move |_, request| {
            let first = |m: &ouro_core::Message| m.text().contains("This is try 1 of 2");
            let waits = request.messages.iter().any(first);
            match (waits, has_result(request)) {
                (true, false) => Ok(call("reserve", "reserve", json!({}))),
                (false, _) if !first_refused => Ok(say("Second table checked.")),
                (true, _) if first_refused => Ok(say("First table booked.")),
                _ => Err(ModelError::Refused("cyber".into())),
            }
        }));
        let mut job = comparison();
        job["tries"] = json!(2);
        job["part_of"] = json!("trips/lisbon");
        job["words"] = json!("Book a table.");
        lisbon(&w);
        let (text, is_error) = w.hand_off_as(Trust::Family, &job);
        assert!(!is_error, "{text}");
        let text: Value = serde_json::from_str(&text).unwrap();
        let first = text["handed_off"][0].as_str().unwrap();
        let second = &text["handed_off"][1];
        let more = json!({"id": second, "say": "By the window.", "words": "By the window?"});
        let (text, is_error) = w.hand_off_as(Trust::Family, &more);
        assert!(!is_error, "{text}");
        w.settle();
        decide(&w, first, true);
        w.settle();
        w.settle();
        let sent = w.sent();
        let refusal = sent
            .iter()
            .find(|s| s.contains("the model refused its turn"));
        let refusal = refusal.unwrap_or_else(|| panic!("{sent:#?}"));
        let (told, other) = match first_refused {
            true => ("Hand nothing off yet", "First table booked."),
            false => ("this leaves nothing undone", "Second table checked."),
        };
        assert!(refusal.contains(told), "{refusal}");
        assert!(!refusal.contains("Nobody is on this job"), "{refusal}");
        // Until the last one is over, another may still do it.
        assert_eq!(on_card(refusal), !first_refused, "{refusal}");
        assert_eq!(sent.iter().filter(|s| on_card(s)).count(), 1, "{sent:#?}");
        // The try that was refused was told this, and the last news has it all the same.
        let later = sent
            .iter()
            .any(|s| on_card(s) && s.contains("\"By the window?\""));
        assert_eq!(later, first_refused, "{sent:#?}");
        assert!(sent.iter().any(|s| s.contains(other)), "{sent:#?}");
    }
}

/// A reminder of its own tells of each try that waited, which still knows of the others.
#[test]
fn a_try_refused_after_its_yes_knows_what_the_others_that_waited_came_to() {
    // Which try is refused, whether the first has the result, and what its news says.
    for (refused, first_has_it, told) in [
        (2, false, "Hand nothing off yet"),
        (3, false, "this leaves nothing undone"),
        (2, true, "this leaves nothing undone"),
    ] {
        for heard in [true, false] {
            let told_alone = move |t: &str| t.contains(told) && !t.contains("tries are over");
            let scripted = model(move |_, request| {
                let is = |n: usize| {
                    let opening = format!("This is try {n} of 3");
                    request.messages.iter().any(|m| m.text().contains(&opening))
                };
                match has_result(request) {
                    false if is(1) && first_has_it => Ok(say("The table is free.")),
                    false if !is(1) => Ok(call("reserve", "reserve", json!({}))),
                    true if !is(refused) => Ok(say("The table is booked.")),
                    _ => Err(ModelError::Refused("cyber".into())),
                }
            });
            let w = approval_world(ScriptedModel::new(move |_, request| {
                if !heard && told_alone(&newest_prompt(request)) {
                    return Err(ModelError::Refused("cyber".into()));
                }
                let reply = scripted.complete(request, &ouro_core::CancelToken::new())?;
                reply.collect()
            }));
            let mut job = comparison();
            job["tries"] = json!(3);
            let ids = w.hand_off(&job);
            w.settle();
            // Telling one something doesn't make it forget the others.
            w.say(&ids[1], "By the window, if there is one.");
            for id in &ids[1..refused] {
                let open = w.arc().list_approvals(None).unwrap();
                let session = format!("scheduled:{id}");
                let approval = open.iter().find(|cp| cp.session_id == session).unwrap();
                let answer = ouro_core::policy::ApprovalAnswer {
                    checkpoint_id: approval.id.clone(),
                    digest: approval.digest.clone(),
                    approved: true,
                    actor_trust: Trust::Family,
                };
                // A refusal after the yes is this call's error, and the job's own news.
                let _ = w
                    .daemon
                    .decide_approval(&answer, None, LaneName::Inner, w.model.as_ref());
                for _ in 0..12 {
                    w.clock.advance(1_000);
                    w.scheduler.tick();
                }
            }
            let sent = w.sent();
            assert_eq!(sent.iter().any(|s| told_alone(s)), heard, "{sent:#?}");
            if heard {
                continue;
            }
            let board = w.board();
            let row = format!("- job {} from ", ids[refused - 1]);
            let line = board.lines().find(|l| l.starts_with(&row));
            let line = line.unwrap_or_else(|| panic!("{board}"));
            assert!(line.contains("Its news is in"), "{line}");
        }
    }
}

/// Each try can be told to do something else once all are over, which no other try then does.
#[test]
fn a_refused_follow_up_is_not_done_by_what_another_try_did() {
    let w = world(model(|_, request| {
        let told = |words: &str| request.messages.iter().any(|m| m.text().contains(words));
        match told("Find a hotel") {
            true => Err(ModelError::Refused("cyber".into())),
            false => Ok(say("It is free.")),
        }
    }));
    let mut job = comparison();
    job["tries"] = json!(2);
    let ids = w.hand_off(&job);
    w.settle();
    w.say(&ids[0], "Book a taxi");
    w.say(&ids[1], "Find a hotel");
    w.settle();
    w.settle();
    let sent = w.sent();
    let refusal = sent.iter().find(|s| s.contains("the model refused"));
    let refusal = refusal.unwrap_or_else(|| panic!("{sent:#?}"));
    assert!(refusal.contains("Nobody is on this job now"), "{refusal}");
}

/// What nobody answered before says nothing of a yes that was given since.
#[test]
fn one_that_fails_after_a_yes_is_not_said_to_have_had_none() {
    let w = approval_world(model(|_, request| {
        if has_result(request) {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        let n = request.messages.len();
        Ok(call(&format!("reserve-{n}"), "reserve", json!({})))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.clock.advance(20 * MINUTE);
    w.settle();
    let sent = w.sent();
    let none_came = "the time for a yes ran out";
    assert!(sent.last().unwrap().contains(none_came), "{sent:#?}");
    w.say(&id, "Ask again");
    w.settle();
    let open = w.arc().list_approvals(None).unwrap();
    let approval = open.iter().max_by_key(|cp| cp.expires_at_ms).unwrap();
    let answer = ouro_core::policy::ApprovalAnswer {
        checkpoint_id: approval.id.clone(),
        digest: approval.digest.clone(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let went = w
        .daemon
        .decide_approval(&answer, None, LaneName::Inner, w.model.as_ref());
    assert!(went.is_err());
    w.settle();
    let sent = w.sent();
    let last = sent.last().unwrap();
    assert!(last.contains("It stopped early"), "{sent:#?}");
    assert!(!last.contains(none_came), "{last}");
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
    assert!(!sent[0].contains("link-key"), "{}", sent[0]);
    w.say(&id, "The site is back");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[1].contains("All fares are in."));
}

#[test]
fn what_a_job_wrote_before_it_stopped_early_shows_no_links_key() {
    for tries in [1, 2] {
        let w = world(model(|prompt, request| {
            if prompt.contains("The site is back") {
                return Ok(say("All fares are in."));
            }
            if has_result(request) {
                return Err(ModelError::Invalid("the tram site is down".into()));
            }
            let mut step = call("look", "list_scheduled_tasks", json!({}));
            let note = say(&format!("Found {LINK} so far.")).remove(0);
            step.insert(0, note);
            Ok(step)
        }));
        let mut input = comparison();
        input["tries"] = json!(tries);
        let ids = w.hand_off(&input);
        for _ in 0..4 {
            w.settle();
            w.clock.advance(6 * MINUTE);
        }
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        let shown = "Found https://plans.example/s/[REDACTED:link-key] so far.";
        assert_eq!(sent[0].matches(shown).count(), tries, "{}", sent[0]);
        assert!(!sent[0].contains(LINK), "{}", sent[0]);
        assert_eq!(sent[0].matches("whole in `wrote`").count(), tries);
        let quoted = json!([format!("Found {LINK} so far.")]);
        for id in &ids {
            assert_eq!(w.wrote(id), quoted);
        }
        w.say(&ids[0], "The site is back");
        w.settle();
        assert!(w.sent()[1].contains("All fares are in."));
        assert_eq!(w.wrote(&ids[0]), quoted);
    }
}

#[test]
fn a_stop_kept_by_an_older_build_is_told_with_words_that_can_be_looked_up() {
    let w = world(model(|_, _| Ok(say("All fares are in."))));
    let mut input = comparison();
    input["tries"] = json!(2);
    let ids = w.hand_off(&input);
    // The first try as an older build left it: over, and nothing said of what it hid.
    let (arc, found) = (w.arc(), format!("Found {LINK} so far."));
    let rec = arc.get_record("hand_offs", &ids[0]).unwrap().unwrap();
    let mut job = rec.body;
    job["began_ms"] = json!(1);
    job["ended"] = json!({"stopped": "the tram site is down", "text": found});
    arc.cas_update("hand_offs", &ids[0], rec.generation, &job)
        .unwrap();
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("whole in `wrote`") && !sent[0].contains(LINK));
    assert_eq!(w.wrote(&ids[0]), json!([found]));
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
        // The same words in the same chat at the same moment are one message, and run once.
        w.clock.advance(1_000);
        let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
        let req = text_from_nora(sense, trust, "hello");
        let asked = w.model.requests().len();
        w.daemon.run_turn_arc(&req, model).unwrap();
        assert!(
            w.model.requests().len() > asked,
            "{sense} {trust:?} never ran"
        );
        let request = w.model.requests().pop().unwrap();
        let prompt = newest_prompt(&request);
        let told = prompt.contains("start it with hand_off");
        // Only a Family turn's job can write the psyche.
        let its_own = prompt.contains("hand off the edit to your psyche");
        assert_eq!(its_own, told && trust == Trust::Family, "{sense} {trust:?}");
        let tools: Vec<String> = request.tools.into_iter().map(|t| t.name).collect();
        (tools, told)
    };
    let work = [
        "shell",
        "write_file",
        "append_file",
        "edit_file",
        "apply_patch",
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
                "look_up",
                "hand_off",
                "cancel_scheduled_task",
                "send_message",
                "voice_call",
                "rest",
                "record_feedback",
                "schedule_task",
                "read_file",
                "grep",
                "web_search",
                "fetch_url",
                "job_status",
                "job_kill",
                "set_effort",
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

/// However a turn makes a job, the job keeps who asked, and so does a job it makes itself.
#[test]
fn a_job_keeps_who_asked_for_it() {
    let w = world(ScriptedModel::new(|_, _| Ok(say("Done."))));
    let ask = |session: &str, friend: Option<&str>, tool: &str, input: Value| {
        let mut req = TurnRequest::new(session, &format!("/tool {tool} {input}"));
        req.trust = Trust::Family;
        req.friend_id = friend.map(Into::into);
        req.transport = session
            .starts_with("scheduled:")
            .then(|| "scheduler".into());
        req.inbound_key = Some(format!("{session}:{input}"));
        let before = w.arc().list_scheduled_tasks().unwrap();
        let model = Arc::new(SyntheticModel);
        let report = w.daemon.run_turn_arc(&req, model).unwrap();
        let tasks = w.arc().list_scheduled_tasks().unwrap();
        let made = (tasks.into_iter()).find(|t| !before.iter().any(|b| b.id == t.id));
        let id = made.unwrap_or_else(|| panic!("{}", report.text)).id;
        let source = w.arc().record_source(ouro_arc::KIND_SCHEDULED_TASKS, &id);
        (id, source.unwrap().said_by)
    };
    let reminder = || json!({"title": "Trams", "prompt": "Compare them.", "in_minutes": 90});
    let watch = json!({"command": "sleep 600", "wake_on": "exit", "expires_in_minutes": 5});
    let nora = Some("friend-nora".to_string());
    let chat = "teams:conv-nora";
    for (tool, input) in [
        ("hand_off", comparison()),
        ("schedule_task", reminder()),
        ("shell", watch),
    ] {
        let (id, asked) = ask(chat, nora.as_deref(), tool, input);
        assert_eq!(asked, nora, "{tool}");
        let job = format!("scheduled:{id}");
        let (_, asked) = ask(&job, None, "schedule_task", reminder());
        assert_eq!(asked, nora, "from a job {tool} made");
    }
    let unasked = json!({"title": "Fares", "prompt": "Check them.", "in_minutes": 90});
    let (_, asked) = ask(chat, None, "schedule_task", unasked);
    assert_eq!(asked, None, "nobody is guessed");
}

impl World {
    /// Lets the scheduler do all that is due for a while, whatever fails.
    fn run_on(&self) {
        for _ in 0..6 {
            self.clock.advance(MINUTE);
            self.scheduler.tick();
            if let Some(teams) = &self.teams {
                teams.idle();
            }
        }
    }

    /// What the next turn of the owner's own session reads before it starts.
    fn board(&self) -> String {
        let mut req = TurnRequest::new("cli:later", "Anything new?");
        req.trust = Trust::Family;
        let model = ScriptedModel::new(|_, _| Ok(say("No.")));
        self.daemon.run_turn_arc(&req, model.clone()).unwrap();
        newest_prompt(&model.requests()[0])
    }

    fn teams(&self) -> &TeamsSense {
        self.teams.as_ref().unwrap()
    }

    fn texts(&self) -> Vec<String> {
        self.teams().sent().into_iter().map(|p| p.text).collect()
    }

    /// What the chats' turns were given to say.
    fn news(&self) -> Vec<String> {
        let requests = self.model.requests();
        let opened = requests.iter().filter(|r| !has_result(r));
        opened
            .map(newest_prompt)
            .filter(|prompt| prompt.contains(NEWS))
            .collect()
    }
}

const NEWS: &str = "[brought here by your session scheduled:";

/// A world whose chats have a model, in which Nora asks for the trams and the chat hands that off.
/// `job` does the jobs, and `tell` answers the turn that reads the news.
fn nora_asked(
    job: impl Fn(&str, &ModelRequest) -> Reply + Send + Sync + 'static,
    tell: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> World {
    nora_asked_with(job, move |request| {
        let prompt = newest_prompt(request);
        prompt.contains(NEWS).then(|| tell(&prompt))
    })
}

/// [`nora_asked`], with `chat` answering whatever request it takes.
fn nora_asked_with(
    job: impl Fn(&str, &ModelRequest) -> Reply + Send + Sync + 'static,
    chat: impl Fn(&ModelRequest) -> Option<Reply> + Send + Sync + 'static,
) -> World {
    let model = ScriptedModel::new(move |_, request| {
        let prompt = newest_prompt(request);
        let mut texts = request.messages.iter().map(Message::text);
        if let Some(reply) = chat(request) {
            reply
        } else if !texts.any(|t| t.contains("compare the trams")) {
            job(&prompt, request)
        } else if has_result(request) {
            Ok(say("On it."))
        } else {
            let mut off = comparison();
            off.as_object_mut().unwrap().remove("answer_to");
            Ok(call("off", "hand_off", off))
        }
    });
    let mut w = world(Arc::clone(&model));
    nora_and_oli(&mut w, model);
    w.teams().nora_writes("msg-7", "compare the trams");
    assert_eq!(w.texts(), ["On it."]);
    w
}

/// Gives the chats `model`, and makes the friends who write there.
fn nora_and_oli(w: &mut World, model: Arc<ScriptedModel>) {
    let friend = json!({
        "id": "nora", "name": "Nora", "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "teams", "externalId": "nora-ext"}],
    });
    std::fs::create_dir_all(w.root.join("friends")).unwrap();
    std::fs::write(w.root.join("friends/nora.json"), friend.to_string()).unwrap();
    let oli = json!({
        "id": "oli", "name": "Oli", "kind": "human", "trustLevel": "friend",
        "externalIds": [{"provider": "teams", "externalId": "oli-ext"}],
    });
    std::fs::write(w.root.join("friends/oli.json"), oli.to_string()).unwrap();
    w.teams.take().unwrap().close(&w.daemon);
    let model = Arc::new(QuietLooks(model));
    w.teams = Some(TeamsSense::connect_with(&w.daemon, &w.root, model));
}

fn no_reminders(w: &World) {
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    assert!(tasks.iter().all(|t| !t.id.starts_with("wake-")));
}

#[test]
fn a_chats_own_turn_says_what_came_of_the_job_it_handed_off() {
    let mut w = nora_asked(
        |_, _| Ok(say("Tram A is 2 euros cheaper.")),
        |_| Ok(say("Tram A it is.")),
    );
    w.run_on();
    assert_eq!(w.texts(), ["On it.", "Tram A it is."]);
    let news = w.news();
    assert_eq!(news.len(), 1, "{news:#?}");
    assert!(news[0].contains("Tram A is 2 euros cheaper.") && news[0].contains("This was so at "));
    assert!(!news[0].contains("Write to them with"), "{}", news[0]);
    no_reminders(&w);

    w.teams.take().unwrap().close(&w.daemon);
    (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
    w.teams = Some(TeamsSense::connect_with(
        &w.daemon,
        &w.root,
        w.model.clone(),
    ));
    w.run_on();
    assert_eq!(w.news().len(), 1, "a restart tells it no second time");
}

#[test]
fn a_backup_reporting_for_family_is_mentioned_once_across_jobs_and_chat() {
    for outcome in ["delivered", "silent", "refused"] {
        let model = model(move |prompt, request| {
            if request.lane == "inner" && request.tools.iter().any(|t| t.name == "send_message") {
                return Ok(if has_result(request) {
                    say("Reported.")
                } else {
                    call(
                        "report",
                        "send_message",
                        json!({
                            "sense": "teams", "conversation_id": "conv-nora",
                            "text": if request.messages.last().unwrap().text().contains("you can mention it once") {
                                "Tram A is cheaper; a backup did this comparison."
                            } else { "Tram A is cheaper." }
                        }),
                    )
                });
            }
            Ok(if has_result(request) {
                say("On it.")
            } else if let Some((_, brought)) = prompt.split_once("[brought here by your session ") {
                if outcome == "refused" {
                    return Err(ModelError::Refused("synthetic refusal".into()));
                }
                if outcome == "silent" {
                    return Ok(say(ouro_core::SILENT_REPLY));
                }
                say(brought.split_once("]\n").unwrap().1.trim())
            } else if prompt.ends_with("compare the trams") {
                call("off", "hand_off", comparison())
            } else {
                say("Nothing else to add.")
            })
        });
        let mut w = world(model.clone());
        nora_and_oli(&mut w, model.clone());
        let unavailable =
            ScriptedModel::new(|_, _| Err(ModelError::Unavailable("synthetic outage".into())));
        let chain = Arc::new(
            FailoverChain::new(
                "inner",
                vec![
                    FailoverEntry::new("inner", "first", "inner-main", unavailable),
                    FailoverEntry::new("inner", "second", "inner-backup", model.clone()),
                ],
                w.daemon.telemetry_sink(),
                w.clock.clone(),
            )
            .unwrap(),
        );
        w.scheduler = BackgroundScheduler::with_lanes(
            w.daemon.clone(),
            LaneExecutorRegistry::new(model.clone()).with_inner(chain.clone()),
            SchedulerConfig::default(),
        );
        let offers = |requests: &[ModelRequest]| {
            requests
                .iter()
                .filter(|r| r.lane == "inner")
                .filter(|r| !has_result(r))
                .filter_map(|r| r.messages.last().map(Message::text))
                .filter(|text| text.contains("you can mention it once"))
                .count()
        };
        w.teams().nora_writes("msg-7", "compare the trams");
        w.run_on();
        assert_eq!(offers(&model.requests()), 1);
        assert_eq!(
            w.texts()
                .iter()
                .filter(|text| text.contains("a backup did this comparison"))
                .count(),
            usize::from(outcome == "delivered"),
            "{outcome}"
        );
        w.teams.take().unwrap().close(&w.daemon);
        (w.daemon, w.scheduler) = open(&w.root, &w.clock, &model);
        w.scheduler = BackgroundScheduler::with_lanes(
            w.daemon.clone(),
            LaneExecutorRegistry::new(model.clone()).with_inner(chain.clone()),
            SchedulerConfig::default(),
        );
        w.teams = Some(TeamsSense::connect_with(&w.daemon, &w.root, model.clone()));
        let before = model.requests().len();
        w.teams().nora_writes("msg-8", "compare the trams");
        w.run_on();
        assert_eq!(
            offers(&model.requests()[before..]),
            usize::from(outcome != "delivered"),
            "{outcome}"
        );
        assert_eq!(
            w.texts()
                .iter()
                .filter(|text| text.contains("a backup did this comparison"))
                .count(),
            0,
            "the only delivered mention was before restart"
        );
        // The outward main is distinct and healthy; only the reporting job stood in for inner-main.
        assert!(
            model
                .requests()
                .iter()
                .filter(|r| r.lane == "outward")
                .all(|r| !r
                    .messages
                    .last()
                    .unwrap()
                    .text()
                    .contains("[harness: backup model]"))
        );
        let told: Value = serde_json::from_str(
            &std::fs::read_to_string(w.root.join("state/backup-model-told.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            told.get("first/inner-main").is_some(),
            outcome == "delivered",
            "{outcome}: {told}"
        );
        w.teams().nora_writes("msg-9", "Anything else?");
        assert!(
            !model
                .prompts()
                .last()
                .unwrap()
                .contains("you can mention it once")
        );
        w.teams.take().unwrap().close(&w.daemon);
    }
}

#[test]
fn a_second_look_includes_the_request_between_a_question_and_its_approval() {
    let asked = AtomicBool::new(false);
    let model = model(move |prompt, request| {
        Ok(if prompt.contains(ouro_core::waiting::LOOK_AGAIN) {
            call("rest", "rest", json!({"reason":"answered"}))
        } else if has_result(request) {
            say("Filed.")
        } else if prompt.contains("File the step") && !asked.swap(true, Ordering::SeqCst) {
            call("step", "synthetic_step", json!({}))
        } else {
            say("I'll check the fares.")
        })
    });
    let effects = Arc::new(AtomicUsize::new(0));
    let step = ChatStep(Step(Arc::clone(&effects)));
    let mut w = world_with_tool(Arc::clone(&model), Some(Arc::new(step)));
    nora_and_oli(&mut w, model);
    w.teams.take().unwrap().close(&w.daemon);
    w.teams = Some(TeamsSense::connect_with(
        &w.daemon,
        &w.root,
        w.model.clone(),
    ));
    w.teams().nora_writes("first", "Morning.");
    w.clock.advance(1_000);
    w.teams().nora_writes("ask", "File the step.");
    w.clock.advance(1_000);
    w.teams().nora_sends_with(
        "Compare fares. Don't buy.",
        json!({"message_id":"fare","reply_to":{"message_id":"trams"}}),
    );
    w.teams().idle();
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    w.clock.advance(1_000);
    w.teams().nora_writes("approval", "approve");
    assert_eq!(
        w.daemon
            .sense_host()
            .unwrap()
            .answered_for("teams:teams:approval")
            .as_deref(),
        Some("teams:teams:ask"),
        "{:?}",
        w.texts()
    );
    let arc = w.arc();
    let sql = "SELECT payload FROM inbound_journal WHERE idempotency_key = ?1";
    let mut row = arc
        .find_payload(sql, &["teams:teams:approval#look"])
        .unwrap()
        .unwrap_or_else(|| {
            // A decision that didn't finish the turn leaves the review to the next answer.
            w.clock.advance(1_000);
            w.teams().nora_writes("next", "Any news?");
            arc.find_payload(sql, &["teams:teams:next#look"])
                .unwrap()
                .unwrap_or_else(|| panic!("missing review: {:?}", w.texts()))
        });
    let params = serde_json::from_value(row["params"].take()).unwrap();
    let keys = ouro_sense_host::host::reviewed_keys(&arc, &params).unwrap();
    assert!(keys.iter().any(|key| key == "teams:teams:fare"), "{keys:?}");
    assert!(
        !keys.iter().any(|key| key == "teams:teams:approval"),
        "{keys:?}"
    );
}

#[test]
fn a_job_noticed_on_the_second_look_keeps_the_request_and_its_thread() {
    let model = model(|prompt, request| {
        Ok(if prompt.contains("This job was handed to you") {
            say("Tram A is cheaper.")
        } else if prompt.contains(NEWS) {
            say("Take tram A.")
        } else if has_result(request) {
            say("I'll compare them.")
        } else if prompt.contains(ouro_core::waiting::LOOK_AGAIN) {
            call(
                "off",
                "hand_off",
                json!({"job":"Compare tram A and tram B.", "done_when":"Both fares are known."}),
            )
        } else {
            say("Good morning!")
        })
    });
    let mut w = world(Arc::clone(&model));
    nora_and_oli(&mut w, model);
    w.teams.take().unwrap().close(&w.daemon);
    w.teams = Some(TeamsSense::connect_with(
        &w.daemon,
        &w.root,
        w.model.clone(),
    ));
    let words = "Morning! Compare the fares. Don't buy a ticket.";
    w.teams().nora_sends_with(
        words,
        json!({"message_id":"msg-7", "reply_to":{"message_id":"root","text":"Buy now?"}}),
    );
    w.teams().idle();
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    assert!(tasks.iter().any(|job| job.prompt.contains(words)));
    assert_eq!(w.trams_answer_to(), comparison()["answer_to"]);
    w.run_on();
    let sent = w.teams().sent();
    let news = sent.iter().find(|p| p.text == "Take tram A.").unwrap();
    assert_eq!(news.in_reply_to.as_deref(), Some("msg-7"));
}

#[test]
fn the_latest_preference_in_a_burst_reaches_the_next_turn() {
    let mut w = nora_asked_with(
        |_, _| Ok(say("Tram A.")),
        |request| {
            let prompt = newest_prompt(request);
            (!prompt.contains("compare the trams") && !has_result(request))
                .then(|| Ok(say("Understood.")))
        },
    );
    w.teams.take().unwrap().close(&w.daemon);
    let host = crate::quiet_looks::build_sense_host(
        w.daemon.clone(),
        w.model.clone(),
        LaneName::Outward,
        vec![],
    )
    .unwrap();
    let caps = ouro_sense_sdk::Capabilities {
        typing: true,
        ..Default::default()
    };
    w.teams = Some(TeamsSense::with_capabilities(
        &w.daemon, &w.root, host, caps,
    ));
    let before = w.model.requests().len();
    w.teams().nora_sends("msg-8", "Less detail");
    w.teams().nora_writes("msg-9", "More");
    assert_eq!(w.model.requests().len(), before + 1, "one gathered turn");
    w.teams().nora_writes("msg-10", "And the return trip?");
    let requests = w.model.requests();
    let prompt = newest_prompt(requests.last().unwrap());
    assert!(prompt.contains("detail: more."), "{prompt}");
    assert!(!prompt.contains("detail: less."), "{prompt}");
}

/// The chat can only put it back on its card if it knows which one that is.
#[test]
fn a_refused_job_names_its_card_and_what_it_had_finished() {
    let w = world(model(|_, request| match has_result(request) {
        true => Err(ModelError::Refused(
            ouro_core::Refusal::from("cyber").saying("Whose sign-in is this?"),
        )),
        false => Ok(call("look", "list_scheduled_tasks", json!({}))),
    }));
    let mut job = comparison();
    job["part_of"] = json!("trips/lisbon");
    let id = w.hand_off(&job).remove(0);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in [
        "Part of: trips/lisbon",
        "its category `cyber`",
        "blocked, category cyber, in its own words: “Whose sign-in is this?”. Nobody is left to ask.",
        "Finished in that turn: `list_scheduled_tasks` (1).",
        &format!("`scheduled:{id}` show what is left"),
    ] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
    for refused in ["Compare tram A", "Compare the two trams"] {
        assert!(!sent[0].contains(refused), "{}", sent[0]);
    }
}

/// A provider's notice with the block is passed on as the provider's, never as the model's reason.
#[test]
fn a_refused_jobs_news_says_whose_notice_came_with_the_block() {
    let w = world(model(|_, _| {
        let notice = ouro_core::Said::Provider("This request was declined.".into());
        Err(ModelError::Refused(
            ouro_core::Refusal::from("cyber").with(notice),
        ))
    }));
    w.hand_off(&comparison());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(
        sent[0].contains(
            "with this notice from its provider, which isn't the model's own words: “This request \
             was declined.”"
        ),
        "{}",
        sent[0]
    );
    assert!(!sent[0].contains("in its own words"), "{}", sent[0]);
}

/// The third one's yes isn't everyone's: whoever waits for the job also hears the second one's no.
#[test]
fn a_job_that_a_third_model_finished_says_why_the_second_one_refused() {
    let w = world(model(|_, request| {
        let asked = match &request.fallback {
            None => 1,
            Some(f) if f.to == "b" => 2,
            Some(_) => return Ok(say("Tram A is cheaper.")),
        };
        let tried = |model: &str, said: ouro_core::Said| ouro_core::TriedModel {
            model: model.into(),
            outcome: "cyber".into(),
            said: Some(said),
        };
        let notice = "Declined. See https://provider.example/safety.";
        let tried = [
            tried("a", ouro_core::Said::Provider(notice.into())),
            tried("b", ouro_core::Said::Model("Whose sign-in is this?".into())),
        ];
        Err(ModelError::RefusedForNow {
            category: "cyber".into(),
            fallback: Box::new(ouro_core::ModelFallback {
                from: "a".into(),
                to: ["b", "c"][asked - 1].into(),
                answered: false,
                tried: tried[..asked].to_vec(),
                then: Vec::new(),
            }),
        })
    }));
    w.hand_off(&comparison());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in [
        "Tram A is cheaper.",
        "Answered by C",
        "B: blocked, category cyber, in its own words: “Whose sign-in is this?”",
    ] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
    assert!(!sent[0].contains("provider.example"), "{}", sent[0]);
}

/// A note from another session once started the same refused request over, which nobody had asked for.
#[test]
fn what_a_job_is_told_while_its_turn_is_refused_waits_until_it_is_told_to_go_on() {
    let turns = Arc::new(AtomicUsize::new(0));
    let (counted, told) = (
        Arc::clone(&turns),
        Arc::new(OnceLock::<(ArcStore, String)>::new()),
    );
    let late = Arc::clone(&told);
    let w = world(model(move |prompt, _| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            let (arc, id) = late.get().unwrap();
            let record = arc.get_record(ouro_arc::KIND_HAND_OFFS, id).unwrap();
            let mut record = record.unwrap();
            record.body["said_n"] = json!(1);
            record.body["said"] = json!([{"n": 1, "text": "Mind the night fares."}]);
            arc.cas_update(
                ouro_arc::KIND_HAND_OFFS,
                id,
                record.generation,
                &record.body,
            )
            .unwrap();
            return Err(ModelError::Refused("cyber".into()));
        }
        assert!(prompt.contains("Mind the night fares."), "{prompt}");
        assert!(prompt.contains("Use the printed timetable."), "{prompt}");
        Ok(say("Tram A is 2 euros cheaper."))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    assert!(told.set((w.arc(), id.clone())).is_ok());
    w.settle();
    w.clock.advance(60 * MINUTE);
    w.settle();
    assert_eq!(
        turns.load(Ordering::SeqCst),
        1,
        "it started again by itself"
    );
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(
        sent[0].contains("What it was told and didn't act on (1) is kept"),
        "{}",
        sent[0]
    );
    w.say(&id, "Use the printed timetable.");
    w.settle();
    assert_eq!(turns.load(Ordering::SeqCst), 2);
    assert!(w.sent()[1].contains("Tram A is 2 euros cheaper."));
}

#[test]
fn a_jobs_question_is_put_to_its_chat_once() {
    let w = nora_asked(
        |_, request| {
            Ok(match has_result(request) {
                true => say("Waiting."),
                false => call("ask", "hand_off", json!({"ask": "Which day?"})),
            })
        },
        |_| Ok(say("Which day do you travel?")),
    );
    w.run_on();
    assert_eq!(w.texts(), ["On it.", "Which day do you travel?"]);
    no_reminders(&w);
}

#[test]
fn news_waits_for_its_sense_and_a_refused_turn_leaves_the_chat_told() {
    let refused = || Err(ModelError::Refused("safety".into()));
    let mut w = nora_asked_with(
        move |_, _| refused(),
        move |request| {
            let prompt = newest_prompt(request);
            if prompt.contains(NEWS) {
                return Some(refused());
            }
            prompt
                .contains("[blocked here; the person here didn't write this]")
                .then(|| Ok(say("The comparison was blocked.")))
        },
    );
    w.teams.take().unwrap().close(&w.daemon);
    w.run_on();
    assert!(w.news().is_empty());
    w.teams = Some(TeamsSense::connect_with(
        &w.daemon,
        &w.root,
        w.model.clone(),
    ));
    w.run_on();
    let news = w.news();
    assert!(!news.is_empty());
    assert!(
        !news[0].contains("Compare tram A and tram B."),
        "what was refused isn't put to a model again: {}",
        news[0]
    );
    for part in [
        "The safety check of the model's provider said no. The reason it gave is its category `safety`.",
        "Nobody is on this job now",
        "Write on its card that it was refused and what comes next",
        "Only don't send the same request again",
    ] {
        assert!(news[0].contains(part), "{part}: {}", news[0]);
    }
    for stop in ["Don't read", "don't repeat", "retry what was refused"] {
        assert!(!news[0].contains(stop), "{stop}: {}", news[0]);
    }
    // The sense started anew, so this is all that was sent since.
    assert_eq!(w.texts(), ["The comparison was blocked."]);
    no_reminders(&w);
}

/// The job failed, and no model reads that or tells it. The chat still hears which job stopped.
#[test]
fn a_chat_hears_once_that_its_job_stopped_when_no_model_will_tell_it() {
    let w = nora_asked_with(
        |_, _| Err(ModelError::InvalidRequest("no such route".into())),
        |request| {
            let prompt = newest_prompt(request);
            let ours = [NEWS, "[blocked here; the person here didn't write this]"];
            (ours.iter().any(|start| prompt.contains(start)))
                .then(|| Err(ModelError::Refused("cyber".into())))
        },
    );
    for _ in 0..3 {
        w.run_on();
        w.clock.advance(60 * MINUTE);
    }
    let texts = w.texts();
    // That it went quiet was news too, before it was given up.
    let [_, quiet, stopped] = texts.as_slice() else {
        panic!("{texts:?}");
    };
    let ended = |told: &str| told.contains("That job stopped before it was done.");
    assert!(!ended(quiet) && ended(stopped), "{texts:?}");
    for told in [quiet, stopped] {
        assert!(told.contains("news of the job I started "), "{told}");
        for not in ["your message", "tram"] {
            assert!(!told.contains(not), "{not}: {told}");
        }
    }
    no_reminders(&w);
}

#[test]
fn a_job_from_a_terminal_and_one_of_an_older_version_reach_the_chat_they_answer_to() {
    let w = nora_asked(
        |_, _| Ok(say("Tram A is 2 euros cheaper.")),
        |_| Ok(say("Tram A it is.")),
    );
    w.run_on();
    let mut in_a_thread = comparison();
    in_a_thread["answer_to"]["in_reply_to"] = json!("msg-2");
    w.hand_off(&in_a_thread);
    w.run_on();
    let old = w.hand_off(&in_a_thread).remove(0);
    let arc = w.arc();
    let mut row = (arc.get_record(ouro_arc::KIND_HAND_OFFS, &old).unwrap()).unwrap();
    assert!(row.body.as_object_mut().unwrap().remove("asked").is_some());
    arc.cas_update(ouro_arc::KIND_HAND_OFFS, &old, row.generation, &row.body)
        .unwrap();
    w.run_on();
    assert_eq!(w.news().len(), 3);
    let sent = w.teams().sent();
    assert_eq!(sent.len(), 4, "{sent:#?}");
    for told in &sent[2..] {
        assert_eq!(told.in_reply_to.as_deref(), Some("msg-2"));
    }
    no_reminders(&w);
}

#[test]
fn what_a_job_writes_to_its_chat_is_said_by_the_chats_own_turn() {
    let w = nora_asked(
        |_, request| {
            Ok(match has_result(request) {
                true => say("Both fares are in the table."),
                false => call(
                    "send",
                    "send_message",
                    json!({"sense": "teams", "conversation_id": "conv-nora", "text": "Halfway."}),
                ),
            })
        },
        |prompt| {
            Ok(say(match prompt.contains("Halfway.") {
                true => "Half of it is done.",
                false => "All of it is done.",
            }))
        },
    );
    w.run_on();
    let texts = w.texts();
    assert!(texts.iter().all(|t| !t.contains("Halfway.")), "{texts:?}");
    assert_eq!(texts[1], "Half of it is done.");
    assert_eq!(texts.last().unwrap(), "All of it is done.");
}

/// The answer to news went out though a "stop" had come in while the model wrote it.
#[test]
fn what_a_person_writes_while_news_is_answered_is_read_before_the_answer_goes_out() {
    let (writing, written) = std::sync::mpsc::channel();
    let (go, gone) = std::sync::mpsc::channel::<()>();
    let gone = Mutex::new(gone);
    let w = nora_asked(
        |_, _| Ok(say("Tram A is 2 euros cheaper.")),
        move |prompt| {
            if prompt.contains("leave the trams") {
                return Ok(say("Stopped."));
            }
            writing.send(()).unwrap();
            gone.lock().unwrap().recv().unwrap();
            Ok(say("I'll book tram A."))
        },
    );
    std::thread::scope(|s| {
        s.spawn(|| w.run_on());
        written.recv_timeout(Duration::from_secs(30)).unwrap();
        w.teams().nora_sends("msg-8", "Please leave the trams.");
        go.send(()).unwrap();
    });
    assert_eq!(w.texts(), ["On it.", "Stopped."]);
}

/// A turn refused with the news and a person's question in it lost the question.
#[test]
fn a_question_refused_together_with_news_is_answered_on_its_own() {
    let refused = || Err(ModelError::Refused("safety".into()));
    for news_first in [true, false] {
        let (writing, written) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let gone = Mutex::new(gone);
        let held = AtomicBool::new(false);
        let w = nora_asked_with(
            |_, _| Ok(say("Tram A is 2 euros cheaper.")),
            move |request| {
                // What it reads in this turn: all since the last answer, which a second look quotes.
                let answered =
                    |m: &&Message| m.role != Role::Assistant || !m.tool_uses().is_empty();
                let turn = request.messages.iter().rev().take_while(answered);
                let turn = turn.filter(|m| !crate::quiet_looks::is_look(m));
                let read: String = turn.map(Message::text).collect();
                let asked = read.contains("Is it raining?");
                let news = read.contains(NEWS);
                if !news && !asked {
                    return None;
                }
                let opens_it = if news_first { news } else { asked };
                if opens_it && !(news && asked) && !held.swap(true, Ordering::SeqCst) {
                    writing.send(()).unwrap();
                    gone.lock().unwrap().recv().unwrap();
                    // A step, so what came meanwhile is read in this turn.
                    return Some(Ok(call("look", "read_file", json!({"path": "none.md"}))));
                }
                Some(match (news, asked) {
                    (true, true) => refused(),
                    (true, false) => Ok(say("Tram A it is.")),
                    _ => Ok(say("No, it's dry.")),
                })
            },
        );
        std::thread::scope(|s| {
            if news_first {
                s.spawn(|| w.run_on());
                written.recv_timeout(Duration::from_secs(30)).unwrap();
                w.teams().nora_sends("msg-8", "Is it raining?");
                go.send(()).unwrap();
            } else {
                w.teams().nora_sends("msg-8", "Is it raining?");
                written.recv_timeout(Duration::from_secs(30)).unwrap();
                for _ in 0..3 {
                    w.clock.advance(MINUTE);
                    w.scheduler.tick();
                }
                go.send(()).unwrap();
            }
        });
        w.run_on();
        assert_eq!(
            w.texts(),
            ["On it.", "No, it's dry.", "Tram A it is."],
            "news first: {news_first}"
        );
    }
}

/// A job wrote straight to a friend whose chat had no message yet.
#[test]
fn a_job_writes_to_a_quiet_friend_through_their_chats_own_turn() {
    let w = nora_asked(
        |prompt, request| {
            let to = |id: &str, chat: &str| {
                let input = json!({"sense": "teams", "conversation_id": chat, "text": "Halfway."});
                Ok(call(id, "send_message", input))
            };
            let results = request.messages.iter().filter(|m| {
                (m.content.iter()).any(|b| matches!(b, ouro_core::ContentBlock::ToolResult { .. }))
            });
            // Oli isn't told which session brought it, so his chat's turn is answered here.
            if prompt.contains("Halfway.") {
                return Ok(say("Hi Oli, half of it is done."));
            }
            match results.count() {
                0 => to("known", "oli-ext"),
                1 => to("nobody", "conv-empty"),
                _ => {
                    let last = format!("{:?}", request.messages.last().unwrap());
                    assert!(last.contains("nothing was sent"), "{last}");
                    Ok(say("Both fares are in the table."))
                }
            }
        },
        |_| Ok(say("All of it is done.")),
    );
    w.run_on();
    let sent = w.teams().sent();
    let sent: Vec<_> = (sent.iter().skip(1))
        .map(|p| (p.conversation_id.as_str(), p.text.as_str()))
        .collect();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent.contains(&("oli-ext", "Hi Oli, half of it is done.")));
    assert!(sent.contains(&("conv-nora", "All of it is done.")));
}

#[test]
fn a_lost_reminder_of_an_asker_with_no_chat_is_on_the_board() {
    let w = world(ScriptedModel::new(|_, _| {
        Err(ModelError::Refused("safety".into()))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.run_on();
    assert_eq!(w.sent(), Vec::<String>::new());
    let board = w.board();
    let row = format!("- job {id} from ");
    let line = board.lines().find(|l| l.starts_with(&row)).unwrap();
    assert!(
        line.contains("stopped before it was done")
            && line.contains("whoever waits for it may not know")
            && !line.contains("tram"),
        "{line}"
    );
    w.say(&id, "Add the night fares");
    assert!(!w.board().contains(&row));
}

/// The turns the daemon begins by itself for a card's step nobody is on, for cards nobody was told
/// of, and for a job's news.
const BY_ITSELF: [&str; 3] = [
    "left-0123456789abcdef-1",
    "tell-0123456789ab-1",
    "wake-handoff-0123456789ab-1",
];

/// A world in which [`World::runs_by_itself`] has a turn write "Pay the fare." to `to`, and that
/// chat's turn answers it with `tell`. Nora's question gets `answer`.
fn fare_for(
    to: &'static str,
    tell: impl Fn() -> Reply + Send + Sync + 'static,
    answer: impl Fn() -> Reply + Send + Sync + 'static,
) -> World {
    nora_asked_with(
        |_, _| Ok(say("Tram A is 2 euros cheaper.")),
        move |request| {
            let prompt = newest_prompt(request);
            if prompt.contains("Say the fare is due") {
                let fare =
                    json!({"sense": "teams", "conversation_id": to, "text": "Pay the fare."});
                return Some(Ok(match has_result(request) {
                    true => say("Seen to."),
                    false => call("write", "send_message", fare),
                }));
            }
            if prompt.contains("2 euros cheaper") {
                return Some(Ok(say("Tram A it is.")));
            }
            if prompt.contains("Pay the fare.") {
                return Some(tell());
            }
            prompt.contains("Is it raining?").then(&answer)
        },
    )
}

impl World {
    fn runs_by_itself(&self, id: &str, to: Option<&str>) {
        let (arc, words) = (self.arc(), "Say the fare is due.".to_string());
        let now = self.clock.now_ms();
        let mut task = arc.wake_task(id.into(), "Fare".into(), words, "family", now);
        if let Some(to) = to {
            task.target_sense = Some("teams".into());
            task.target_conversation_id = Some(to.into());
        }
        arc.create_scheduled_task(&task).unwrap();
    }

    fn turns_about(&self, words: &str) -> usize {
        let requests = self.model.requests();
        let opened = requests.iter().filter(|r| !has_result(r));
        opened.filter(|r| newest_prompt(r).contains(words)).count()
    }
}

#[test]
fn a_wake_addressed_to_the_main_chat_does_not_follow_its_last_thread() {
    let w = fare_for(
        "conv-oli",
        || Ok(say("The fare is due today.")),
        || Ok(say("No, it's dry.")),
    );
    w.run_on();
    w.teams().writes(
        "oli-ext",
        "conv-oli",
        "Is it raining?",
        json!({"message_id":"rain", "reply_to":{"message_id":"weather"}}),
    );
    w.teams().idle();
    w.runs_by_itself(BY_ITSELF[2], None);
    w.run_on();
    let sent = w.teams().sent();
    let fare = sent
        .iter()
        .find(|p| p.text == "The fare is due today.")
        .unwrap();
    assert_eq!(fare.conversation_id, "conv-oli");
    assert_eq!(fare.in_reply_to, None);
    assert_eq!(fare.thread_id, None);
}

/// One of these texted somebody in the night, from outside their chat.
#[test]
fn what_a_turn_the_daemon_began_by_itself_writes_is_said_by_the_chats_own_turn() {
    for id in BY_ITSELF {
        let w = fare_for(
            "conv-nora",
            || Ok(say("The fare is due today.")),
            || panic!("nobody asked"),
        );
        w.run_on();
        w.runs_by_itself(id, None);
        w.run_on();
        assert_eq!(
            w.texts(),
            ["On it.", "Tram A it is.", "The fare is due today."],
            "{id}"
        );
    }
}

#[test]
fn what_the_daemon_began_by_itself_has_for_a_busy_chat_is_said_there_once() {
    for id in BY_ITSELF {
        let (writing, written) = std::sync::mpsc::channel();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let (gone, held) = (Mutex::new(gone), AtomicBool::new(false));
        let w = fare_for(
            "conv-nora",
            || Ok(say("No, it's dry. The fare is due today.")),
            move || {
                if !held.swap(true, Ordering::SeqCst) {
                    writing.send(()).unwrap();
                    gone.lock().unwrap().recv().unwrap();
                }
                Ok(say("No, it's dry."))
            },
        );
        w.run_on();
        w.teams().nora_sends("msg-8", "Is it raining?");
        written.recv_timeout(Duration::from_secs(30)).unwrap();
        w.runs_by_itself(id, None);
        for _ in 0..3 {
            w.clock.advance(MINUTE);
            w.scheduler.tick();
        }
        go.send(()).unwrap();
        w.run_on();
        let texts = w.texts();
        let fares = texts.iter().filter(|t| t.contains("fare is due")).count();
        assert_eq!(fares, 1, "{id}: {texts:?}");
        assert!(!texts.iter().any(|t| t == "Pay the fare."), "{id}");
        assert!(texts.iter().any(|t| t.contains("it's dry")), "{id}");
    }
}

/// A wake made for the chat it writes to isn't run again because that chat said nothing.
#[test]
fn a_chat_may_keep_to_itself_what_the_daemon_began_by_itself_had_for_it() {
    let turns = BY_ITSELF.map(|id| (id, None)).into_iter();
    for (id, to) in turns.chain([
        (BY_ITSELF[2], Some("conv-nora")),
        (BY_ITSELF[2], Some("oli-ext")),
    ]) {
        let quiet = || {
            Ok(call(
                "rest",
                "rest",
                json!({"reason": "It can wait until morning."}),
            ))
        };
        let w = fare_for(to.unwrap_or("conv-nora"), quiet, || panic!("nobody asked"));
        w.run_on();
        w.runs_by_itself(id, to);
        for _ in 0..3 {
            w.run_on();
            w.clock.advance(60 * MINUTE);
        }
        assert_eq!(w.texts(), ["On it.", "Tram A it is."], "{id} {to:?}");
        assert_eq!(w.status(id), "completed");
        assert_eq!(w.turns_about("Say the fare is due"), 1, "{id} {to:?}");
        assert_eq!(w.turns_about("Pay the fare."), 1, "{id} {to:?}");
    }
}

/// These are for somebody whose chat's own turn failed or left something out, and a person's own
/// task isn't the daemon's.
#[test]
fn a_turn_for_a_chat_that_said_nothing_still_writes_there_itself() {
    for id in [
        "left-out-0123456789abcdef",
        "in-doubt-0123456789abcdef",
        "task-0123456789ab",
    ] {
        let w = fare_for(
            "conv-nora",
            || panic!("the chat's turn isn't asked"),
            || panic!("nobody asked"),
        );
        w.run_on();
        w.runs_by_itself(id, None);
        w.run_on();
        assert_eq!(w.texts()[2..], ["Pay the fare."], "{id}");
    }
}

/// A reminder for Nora's chat, or for nobody's, that the model refuses. `tell` answers the chat's
/// turn about it.
fn refused_reminder(
    for_a_chat: bool,
    wrote_first: bool,
    tell: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> World {
    // The reminder's prompt quotes the chat, so it is told from the chat's own turns first.
    let chat = move |request: &ModelRequest| {
        let prompt = newest_prompt(request);
        let to_nora = json!({
            "sense": "teams", "conversation_id": "conv-nora", "text": "Pay the fare.",
        });
        if prompt.contains(NEWS) || prompt.contains("Nobody has told them.") {
            Some(tell(&prompt))
        } else if !prompt.contains("Say the fare is due") {
            None
        } else if wrote_first && !has_result(request) {
            Some(Ok(call("write", "send_message", to_nora)))
        } else {
            Some(Err(ModelError::Refused("cyber".into())))
        }
    };
    let w = nora_asked_with(|_, _| Ok(say("Tram A is 2 euros cheaper.")), chat);
    w.run_on();
    let arc = w.arc();
    let now = w.clock.now_ms();
    let words = "Say the fare is due.".to_string();
    let mut reminder = arc.wake_task("rem-1".into(), "Fare".into(), words, "family", now);
    if for_a_chat {
        reminder.target_sense = Some("teams".into());
        reminder.target_conversation_id = Some("conv-nora".into());
    }
    arc.create_scheduled_task(&reminder).unwrap();
    drop(arc);
    w.run_on();
    w
}

#[test]
fn a_refused_reminder_is_told_in_the_chat_it_was_for() {
    let tell = |prompt: &str| {
        Ok(say(match prompt.contains("A reminder of yours") {
            true => "Your reminder was blocked.",
            false => "Tram A it is.",
        }))
    };
    let w = refused_reminder(true, false, tell);
    let told = ["On it.", "Tram A it is.", "Your reminder was blocked."];
    assert_eq!(w.texts(), told);
    assert_eq!(w.status("rem-1"), "failed");
    let woken = |w: &World| {
        let tasks = w.arc().list_scheduled_tasks().unwrap();
        (tasks.iter()).any(|t| t.id.starts_with("cut-off-refused-rem-1"))
    };
    assert!(!woken(&w), "one turn tells them, not two");
    let news = w.news().pop().unwrap();
    for part in ["its category `cyber`", "`rem-1`", "no finished step"] {
        assert!(news.contains(part), "{part}: {news}");
    }
    assert!(!news.contains("the fare is due"), "{news}");

    let w = refused_reminder(false, false, tell);
    assert_eq!(w.texts(), told[..2], "it was for no chat");
    assert!(woken(&w), "so the agent hears of it");
    let w = refused_reminder(true, true, tell);
    assert_eq!(
        w.texts(),
        [told[0], told[1], "Pay the fare."],
        "it had written"
    );
}

/// Refusing that turn as well leaves the fixed line, once.
#[test]
fn a_refused_reminder_is_told_though_its_telling_is_refused_too() {
    let w = refused_reminder(true, false, |prompt| {
        match prompt.contains("Tram A is 2 euros cheaper.") {
            true => Ok(say("Tram A it is.")),
            false => Err(ModelError::Refused("cyber".into())),
        }
    });
    let texts = w.texts();
    assert_eq!(texts.len(), 3, "{texts:#?}");
    let told = &texts[2];
    assert!(told.contains("pass on a reminder I set up "), "{told}");
    assert!(
        !told.contains("the job") && !told.contains("fare"),
        "{told}"
    );
}

const SAFETY: &str = "cyber";

/// Nora's chat has a task for it that runs every hour. `runs` has how
/// each of the task's runs goes, a minute and then an hour apart.
/// `tell` answers the chat's turn about it.
fn hourly(runs: &'static [Run], tell: impl Fn(&str) -> Reply + Send + Sync + 'static) -> World {
    let begun = AtomicUsize::new(0);
    let chat = move |request: &ModelRequest| {
        let prompt = newest_prompt(request);
        if prompt.contains(NEWS) || prompt.contains("Nobody has told them.") {
            return Some(tell(&prompt));
        }
        if prompt.contains("is due for her") {
            let to_nora = json!({
                "sense": "teams", "conversation_id": "conv-nora", "text": "Pay the fare.",
            });
            let n = match has_result(request) {
                true => begun.load(Ordering::SeqCst) - 1,
                false => begun.fetch_add(1, Ordering::SeqCst),
            };
            return Some(match (runs[n], has_result(request)) {
                (Run::Blocked, _) | (Run::Writes, true) => Err(ModelError::Refused(SAFETY.into())),
                (Run::Writes, false) => Ok(call("write", "send_message", to_nora)),
                (Run::Done, _) => Ok(say("Nothing is due.")),
                (Run::Fails, _) => Err(ModelError::InvalidRequest("made up".into())),
            });
        }
        None
    };
    let w = nora_asked_with(|_, _| Ok(say("Tram A is 2 euros cheaper.")), chat);
    w.run_on();
    let (arc, now) = (w.arc(), w.clock.now_ms());
    let words = "Say what is due for her.".to_string();
    let task = ouro_arc::ScheduledTask {
        schedule: "1h".into(),
        one_shot: false,
        target_sense: Some("teams".into()),
        target_conversation_id: Some("conv-nora".into()),
        ..arc.wake_task("hourly-1".into(), "Fares due".into(), words, "family", now)
    };
    arc.create_scheduled_task(&task).unwrap();
    drop(arc);
    for n in 1..=runs.len() {
        w.run_on();
        assert_eq!(w.receipts("hourly-1").len(), n);
        w.clock.advance(55 * MINUTE);
    }
    w
}

#[derive(Clone, Copy)]
enum Run {
    Blocked,
    /// Writes in the chat, and is then refused.
    Writes,
    Done,
    Fails,
}

impl World {
    fn receipts(&self, id: &str) -> Vec<String> {
        let receipts = self.arc().list_habit_receipts(Some(id)).unwrap();
        receipts.into_iter().map(|r| r.outcome).collect()
    }

    /// What the agent was woken with in private because `id` was blocked.
    fn woken_about(&self, id: &str) -> Vec<String> {
        let mut tasks = self.arc().list_scheduled_tasks().unwrap();
        tasks.retain(|t| t.id.starts_with(&format!("cut-off-refused-{id}-")));
        assert!(tasks.iter().all(|t| t.target_sense.is_none()));
        tasks.into_iter().map(|t| t.prompt).collect()
    }
}

fn tells(prompt: &str) -> Reply {
    Ok(say(match prompt.contains("A repeating task of yours") {
        true => "It was blocked, and runs again in an hour.",
        false => "Tram A it is.",
    }))
}

const TOLD: &str = "It was blocked, and runs again in an hour.";

#[test]
fn a_repeating_task_that_is_blocked_is_told_in_its_chat_once() {
    let w = hourly(&[Run::Blocked], tells);
    assert_eq!(w.texts(), ["On it.", "Tram A it is.", TOLD]);
    assert_eq!(w.status("hourly-1"), "active");
    assert!(w.woken_about("hourly-1").is_empty(), "one turn tells them");
    let news = w.news().pop().unwrap();
    let next = w.arc().get_scheduled_task("hourly-1").unwrap().unwrap();
    let next = ouro_arc::format_iso8601_utc(next.body.next_run_ms.unwrap());
    let next = format!("It runs again at {next}.");
    for part in ["its category `cyber`", "`hourly-1`", next.as_str()] {
        assert!(news.contains(part), "{part}: {news}");
    }
    assert!(!news.contains("is due for her"), "{news}");

    use Run::{Blocked, Done, Fails};
    let w = hourly(&[Blocked, Fails, Blocked, Blocked], tells);
    assert_eq!(w.texts(), ["On it.", "Tram A it is.", TOLD], "only once");
    let woken = w.woken_about("hourly-1");
    assert_eq!(woken.len(), 1, "{woken:#?}");
    assert!(
        woken[0].contains("refused 2 runs of your repeating task `hourly-1`")
            && !woken[0].contains("is due for her"),
        "{}",
        woken[0]
    );

    let w = hourly(&[Blocked, Blocked, Done, Blocked], tells);
    assert_eq!(w.texts()[2..], [TOLD, TOLD], "it had run since");
    let told = |r: &ModelRequest| newest_prompt(r).contains("A model refused 2 runs of this");
    assert_eq!(w.model.requests().iter().filter(|r| told(r)).count(), 1);
    assert_eq!(w.woken_about("hourly-1").len(), 1);
}

#[test]
fn a_blocked_repeating_task_that_wrote_in_its_chat_leaves_it_at_that() {
    let w = hourly(&[Run::Writes], tells);
    assert_eq!(w.texts(), ["On it.", "Tram A it is.", "Pay the fare."]);
}

/// A message handed to the turn running in the chat reaches it too.
#[test]
fn a_blocked_repeating_task_whose_words_a_running_turn_says_leaves_it_at_that() {
    let (writing, written) = std::sync::mpsc::channel();
    let (go, gone) = std::sync::mpsc::channel::<()>();
    let gone = Mutex::new(gone);
    let held = AtomicBool::new(false);
    let w = nora_asked_with(
        |_, _| Ok(say("Tram A is 2 euros cheaper.")),
        move |request| {
            let prompt = newest_prompt(request);
            if prompt.contains("is due for her") {
                let fare = json!({
                    "sense": "teams", "conversation_id": "conv-nora", "text": "Pay the fare.",
                });
                return Some(match has_result(request) {
                    true => Err(ModelError::Refused(SAFETY.into())),
                    false => Ok(call("write", "send_message", fare)),
                });
            }
            let all = request.messages.iter().map(Message::text);
            let all = all.collect::<Vec<_>>().join("\n");
            if all.contains("Is it raining?") && !held.swap(true, Ordering::SeqCst) {
                writing.send(()).unwrap();
                gone.lock().unwrap().recv().unwrap();
            }
            (all.contains("Is it raining?") || prompt.contains(NEWS))
                .then(|| Ok(say("It's dry. Pay the fare.")))
        },
    );
    w.run_on();
    let (arc, now) = (w.arc(), w.clock.now_ms());
    let words = "Say what is due for her.".to_string();
    let task = ouro_arc::ScheduledTask {
        schedule: "1h".into(),
        one_shot: false,
        target_sense: Some("teams".into()),
        target_conversation_id: Some("conv-nora".into()),
        ..arc.wake_task("hourly-1".into(), "Fares due".into(), words, "family", now)
    };
    arc.create_scheduled_task(&task).unwrap();
    w.teams().nora_sends("msg-8", "Is it raining?");
    written.recv_timeout(Duration::from_secs(30)).unwrap();
    w.clock.advance(MINUTE);
    w.scheduler.tick();
    go.send(()).unwrap();
    w.teams().idle();
    w.run_on();
    assert_eq!(w.receipts("hourly-1"), ["refused"]);
    let sends = w.model.requests();
    let handed = |r: &ModelRequest| {
        (r.messages.iter().flat_map(|m| &m.content)).any(|block| match block {
            ContentBlock::ToolResult { content, .. } => content.contains("\"handed\":true"),
            _ => false,
        })
    };
    assert!(sends.iter().any(handed), "it was handed over");
    let told = |r: &ModelRequest| {
        (r.messages.iter()).any(|m| m.text().contains("A repeating task of yours"))
    };
    assert!(!sends.iter().any(told));
}

/// A chat's turn may decide that nobody there would miss it. Refusing that turn leaves a fixed line.
#[test]
fn a_blocked_repeating_task_is_told_as_its_chats_turn_decides() {
    let about_it = |prompt: &str| !prompt.contains("Tram A is 2 euros cheaper.");
    let w = hourly(&[Run::Blocked], move |prompt| match about_it(prompt) {
        true => Ok(call(
            "rest",
            "rest",
            json!({"reason": "Nobody waits for it."}),
        )),
        false => tells(prompt),
    });
    assert_eq!(w.texts(), ["On it.", "Tram A it is."]);

    let w = hourly(
        &[Run::Blocked, Run::Blocked],
        move |prompt| match about_it(prompt) {
            true => Err(ModelError::Refused(SAFETY.into())),
            false => tells(prompt),
        },
    );
    let texts = w.texts();
    assert_eq!(texts.len(), 3, "{texts:#?}");
    for part in ["what I do here regularly", "try it again at its next time"] {
        assert!(texts[2].contains(part), "{part}: {}", texts[2]);
    }
    assert!(!texts[2].contains("due for her"), "{}", texts[2]);
}

/// The chat is no place to tell it when nobody there is trusted with it, so the agent hears.
#[test]
fn a_blocked_repeating_task_whose_chat_cant_be_told_wakes_the_agent() {
    let w = world(ScriptedModel::new(|_, _| {
        Err(ModelError::Refused(SAFETY.into()))
    }));
    let (arc, now) = (w.arc(), w.clock.now_ms());
    let words = "Say what is due for her.".to_string();
    let task = ouro_arc::ScheduledTask {
        schedule: "1h".into(),
        one_shot: false,
        target_sense: Some("teams".into()),
        target_conversation_id: Some("conv-nobody".into()),
        ..arc.wake_task("hourly-1".into(), "Fares due".into(), words, "family", now)
    };
    arc.create_scheduled_task(&task).unwrap();
    w.run_on();
    assert_eq!(w.sent(), Vec::<String>::new());
    let woken = w.woken_about("hourly-1");
    assert_eq!(woken.len(), 1, "{woken:#?}");
    assert!(woken[0].contains("refused a run of your repeating task"));
    w.clock.advance(55 * MINUTE);
    w.run_on();
    assert_eq!(w.receipts("hourly-1"), ["refused", "refused"]);
    assert_eq!(w.woken_about("hourly-1").len(), 1, "once for the whole row");
}

/// The next run of a habit reads that the last was blocked, without its words, and two in a row
/// wake the agent once.
#[test]
fn a_blocked_habit_is_known_to_its_next_run_and_then_wakes_the_agent() {
    let w = world(ScriptedModel::new(|_, request| {
        match newest_prompt(request).contains("Look at the tide") {
            true => Err(ModelError::Refused(SAFETY.into())),
            false => Ok(say("Seen.")),
        }
    }));
    let habit = "---\ncadence: 1h\nstatus: active\n---\nLook at the tide.";
    std::fs::write(w.root.join("habits/tide.md"), habit).unwrap();
    w.run_on();
    assert_eq!(w.receipts("tide"), ["refused"]);
    assert!(w.woken_about("tide").is_empty());
    for n in 2..=3 {
        w.clock.advance(55 * MINUTE);
        w.run_on();
        assert_eq!(w.receipts("tide").len(), n);
        let woken = w.woken_about("tide");
        assert_eq!(woken.len(), 1, "{woken:#?}");
        assert!(woken[0].contains("refused 2 runs of your habit `tide`"));
        assert!(!woken[0].contains("Look at the tide"));
    }
    let requests = w.model.requests();
    let runs: Vec<&ModelRequest> = (requests.iter())
        .filter(|r| newest_prompt(r).contains("Look at the tide"))
        .collect();
    let prompts: Vec<_> = runs.into_iter().map(newest_prompt).collect();
    assert_eq!(prompts.len(), 3);
    assert!(!prompts[0].contains("A model refused"), "{}", prompts[0]);
    for (prompt, known) in [
        (&prompts[1], "a run of this"),
        (&prompts[2], "2 runs of this"),
    ] {
        assert!(
            prompt.contains(&format!("A model refused {known}")),
            "{prompt}"
        );
    }
}

#[test]
fn a_try_that_finished_is_told_though_another_was_refused() {
    let w = world(model(|prompt, _| {
        match prompt.contains("This is try 1 of 2") {
            true => Err(ModelError::Refused("safety".into())),
            false => Ok(say("Tram A is 2 euros cheaper.")),
        }
    }));
    let mut job = comparison();
    job["tries"] = json!(2);
    w.hand_off(&job);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    for part in [
        "Try 1 (`",
        "the model refused its turn",
        "Tram A is 2 euros cheaper.",
        "Give them the result above",
    ] {
        assert!(sent[0].contains(part), "{part}: {}", sent[0]);
    }
    assert!(!sent[0].contains("Tell them it stopped"), "{}", sent[0]);
}

/// Nora hands off a job that touches a file, and `texts` come in while it is at work. Each has a
/// turn of its own, which `chat` answers given the file, its session and the job's id. The job goes
/// on once all have begun or, with `told`, have run a call. With `by_helper` a sub-agent of the job
/// touches the file.
/// Returns the file and what the job was told, its newest words in each request.
fn texts_during_a_change(
    sessions: &[&'static str],
    told: bool,
    by_helper: bool,
    chat: impl Fn(&Path, &str, &str, &ModelRequest) -> Reply + Send + Sync + 'static,
) -> (World, PathBuf, Vec<String>) {
    let running = Arc::new(OnceLock::<Arc<Daemon>>::new());
    let (daemon, chat) = (Arc::clone(&running), Arc::new(chat));
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let command = format!("touch '{}'", ran.display());
    let (file, sessions) = (ran.clone(), sessions.to_vec());
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (words, begun) = (Arc::clone(&heard), AtomicUsize::new(0));
    let turns = Arc::new(std::sync::Mutex::new(Vec::new()));
    let open = Arc::clone(&turns);
    let w = world(model(move |prompt, request| {
        let touch = || call("own", "shell", json!({"command": command}));
        if request
            .messages
            .iter()
            .any(|m| m.text().contains("Helper:"))
        {
            return Ok(if has_result(request) {
                say("Done here.")
            } else {
                touch()
            });
        }
        let of_the_job = |m: &Message| m.text().contains("This job was handed to you");
        if !request.messages.iter().any(of_the_job) {
            return Ok(if has_result(request) {
                say("On it.")
            } else {
                call("off", "hand_off", comparison())
            });
        }
        words.lock().unwrap().push(prompt.to_string());
        match (begun.fetch_add(1, Ordering::SeqCst), by_helper) {
            (0, _) => {}
            (1, true) => {
                let mut results = request.messages.iter().flat_map(|m| &m.content);
                let started = results.find_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => {
                        serde_json::from_str::<Value>(content).ok()
                    }
                    _ => None,
                });
                let id = started.unwrap()["id"].clone();
                return Ok(call("wait", "subagent_wait", json!({"id": id})));
            }
            _ => return Ok(say("Tram A is 2 euros cheaper.")),
        }
        let store = daemon.get().unwrap().arc_store().unwrap();
        let mut jobs = store.list_scheduled_tasks().unwrap().into_iter();
        let id = jobs.find(|t| t.id.starts_with("handoff-")).unwrap().id;
        let (started, starts) = std::sync::mpsc::channel();
        for &session in &sessions {
            let (daemon, chat) = (Arc::clone(daemon.get().unwrap()), Arc::clone(&chat));
            let (file, id, started) = (file.clone(), id.clone(), started.clone());
            open.lock().unwrap().push(std::thread::spawn(move || {
                let mut req = text_from_nora("teams", Trust::Family, "one more thing");
                req.session = session.into();
                let model = ScriptedModel::new(move |_, request| {
                    if !told || has_result(request) {
                        let _ = started.send(());
                    }
                    chat(&file, session, &id, request)
                });
                daemon.run_turn_arc(&req, model).unwrap();
            }));
        }
        for _ in &sessions {
            starts.recv_timeout(Duration::from_secs(30)).unwrap();
        }
        Ok(if by_helper {
            let task = json!({"task": "Helper: touch the file.", "allowed_tools": ["shell"]});
            call("start", "subagent_spawn", task)
        } else {
            touch()
        })
    }));
    let _ = running.set(Arc::clone(&w.daemon));
    let req = text_from_nora("teams", Trust::Family, "compare the trams");
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&req, model).unwrap();
    w.settle();
    for turn in turns.lock().unwrap().drain(..) {
        turn.join().unwrap();
    }
    let heard = std::mem::take(&mut *heard.lock().unwrap());
    // The folder goes with the test's process.
    let _ = dir.keep();
    (w, ran, heard)
}

#[test]
fn a_job_reads_what_its_chat_told_it_while_its_sub_agent_keeps_working() {
    for by_helper in [false, true] {
        let chat = ["teams:conv-nora"];
        let (w, ran, heard) = texts_during_a_change(&chat, true, by_helper, |_, _, id, request| {
            if has_result(request) {
                return Ok(say("I told it."));
            }
            let words = json!({"id": id, "say": "Don't touch the file."});
            Ok(call("tell", "hand_off", words))
        });
        assert_eq!(
            ran.exists(),
            by_helper,
            "the parent reads its news first; the child keeps working"
        );
        let told = heard.iter().any(|h| h.contains("Don't touch the file."));
        assert!(told, "{heard:#?}");
        assert_eq!(w.sent().len(), 1);
    }
}

#[test]
fn a_job_that_goes_on_after_a_yes_reads_what_it_was_told_first_too() {
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let w = world_with_tool(
        model(|_, request| {
            let of_the_job = |m: &Message| m.text().contains("This job was handed to you");
            Ok(if request.messages.iter().any(of_the_job) {
                call("step", "synthetic_step", json!({}))
            } else if has_result(request) {
                say("On it.")
            } else {
                call("off", "hand_off", comparison())
            })
        }),
        Some(Arc::new(Step(Arc::default()))),
    );
    let req = text_from_nora("teams", Trust::Family, "compare the trams");
    let chat = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    w.daemon.run_turn_arc(&req, chat).unwrap();
    w.settle();
    let jobs = w.arc().list_scheduled_tasks().unwrap();
    let id = jobs.iter().find(|t| t.id.starts_with("handoff-")).unwrap();
    let id = id.id.clone();
    let approvals = w.daemon.approvals_snapshot().unwrap();
    let approval = &approvals["approvals"][0];
    let answer = ouro_core::policy::ApprovalAnswer {
        checkpoint_id: approval["checkpoint_id"].as_str().unwrap().into(),
        digest: approval["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let (daemon, file) = (Arc::clone(&w.daemon), ran.clone());
    let turn = Arc::new(std::sync::Mutex::new(None));
    let open = Arc::clone(&turn);
    let resumed = ScriptedModel::new(move |n, _| {
        if n > 0 {
            return Ok(say("I left the file alone."));
        }
        let (started, starts) = std::sync::mpsc::channel();
        let (daemon, id) = (Arc::clone(&daemon), id.clone());
        *open.lock().unwrap() = Some(std::thread::spawn(move || {
            let model = ScriptedModel::new(move |_, request| {
                if has_result(request) {
                    let _ = started.send(());
                    return Ok(say("I told it."));
                }
                let words = json!({"id": id, "say": "Don't touch the file."});
                Ok(call("tell", "hand_off", words))
            });
            let req = text_from_nora("teams", Trust::Family, "one more thing");
            daemon.run_turn_arc(&req, model).unwrap();
        }));
        starts.recv_timeout(Duration::from_secs(30)).unwrap();
        let command = format!("touch '{}'", file.display());
        Ok(call("own", "shell", json!({"command": command})))
    });
    let model = Arc::clone(&resumed) as Arc<dyn ModelExecutor>;
    let lane = ouro_mind::LaneName::Outward;
    let result = w.daemon.decide_approval_arc(&answer, None, lane, model);
    assert_eq!(result.unwrap().text, "I left the file alone.");
    turn.lock().unwrap().take().unwrap().join().unwrap();
    assert!(!ran.exists(), "it did what Nora had just stopped");
}

#[test]
fn a_new_message_never_makes_a_job_wait() {
    let chats = ["teams:conv-nora", "teams:conv-ola", "teams:conv-nora#msg-9"];
    let (_w, ran, _) = texts_during_a_change(&chats, false, false, |file, session, _, _| {
        for _ in 0..200 {
            if file.exists() {
                return Ok(say("Hi."));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the job waited for {session}");
    });
    assert!(ran.exists());
}

/// Runs reminder `wake` after restarts cut it off until it was given up.
fn cut_off_wake(w: &mut World, wake: &str) {
    let arc = w.arc();
    let due = arc.get_scheduled_task(wake).unwrap().unwrap().body;
    let due = due.next_run_ms.unwrap();
    w.clock.advance(due.saturating_sub(w.clock.now_ms()));
    let session = format!("scheduled:{wake}");
    let key = format!("{session}:{due}");
    crate::restart_resumes_turns::cut_off(&arc, &session, &key, 3, false);
    drop(arc);
    w.teams.take().unwrap().close(&w.daemon);
    (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
    w.daemon.interrupted_turns().unwrap();
    let ticked = w.scheduler.tick();
    // What tells of it may run in the same pass.
    assert_eq!(ticked.tasks_ran[0], wake, "{ticked:?}");
}

/// The turn of `task` gives its line to the chat, whose own turn is given up before it says it.
fn lose_in_a_busy_chat(w: &mut World, task: &ouro_arc::ScheduledTask) {
    let arc = w.arc();
    let task = arc.get_scheduled_task(&task.id).unwrap().unwrap().body;
    let due = task.next_run_ms.unwrap();
    w.clock.advance(due.saturating_sub(w.clock.now_ms()));
    let now = w.clock.now_ms();
    let claimed = arc.claim_due_scheduled_task(now, "old", false, &[]);
    assert_eq!(claimed.unwrap().unwrap().task.id, task.id);
    let run = format!("scheduled:{}:{due}", task.id);
    let payload = json!({"session": format!("scheduled:{}", task.id)});
    let event = |key| ouro_arc::InboundEvent {
        transport: "test",
        idempotency_key: key,
        payload: &payload,
    };
    arc.record_inbound(&event(&run), due).unwrap();
    arc.begin_turn(&run, 3, due).unwrap();
    let relay = event("relay");
    arc.record_inbound_for_reminder(&relay, due, Some((&run, "send")))
        .unwrap();
    arc.fail_turn("relay", "the sense gave up", 0).unwrap();
    arc.complete_turn(&run).unwrap();
    drop(arc);
    w.teams.take().unwrap().close(&w.daemon);
    (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
}

/// A reminder that restarts cut off wakes the agent first. The board has the job only when that turn
/// is refused, or never tells the chat.
#[test]
fn a_wake_that_restarts_cut_off_goes_to_the_agent_and_to_the_board_only_if_that_tells_nobody() {
    // How the notice's turn goes, how often it is asked, and whether the chat is told.
    for (ends, asked, told) in [
        ("sends", 2, true),
        ("sends, then is refused", 2, true),
        ("is refused", 1, false),
        ("sends nothing", 3, false),
        ("is cut off and fails", 3, false),
        ("fails, then a busy chat loses it", 1, false),
    ] {
        let mut w = world(model(move |prompt, request| {
            let refused = || Err(ModelError::Refused("safety".into()));
            if !prompt.contains("[Scheduled Task: Cut off: ") {
                return Ok(say("Tram A is cheaper."));
            }
            match (ends, has_result(request)) {
                ("is refused", _) | ("sends, then is refused", true) => refused(),
                ("is cut off and fails" | "fails, then a busy chat loses it", _) => {
                    Err(ModelError::Invalid("not now".into()))
                }
                ("sends nothing", _) | (_, true) => Ok(say("Done.")),
                _ => {
                    let to = json!({"sense": "teams", "conversation_id": "conv-nora",
                                    "in_reply_to": "msg-7", "text": "Tram A is cheaper."});
                    Ok(call("send", "send_message", to))
                }
            }
        }));
        let id = w.hand_off(&comparison()).remove(0);
        let wake = format!("wake-{id}-1");
        // The job runs; the scan after it makes the reminder, which must not run yet.
        w.clock.advance(1_000);
        w.scheduler.tick();
        let found = scan(&w.daemon, w.clock.now_ms());
        assert!(found.errors.is_empty(), "{:?}", found.errors);
        for _ in 0..3 {
            cut_off_wake(&mut w, &wake);
        }
        assert_eq!(w.status(&wake), "failed");
        let mut tasks = w.arc().list_scheduled_tasks().unwrap();
        tasks.retain(|t| t.id.starts_with("cut-off-"));
        assert_eq!(tasks.len(), 1, "{ends}: {tasks:?}");
        if ends == "is cut off and fails" {
            for _ in 0..4 {
                cut_off_wake(&mut w, &tasks[0].id);
                assert_eq!(w.status(&tasks[0].id), "active", "it is told until heard");
            }
        }
        if ends == "fails, then a busy chat loses it" {
            lose_in_a_busy_chat(&mut w, &tasks[0]);
        }
        w.run_on();
        w.run_on();
        let prompts = w.model.requests();
        let prompts = prompts.iter().map(newest_prompt);
        let notices = prompts.filter(|p| p.contains("[Scheduled Task: Cut off: "));
        assert_eq!(notices.count(), asked, "{ends}");
        let hears: &[&str] = if told { &["Tram A is cheaper."] } else { &[] };
        assert_eq!(w.sent(), hears, "{ends}");
        let unheard = w.board().contains(&format!("- job {id} from "));
        assert_eq!(unheard, !told, "{ends}");
    }
}

#[test]
fn a_cut_off_wake_no_chat_waits_for_is_on_the_board_once_its_notice_is_lost_too() {
    let mut w = world(model(|prompt, _| {
        match prompt.contains("[Scheduled Task: Cut off: ") {
            true => Err(ModelError::Invalid("not now".into())),
            false => Ok(say("Tram A is cheaper.")),
        }
    }));
    let mut job = comparison();
    job.as_object_mut().unwrap().remove("answer_to");
    job.as_object_mut().unwrap().remove("words");
    let id = w.hand_off(&job).remove(0);
    let wake = format!("wake-{id}-1");
    w.clock.advance(1_000);
    w.scheduler.tick();
    let found = scan(&w.daemon, w.clock.now_ms());
    assert!(found.errors.is_empty(), "{:?}", found.errors);
    for _ in 0..3 {
        cut_off_wake(&mut w, &wake);
    }
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let notice = tasks.iter().find(|t| t.id.starts_with("cut-off-"));
    let notice = notice.expect("the agent is told first").id.clone();
    let row = format!("- job {id} from ");
    assert_eq!(w.status(&notice), "active", "it failed once, or hasn't run");
    assert!(!w.board().contains(&row));
    for _ in 0..4 {
        cut_off_wake(&mut w, &notice);
        assert_eq!(w.status(&notice), "active", "it is told until heard");
    }
    w.run_on();
    w.run_on();
    assert!(w.board().contains(&row), "{}", w.board());
    assert_eq!(w.sent(), Vec::<String>::new());
}

/// A reminder for a chat outlives the job that set it up, and so does what tells of it. What tells
/// of a task the job would have gone on by stays the job's, to be cancelled with it.
#[test]
fn what_tells_of_a_cut_off_task_a_job_set_up_outlives_the_job_only_if_it_was_for_a_chat() {
    for for_a_chat in [true, false] {
        tells_of_a_jobs_task(for_a_chat);
    }
}

fn tells_of_a_jobs_task(for_a_chat: bool) {
    let mut w = world(model(|_, _| Ok(say("Done."))));
    let id = w.hand_off(&comparison()).remove(0);
    if !for_a_chat {
        // The job is over, so its task runs a turn of its own.
        w.settle();
    }
    let arc = w.arc();
    let now = w.clock.now_ms();
    let mut reminder = arc.wake_task(
        "rem-1".into(),
        "Trams".into(),
        "Say it.".into(),
        "family",
        now,
    );
    reminder.created_by_session = Some(format!("scheduled:{id}"));
    if for_a_chat {
        reminder.target_sense = Some("teams".into());
        reminder.target_conversation_id = Some("conv-nora".into());
    }
    arc.create_scheduled_task(&reminder).unwrap();
    if for_a_chat {
        arc.cancel_scheduled_task(&id).unwrap();
    }
    drop(arc);
    for _ in 0..3 {
        cut_off_wake(&mut w, "rem-1");
    }
    let tasks = w.arc().list_scheduled_tasks().unwrap();
    let notice = tasks.iter().find(|t| t.id.starts_with("cut-off-")).unwrap();
    let the_jobs = notice.created_by_session == reminder.created_by_session;
    assert_eq!(the_jobs, !for_a_chat, "{notice:?}");
    assert_eq!(w.status("rem-1"), "failed");
    w.settle();
    let requests = w.model.requests();
    let mut prompts = requests.iter().map(newest_prompt);
    assert!(prompts.any(|p| p.contains("[Scheduled Task: Cut off: Trams")));
}

/// A coding tool made of files in its folder, each beginning with the job's id: `status` shows
/// what the test wrote, and the others write down what they were given.
#[cfg(unix)]
struct Kit {
    w: World,
    folder: tempfile::TempDir,
}

#[cfg(unix)]
impl Kit {
    fn new() -> Self {
        Self::with(model(|_, _| Ok(say("The strand did it."))))
    }

    fn with(model: Arc<ScriptedModel>) -> Self {
        let kit = Self {
            w: world(model),
            folder: tempfile::tempdir().unwrap(),
        };
        kit.set_up(
            r#"printf %s "$OURO_TEXT" > "$OURO_JOB.brief" && echo "session-7""#,
            r#"echo "$OURO_HANDLE" > "$OURO_JOB.stopped""#,
        );
        kit
    }

    fn set_up(&self, start: &str, stop: &str) {
        let path = self.w.root.join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        agent["codingTools"] = json!({"kit": {
            "start": start,
            "status": r#"cat "$OURO_JOB.status""#,
            "say": r#"printf '%s: %s' "$OURO_HANDLE" "$OURO_TEXT" > "$OURO_JOB.said""#,
            "stop": stop,
        }});
        std::fs::write(path, agent.to_string()).unwrap();
    }

    /// Changes one of the four commands.
    fn set(&self, which: &str, command: &str) {
        let path = self.w.root.join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        agent["codingTools"]["kit"][which] = json!(command);
        std::fs::write(path, agent.to_string()).unwrap();
    }

    /// Lets the scheduler look several times, and checks that no more than `n` messages were sent.
    fn sent_only(&self, n: usize) {
        for _ in 0..10 {
            self.w.settle();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let sent = self.w.sent();
        assert_eq!(sent.len(), n, "{sent:#?}");
    }

    fn listed(&self, id: &str) -> Value {
        let input = json!({"id": id});
        let (text, _) = self.w.tool(Trust::Family, "list_scheduled_tasks", &input);
        serde_json::from_str::<Value>(&text).unwrap()["scheduled_tasks"][0].clone()
    }

    fn job(&self) -> Value {
        let mut job = comparison();
        job["to"] = json!("kit");
        job["cwd"] = json!(self.folder.path());
        job
    }

    fn shows(&self, id: &str, status: &Value) {
        std::fs::write(self.file(id, "status"), status.to_string()).unwrap();
    }

    fn file(&self, id: &str, what: &str) -> PathBuf {
        self.folder.path().join(format!("{id}.{what}"))
    }

    fn read(&self, id: &str, what: &str) -> String {
        std::fs::read_to_string(self.file(id, what)).unwrap_or_default()
    }

    /// Lets the scheduler go on until `n` messages were sent, and returns the newest.
    fn sent(&self, n: usize) -> String {
        for _ in 0..600 {
            self.w.settle();
            let mut sent = self.w.sent();
            assert!(sent.len() <= n, "{sent:#?}");
            if sent.len() == n {
                return sent.remove(n - 1);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("{n} messages never came: {:#?}", self.w.sent());
    }
}

#[cfg(unix)]
#[test]
fn a_coding_tool_does_the_job_asks_and_hands_back_its_result() {
    let mut kit = Kit::new();
    let mut job = kit.job();
    job["part_of"] = json!("trips/lisbon, getting about");
    let id = kit.w.hand_off(&job).remove(0);
    let brief = kit.read(&id, "brief");
    assert!(
        brief.contains(&format!("in their words:\n{WORDS}\n")),
        "{brief}"
    );
    // The tool can't look up the agent's plan, so it isn't told to read it.
    assert!(
        brief.contains("Part of: trips/lisbon, getting about\n")
            && !brief.contains("read it first"),
        "{brief}"
    );
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    let asks = kit.sent(1);
    assert!(asks.contains("It asks: Which year?"), "{asks}");

    // The daemon restarts, and the tool goes on showing its question until it has read the answer.
    let (daemon, scheduler) = open(&kit.w.root, &kit.w.clock, &kit.w.model);
    let old = kit.w.teams.take().unwrap();
    old.close(&kit.w.daemon);
    kit.w.teams = Some(TeamsSense::connect(&daemon, &kit.w.root));
    (kit.w.daemon, kit.w.scheduler) = (daemon, scheduler);
    kit.w.say(&id, "2024, \"please\"\n— Nora");
    assert_eq!(kit.read(&id, "said"), "session-7: 2024, \"please\"\n— Nora");
    for _ in 0..10 {
        kit.w.settle();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(kit.w.sent(), Vec::<String>::new());

    kit.shows(
        &id,
        &json!({"state": "stopped", "text": "The 2024 fares are in."}),
    );
    let ended = kit.sent(1);
    assert!(
        ended.contains("It finished, and says:\nThe 2024 fares are in."),
        "{ended}"
    );
    assert_eq!(kit.w.status(&id), "completed");
    kit.w.say(&id, "Add tram C");
    kit.shows(
        &id,
        &json!({"state": "stopped", "why": "out of credit", "text": "C is left."}),
    );
    let early = kit.sent(2);
    assert!(early.contains("It stopped early: out of credit"), "{early}");
}

#[cfg(unix)]
#[test]
fn a_coding_tool_that_goes_quiet_or_cannot_be_read_is_told_of_once() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.w.settle();
    kit.w.clock.advance(16 * MINUTE);
    let quiet = kit.sent(1);
    for part in ["gone quiet", "can't be read", "No such file"] {
        assert!(quiet.contains(part), "{part}: {quiet}");
    }
    assert!(!quiet.contains("peek_session"), "{quiet}");
    kit.w.clock.advance(16 * MINUTE);
    kit.w.settle();
    assert_eq!(kit.w.sent().len(), 1);
    kit.shows(
        &id,
        &json!({"state": "stopped", "text": "All fares are in."}),
    );
    assert!(kit.sent(2).contains("All fares are in."));
}

/// Every chat carries a tool's description before anyone's first word, so what can't work isn't in it.
#[cfg(unix)]
#[test]
fn an_agent_hears_of_handing_a_job_to_a_coding_tool_only_where_one_is_set_up() {
    let fields = |daemon: &Daemon| {
        let tools = daemon.tool_descriptors().unwrap();
        let hand_off = tools.into_iter().find(|t| t.name == "hand_off").unwrap();
        ["to", "cwd"].map(|field| hand_off.input_schema["properties"][field].clone())
    };
    let without = world(model(|_, _| Ok(say("Done."))));
    assert_eq!(fields(&without.daemon), [Value::Null, Value::Null]);
    // Asked for one anyway, it learns how to have one.
    let mut job = comparison();
    job["to"] = json!("kit");
    job["cwd"] = json!("/");
    let (said, _) = without.tool(Trust::Family, "hand_off", &job);
    assert!(said.contains("codingTools"), "{said}");
    let kit = Kit::with(model(|_, _| Ok(say("Done."))));
    let [to, cwd] = fields(&kit.w.daemon);
    assert!(
        to["description"].as_str().unwrap().contains("(kit)"),
        "{to}"
    );
    assert!(cwd["description"].is_string(), "{cwd}");
}

#[cfg(unix)]
#[test]
fn cancelling_a_coding_tools_job_stops_the_tool_or_says_it_may_still_run() {
    let kit = Kit::new();
    let cancel = |id: &str| {
        let (text, is_error) =
            kit.w
                .tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}));
        assert!(!is_error, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()["job"].clone()
    };
    let id = kit.w.hand_off(&kit.job()).remove(0);
    assert_eq!(cancel(&id), "is stopped");
    assert_eq!(kit.read(&id, "stopped"), "session-7\n");
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.set_up("true", "echo 'no such session' >&2; exit 3");
    let job = cancel(&id).as_str().unwrap().to_string();
    for part in ["may still be running", "exit 3", "no such session"] {
        assert!(job.contains(part), "{part}: {job}");
    }
}

#[cfg(unix)]
#[test]
fn tries_by_a_coding_tool_come_back_together_with_the_one_that_did_not_start() {
    let kit = Kit::new();
    kit.set_up(
        r#"case "$OURO_JOB" in *-2) echo "no room" >&2; exit 1;; esac; echo started"#,
        "true",
    );
    let mut job = kit.job();
    job["tries"] = json!(2);
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &job);
    assert!(!is_error, "{text}");
    let result: Value = serde_json::from_str(&text).unwrap();
    assert!(
        result["not_started"][0]
            .as_str()
            .unwrap()
            .contains("no room"),
        "{text}"
    );
    let first = result["handed_off"][0].as_str().unwrap();
    kit.shows(first, &json!({"state": "stopped", "text": "Tram A."}));
    let sent = kit.sent(1);
    for part in ["All 2 tries are over", "Tram A.", "no room"] {
        assert!(sent.contains(part), "{part}: {sent}");
    }
}

#[cfg(unix)]
#[test]
fn a_job_no_coding_tool_can_take_is_refused_and_leaves_nothing() {
    let kit = Kit::new();
    let with = |key: &str, value: Value| {
        let mut job = kit.job();
        job[key] = value;
        job
    };
    let refused = |trust: Trust, input: &Value, why: &str| {
        let (text, is_error) = kit.w.hand_off_as(trust, input);
        assert!(is_error && text.contains(why), "{input}: {text}");
    };
    refused(Trust::Friend, &kit.job(), "Family trust");
    refused(Trust::Family, &with("to", json!("luna")), "there is `kit`");
    refused(
        Trust::Family,
        &with("cwd", Value::Null),
        "`cwd` is required",
    );
    refused(
        Trust::Family,
        &with("cwd", json!("/nowhere")),
        "`/nowhere` isn't",
    );
    kit.set_up("echo 'sign in first' >&2; exit 4", "true");
    refused(Trust::Family, &kit.job(), "exit 4: sign in first");
    kit.w.settle();
    assert_eq!(kit.w.sent(), Vec::<String>::new());
    let (listed, _) = kit
        .w
        .tool(Trust::Family, "list_scheduled_tasks", &json!({}));
    assert!(!listed.contains("handoff-"), "{listed}");
    kit.set_up("true", "");
    refused(Trust::Family, &kit.job(), "needs all four shell commands");
}

#[cfg(unix)]
#[test]
fn a_reply_of_a_coding_tool_is_told_once_and_the_same_words_again_are_a_new_one() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    let shows = |state: &str, text: &str, turn: u32, at: u32| {
        kit.shows(
            &id,
            &json!({"state": state, "text": text, "turn": turn, "at": at, "why": ""}),
        );
    };
    shows("asking", "Which year?", 1, 1);
    kit.sent(1);
    shows("asking", "Which year?", 1, 2);
    kit.sent_only(1);
    kit.w.say(&id, "2024");
    shows("stopped", "Done.", 2, 3);
    let ended = kit.sent(2);
    assert!(
        ended.contains("It finished, and says:\nDone."),
        "a blank `why` is none: {ended}"
    );
    kit.w.say(&id, "Add tram C");
    shows("stopped", "Done.", 2, 4);
    kit.sent_only(2);
    shows("stopped", "Done.", 3, 5);
    assert!(kit.sent(3).contains("Done."));
}

#[cfg(unix)]
#[test]
fn what_a_coding_tool_did_before_it_is_told_more_comes_back_with_that() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "stopped", "text": "Tram A is in."}));
    let more = json!({"id": id, "say": "Add tram C"});
    kit.set("say", "echo 'not now' >&2; exit 5");
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error && text.contains("Not told."), "{text}");
    assert_eq!(kit.w.status(&id), "completed", "nothing was told");
    kit.set("say", "true");
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(!is_error, "{text}");
    let told: Value = serde_json::from_str(&text).unwrap();
    assert!(
        told["until_now"]
            .as_str()
            .unwrap()
            .contains("Tram A is in."),
        "{text}"
    );
    kit.sent_only(0);
    assert_eq!(kit.w.status(&id), TASK_WATCHING);
    kit.shows(&id, &json!({"state": "stopped", "text": "C is in too."}));
    assert!(kit.sent(1).contains("C is in too."));
}

#[cfg(unix)]
#[test]
fn a_coding_tool_that_keeps_its_output_open_holds_nothing_up() {
    let kit = Kit::new();
    kit.set(
        "start",
        "perl -MPOSIX -e 'fork and exit; POSIX::setsid(); sleep 60'; echo up",
    );
    let began = std::time::Instant::now();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    assert!(began.elapsed().as_secs() < 30, "{:?}", began.elapsed());
    kit.w.say(&id, "Go on");
    assert_eq!(kit.read(&id, "said"), "up: Go on");
}

#[cfg(unix)]
#[test]
fn a_coding_tool_cancelled_while_it_starts_is_stopped_once_it_has() {
    let kit = Kit::new();
    kit.set(
        "start",
        r#"touch "$OURO_JOB.starting"; until [ -e go ]; do sleep 0.05; done; echo late"#,
    );
    let (arc, folder) = (kit.w.arc(), kit.folder.path().to_path_buf());
    let cancels = std::thread::spawn(move || {
        let starting = || {
            let names = std::fs::read_dir(&folder).unwrap();
            names
                .filter_map(|f| f.unwrap().file_name().into_string().ok())
                .find_map(|name| Some(name.strip_suffix(".starting")?.to_string()))
        };
        let id = loop {
            if let Some(id) = starting() {
                break id;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        arc.cancel_scheduled_task(&id).unwrap();
        std::fs::write(folder.join("go"), "").unwrap();
        id
    });
    let (text, _) = kit.w.hand_off_as(Trust::Family, &kit.job());
    let id = cancels.join().unwrap();
    assert!(text.contains("is stopped"), "{text}");
    assert_eq!(kit.read(&id, "stopped"), "late\n");
    kit.sent_only(0);
}

#[cfg(unix)]
#[test]
fn the_list_shows_where_a_coding_tool_stands_and_a_finished_one_can_be_closed() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "stopped", "text": "Both are in."}));
    assert!(kit.sent(1).contains("`cancel_scheduled_task` closes it"));
    let tool = kit.listed(&id)["coding_tool"].clone();
    assert_eq!(
        (&tool["name"], &tool["shows"]),
        (&json!("kit"), &json!("Both are in."))
    );
    let (text, is_error) = kit
        .w
        .tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}));
    assert!(!is_error, "{text}");
    assert_eq!(kit.read(&id, "stopped"), "session-7\n");
    kit.sent_only(1);
}

#[cfg(unix)]
#[test]
fn only_the_chat_that_asked_sees_a_coding_tools_links_whole() {
    let kit = Kit::new();
    let hidden = "https://plans.example/s/[REDACTED:link-key]";
    let ask = |session: &str, tool: &str, input: Value| {
        kit.w.tool_in(session, Trust::Family, tool, &input).0
    };
    let whole = |text: &str| text.contains(LINK) && !text.contains(hidden);
    let without = |text: &str| text.contains(hidden) && !text.contains("q7Zt");
    let id = kit.w.hand_off(&kit.job()).remove(0);
    let one = json!({"id": id});
    let question = format!("May I send Sam {LINK}?");
    kit.shows(&id, &json!({"state": "asking", "text": question}));

    // Another chat tells it more before anyone has heard the question.
    let more = json!({"id": id, "say": "Add tram C"});
    let refused = ask("desk", "hand_off", more);
    assert!(
        refused.contains("Not told") && without(&refused),
        "{refused}"
    );
    assert!(whole(&kit.sent(1)));
    assert_eq!(kit.listed(&id)["wrote"].as_array().unwrap().len(), 1);

    kit.w.settle();
    for input in [json!({}), one.clone()] {
        let own = ask("cli", "list_scheduled_tasks", input.clone());
        let own: Value = serde_json::from_str(&own).unwrap();
        let other = ask("desk", "list_scheduled_tasks", input);
        let other: Value = serde_json::from_str(&other).unwrap();
        let tasks = |list: &Value| {
            let tasks = list["scheduled_tasks"].as_array().unwrap().clone();
            tasks.into_iter().find(|t| t["id"] == json!(id)).unwrap()
        };
        let (mine, theirs) = (tasks(&own), tasks(&other));
        for of in ["/asks", "/coding_tool/shows"] {
            let shown = |task: &Value| task.pointer(of).unwrap().to_string();
            assert!(whole(&shown(&mine)), "{of}: {mine}");
            assert!(without(&shown(&theirs)), "{of}: {theirs}");
        }
        assert!(own["hidden"].is_null(), "{own}");
        let note = other["hidden"].as_str().unwrap();
        assert!(note.contains("handed the job off sees it"));
        // Nothing else in the job is hidden here, so its `id` isn't said to show more.
        assert!(!note.contains("shows it whole"), "{note}");
    }

    let long = format!(
        "echo '{} {LINK} {}' >&2; exit 3",
        "x ".repeat(40),
        "y ".repeat(720)
    );
    let cancel = |session: &str, stop: &str| {
        kit.set("stop", stop);
        let text = ask(session, "cancel_scheduled_task", one.clone());
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let stop = format!("echo 'still open: {LINK}' >&2; exit 3");
    let theirs = cancel("desk", &stop);
    assert!(without(&theirs["job"].to_string()), "{theirs}");
    assert!(
        theirs["hidden"]
            .as_str()
            .unwrap()
            .contains("handed the job off")
    );
    let mine = cancel("cli", &stop);
    assert!(whole(&mine["job"].to_string()) && mine["hidden"].is_null());
    // What is left of a long complaint never begins inside a link.
    let cut = cancel("desk", &long)["job"].to_string();
    assert!(cut.contains("y y") && !cut.contains("NoB1xQ"), "{cut}");
}

#[cfg(unix)]
#[test]
fn a_coding_tools_result_told_to_another_chat_shows_no_links_key() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    let result = format!("The plan: {LINK}");
    kit.shows(&id, &json!({"state": "stopped", "text": result}));
    let more = json!({"id": id, "say": "Add tram C"});
    let (told, is_error) = kit.w.tool_in("desk", Trust::Family, "hand_off", &more);
    assert!(!is_error && told.contains("until_now"), "{told}");
    assert!(
        told.contains("[REDACTED:link-key]") && !told.contains("q7Zt"),
        "{told}"
    );
    let kept = kit.listed(&id)["wrote"].clone();
    assert!(kept[0].as_str().unwrap().ends_with(&result), "{kept}");
}

#[cfg(unix)]
#[test]
fn what_a_coding_tools_commands_print_shows_another_chat_no_links_key() {
    let fails = format!("echo 'still open: {LINK}' >&2; exit 3");
    let killed = format!("echo 'still open: {LINK}' >&2; kill -9 $$");
    let malformed = format!("echo 'still open: {LINK}'");
    let escaped = json!({"state": "done", "text": LINK}).to_string();
    let escaped = format!("printf %s '{}'", escaped.replace('/', "\\/"));
    let long = format!("{}|{LINK}|{}", "y".repeat(1_600), "y".repeat(100));
    let long = format!("echo '{long}' >&2; exit 3");
    let commands = [
        ("say", &fails),
        ("say", &killed),
        ("say", &long),
        ("status", &fails),
        ("status", &malformed),
        ("status", &escaped),
        ("stop", &fails),
        ("stop", &long),
    ];
    for (which, command) in commands {
        for session in ["desk", "cli"] {
            let kit = Kit::new();
            let id = kit.w.hand_off(&kit.job()).remove(0);
            kit.shows(&id, &json!({"state": "working", "text": "At it."}));
            kit.set(which, command);
            let (tool, input) = match which {
                "stop" => ("cancel_scheduled_task", json!({"id": id})),
                _ => ("hand_off", json!({"id": id, "say": "Add tram C"})),
            };
            let (told, _) = kit.w.tool_in(session, Trust::Family, tool, &input);
            let own = session == "cli";
            assert_eq!(told.contains(LINK), own, "{which} {session}: {told}");
            assert_eq!(told.contains("q7Zt"), own, "{which} {session}: {told}");
            let noted = told.contains("handed the job off sees it");
            assert_eq!(noted, !own, "{which} {session}: {told}");
            let kept = kit.listed(&id)["wrote"].to_string();
            assert_eq!(kept.contains(LINK), !own, "{which} {session}: {kept}");
        }
    }
}

#[cfg(unix)]
#[test]
fn what_a_stopped_coding_tool_wrote_can_be_looked_up_when_the_reply_says_so() {
    for (session, tries) in [("cli", 1), ("desk", 1), ("cli", 2)] {
        let kit = Kit::new();
        let mut job = kit.job();
        job["tries"] = json!(tries);
        let id = kit.w.hand_off(&job).remove(0);
        let draft = format!("Draft: {LINK}");
        let stopped = json!({"state": "stopped", "why": "out of credit", "text": draft});
        kit.shows(&id, &stopped);
        let more = json!({"id": id, "say": "Go on"});
        let (told, is_error) = kit.w.tool_in(session, Trust::Family, "hand_off", &more);
        assert!(!is_error && told.contains("whole in `wrote`"), "{told}");
        assert!(!told.contains("q7Zt"), "{told}");
        kit.shows(&id, &json!({"state": "working", "text": "On C."}));
        kit.sent_only(0);
        let kept = kit.listed(&id)["wrote"].to_string();
        assert!(kept.contains(&draft), "{session}: {kept}");
    }
}

#[cfg(unix)]
#[test]
fn a_coding_tools_cut_off_start_output_is_not_a_successful_hand_off() {
    let kit = Kit::new();
    let cap = ouro_sandbox::Limits::default().max_capture_bytes;
    std::fs::write(kit.folder.path().join("large"), vec![b'x'; cap + 1]).unwrap();
    kit.set("start", "cat large");
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &kit.job());
    assert!(is_error, "{text}");
    assert!(
        text.contains("output was cut off at the capture limit"),
        "{text}"
    );
    assert!(text.contains("may have completed all the same"), "{text}");
    assert!(text.contains("Nothing was handed off"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_coding_tools_long_complaint_is_never_cut_inside_a_secret_or_a_link() {
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let ends = "y".repeat(1_480);
    for (text, part) in [(secret.as_str(), "a1B2"), (LINK, "NoB1xQ")] {
        let kit = Kit::new();
        let id = kit.w.hand_off(&kit.job()).remove(0);
        kit.set("stop", &format!("echo '{text}|{ends}' >&2; exit 3"));
        let one = json!({"id": id});
        let (told, _) = kit
            .w
            .tool_in("desk", Trust::Family, "cancel_scheduled_task", &one);
        assert!(told.contains("yyy") && !told.contains(part), "{told}");
    }
}

/// Runs `then` once `file` is in the kit's folder, on another thread.
#[cfg(unix)]
fn once(kit: &Kit, file: PathBuf, then: impl FnOnce(&ArcStore) + Send + 'static) {
    let arc = kit.w.arc();
    std::thread::spawn(move || {
        while !file.exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        then(&arc);
    });
}

#[cfg(unix)]
#[test]
fn a_reply_that_comes_while_a_coding_tool_is_told_more_does_not_end_the_job() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "working", "turn": 1}));
    kit.set(
        "say",
        r#"echo '{"state": "stopped", "text": "Tram A.", "turn": 1}' > "$OURO_JOB.status"
        touch telling; sleep 2
        echo '{"state": "working", "turn": 2}' > "$OURO_JOB.status""#,
    );
    std::thread::scope(|threads| {
        let told = threads.spawn(|| kit.w.say(&id, "Add tram C"));
        while !kit.folder.path().join("telling").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        kit.w.clock.advance(MINUTE);
        kit.sent_only(0);
        told.join().unwrap();
    });
    kit.shows(
        &id,
        &json!({"state": "stopped", "text": "And C.", "turn": 2}),
    );
    assert!(kit.sent(1).contains("And C."));
}

#[cfg(unix)]
#[test]
fn a_question_nobody_has_heard_is_not_taken_as_answered() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    let more = json!({"id": id, "say": "Add tram C"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error && text.contains("It asks: Which year?"), "{text}");
    assert!(!kit.file(&id, "said").exists());
    // Another chat's turn was told, so the one that waits for the job still has to be.
    let other = Kit::new();
    let asked = other.w.hand_off(&other.job()).remove(0);
    other.shows(&asked, &json!({"state": "asking", "text": "Which year?"}));
    let more = json!({"id": asked, "say": "Add tram C"});
    let (text, is_error) = other.w.tool_in("desk", Trust::Family, "hand_off", &more);
    assert!(is_error && text.contains("It asks: Which year?"), "{text}");
    assert!(other.sent(1).contains("Which year?"));
    other.sent_only(1);

    kit.w.say(&id, "2024, and add tram C");
    assert_eq!(kit.read(&id, "said"), "session-7: 2024, and add tram C");
    kit.sent_only(0);
}

/// The message about a job's question that the model of a turn in the chat, begun now, reads, or "".
fn told_in_chat(daemon: &Daemon, question: &str) -> String {
    let chat = ScriptedModel::new(|_, _| Ok(say("Morning!")));
    let mut req = TurnRequest::new("cli", "Good morning");
    req.trust = Trust::Family;
    let ran = Arc::clone(&chat) as Arc<dyn ModelExecutor>;
    daemon.run_turn_arc(&req, ran).unwrap();
    let last = chat.requests().pop().unwrap();
    let blocks = last.messages.iter().flat_map(|m| &m.content);
    let mut told = blocks.filter_map(|b| match b {
        ouro_core::ContentBlock::Text { text, .. } if text.contains(question) => Some(text.clone()),
        _ => None,
    });
    let first = told.next().unwrap_or_default();
    assert_eq!(told.next(), None);
    first
}

/// Runs a turn that tells a job more just as it asks something, and then does what `then` says.
/// Returns what its model last read, or `None` when the turn failed.
#[cfg(unix)]
fn refused(
    kit: &Kit,
    then: impl Fn(usize, &str) -> Reply + Send + Sync + 'static,
) -> Option<String> {
    let (job, arc, folder) = (kit.job(), kit.w.arc(), kit.folder.path().to_path_buf());
    let chat = ScriptedModel::new(move |step, _| {
        if step == 0 {
            return Ok(call("off", "hand_off", job.clone()));
        }
        let tasks = arc.list_scheduled_tasks().unwrap();
        let job = tasks.iter().find(|t| t.id.starts_with("handoff-")).unwrap();
        match step {
            1 => {
                let asks = json!({"state": "asking", "text": "Which year?"});
                let file = folder.join(format!("{}.status", job.id));
                std::fs::write(file, asks.to_string()).unwrap();
                let more = json!({"id": job.id, "say": "Add tram C"});
                Ok(call("more", "hand_off", more))
            }
            _ => then(step, &job.id),
        }
    });
    let mut req = TurnRequest::new("cli", "Which tram?");
    req.trust = Trust::Family;
    let ran = Arc::clone(&chat) as Arc<dyn ModelExecutor>;
    kit.w.daemon.run_turn_arc(&req, ran).ok()?;
    let last = chat.requests().pop().unwrap();
    Some(serde_json::to_string(&last.messages).unwrap())
}

#[cfg(unix)]
#[test]
fn a_question_that_refuses_what_a_turn_says_is_told_once() {
    let kit = Kit::new();
    let look = json!({"id": "none"});
    let heard = refused(&kit, move |step, _| {
        Ok(match step {
            2 => call("look", "list_scheduled_tasks", look.clone()),
            _ => say("I'll ask."),
        })
    });
    let heard = heard.unwrap();
    assert_eq!(heard.matches("Which year?").count(), 1, "{heard}");
    kit.sent_only(0);

    let kit = Kit::new();
    let heard = refused(&kit, |step, id| {
        Ok(match step {
            2 => call("year", "hand_off", json!({"id": id, "say": "2024"})),
            _ => say("Told."),
        })
    });
    let heard = heard.unwrap();
    assert_eq!(heard.matches("Which year?").count(), 1, "{heard}");
}

#[cfg(unix)]
#[test]
fn a_question_that_refused_a_turn_which_then_failed_still_wakes_the_chat() {
    let kit = Kit::new();
    let failed = refused(&kit, |_, _| {
        Err(ModelError::Invalid("the tram site is down".into()))
    });
    assert!(failed.is_none(), "{failed:?}");
    assert!(kit.sent(1).contains("Which year?"));
    kit.sent_only(1);

    // What it wrote to the chat before it failed needn't have been the question.
    let kit = Kit::new();
    let mut wrote = comparison()["answer_to"].clone();
    wrote["text"] = json!("One moment.");
    let failed = refused(&kit, move |step, _| match step {
        2 => Ok(call("moment", "send_message", wrote.clone())),
        _ => Err(ModelError::Invalid("the tram site is down".into())),
    });
    assert!(failed.is_none(), "{failed:?}");
    assert_eq!(kit.w.sent(), ["One moment."]);
    assert!(kit.sent(2).contains("Which year?"));
    kit.sent_only(2);
}

#[cfg(unix)]
#[test]
fn a_wake_refused_by_the_next_question_tells_it_unless_that_turn_fails() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    type Running = (Arc<Daemon>, Arc<ManualClock>, String, PathBuf);
    // The step its turn fails at: never, before it has asked, or once it has.
    for fails_at in [None, Some(1), Some(2)] {
        let running = Arc::new(OnceLock::<Running>::new());
        let (seen, steps) = (Arc::clone(&running), AtomicUsize::new(0));
        let kit = Kit::with(ScriptedModel::new(move |_, request| {
            let prompt = newest_prompt(request);
            if !prompt.contains("Which year?") {
                return replies(&|_, _| Ok(say("Unused.")), request);
            }
            let (daemon, clock, id, status) = seen.get().unwrap();
            match steps.fetch_add(1, SeqCst) {
                0 => {
                    // Whoever writes in the chat meanwhile isn't asked there as well.
                    let told = told_in_chat(daemon, "Which year?");
                    assert!(told.contains("don't ask them too"), "{told}");
                    let asks = json!({"state": "asking", "text": "Which line?"});
                    std::fs::write(status, asks.to_string()).unwrap();
                    Ok(call("year", "hand_off", json!({"id": id, "say": "2024"})))
                }
                1 => {
                    for _ in 0..3 {
                        clock.advance(1_000);
                        let found = scan(daemon, clock.now_ms());
                        assert!(found.fired.is_empty(), "{:?}", found.fired);
                    }
                    let told = told_in_chat(daemon, "Which line?");
                    assert!(told.contains("don't ask them too"), "{told}");
                    if fails_at == Some(1) {
                        return Err(ModelError::Invalid("the tram site is down".into()));
                    }
                    Ok(send(&prompt, "Which line?"))
                }
                // Run again, it would send what it was first woken with.
                2 if fails_at == Some(1) => Ok(send(&prompt, "Which year?")),
                2 if fails_at.is_some() => Err(ModelError::Invalid("the tram site is down".into())),
                _ => Ok(say("Told them.")),
            }
        }));
        let id = kit.w.hand_off(&kit.job()).remove(0);
        let (daemon, clock) = (Arc::clone(&kit.w.daemon), Arc::clone(&kit.w.clock));
        let _ = running.set((daemon, clock, id.clone(), kit.file(&id, "status")));
        kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
        assert!(kit.sent(1).contains("Which line?"));
        kit.w.clock.advance(10 * MINUTE);
        kit.sent_only(1);
        assert!(!kit.file(&id, "said").exists());
    }
}

/// What a wake put in the chat is in it though the wake then fails. Words that don't hold the
/// question don't stand in for it.
#[cfg(unix)]
#[test]
fn a_question_a_failed_wake_put_in_the_chat_is_there_once() {
    for (wrote, times) in [
        ("Which\nline?", 1),
        ("One moment.", 2),
        ("NotWhich line?", 2),
    ] {
        let running = Arc::new(OnceLock::<(String, PathBuf)>::new());
        let (seen, steps) = (Arc::clone(&running), AtomicUsize::new(0));
        let mut kit = Kit::with(ScriptedModel::new(move |_, _| {
            let (id, status) = seen.get().unwrap();
            let to_oli = |text: &str| {
                let to = json!({"sense": "teams", "conversation_id": "oli-ext", "text": text});
                Ok(call("send", "send_message", to))
            };
            match steps.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    let asks = json!({"state": "asking", "text": "Which line?"});
                    std::fs::write(status, asks.to_string()).unwrap();
                    Ok(call("year", "hand_off", json!({"id": id, "say": "2024"})))
                }
                1 => to_oli(wrote),
                2 => Err(ModelError::Invalid("the tram site is down".into())),
                3 => to_oli("Which line?"),
                _ => Ok(say("Told them.")),
            }
        }));
        nora_and_oli(
            &mut kit.w,
            ScriptedModel::new(|_, request| Ok(say(&format!("Oli, {}", newest_prompt(request))))),
        );
        let mut job = kit.job();
        job["answer_to"] = json!({"sense": "teams", "conversation_id": "oli-ext"});
        let id = kit.w.hand_off(&job).remove(0);
        running.set((id.clone(), kit.file(&id, "status"))).unwrap();
        kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
        for _ in 0..600 {
            if kit.w.texts().len() >= times {
                break;
            }
            kit.w.settle();
            std::thread::sleep(Duration::from_millis(50));
        }
        for _ in 0..10 {
            kit.w.settle();
            std::thread::sleep(Duration::from_millis(50));
        }
        let sent = kit.w.texts();
        assert_eq!(sent.len(), times, "{wrote}: {sent:#?}");
        assert!(sent[0].contains(wrote), "{wrote}: {sent:#?}");
        assert!(sent[0].starts_with("Oli, "), "{sent:#?}");
    }
}

#[cfg(unix)]
#[test]
fn a_question_that_refuses_a_wake_made_for_other_news_costs_neither() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    // Whether the news is of the job that asks, told to go on by the same turn, or of another; and
    // whether that turn fails before it has told the news, or after.
    for (same, told_first) in [(false, false), (false, true), (true, false), (true, true)] {
        let asked = Arc::new(OnceLock::<(String, PathBuf)>::new());
        let (seen, steps) = (Arc::clone(&asked), AtomicUsize::new(0));
        let kit = Kit::with(ScriptedModel::new(move |_, request| {
            let texts: Vec<_> = request.messages.iter().map(|m| m.text()).collect();
            let Some(wake) = texts
                .iter()
                .find(|t| t.contains("A job you handed off is over"))
            else {
                return replies(&|_, _| Ok(say("Unused.")), request);
            };
            let (id, status) = seen.get().unwrap();
            let mut step = steps.fetch_add(1, SeqCst);
            if same {
                let Some(next) = step.checked_sub(1) else {
                    let input = json!({"id": id, "say": "Add tram C."});
                    return Ok(call("more", "hand_off", input));
                };
                step = next;
            }
            match (step, told_first) {
                (0, _) => {
                    let asks = json!({"state": "asking", "text": "Which line?"});
                    std::fs::write(status, asks.to_string()).unwrap();
                    let input = json!({"id": id, "say": "Use the other table."});
                    Ok(call("other", "hand_off", input))
                }
                (1, true) | (2, false) => Ok(send(wake, "The table is done.")),
                (1, false) | (2, true) => Err(ModelError::Invalid("the tram site is down".into())),
                _ => Ok(say("Told them.")),
            }
        }));
        let asks = kit.w.hand_off(&kit.job()).remove(0);
        let ends = if same {
            asks.clone()
        } else {
            kit.w.hand_off(&kit.job()).remove(0)
        };
        asked
            .set((asks.clone(), kit.file(&asks, "status")))
            .unwrap();
        kit.shows(&asks, &json!({"state": "working"}));
        kit.shows(
            &ends,
            &json!({"state": "stopped", "text": "The table is done."}),
        );
        kit.sent(2);
        for told in ["The table is done.", "Which line?"] {
            let sent = kit.w.sent();
            assert!(sent.iter().any(|t| t.contains(told)), "{told}: {sent:#?}");
        }
        kit.w.clock.advance(10 * MINUTE);
        kit.sent_only(2);
        let said = if same { "session-7: Add tram C." } else { "" };
        assert_eq!(kit.read(&asks, "said"), said);
    }
}

#[cfg(unix)]
#[test]
fn a_question_whose_turn_failed_is_asked_by_the_chats_running_turn_alone() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let asked = Arc::new(OnceLock::<(String, PathBuf)>::new());
    let (seen, steps) = (Arc::clone(&asked), Arc::new(AtomicUsize::new(0)));
    let ran = Arc::clone(&steps);
    let kit = Kit::with(ScriptedModel::new(move |_, request| {
        let (id, status) = seen.get().unwrap();
        match ran.fetch_add(1, SeqCst) {
            0 => {
                let asks = json!({"state": "asking", "text": "Which line?"});
                std::fs::write(status, asks.to_string()).unwrap();
                Ok(call("year", "hand_off", json!({"id": id, "say": "2024"})))
            }
            1 => Err(ModelError::Invalid("the tram site is down".into())),
            _ => Ok(send(&newest_prompt(request), "Which year?")),
        }
    }));
    let id = kit.w.hand_off(&kit.job()).remove(0);
    asked.set((id.clone(), kit.file(&id, "status"))).unwrap();
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    // The wake is made, and its turn runs once one in the chat has begun.
    let mut woken = false;
    for _ in 0..600 {
        kit.w.clock.advance(1_000);
        woken = !scan(&kit.w.daemon, kit.w.clock.now_ms()).fired.is_empty();
        if woken {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(woken);
    let inside = open(&kit.w.root, &kit.w.clock, &kit.w.model);
    let (clock, tried) = (Arc::clone(&kit.w.clock), Arc::clone(&steps));
    let chat = ScriptedModel::new(move |step, _| {
        Ok(match step {
            0 => {
                for _ in 0..3 {
                    clock.advance(1_000);
                    inside.1.tick();
                }
                assert_eq!(tried.load(SeqCst), 2);
                call("look", "list_scheduled_tasks", json!({"id": "none"}))
            }
            _ => say("Which line?"),
        })
    });
    let mut req = TurnRequest::new("cli", "Good morning");
    req.trust = Trust::Family;
    let ran = Arc::clone(&chat) as Arc<dyn ModelExecutor>;
    kit.w.daemon.run_turn_arc(&req, ran).unwrap();
    let last = chat.requests().pop().unwrap();
    let mut texts = last.messages.iter().map(ouro_core::Message::text);
    assert!(texts.any(|t| t.contains("Which line?") && t.contains("otherwise ask them")));
    kit.w.clock.advance(10 * MINUTE);
    kit.sent_only(0);
}

#[cfg(unix)]
#[test]
fn a_question_that_comes_while_another_chat_tells_the_job_more_wakes_its_own_chat_after() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.set(
        "status",
        r#"if mkdir first 2>/dev/null; then
            until [ -e second ]; do sleep 0.05; done
        elif mkdir second 2>/dev/null; then
            until [ -e go ]; do sleep 0.05; done
        fi; cat "$OURO_JOB.status""#,
    );
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    kit.w.settle();
    while !kit.folder.path().join("first").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let more = json!({"id": id, "say": "Add tram C"});
    std::thread::scope(|threads| {
        let told = threads.spawn(|| kit.w.tool_in("desk", Trust::Family, "hand_off", &more));
        while !kit.folder.path().join("second").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        kit.sent_only(0);
        // Nor is its own chat told, while that turn may be the one to ask.
        assert_eq!(told_in_chat(&kit.w.daemon, "Which year?"), "");
        std::fs::write(kit.folder.path().join("go"), "").unwrap();
        let (text, is_error) = told.join().unwrap();
        assert!(is_error && text.contains("It asks: Which year?"), "{text}");
    });
    assert!(kit.sent(1).contains("Which year?"));
    kit.sent_only(1);
    assert!(!kit.file(&id, "said").exists());
}

#[cfg(unix)]
#[test]
fn a_result_comes_back_even_when_telling_the_tool_more_was_cut_off() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "stopped", "text": "Tram A is in."}));
    kit.set("say", "kill -9 $$");
    let more = json!({"id": id, "say": "Add tram C"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error, "{text}");
    for part in ["may have been told or not", "Tram A is in."] {
        assert!(text.contains(part), "{part}: {text}");
    }
    kit.set("status", "exit 1");
    let (text, _) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(text.contains("couldn't be read"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_job_cancelled_while_it_is_told_more_is_stopped_after_that() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "working"}));
    kit.set(
        "say",
        r#"touch telling; until [ -e go ]; do sleep 0.05; done; echo told > "$OURO_JOB.said""#,
    );
    kit.set("stop", r#"cat "$OURO_JOB.said" > "$OURO_JOB.stopped""#);
    let (job, go) = (id.clone(), kit.folder.path().join("go"));
    once(&kit, kit.folder.path().join("telling"), move |arc| {
        arc.cancel_scheduled_task(&job).unwrap();
        std::fs::write(go, "").unwrap();
    });
    let more = json!({"id": id, "say": "Add tram C"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error && text.contains("and is stopped"), "{text}");
    assert_eq!(kit.read(&id, "stopped"), "told\n");
}

#[cfg(unix)]
#[test]
fn a_coding_tool_is_told_one_thing_at_a_time() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "working"}));
    kit.set(
        "say",
        r#"touch telling; until [ -e go ]; do sleep 0.05; done; echo "$OURO_TEXT" >> "$OURO_JOB.said""#,
    );
    let more = json!({"id": id, "say": "And D"});
    std::thread::scope(|threads| {
        let first = threads.spawn(|| kit.w.say(&id, "Add tram C"));
        while !kit.folder.path().join("telling").exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (text, is_error) = kit.w.tool_in("desk", Trust::Family, "hand_off", &more);
        std::fs::write(kit.folder.path().join("go"), "").unwrap();
        assert!(is_error && text.contains("something else"), "{text}");
        first.join().unwrap();
    });
    assert_eq!(kit.read(&id, "said"), "Add tram C\n");
}

#[cfg(unix)]
#[test]
fn a_coding_tool_that_keeps_showing_its_old_reply_goes_quiet() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    let shows = |at: u32| {
        let status = json!({"state": "stopped", "text": "Tram A.", "turn": 1, "at": at});
        kit.shows(&id, &status);
    };
    shows(1);
    kit.sent(1);
    kit.w.say(&id, "Add tram C");
    for at in 2..5 {
        shows(at);
        kit.w.clock.advance(6 * MINUTE);
        kit.w.settle();
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    assert!(kit.sent(2).contains("gone quiet"));
}

#[cfg(unix)]
#[test]
fn a_stop_that_was_cut_off_is_run_again() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.set("stop", "kill -9 $$");
    let input = json!({"id": id});
    let (text, _) = kit.w.tool(Trust::Family, "cancel_scheduled_task", &input);
    assert!(text.contains("run again until it works"), "{text}");
    kit.set("stop", r#"echo "$OURO_HANDLE" >> "$OURO_JOB.stopped""#);
    for _ in 0..200 {
        kit.w.clock.advance(MINUTE);
        kit.w.settle();
        if kit.file(&id, "stopped").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    kit.sent_only(0);
    assert_eq!(kit.read(&id, "stopped"), "session-7\n", "once");
}

#[cfg(unix)]
#[test]
fn a_start_that_was_cut_off_is_stopped_by_the_jobs_id() {
    let kit = Kit::new();
    kit.set("start", "kill -9 $$");
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &kit.job());
    assert!(is_error && text.contains("may be running"), "{text}");
    let names = std::fs::read_dir(kit.folder.path()).unwrap();
    let names: Vec<String> = names
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    let id = names[0].strip_suffix(".stopped").unwrap();
    assert_eq!(kit.read(id, "stopped"), format!("{id}\n"));
}

#[cfg(unix)]
#[test]
fn a_question_is_not_missed_when_an_older_look_is_saved_first() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.set(
        "status",
        r#"if mkdir first 2>/dev/null; then
            until [ -e second ]; do sleep 0.05; done; echo '{"state": "working", "at": 2}'
        else
            if mkdir second 2>/dev/null; then sleep 2; fi; cat "$OURO_JOB.status"
        fi"#,
    );
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    kit.w.settle();
    while !kit.folder.path().join("first").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let more = json!({"id": id, "say": "Add tram C"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error && text.contains("It asks: Which year?"), "{text}");
    assert!(!kit.file(&id, "said").exists());
}

#[cfg(unix)]
#[test]
fn a_coding_tools_question_and_result_reach_the_chats_own_turn() {
    let input = Arc::new(OnceLock::<Value>::new());
    let given = Arc::clone(&input);
    let answer = Arc::new(OnceLock::<Value>::new());
    let reply = Arc::clone(&answer);
    let mut kit = Kit::with(model(move |prompt, request| {
        Ok(if prompt.contains(NEWS) {
            say(if prompt.contains("Which year?") {
                "Which year?"
            } else {
                "Every fare is in the table."
            })
        } else if has_result(request) {
            say(if reply.get().is_some() {
                "I told it."
            } else {
                "On it."
            })
        } else if prompt.contains("Please use 2027.") {
            call("answer", "hand_off", reply.get().unwrap().clone())
        } else {
            call("off", "hand_off", given.get().unwrap().clone())
        })
    }));
    input.set(kit.job()).unwrap();
    let friend = json!({
        "id": "nora", "name": "Nora", "kind": "human", "trustLevel": "family",
        "externalIds": [{"provider": "teams", "externalId": "nora-ext"}],
    });
    std::fs::create_dir_all(kit.w.root.join("friends")).unwrap();
    std::fs::write(kit.w.root.join("friends/nora.json"), friend.to_string()).unwrap();
    kit.w.teams.take().unwrap().close(&kit.w.daemon);
    kit.w.teams = Some(TeamsSense::connect_with(
        &kit.w.daemon,
        &kit.w.root,
        Arc::new(QuietLooks(kit.w.model.clone())),
    ));
    kit.w.teams().nora_writes("msg-7", "compare the trams");
    assert_eq!(kit.w.texts(), ["On it."]);
    let delivered = |n| {
        for _ in 0..600 {
            kit.w.run_on();
            let sent = kit.w.texts();
            assert!(sent.len() <= n, "{sent:?}");
            if sent.len() == n {
                return sent;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{n} messages never came: {:?}", kit.w.texts());
    };
    let tasks = kit.w.arc().list_scheduled_tasks().unwrap();
    let id = tasks
        .iter()
        .find(|t| t.id.starts_with("handoff-"))
        .unwrap()
        .id
        .clone();
    kit.shows(&id, &json!({"state": "asking", "text": "Which year?"}));
    let sent = delivered(2);
    assert_eq!(sent, ["On it.", "Which year?"]);
    no_reminders(&kit.w);

    answer.set(json!({"id": id, "say": "2027"})).unwrap();
    kit.w.teams().nora_writes("msg-8", "Please use 2027.");
    assert_eq!(delivered(3), ["On it.", "Which year?", "I told it."]);
    assert_eq!(kit.read(&id, "said"), "session-7: 2027");
    kit.shows(
        &id,
        &json!({"state": "stopped", "text": "Every fare is in the table."}),
    );
    let sent = delivered(4);
    assert_eq!(
        sent,
        [
            "On it.",
            "Which year?",
            "I told it.",
            "Every fare is in the table."
        ]
    );
    no_reminders(&kit.w);
}

#[cfg(unix)]
#[test]
fn cancelling_a_chats_turn_cuts_off_the_start_of_its_coding_tool() {
    let input = Arc::new(OnceLock::<Value>::new());
    let given = Arc::clone(&input);
    let kit = Kit::with(model(move |_, request| {
        Ok(if has_result(request) {
            say("On it.")
        } else {
            call("off", "hand_off", given.get().unwrap().clone())
        })
    }));
    input.set(kit.job()).unwrap();
    kit.set("start", "touch starting; sleep 60; touch finished");
    let (cancel, folder) = (
        ouro_core::CancelToken::new(),
        kit.folder.path().to_path_buf(),
    );
    let turn = cancel.clone();
    let cancels = std::thread::spawn(move || {
        let mut started = false;
        for _ in 0..1_500 {
            started = folder.join("starting").exists();
            if started {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        turn.cancel();
        started
    });
    // Who asked is known here, so the job keeps it.
    let mut req = text_from_nora("teams", Trust::Family, "compare the trams with kit");
    req.friend_id = Some("friend-nora".into());
    let model = Arc::clone(&kit.w.model) as Arc<dyn ModelExecutor>;
    let turn = kit.w.daemon.run_turn_unjournaled_arc(&req, model, cancel);
    let turn = turn.map_err(|e| e.to_string());
    assert!(cancels.join().unwrap(), "`start` never ran: {turn:?}");
    let stopped = || {
        let names = std::fs::read_dir(kit.folder.path()).unwrap();
        names
            .filter_map(|f| f.unwrap().file_name().into_string().ok())
            .any(|name| name.ends_with(".stopped"))
    };
    for _ in 0..600 {
        if stopped() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(stopped(), "`stop` never ran");
    assert!(!kit.folder.path().join("finished").exists());
}

/// Leaves job `id` as a daemon that stopped in the middle of a `start` or `say` does.
#[cfg(unix)]
fn stopped_during(kit: &Kit, id: &str, handle: &Value) {
    let arc = kit.w.arc();
    let mut rec = arc.get_record("hand_offs", id).unwrap().unwrap();
    rec.body["tool"]["handle"] = handle.clone();
    rec.body["tool"]["busy_until_ms"] = json!(kit.w.clock.now_ms() + 4 * MINUTE);
    arc.cas_update("hand_offs", id, rec.generation, &rec.body)
        .unwrap();
}

#[cfg(unix)]
#[test]
fn after_a_restart_a_tool_is_told_no_more_until_the_last_words_have_surely_arrived() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    kit.shows(&id, &json!({"state": "working"}));
    stopped_during(&kit, &id, &json!("session-7"));
    let more = json!({"id": id, "say": "And D"});
    let (text, is_error) = kit.w.hand_off_as(Trust::Family, &more);
    assert!(is_error && text.contains("in a few minutes"), "{text}");
    kit.w.clock.advance(5 * MINUTE);
    kit.w.say(&id, "And D");
    assert_eq!(kit.read(&id, "said"), "session-7: And D");
}

#[cfg(unix)]
#[test]
fn a_job_cancelled_after_a_restart_during_its_start_is_not_said_to_be_stopped() {
    let kit = Kit::new();
    let id = kit.w.hand_off(&kit.job()).remove(0);
    stopped_during(&kit, &id, &Value::Null);
    let input = json!({"id": id});
    for _ in 0..2 {
        let (text, _) = kit.w.tool(Trust::Family, "cancel_scheduled_task", &input);
        assert!(text.contains("could only go by the job's id"), "{text}");
        kit.w.clock.advance(5 * MINUTE);
    }
}

/// The job a prompt is about. The rest of the prompt can name others: every turn is told what the
/// agent's other sessions are doing.
fn its_job(prompt: &str) -> &str {
    let job = prompt.split_once("\nThe job:").map(|(_, rest)| rest);
    let job = job.and_then(|rest| rest.split_once("\nDone means: "));
    job.map_or("", |(job, _)| job.trim())
}

/// The results of the shop's tool in `request`.
fn from_shop(request: &ModelRequest) -> Vec<String> {
    let blocks = request.messages.iter().flat_map(|m| m.content.iter());
    let results = blocks.filter_map(|b| match b {
        ContentBlock::ToolResult { content, .. } => Some(unmarked(content).to_string()),
        _ => None,
    });
    results.filter(|r| r.contains("order")).collect()
}

/// Whether the request holds a call that asked something.
fn asked(request: &ModelRequest) -> bool {
    let mut blocks = request.messages.iter().flat_map(|m| m.content.iter());
    blocks.any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == "ask"))
}

/// Nora's chat and the owner's own session, whose jobs order lamps from a made-up shop.
struct Lamps {
    w: World,
    shop: tempfile::TempDir,
    said: AtomicUsize,
}

const PLEASE: &str = "Please use hand_off with ";
const GO_ON: &str = "Order it after all";
const OVER: &str = "A job you handed off is over";

// A worker reads a copy of the original command in the brief. Only Nora's turn executes it.
fn lamp_request(prompt: &str) -> Option<&str> {
    prompt.split_once("</turn_context>")?.1.strip_prefix(PLEASE)
}

fn lamps() -> Lamps {
    let shop = tempfile::tempdir().unwrap();
    let servers = json!({"mcpServers": {"shop": shop_server(shop.path())}});
    let orders = || {
        let lamp = json!({"item": "lamp"});
        Ok(call("buy", "mcp__shop__place_order", lamp))
    };
    let model = ScriptedModel::new(move |_, request| {
        let prompt = newest_prompt(request);
        if let Some(input) = lamp_request(&prompt) {
            return Ok(if has_result(request) {
                say("On it.")
            } else {
                let input = input.lines().next().unwrap();
                call("off", "hand_off", serde_json::from_str(input).unwrap())
            });
        }
        // What the chat's turn is told while she waits.
        if prompt.contains("Nora has waited") {
            return Ok(say("On it."));
        }
        let results = from_shop(request);
        if prompt.contains("[Scheduled Task: A job you handed off") {
            return if its_job(&prompt).contains("the wake orders") && results.is_empty() {
                orders()
            } else {
                Ok(say("I told nobody."))
            };
        }
        if prompt.contains(NEWS) {
            return Ok(say("There you are."));
        }
        let job = its_job(&prompt);
        let told_more = prompt.contains(GO_ON);
        if job.is_empty() && !told_more {
            return Ok(say("Nothing to do."));
        }
        if job.contains("Only look") && !told_more {
            return Ok(say("There is a lamp."));
        }
        let another = job.contains("whatever came before")
            && !results.iter().any(|r| r.starts_with("ordered"));
        if results.is_empty() || another {
            return orders();
        }
        if job.contains("badly") {
            return Err(ModelError::Invalid("the tram site is down".into()));
        }
        // Told to go on, it orders and then asks.
        Ok(if told_more && !asked(request) {
            call("ask", "hand_off", json!({"ask": "Another?"}))
        } else {
            say("Done.")
        })
    });
    let mut w = world_with(Arc::clone(&model), None, servers);
    nora_and_oli(&mut w, model);
    // An order is dated by the real clock.
    let now = SystemClock.now_ms() + 24 * 60 * MINUTE;
    w.clock.advance(now - w.clock.now_ms());
    Lamps {
        w,
        shop,
        said: AtomicUsize::new(0),
    }
}

impl Lamps {
    /// Nora's chat calls `hand_off` with `input`.
    fn nora(&self, input: &Value) {
        let n = self.said.fetch_add(1, Ordering::SeqCst);
        let text = format!("{PLEASE}{input}");
        self.w.teams().nora_writes(&format!("lamp-{n}"), &text);
    }

    fn nora_wants(&self, job: &str) {
        self.nora(&json!({"job": job, "done_when": "It is there."}));
    }

    /// The id of the job `job`.
    fn id(&self, job: &str) -> String {
        let tasks = self.w.arc().list_scheduled_tasks().unwrap();
        let its = |t: &&ouro_arc::ScheduledTask| its_job(&t.prompt) == job;
        tasks.iter().find(its).unwrap().id.clone()
    }

    /// The first thing the shop's tool told a turn whose prompt `is` it.
    fn told(&self, is: impl Fn(&str) -> bool) -> String {
        let requests = self.w.model.requests();
        let its = requests.iter().filter(|r| is(&newest_prompt(r)));
        let told = its.map(from_shop).find(|r| !r.is_empty());
        let mut told = told.unwrap_or_else(|| {
            let prompts: Vec<_> = requests.iter().map(newest_prompt).collect();
            panic!("none of these called the shop: {prompts:#?}")
        });
        told.remove(0)
    }

    /// What the shop's tool told `job` itself.
    fn did(&self, job: &str) -> String {
        self.told(|prompt| !prompt.contains(OVER) && its_job(prompt) == job)
    }

    /// What the shop's tool told `job`, which Nora's chat hands off and then hears the end of.
    fn order(&self, job: &str) -> String {
        self.nora_wants(job);
        self.settle();
        self.did(job)
    }

    /// As [`Self::order`] from the owner's own session, which no news is put in.
    fn order_for_nobody(&self, job: &str) -> String {
        self.w
            .hand_off(&json!({"job": job, "done_when": "It is there."}));
        self.settle();
        self.did(job)
    }

    /// Gives all there is time to end, a job whose model fails included.
    fn settle(&self) {
        for _ in 0..4 {
            self.w.run_on();
            self.w.clock.advance(6 * MINUTE);
        }
    }

    fn placed(&self, n: usize) {
        let orders = std::fs::read_to_string(self.shop.path().join("orders"));
        assert_eq!(orders.unwrap().lines().count(), n);
    }

    /// `told` is that the first order was made, and no other was.
    #[track_caller]
    fn shown_it(&self, told: &str) {
        assert!(
            told.contains("order #1") && !told.starts_with("ordered"),
            "{told}"
        );
        self.placed(1);
    }
}

#[test]
fn a_job_for_the_same_order_is_shown_it_until_the_chat_was_told_by_one_that_finished() {
    let lamps = lamps();
    // It ordered, and then its model failed for good.
    assert_eq!(lamps.order("Order a lamp, badly"), "ordered #1");
    lamps.shown_it(&lamps.order("Order a lamp, please"));
    // The chat was told by that one, so the next is another order.
    assert_eq!(lamps.order("Order one more lamp"), "ordered #2");
}

#[test]
fn two_jobs_handed_off_before_either_ended_order_once() {
    let lamps = lamps();
    lamps.nora_wants("Order a lamp");
    lamps.nora_wants("Order that lamp");
    lamps.settle();
    lamps.placed(1);
}

#[test]
fn what_a_job_orders_after_it_was_told_to_go_on_is_not_known_from_what_it_said_before() {
    let lamps = lamps();
    lamps.nora_wants("Only look for a lamp");
    lamps.settle();
    let id = lamps.id("Only look for a lamp");
    lamps.nora(&json!({"id": id, "say": GO_ON}));
    lamps.settle();
    assert_eq!(
        lamps.told(|p| p.contains(GO_ON) && lamp_request(p).is_none()),
        "ordered #1"
    );
    lamps.shown_it(&lamps.order("Order a lamp, please"));
}

#[test]
fn an_older_job_that_goes_on_is_shown_what_the_chat_was_told_of_since() {
    let lamps = lamps();
    lamps.nora_wants("Only look for a lamp");
    lamps.settle();
    assert_eq!(lamps.order("Order a lamp"), "ordered #1");
    // Told of it, the chat has other turns first.
    lamps.nora_wants("Only look at the shop");
    lamps.settle();
    let id = lamps.id("Only look for a lamp");
    lamps.nora(&json!({"id": id, "say": GO_ON}));
    lamps.settle();
    lamps.shown_it(&lamps.told(|p| p.contains(GO_ON) && lamp_request(p).is_none()));
}

#[test]
fn a_wake_is_shown_what_its_job_ordered() {
    let lamps = lamps();
    let job = "Order a lamp badly, then the wake orders";
    assert_eq!(lamps.order_for_nobody(job), "ordered #1");
    lamps.shown_it(&lamps.told(|p| p.contains(OVER)));
}

/// Its history never holds the news, so only a later order passes one on.
#[test]
fn orders_nobody_can_be_told_of_do_not_pile_up() {
    let lamps = lamps();
    assert_eq!(lamps.order_for_nobody("Order a lamp"), "ordered #1");
    lamps.shown_it(&lamps.order_for_nobody("Order that lamp"));
    for n in 1..3 {
        let shown = lamps.order_for_nobody(&format!("Order lamp {n}, whatever came before"));
        assert!(shown.contains(&format!("order #{n}")), "{shown}");
        assert!(!shown.contains(&format!("order #{}", n - 1)), "{shown}");
        lamps.placed(n + 1);
    }
}

/// Nora and Ola, family, write from Teams.
fn with_friends(w: &mut World) {
    for name in ["nora", "ola"] {
        let friend = json!({
            "id": format!("friend-{name}"),
            "name": name,
            "trustLevel": "family",
            "externalIds": [{"provider": "teams", "externalId": format!("aad-{name}")}],
        });
        let path = w.root.join(format!("friends/friend-{name}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, friend.to_string()).unwrap();
    }
    w.reopen();
}

/// A job's model that, once let go, looks something up and then is done.
struct TwoSteps {
    asked: Arc<AtomicUsize>,
    began: std::sync::mpsc::Receiver<()>,
    go: std::sync::mpsc::Sender<()>,
    /// While it is locked, the job doesn't finish.
    ends: Arc<std::sync::Mutex<()>>,
}

fn two_steps() -> (Arc<ScriptedModel>, TwoSteps) {
    let asked = Arc::new(AtomicUsize::new(0));
    let (begins, began) = std::sync::mpsc::channel();
    let (go, goes) = std::sync::mpsc::channel::<()>();
    let (times, goes) = (Arc::clone(&asked), std::sync::Mutex::new(goes));
    let ends = Arc::new(std::sync::Mutex::new(()));
    let may_end = Arc::clone(&ends);
    let model = model(move |_, _| {
        if times.fetch_add(1, Ordering::SeqCst) > 0 {
            let _ends = may_end.lock();
            return Ok(say("Tram A is 2 euros cheaper."));
        }
        let _ = begins.send(());
        let _ = goes.lock().unwrap().recv_timeout(Duration::from_secs(60));
        Ok(call("look", "list_scheduled_tasks", json!({})))
    });
    let job = TwoSteps {
        asked,
        began,
        go,
        ends,
    };
    (model, job)
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{what} never happened");
}

impl World {
    fn reopen(&mut self) {
        self.teams.take().unwrap().close(&self.daemon);
        (self.daemon, self.scheduler) = open(&self.root, &self.clock, &self.model);
        self.teams = Some(TeamsSense::connect(&self.daemon, &self.root));
    }

    fn writes(&self, who: &str, chat: &str, text: &str, meta: Value) {
        let teams = self.teams.as_ref().unwrap();
        teams.writes(&format!("aad-{who}"), chat, text, meta);
    }

    /// Has Nora hand a job off from her chat, and returns its id.
    fn nora_hands_off(&self, meta: &Value) -> String {
        self.nora_hands_off_with(meta, comparison())
    }

    fn nora_hands_off_with(&self, meta: &Value, input: Value) -> String {
        self.writes(
            "nora",
            "conv-nora",
            &format!("/tool hand_off {input}"),
            meta.clone(),
        );
        let handed = || {
            let tasks = self.arc().list_scheduled_tasks().unwrap();
            tasks.into_iter().find(|t| t.id.starts_with("handoff-"))
        };
        eventually("the hand-off", || {
            handed().is_some() && !self.teams.as_ref().unwrap().sent().is_empty()
        });
        handed().unwrap().id
    }

    /// The words that have job `id` stand still, as the agent sees them.
    fn stands_still(&self, id: &str) -> Value {
        let (text, _) = self.tool(Trust::Family, "list_scheduled_tasks", &json!({"id": id}));
        let found: Value = serde_json::from_str(&text).unwrap();
        found["scheduled_tasks"][0]["stands_still"].clone()
    }

    /// Runs `meanwhile` while the scheduler does all that is due.
    fn while_settling<T>(&self, meanwhile: impl FnOnce() -> T) -> T {
        let (scheduler, clock) = (&self.scheduler, &self.clock);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                for _ in 0..6 {
                    clock.advance(1_000);
                    scheduler.tick();
                }
            });
            let met = std::panic::catch_unwind(std::panic::AssertUnwindSafe(meanwhile));
            met.unwrap_or_else(|failure| {
                // A job that stands still would keep the scheduler, and the failure, for good.
                for task in self.arc().list_scheduled_tasks().unwrap() {
                    self.tool(
                        Trust::Family,
                        "cancel_scheduled_task",
                        &json!({"id": task.id}),
                    );
                }
                std::panic::resume_unwind(failure)
            })
        })
    }

    /// Has the jobs' news reach the chats, with nothing else that is due.
    fn looks(&self) {
        scan(&self.daemon, self.clock.now_ms());
    }
}

#[test]
fn a_bare_wait_stands_the_chats_job_still_until_they_say_go_on() {
    let (model, job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let id = w.nora_hands_off(&Value::Null);
    let told = || {
        let history = w.arc().session_history_blob("teams:conv-nora");
        history.unwrap().unwrap_or_default()
    };
    let (elsewhere, held, other, asked, after) = w.while_settling(|| {
        let ends = job.ends.lock().unwrap();
        job.began.recv_timeout(Duration::from_secs(60)).unwrap();
        w.writes("nora", "conv-other", "Wait!", Value::Null);
        let elsewhere = w.stands_still(&id);
        w.writes("nora", "conv-nora", "Wait!", Value::Null);
        let held = w.stands_still(&id);
        job.go.send(()).unwrap();
        w.writes("nora", "conv-other", "go on", Value::Null);
        std::thread::sleep(Duration::from_millis(1_500));
        let (other, asked) = (w.stands_still(&id), job.asked.load(Ordering::SeqCst));
        w.writes("nora", "conv-nora", "ok, go on", Value::Null);
        let after = w.stands_still(&id);
        // A job that is over by then is told of as finished instead.
        eventually("word that it goes on", || told().contains("hold 2"));
        drop(ends);
        (elsewhere, held, other, asked, after)
    });
    assert_eq!(elsewhere, Value::Null, "another chat held it");
    assert_eq!(held, "Wait!");
    assert_eq!(other, "Wait!", "another chat let it go on");
    assert_eq!(asked, 1, "it went on while it was to wait");
    assert_eq!(after, Value::Null);
    assert_eq!(job.asked.load(Ordering::SeqCst), 2);
    let told = told();
    assert!(told.contains("stands still"), "{told}");
    assert!(told.contains("They wrote: Wait!"), "{told}");
}

/// Says what `says` makes of each question whether a job should wait, and leaves the rest to `rest`.
struct Judge<F> {
    says: F,
    asked: Mutex<Vec<Value>>,
    rest: Arc<ScriptedModel>,
}

impl<F: Fn(&Value) -> Reply + Send + Sync> ModelExecutor for Judge<F> {
    fn complete(
        &self,
        request: &ModelRequest,
        stop: &ouro_core::CancelToken,
    ) -> Result<ouro_core::ModelStream, ModelError> {
        if !request.system.iter().any(|b| b.text.contains("UNSURE")) {
            // What a chat's messages ask for is read by this lane too, and is no step of the job.
            if newest_prompt(request).starts_with("A chat between") {
                return Ok(Box::new(say("[]").into_iter().map(Ok)));
            }
            return self.rest.complete(request, stop);
        }
        let asked: Value = serde_json::from_str(&newest_prompt(request)).unwrap();
        self.asked.lock().unwrap().push(asked.clone());
        let events = (self.says)(&asked)?;
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

impl<F> Judge<F> {
    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }
}

/// Has `w` serve its chats, with `says` for whether a job should wait.
fn judged<F>(w: &World, says: F) -> Arc<Judge<F>>
where
    F: Fn(&Value) -> Reply + Send + Sync + 'static,
{
    let judge = Arc::new(Judge {
        says,
        asked: Mutex::default(),
        rest: Arc::clone(&w.model),
    });
    let lanes = LaneExecutorRegistry::new(Arc::new(SyntheticModel));
    w.daemon
        .set_lane_executors(lanes.with_inner(Arc::clone(&judge) as Arc<dyn ModelExecutor>));
    w.daemon.capture_test_telemetry();
    w.daemon.interrupted_turns().unwrap();
    judge
}

/// The answers to those questions so far, and whether each had the job wait.
fn weighed(w: &World) -> Vec<(String, bool)> {
    let events = w.daemon.telemetry().into_iter();
    let events = events.filter(|event| event.name == "wait_check");
    events
        .map(|event| {
            let answer = event.attrs["answer"].as_str().unwrap().to_string();
            (answer, event.attrs["held"].as_bool().unwrap())
        })
        .collect()
}

#[test]
fn a_long_message_that_means_stop_pauses_it() {
    let (model, job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let judge = judged(&w, |asked| {
        let stops = asked["they_just_wrote"] == "no, forget that one";
        Ok(say(if stops { "WAIT" } else { "GO_ON" }))
    });
    let id = w.nora_hands_off(&Value::Null);
    let told = || {
        let history = w.arc().session_history_blob("teams:conv-nora");
        history.unwrap().unwrap_or_default()
    };
    w.while_settling(|| {
        job.began.recv_timeout(Duration::from_secs(60)).unwrap();
        // Another chat's job isn't even asked about.
        w.writes("nora", "conv-other", "no, forget that one", Value::Null);
        w.writes("nora", "conv-nora", "how is it going?", Value::Null);
        eventually("an answer", || weighed(&w) == [("go_on".into(), false)]);
        assert_eq!(w.stands_still(&id), Value::Null);
        w.writes("nora", "conv-nora", "no, forget that one", Value::Null);
        eventually("the hold", || weighed(&w).contains(&("wait".into(), true)));
        assert_eq!(w.stands_still(&id), "no, forget that one");
        job.go.send(()).unwrap();
        eventually("word of it", || {
            w.looks();
            told().contains("A quick look took that")
        });
        std::thread::sleep(Duration::from_millis(1_500));
        let asked = job.asked.load(Ordering::SeqCst);
        assert_eq!(asked, 1, "it went on while it was to wait");
        // The agent decides what becomes of it.
        w.say(&id, "go on");
        assert_eq!(w.stands_still(&id), Value::Null);
    });
    assert_eq!(job.asked.load(Ordering::SeqCst), 2);
    let asked = judge.asked();
    assert_eq!(asked.len(), 2, "{asked:#?}");
    assert_eq!(asked[1]["the_work"], "Compare tram A and tram B.");
    let words = WORDS.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(asked[1]["they_asked"], json!([words]));
}

#[test]
fn in_a_group_a_message_is_weighed_only_for_the_agent_and_what_that_person_asked_for() {
    let (model, _job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let judge = judged(&w, |_| Ok(say("WAIT")));
    let group = json!({"is_group": true});
    let id = w.nora_hands_off(&group);
    for (who, text) in [
        ("nora", "Ola, wait for me at the station"),
        ("ola", "handy, forget about the trams"),
    ] {
        w.writes(who, "conv-nora", text, group.clone());
    }
    w.writes("nora", "conv-nora", "handy, forget the trams", group);
    eventually("the hold", || weighed(&w) == [("wait".into(), true)]);
    assert_eq!(w.stands_still(&id), "handy, forget the trams");
    assert_eq!(judge.asked().len(), 1);
    // Said outright, it is no guess any more.
    w.writes(
        "nora",
        "conv-nora",
        "handy, wait",
        json!({"is_group": true}),
    );
    assert_eq!(w.stands_still(&id), "handy, wait");
}

#[test]
fn a_hold_that_comes_after_the_chats_turn_is_told_there_once() {
    late_hold("conv-nora");
    late_hold("conv-fares");
}

fn late_hold(destination: &str) {
    let (model, job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let (answers, answer) = std::sync::mpsc::channel::<()>();
    let answer = Mutex::new(answer);
    let judge = judged(&w, move |_| {
        let answer = answer.lock().unwrap();
        let _ = answer.recv_timeout(Duration::from_secs(60));
        Ok(say("WAIT"))
    });
    let mut input = comparison();
    input["answer_to"]["conversation_id"] = json!(destination);
    let id = w.nora_hands_off_with(&Value::Null, input);
    let told = || {
        let history = w
            .arc()
            .session_history_blob("teams:conv-nora")
            .unwrap()
            .unwrap();
        let messages: Vec<Message> = serde_json::from_str(&history).unwrap();
        // Count the incoming notice, not the synthetic model's clipped echo of it.
        messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| {
                m.text()
                    .matches("A job you handed off stands still")
                    .count()
            })
            .sum::<usize>()
    };
    w.while_settling(|| {
        job.began.recv_timeout(Duration::from_secs(60)).unwrap();
        w.writes("nora", "conv-nora", "that's the wrong city", Value::Null);
        eventually("the question", || !judge.asked().is_empty());
        w.teams.as_ref().unwrap().idle();
        answers.send(()).unwrap();
        eventually("the hold", || weighed(&w).contains(&("wait".into(), true)));
        for _ in 0..3 {
            eventually("word of it", || {
                w.looks();
                told() > 0
            });
            w.teams.as_ref().unwrap().idle();
        }
        assert_eq!(told(), 1);
        assert!(
            w.teams()
                .sent()
                .iter()
                .all(|p| p.conversation_id == "conv-nora")
        );
        assert_eq!(w.trams_answer_to()["conversation_id"], destination);
        w.writes("nora", "conv-nora", "go on", Value::Null);
        assert_eq!(w.stands_still(&id), Value::Null);
        w.writes("nora", "conv-nora", "/stop", Value::Null);
        assert_eq!(w.stands_still(&id), "/stop");
        w.say(&id, "go on");
        job.go.send(()).unwrap();
    });
}

/// A tool that runs until it is let go.
struct Posts(
    Effect,
    std::sync::mpsc::Sender<()>,
    Mutex<std::sync::mpsc::Receiver<()>>,
);

impl ToolExecutor for Posts {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut tool = ToolDescriptor::new("post", "Posts a card", json!({"type": "object"}))
            .with_effect(self.0, false);
        tool.mcp_origin = Some(("post".into(), "post".into()));
        vec![tool]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let _ = self.1.send(());
        let _ = self.2.lock().unwrap().recv_timeout(Duration::from_secs(60));
        ToolOutcome::ok("posted")
    }
}

#[test]
fn when_no_model_can_say_only_what_cannot_be_undone_waits() {
    for (effect, holds) in [(Effect::Write, true), (Effect::Read, false)] {
        let (begins, began) = std::sync::mpsc::channel();
        let (go, goes) = std::sync::mpsc::channel();
        let posts = Arc::new(Posts(effect, begins, Mutex::new(goes)));
        let model = model(|_, request| {
            Ok(match has_result(request) {
                true => say("It is done."),
                false => call("post", "post", json!({})),
            })
        });
        let mut w = world(model);
        with_friends(&mut w);
        w.teams.take().unwrap().close(&w.daemon);
        (w.daemon, w.scheduler) = open_with_tool(&w.root, &w.clock, &w.model, Some(posts));
        w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
        let judge = judged(&w, |_| {
            Err(ModelError::InvalidRequest("no such model".into()))
        });
        let id = w.nora_hands_off(&Value::Null);
        w.while_settling(|| {
            began.recv_timeout(Duration::from_secs(60)).unwrap();
            w.writes("nora", "conv-nora", "is that the blue one?", Value::Null);
            eventually("an answer", || weighed(&w) == [("failed".into(), holds)]);
            assert_eq!(w.stands_still(&id).is_string(), holds);
            go.send(()).unwrap();
            if holds {
                w.say(&id, "go on");
            }
        });
        assert_eq!(judge.asked()[0]["running_now"][0]["tool"], "post");
    }
}

#[test]
fn an_answer_that_comes_after_the_job_was_told_something_changes_nothing() {
    let (model, job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let (answers, answer) = std::sync::mpsc::channel::<()>();
    let answer = Mutex::new(answer);
    let judge = judged(&w, move |_| {
        let answer = answer.lock().unwrap();
        let _ = answer.recv_timeout(Duration::from_secs(60));
        Ok(say("WAIT"))
    });
    let id = w.nora_hands_off(&Value::Null);
    w.while_settling(|| {
        job.began.recv_timeout(Duration::from_secs(60)).unwrap();
        w.writes("nora", "conv-nora", "tram C, not tram B", Value::Null);
        eventually("the question", || !judge.asked().is_empty());
        w.say(&id, "Tram C, not tram B.");
        answers.send(()).unwrap();
        eventually("an answer", || {
            weighed(&w).contains(&("wait".into(), false))
        });
        assert_eq!(w.stands_still(&id), Value::Null);
        job.go.send(()).unwrap();
    });
}

/// Nothing can have a coding tool stand still, so nobody is told that it does.
#[cfg(unix)]
#[test]
fn a_wait_never_claims_to_hold_a_coding_tool() {
    let mut kit = Kit::new();
    with_friends(&mut kit.w);
    let input = format!("/tool hand_off {}", kit.job());
    kit.w.writes("nora", "conv-nora", &input, Value::Null);
    let handed = || {
        let tasks = kit.w.arc().list_scheduled_tasks().unwrap();
        tasks.into_iter().find(|t| t.id.starts_with("handoff-"))
    };
    eventually("the hand-off", || handed().is_some());
    let id = handed().unwrap().id;
    eventually("the tool's start", || !kit.read(&id, "brief").is_empty());
    kit.shows(&id, &json!({"state": "working"}));
    kit.w.writes("nora", "conv-nora", "Wait!", Value::Null);
    assert_eq!(kit.w.stands_still(&id), Value::Null);
    kit.w.say(&id, "wait");
    assert_eq!(kit.read(&id, "said"), "session-7: wait");
    assert_eq!(kit.w.stands_still(&id), Value::Null);
}

#[test]
fn in_a_group_only_a_wait_meant_for_the_agent_holds_what_that_person_asked_for() {
    let (model, _job) = two_steps();
    let mut w = world(model);
    with_friends(&mut w);
    let group = json!({"is_group": true});
    let id = w.nora_hands_off(&group);
    w.writes("nora", "conv-nora", "wait", group.clone());
    assert_eq!(
        w.stands_still(&id),
        Value::Null,
        "she said it to somebody else"
    );
    w.writes("ola", "conv-nora", "handy, wait", group.clone());
    assert_eq!(w.stands_still(&id), Value::Null, "Ola asked for nothing");
    w.writes("nora", "conv-nora", "handy, wait", group.clone());
    assert_eq!(w.stands_still(&id), "handy, wait");
    w.writes("ola", "conv-nora", "handy, go on", group);
    assert_eq!(w.stands_still(&id), "handy, wait");
    // Teams takes the mention of the agent out of the text.
    let mentioned = json!({"is_group": true, "bot_mentioned": true});
    w.writes("nora", "conv-nora", "go on", mentioned.clone());
    assert_eq!(w.stands_still(&id), Value::Null);
    w.writes("nora", "conv-nora", "wait", mentioned);
    assert_eq!(w.stands_still(&id), "wait");
}

#[test]
fn a_job_that_stands_still_does_so_after_a_restart_too() {
    let (model, job) = two_steps();
    let mut w = world(model);
    let id = w.hand_off(&comparison()).remove(0);
    w.say(&id, "wait");
    w.reopen();
    job.go.send(()).unwrap();
    let asked = w.while_settling(|| {
        std::thread::sleep(Duration::from_millis(1_500));
        let asked = job.asked.load(Ordering::SeqCst);
        w.say(&id, "go on");
        asked
    });
    assert_eq!(asked, 0, "it began while it was to wait");
    assert_eq!(job.asked.load(Ordering::SeqCst), 2);
}

#[test]
fn a_job_cancelled_while_it_stands_still_ends() {
    let (model, job) = two_steps();
    let w = world(model);
    let id = w.hand_off(&comparison()).remove(0);
    let (text, is_error) = w.while_settling(|| {
        job.began.recv_timeout(Duration::from_secs(60)).unwrap();
        w.say(&id, "wait");
        job.go.send(()).unwrap();
        w.tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}))
    });
    assert!(!is_error, "{text}");
    assert_eq!(w.status(&id), "cancelled");
    assert!(w.sent().is_empty(), "{:#?}", w.sent());
}

#[cfg(unix)]
#[test]
fn a_job_cancelled_while_it_runs_a_command_ends_that_too() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ticks");
    let ticks = || std::fs::metadata(&file).map_or(0, |ticks| ticks.len());
    let command = format!(
        "for i in $(seq 300); do printf x >> '{}'; sleep 0.05; done",
        file.display()
    );
    let w = world(model(move |_, request| {
        if has_result(request) {
            return Ok(say("It was cancelled."));
        }
        Ok(call("own", "shell", json!({"command": command})))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    let (told, _) = w.while_settling(|| {
        eventually("the command", || ticks() > 3);
        w.tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}))
    });
    assert!(ticks() < 300, "the command ran to its end");
    assert!(told.contains("has been told to end"), "{told}");
    assert_eq!(w.status(&id), "cancelled");
}

#[test]
fn a_yes_lets_a_job_go_on_that_was_told_to_wait_before() {
    let w = approval_world(model(|_, request| {
        if has_result(request) {
            Ok(say("The table is booked."))
        } else {
            Ok(call("reserve", "reserve", json!({})))
        }
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.settle();
    w.say(&id, "wait");
    assert_eq!(w.stands_still(&id), "wait");
    assert_eq!(decide(&w, &id, true).text, "The table is booked.");
    assert_eq!(w.stands_still(&id), Value::Null);
}

#[cfg(unix)]
#[test]
fn a_correction_ends_the_frozen_command_and_is_read_first() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ticks");
    let ticks = || std::fs::metadata(&file).map_or(0, |ticks| ticks.len());
    // It ends only when it is ended.
    let command = format!(
        "while :; do printf x >> '{}'; sleep 0.05; done",
        file.display()
    );
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    let words = Arc::clone(&heard);
    let w = world(model(move |prompt, request| {
        if !has_result(request) && words.lock().unwrap().is_empty() {
            words.lock().unwrap().push(String::new());
            return Ok(call("own", "shell", json!({"command": command})));
        }
        words.lock().unwrap().push(prompt.to_string());
        Ok(say("Only tram B, then."))
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.while_settling(|| {
        eventually("the command", || ticks() > 3);
        w.say(&id, "hold on");
        let last = std::cell::Cell::new(ticks());
        eventually("the command stands still", || {
            std::thread::sleep(Duration::from_millis(500));
            last.replace(ticks()) == last.get()
        });
        w.say(&id, "Only look at tram B.");
    });
    let heard = heard.lock().unwrap();
    assert!(heard[1].contains("Only look at tram B."), "{heard:#?}");
}

const TRIP: &str =
    "Make a packing list for the four of us for the ferry trip. Kit ticks things off too.";
/// It names the card, which would show that card to a turn that may see cards.
const LIST: &str = "https://lists.example/trips/ferry?k=7";

/// Nora's packing list, handed off.
fn packing_list() -> Value {
    json!({
        "job": "Write the packing list as a shared page. SECRET-BRIEF: only two are going.",
        "done_when": "The page holds the list.",
        "part_of": "trips/ferry",
        "words": TRIP,
        "answer_to": {"sense": "teams", "conversation_id": "conv-nora", "in_reply_to": "msg-7"},
    })
}

fn is_first_look(prompt: &str) -> bool {
    prompt.contains("[Scheduled Task: First look: ")
}

/// Does jobs with `job` and first looks with `look`.
fn looked_at(
    job: impl Fn(&str) -> Reply + Send + Sync + 'static,
    look: impl Fn(&str, &ModelRequest) -> Reply + Send + Sync + 'static,
) -> Arc<ScriptedModel> {
    model(move |prompt, request| match is_first_look(prompt) {
        true => look(prompt, request),
        false => job(prompt),
    })
}

fn looks(w: &World) -> Vec<ModelRequest> {
    let mut requests = w.model.requests();
    requests.retain(|r| is_first_look(&newest_prompt(r)));
    requests
}

fn made_list(_: &str) -> Reply {
    Ok(say(&format!(
        "SECRET-REPORT: a list for two.\n\nOpen: {LIST}\n- **Before:** /tmp/old-list.html"
    )))
}

#[test]
fn closing_an_ask_starts_a_look_that_has_never_seen_the_card() {
    let w = world(looked_at(made_list, |_, _| {
        Ok(say("It is for two, not four. Kit can't open it."))
    }));
    let card = w.root.join("desk/trips/ferry/task.md");
    std::fs::create_dir_all(card.parent().unwrap()).unwrap();
    let text = "---\nschema_version: 1\nkind: task\ntrack: trips\nslug: ferry\n\
                title: SECRET-CARD ferry\nstatus: processing\n---\n\n**Next step:** Ask Kit about the SECRET-CARD ferry packing list.\n";
    std::fs::write(card, text).unwrap();
    w.hand_off(&packing_list());
    w.settle();

    let all = w.model.requests();
    assert!(
        format!("{:?}", all[0]).contains("SECRET-CARD"),
        "the job sees the card, so its absence below means something"
    );
    let looks = looks(&w);
    assert_eq!(looks.len(), 1);
    let given = format!("{:?}", looks[0]);
    for part in ["four of us", LIST, "/tmp/old-list.html"] {
        assert!(given.contains(part), "{part}: {given}");
    }
    for hidden in ["SECRET-CARD", "SECRET-BRIEF", "SECRET-REPORT"] {
        assert!(!given.contains(hidden), "{hidden}: {given}");
    }
    let tools: Vec<&str> = looks[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tools.contains(&"shell"), "{tools:?}");
    for kept_back in [
        "look_up",
        "peek_session",
        "send_message",
        "hand_off",
        "subagent_spawn",
    ] {
        assert!(!tools.contains(&kept_back), "{kept_back}: {tools:?}");
    }

    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(
        sent[0].contains("It is for two, not four. Kit can't open it."),
        "{}",
        sent[0]
    );
}

#[test]
fn nobody_hears_it_is_done_while_the_first_look_goes_on() {
    let running = Arc::new(OnceLock::<(Arc<Daemon>, Arc<ManualClock>)>::new());
    let seen = Arc::clone(&running);
    let w = world(looked_at(made_list, move |_, _| {
        let (daemon, clock) = seen.get().unwrap();
        for _ in 0..3 {
            clock.advance(MINUTE);
            assert!(scan(daemon, clock.now_ms()).fired.is_empty());
        }
        Ok(say("All there."))
    }));
    let _ = running.set((Arc::clone(&w.daemon), Arc::clone(&w.clock)));
    w.hand_off(&packing_list());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("All there."), "{}", sent[0]);
}

#[test]
fn a_look_that_could_not_open_it_says_so() {
    let w = world(looked_at(made_list, |prompt, _| {
        assert!(prompt.contains("What you couldn't open or try, and why."));
        Ok(say("I couldn't open it: it asks for a sign-in."))
    }));
    w.hand_off(&packing_list());
    w.settle();
    let sent = w.sent();
    assert!(
        sent[0].contains("I couldn't open it: it asks for a sign-in."),
        "{sent:#?}"
    );
}

/// Told only to change nothing, looks at a shared list never ticked a box, so nobody learned
/// whether Kit's ticks were kept (#6570).
#[test]
fn a_look_tries_what_it_can_put_back_and_asks_if_others_can_open_it_too() {
    let w = world(looked_at(made_list, |_, _| Ok(say("All there."))));
    w.hand_off(&packing_list());
    w.settle();
    let told = newest_prompt(&looks(&w)[0]);
    for part in [
        "Where using it changes only the thing itself, tells nobody and can be put back, such as \
         a ticked box on a list, do it, see whether it is kept, and put it back at once. If you \
         can't tell what it would set off, leave it and say so. Change nothing else, write to \
         nobody,",
        "everyone it is for can open it on their own phone or computer, not only you on this one",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
}

#[test]
fn a_look_that_fails_or_takes_too_long_holds_nothing_up_for_good() {
    let w = world(looked_at(made_list, |_, _| {
        Err(ModelError::Invalid("the tram site is down".into()))
    }));
    w.hand_off(&packing_list());
    w.settle();
    assert_eq!(w.sent(), Vec::<String>::new());
    for _ in 0..4 {
        w.clock.advance(6 * MINUTE);
        w.settle();
    }
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(
        sent[0].contains("Nobody else has used it yet"),
        "{}",
        sent[0]
    );
}

#[test]
fn a_job_that_goes_on_is_looked_at_afresh_with_what_they_agreed_to_since() {
    let w = world(looked_at(made_list, |_, _| Ok(say("LOOKED"))));
    let id = w.hand_off(&packing_list()).remove(0);
    w.settle();
    let (text, is_error) = w.hand_off_as(
        Trust::Family,
        &json!({"id": id, "say": "MY-OWN-TAKE: add it.", "words": "Kit is bringing the dog!"}),
    );
    assert!(!is_error, "{text}");
    w.settle();
    let looks = looks(&w);
    assert_eq!(looks.len(), 2);
    assert!(!newest_prompt(&looks[0]).contains("the dog"));
    let second = format!("{:?}", looks[1]);
    assert!(second.contains("Kit is bringing the dog!"), "{second}");
    assert!(!second.contains("MY-OWN-TAKE"), "{second}");
    assert!(!second.contains("LOOKED"), "{second}");
    let told = w.model.prompts();
    assert!(
        told.iter()
            .any(|p| p.contains("MY-OWN-TAKE: add it.\nIn their words:\nKit is bringing the dog!")),
        "the job hears both"
    );
    assert_eq!(w.sent().len(), 2);
}

#[test]
fn a_question_answered_in_chat_starts_none() {
    let w = world(looked_at(
        |_| Ok(say("The ferry leaves at 9.")),
        |_, _| panic!("there is nothing to open"),
    ));
    w.hand_off(&packing_list());
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("named nothing to open"), "{}", sent[0]);
}

#[test]
fn a_job_told_to_go_on_during_its_look_gives_what_it_had() {
    let w = Arc::new(OnceLock::<World>::new());
    let seen = Arc::clone(&w);
    let heard = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&heard);
    let built = world(looked_at(made_list, move |_, _| {
        let w = seen.get().unwrap();
        let id = w.arc().list_scheduled_tasks().unwrap();
        let id = id.iter().find(|t| t.id.starts_with("handoff-")).unwrap();
        if told.lock().unwrap().is_empty() {
            let answer = w.hand_off_as(Trust::Family, &json!({"id": id.id, "say": "Add a tent."}));
            told.lock().unwrap().push(answer);
        }
        Ok(say("LOOKED"))
    }));
    let _ = w.set(built);
    let w = w.get().unwrap();
    w.hand_off(&packing_list());
    w.settle();
    let (text, is_error) = heard.lock().unwrap().remove(0);
    assert!(!is_error, "{text}");
    assert!(text.contains("until_now") && text.contains(LIST), "{text}");
}

#[test]
fn a_look_cut_off_by_a_restart_gets_its_whole_time_again() {
    let tries = Arc::new(AtomicUsize::new(0));
    let mut w = world(looked_at(made_list, move |_, _| {
        match tries.fetch_add(1, Ordering::SeqCst) {
            0 => Err(ModelError::Invalid("the tram site is down".into())),
            _ => Ok(say("All there.")),
        }
    }));
    w.hand_off(&packing_list());
    w.settle();
    assert_eq!(w.sent(), Vec::<String>::new());

    w.teams.take().unwrap().close(&w.daemon);
    w.clock.advance(60 * MINUTE);
    w.daemon = Arc::new(Daemon::open(&w.root).unwrap().with_clock(w.clock.clone()));
    w.scheduler = BackgroundScheduler::new(
        w.daemon.clone(),
        w.model.clone(),
        SchedulerConfig::default(),
    );
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("All there."), "{}", sent[0]);
}

#[cfg(unix)]
#[test]
fn what_a_coding_tool_made_is_looked_at_each_time_it_finishes() {
    let kit = Kit::with(looked_at(
        |_| panic!("the coding tool does the job"),
        |prompt, _| {
            Ok(say(match prompt.contains("/second") {
                true => "LOOKED-TWICE",
                false => "LOOKED-ONCE",
            }))
        },
    ));
    let id = kit.w.hand_off(&kit.job()).remove(0);
    let brief = kit.read(&id, "brief");
    assert!(brief.contains("`Open: <"), "{brief}");
    let made = |page: &str| json!({"state": "stopped", "text": format!("Made it.\nOpen: {page}")});
    kit.shows(&id, &made("https://fares.example/first"));
    let first = kit.sent(1);
    assert!(first.contains("LOOKED-ONCE"), "{first}");

    kit.w.say(&id, "Add the night tram.");
    kit.shows(&id, &made("https://fares.example/second"));
    let second = kit.sent(2);
    assert!(
        second.contains("LOOKED-TWICE") && !second.contains("LOOKED-ONCE"),
        "{second}"
    );
    assert_eq!(looks(&kit.w).len(), 2);
}

/// Makes the packing list in a scheduled task that answers in Nora's chat itself, and sends what
/// it has read by then. `look` is who uses the list first.
fn list_made_on_schedule(look: impl Fn() -> Reply + Send + Sync + 'static) -> World {
    let w = world(model(move |prompt, request| {
        if prompt.starts_with("Somebody asked for something") {
            return look();
        }
        let results: Vec<String> = (request.messages.iter().flat_map(|m| &m.content))
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        Ok(match results.as_slice() {
            [] => call(
                "look",
                "first_look",
                json!({"words": TRIP, "open": [LIST], "before": "/tmp/old-list.html"}),
            ),
            [read] => call(
                "send",
                "send_message",
                json!({"sense": "teams", "conversation_id": "conv-nora", "in_reply_to": "msg-7", "text": read}),
            ),
            _ => say("Told them."),
        })
    }));
    let card = w.root.join("desk/trips/ferry/task.md");
    std::fs::create_dir_all(card.parent().unwrap()).unwrap();
    let text = "---\nschema_version: 1\nkind: task\ntrack: trips\nslug: ferry\n\
                title: SECRET-CARD ferry\nstatus: processing\n---\n\n**Next step:** Ask Kit about the SECRET-CARD ferry packing list.\n";
    std::fs::write(card, text).unwrap();
    let (text, is_error) = w.tool(
        Trust::Family,
        "schedule_task",
        &json!({
            "title": "Ferry list",
            "prompt": "SECRET-BRIEF: make the ferry packing list, for two.",
            "in_minutes": 1,
            "target_sense": "teams",
            "target_conversation_id": "conv-nora",
        }),
    );
    assert!(!is_error, "{text}");
    w.clock.advance(2 * MINUTE);
    w.settle();
    w
}

#[test]
fn a_scheduled_task_reads_what_a_first_look_found_before_it_tells_them() {
    let w = list_made_on_schedule(|| Ok(say("It is for two, not four.")));
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("It is for two, not four."), "{}", sent[0]);

    let all = w.model.requests();
    let (looks, own): (Vec<_>, Vec<_>) = all
        .iter()
        .partition(|r| newest_prompt(r).starts_with("Somebody asked for something"));
    let own = format!("{:?}", own[0]);
    assert!(
        own.contains("1 idle cards"),
        "the task sees the board: {own}"
    );
    assert!(own.contains("call first_look once it is finished"), "{own}");
    assert_eq!(looks.len(), 1);
    let given = format!("{:?}", looks[0]);
    for part in ["four of us", LIST, "/tmp/old-list.html"] {
        assert!(given.contains(part), "{part}: {given}");
    }
    for hidden in ["idle cards", "SECRET-CARD", "SECRET-BRIEF"] {
        assert!(!given.contains(hidden), "{hidden}: {given}");
    }
    let tools: Vec<&str> = looks[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(tools.contains(&"shell"), "{tools:?}");
    for kept_back in ["look_up", "send_message", "first_look", "subagent_spawn"] {
        assert!(!tools.contains(&kept_back), "{kept_back}: {tools:?}");
    }
}

#[test]
fn a_scheduled_task_whose_first_look_fails_hears_that_nobody_used_it() {
    let w = list_made_on_schedule(|| Err(ModelError::Invalid("the tram site is down".into())));
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(
        sent[0].contains("Nobody else has used it yet"),
        "{}",
        sent[0]
    );
}

#[test]
fn a_first_look_is_offered_only_to_work_that_has_none() {
    let w = world(looked_at(made_list, |_, _| Ok(say("All there."))));
    w.hand_off(&packing_list());
    w.settle();
    let mut chat = TurnRequest::new("teams:conv-nora", "How long is the ferry?");
    chat.trust = Trust::Family;
    chat.transport = Some("teams".into());
    w.daemon.run_turn_arc(&chat, w.model.clone()).unwrap();
    for transport in ["teams", "voice_pstn"] {
        let mut guest = text_from_nora(transport, Trust::Acquaintance, "How long is the ferry?");
        guest.friend_id = Some("friend-nora".into());
        w.daemon.run_turn_arc(&guest, w.model.clone()).unwrap();
    }
    let requests = w.model.requests();
    assert!(requests.len() >= 6, "job, look, wake, chats and call");
    for request in requests {
        let told = format!("{request:?}");
        assert!(!told.contains("first_look"), "{told}");
    }
    let mut terminal = TurnRequest::new("cli", "How long is the ferry?");
    terminal.trust = Trust::Family;
    w.daemon.run_turn_arc(&terminal, w.model.clone()).unwrap();
    let newest = w.model.requests().pop().unwrap();
    let tool = newest.tools.iter().find(|t| t.name == "first_look");
    assert!(tool.is_some_and(|t| !t.defer_loading), "loaded, not hidden");
}

#[cfg(unix)]
#[test]
fn stopping_a_turn_stops_the_first_look_it_waits_for() {
    let dir = tempfile::tempdir().unwrap();
    let (starting, finished) = (dir.path().join("starting"), dir.path().join("finished"));
    let command = format!(
        "touch '{}'; sleep 60; touch '{}'",
        starting.display(),
        finished.display()
    );
    let w = world(model(move |prompt, _| {
        Ok(if prompt.starts_with("Somebody asked for something") {
            call("use", "shell", json!({"command": command}))
        } else {
            call("look", "first_look", json!({"words": TRIP, "open": [LIST]}))
        })
    }));
    let cancel = ouro_core::CancelToken::new();
    let turn = cancel.clone();
    let stops = std::thread::spawn(move || {
        let begun = (0..1_500).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            starting.exists()
        });
        turn.cancel();
        begun
    });
    let mut req = TurnRequest::new("cli", "Make the ferry packing list.");
    req.trust = Trust::Family;
    let model = Arc::clone(&w.model) as Arc<dyn ModelExecutor>;
    let ended = w.daemon.run_turn_unjournaled_arc(&req, model, cancel);
    let ended = ended.map_err(|e| e.to_string());
    assert!(stops.join().unwrap(), "the look never began: {ended:?}");
    let kind = ouro_daemon::hands::tools::SUBAGENT_ARC_KIND;
    let looks = || w.arc().list(kind).unwrap();
    let stopped = (0..600).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        looks()
            .iter()
            .any(|look| look.body["result"]["status"] == "cancelled")
    });
    assert!(stopped, "{:?}", looks());
    assert!(!finished.exists());
}
