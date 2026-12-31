//! Handed-off jobs end to end: `hand_off` moves a job out of the chat, and that chat is woken once
//! each when the job ends, asks something or goes quiet.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, TASK_WATCHING};
use ouro_core::{
    Clock, ContentBlock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    Role, Trust,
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
    world_with_tool(model, None)
}

fn world_with_tool(
    model: Arc<ScriptedModel>,
    tool: Option<Arc<dyn ouro_core::ToolExecutor>>,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = make_bundle(dir.path(), "handy", json!({}));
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

fn progress_with_a_side_effect() -> Vec<ouro_core::ModelEvent> {
    let mut step = call(
        "follow-up",
        "schedule_task",
        json!({
            "title": "Synthetic follow-up",
            "prompt": "Check the fictional tram fares again.",
            "in_minutes": 60,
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

#[test]
fn an_approved_job_still_owes_a_result_without_repeating_the_approved_effect() {
    use ouro_core::policy::ApprovalAnswer;
    use ouro_core::{Effect, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
    use ouro_mind::LaneName;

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
    assert_eq!(kit.listed(&id)["wrote"].as_array().unwrap().len(), 1);
    assert!(whole(&kit.sent(1)));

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
