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
fn a_job_that_opens_with_its_step_is_seen_to_have_it() {
    let w = world(model(|_, _| Ok(say("Never read."))));
    let ask = json!({
        "status": "asked", "words": "Which tram is cheaper?", "createdAt": "2026-12-27T16:00:00Z",
        "origin": {"friendId": "nora", "channel": "teams", "key": "teams:conv-nora"},
        "steps": [{"step": "compare the fares", "done": null}, {"step": "tell her", "done": null}],
    });
    w.arc().put_record(KIND_OBLIGATIONS, "trams", &ask).unwrap();
    let mut job = comparison();
    job["job"] = json!("Promise-Step: trams#1\nPromise-Step: trams#2\nCompare tram A and tram B.");
    let id = w.hand_off(&job).remove(0);

    let mut req = TurnRequest::new("cli:later", "Who has what?");
    req.trust = Trust::Family;
    let model = ScriptedModel::new(|_, _| Ok(say("The job.")));
    w.daemon.run_turn_arc(&req, model.clone()).unwrap();
    let read = newest_prompt(&model.requests()[0]);
    let asked = read
        .lines()
        .find(|l| l.contains("Which tram is cheaper?"))
        .unwrap();
    let has = format!("job {id}: #1 compare the fares; #2 tell her");
    assert!(asked.contains(&has), "{asked}");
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

impl World {
    /// Keeps what Nora, a person it knows, asked, with `steps` still to do.
    fn asked(&self, steps: &[&str]) {
        let nora = json!({
            "schemaVersion": 1, "id": "nora", "name": "Nora", "kind": "human",
            "trustLevel": "family", "externalIds": [], "notes": {},
        });
        std::fs::create_dir_all(self.root.join("friends")).unwrap();
        std::fs::write(self.root.join("friends/nora.json"), nora.to_string()).unwrap();
        let steps = steps.iter().map(|s| json!({"step": s, "done": null}));
        let ask = json!({
            "status": "asked", "words": "Which tram is cheaper?",
            "createdAt": "2026-12-27T16:00:00Z",
            "origin": {"friendId": "nora", "channel": "teams", "key": "teams:conv-nora"},
            "steps": steps.collect::<Vec<_>>(),
        });
        self.arc()
            .put_record(KIND_OBLIGATIONS, "trams", &ask)
            .unwrap();
    }

    fn ask(&self) -> Value {
        let ask = self.arc().get_record(KIND_OBLIGATIONS, "trams").unwrap();
        ask.unwrap().body
    }
}

fn tick(n: u64) -> Reply {
    let input = json!({"action": "step", "id": "trams", "step_number": n, "note": "Done."});
    Ok(call(&format!("tick-{n}"), "track_promise", input))
}

#[test]
fn a_job_that_ticks_its_steps_goes_on_and_tells_its_result_once() {
    // With a third step still open, or with the whole ask done and so owed a report.
    for steps in [
        &["compare the fares", "tell her", "book it"][..],
        &["compare the fares", "tell her"][..],
    ] {
        let w = world(model(move |prompt, request| {
            assert!(
                !prompt.contains("nobody has been told"),
                "told already: {prompt}"
            );
            let answers = request.messages.iter();
            match answers.filter(|m| m.role == Role::Assistant).count() {
                0 => tick(1),
                1 => tick(2),
                _ => Ok(say("Both are done.")),
            }
        }));
        w.asked(steps);
        let mut job = comparison();
        job["job"] = json!("Compare them.\nPromise-Step: trams#1\nPromise-Step: trams#2");
        w.hand_off(&job);
        w.settle();
        w.settle();
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains("Both are done."), "{}", sent[0]);
        let ask = w.ask();
        assert_eq!(ask["status"] == "kept", steps.len() == 2, "{ask}");
        assert_eq!(ask["told"].is_string(), steps.len() == 2, "{ask}");
    }
}

#[test]
fn a_question_from_a_job_is_not_the_report_of_what_it_finished() {
    let w = world(model(|_, request| {
        let answers = request.messages.iter();
        match answers.filter(|m| m.role == Role::Assistant).count() {
            0 => tick(1),
            1 => Ok(call("ask", "hand_off", json!({"ask": "Shall I book it?"}))),
            _ => Ok(say("Waiting.")),
        }
    }));
    w.asked(&["compare the fares"]);
    let mut job = comparison();
    job["job"] = json!("Compare them.\nPromise-Step: trams#1");
    w.hand_off(&job);
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Shall I book it?"), "{}", sent[0]);
    let ask = w.ask();
    assert_eq!(
        (&ask["status"], &ask["told"]),
        (&json!("kept"), &json!(false))
    );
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

const WAKE: &str = "[Scheduled Task: A job you handed off";

/// A model that refuses every wake, and does the jobs with `job`.
fn refuses_wakes(
    job: impl Fn(&str, &ModelRequest) -> Reply + Send + Sync + 'static,
) -> Arc<ScriptedModel> {
    ScriptedModel::new(move |_, request| {
        let prompt = newest_prompt(request);
        match prompt.contains(WAKE) {
            true => Err(ModelError::Refused("safety".into())),
            false => job(&prompt, request),
        }
    })
}

impl World {
    /// Lets the scheduler do all that is due for a while, whatever fails.
    fn run_on(&self) {
        for _ in 0..6 {
            self.clock.advance(MINUTE);
            self.scheduler.tick();
        }
    }

    /// Hands `input` off from Nora's own chat.
    fn hand_off_from_noras_chat(&self, trust: Trust, input: &Value) -> String {
        let mut req = TurnRequest::new("teams:conv-nora", &format!("/tool hand_off {input}"));
        req.trust = trust;
        self.daemon
            .run_turn_arc(&req, Arc::new(SyntheticModel))
            .unwrap();
        let jobs = self.arc().list(ouro_arc::KIND_HAND_OFFS).unwrap();
        jobs.last().unwrap().id.clone()
    }

    /// What the next turn of the owner's own session reads before it starts.
    fn board(&self) -> String {
        let mut req = TurnRequest::new("cli:later", "Anything new?");
        req.trust = Trust::Family;
        let model = ScriptedModel::new(|_, _| Ok(say("No.")));
        self.daemon.run_turn_arc(&req, model.clone()).unwrap();
        newest_prompt(&model.requests()[0])
    }
}

#[test]
fn a_refused_job_whose_wake_is_refused_too_still_reaches_its_chat() {
    let w = world(refuses_wakes(|_, _| {
        Err(ModelError::Refused("safety".into()))
    }));
    let id = w.hand_off_from_noras_chat(Trust::Family, &comparison());
    w.run_on();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "told once: {sent:#?}");
    assert_eq!(
        sent[0],
        "Something you asked me for stopped before it was done, and it isn't running now. You \
         asked: \"Compare the two trams — \"really\" compare, fares too 🙂\""
    );
    let asked = w.model.requests();
    assert_eq!(asked.len(), 2, "one try at the job and one at the wake");
    let wake = newest_prompt(&asked[1]);
    let (_, wake) = wake.split_once("[Scheduled Task: ").unwrap();
    // The lines of the chat it shows are the chat's own.
    let own = wake.lines().filter(|line| !line.starts_with("- "));
    let own = own.collect::<Vec<_>>().join("\n");
    assert!(
        !own.contains("Compare tram A and tram B.") && own.contains(&id),
        "what was refused isn't put to a model again: {own}"
    );

    let board = w.board();
    let row = format!("- job {id} from ");
    let line = board.lines().find(|l| l.starts_with(&row)).unwrap();
    assert!(
        line.contains("stopped before it was done")
            && line.contains("its chat got only a fixed line")
            && !line.contains("tram"),
        "{line}"
    );

    let (text, is_error) = w.tool(Trust::Family, "cancel_scheduled_task", &json!({"id": id}));
    assert!(!is_error, "{text}");
    assert!(!w.board().contains(&row));
    w.run_on();
    assert_eq!(w.sent().len(), 1, "and never again");
}

#[test]
fn a_result_whose_wake_is_refused_is_said_to_be_finished() {
    let w = world(refuses_wakes(|_, _| Ok(say("Tram A is cheaper."))));
    let id = w.hand_off(&comparison()).remove(0);
    w.run_on();
    // Handed off outside Nora's chat, so her words aren't said back there.
    assert_eq!(
        w.sent(),
        [
            "Something you asked me for has finished, but I couldn't write up the result. Ask me \
             for it."
        ]
    );
    let board = w.board();
    let news = format!("Its news is in list_scheduled_tasks {{\"id\": \"wake-{id}-1\"}}");
    assert!(board.contains(&news), "{board}");
    w.say(&id, "Add the night fares");
    assert!(!w.board().contains(&format!("- job {id} from ")));
}

#[test]
fn a_lost_question_is_told_and_a_lost_wake_waits_for_its_sense() {
    let mut w = world(refuses_wakes(|_, request| {
        Ok(match has_result(request) {
            true => say("Waiting."),
            false => call("ask", "hand_off", json!({"ask": "Which day?"})),
        })
    }));
    let id = w.hand_off(&comparison()).remove(0);
    w.teams.take().unwrap().close(&w.daemon);
    w.run_on();
    assert!(w.board().contains("its chat hasn't been told"));
    w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
    w.run_on();
    assert_eq!(
        w.sent(),
        [
            "Something you asked me for is waiting on a question I couldn't pass on. Ask me what it is."
        ]
    );
    assert!(w.board().contains(&format!("- job {id} from ")));
}

#[test]
fn a_less_trusted_job_is_told_only_in_the_chat_it_came_from() {
    let w = world(refuses_wakes(|_, _| {
        Err(ModelError::Refused("safety".into()))
    }));
    let (text, is_error) = w.hand_off_as(Trust::Friend, &comparison());
    assert!(!is_error, "{text}");
    w.run_on();
    assert_eq!(w.sent(), Vec::<String>::new());
    let board = w.board();
    assert!(
        board.contains("whoever waits for it may not know"),
        "{board}"
    );
    assert!(!board.contains("Its news is in"));

    w.hand_off_from_noras_chat(Trust::Friend, &comparison());
    w.run_on();
    assert_eq!(w.sent().len(), 1);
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

/// A model for a promise's work: `job` does the first job, `next` the session that carries on, and
/// each reminder about the job is refused.
fn carried_on(
    job: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
    next: impl Fn(&ModelRequest) -> Reply + Send + Sync + 'static,
) -> Arc<ScriptedModel> {
    refuses_wakes(move |prompt, request| match prompt.contains(CARRIES_ON) {
        true => next(request),
        false => job(request),
    })
}

type Job = Box<dyn Fn(&ModelRequest) -> Reply + Send + Sync>;

const CARRIES_ON: &str = "Carry on from the existing result";

/// Does Nora's step and ticks it.
fn finishes(request: &ModelRequest) -> Reply {
    Ok(match has_result(request) {
        true => say("Done."),
        false => call(
            "tick",
            "track_promise",
            json!({"action": "step", "id": "trams", "step_number": 1, "note": "The fares are in."}),
        ),
    })
}

/// The comparison as a job that names `steps`.
fn noras_job(steps: &str) -> Value {
    let mut job = comparison();
    job["job"] = json!(format!("{steps}Compare tram A and tram B."));
    job
}

fn a_step_then(end: ModelError) -> impl Fn(&ModelRequest) -> Reply + Send + Sync {
    move |request| match has_result(request) {
        true => Err(end.clone()),
        false => Ok(call("look", "list_scheduled_tasks", json!({}))),
    }
}

impl World {
    /// Keeps what Nora asked, with `steps` still to do.
    fn asks(&self, steps: &[&str]) {
        let steps = steps.iter().map(|s| json!({"step": s, "done": null}));
        let ask = json!({
            "status": "asked", "words": "Which tram is cheaper?",
            "createdAt": "2026-12-27T16:00:00Z",
            "origin": {"friendId": "nora", "channel": "teams", "key": "teams:conv-nora"},
            "steps": steps.collect::<Vec<_>>(),
        });
        self.arc()
            .put_record(KIND_OBLIGATIONS, "trams", &ask)
            .unwrap();
    }

    /// Hands off the one step of what Nora asked.
    fn hand_off_noras_step(&self) -> String {
        self.asks(&["compare the fares"]);
        self.hand_off(&noras_job("Promise-Step: trams#1\n"))
            .remove(0)
    }

    fn step_is_done(&self) -> bool {
        let ask = self.arc().get_record(KIND_OBLIGATIONS, "trams").unwrap();
        !ask.unwrap().body["steps"][0]["done"].is_null()
    }

    /// The prompts of the turns that carried on, one for each time one was started.
    fn carried_on(&self) -> Vec<String> {
        let asked = self.model.requests();
        let starts = asked.iter().filter(|request| !has_result(request));
        let prompts = starts.map(newest_prompt);
        prompts.filter(|p| p.contains(CARRIES_ON)).collect()
    }
}

#[test]
fn the_work_of_a_job_that_died_is_finished_by_another_session() {
    let refused = || ModelError::Refused("safety".into());
    let crashed = || ModelError::Invalid("the connection broke".into());
    let ends: [Job; 3] = [
        Box::new(a_step_then(refused())),
        Box::new(move |_| Err(refused())),
        Box::new(a_step_then(crashed())),
    ];
    for (n, job) in ends.into_iter().enumerate() {
        let w = world(carried_on(job, finishes));
        w.hand_off_noras_step();
        for _ in 0..4 {
            w.run_on();
        }
        assert!(w.step_is_done(), "case {n}");
        let carried = w.carried_on();
        assert_eq!(carried.len(), 1, "case {n}: one session took it up");
        assert!(
            carried[0].contains("Which tram is cheaper?")
                && !carried[0].contains("Compare tram A and tram B."),
            "from what was asked, not from the brief: {}",
            carried[0]
        );
        assert_eq!(
            w.sent(),
            Vec::<String>::new(),
            "case {n}: nothing to be told"
        );
    }
}

const GAVE_UP: &str = "Part of something you asked me for is still open, and I've stopped trying to \
                       finish it by myself. Ask me where it stands.";

const STOPPED: &str =
    "Something you asked me for stopped before it was done, and it isn't running now.";

fn refuses() -> Reply {
    Err(ModelError::Refused("safety".into()))
}

#[test]
fn work_that_is_refused_again_stops_and_its_chat_is_told_once() {
    let refused = ModelError::Refused("safety".into());
    let w = world(carried_on(a_step_then(refused), |_| refuses()));
    let id = w.hand_off_noras_step();
    for _ in 0..12 {
        w.run_on();
    }
    assert!(!w.step_is_done());
    assert_eq!(w.carried_on().len(), 1, "a refusal isn't tried again");
    assert_eq!(w.sent(), [GAVE_UP]);
    assert!(w.board().contains(&format!("- job {id} from ")));

    // Handed off again by hand, it dies again: nobody carries on, so that is told too.
    w.hand_off(&noras_job("Promise-Step: trams#1\n"));
    for _ in 0..4 {
        w.run_on();
    }
    assert_eq!(w.sent(), [GAVE_UP, STOPPED]);
}

#[test]
fn a_chat_that_heard_the_job_end_hears_when_the_agent_gives_up() {
    // Refused, or finished with its step never ticked: each try at one step, told of together.
    for finishes in [false, true] {
        let w = world(model(move |prompt, _| {
            match finishes && !prompt.contains(CARRIES_ON) {
                true => Ok(say("Tram A is 2 euros cheaper.")),
                false => refuses(),
            }
        }));
        w.asks(&["compare the fares"]);
        let mut job = noras_job("Promise-Step: trams#1\n");
        job["tries"] = json!(3);
        w.hand_off(&job);
        for _ in 0..4 {
            w.run_on();
        }
        let sent = w.sent();
        assert_eq!(sent.len(), 2, "{finishes}: {sent:#?}");
        assert!(sent[0].contains("All 3 tries are over."), "{}", sent[0]);
        assert_eq!(sent[1], GAVE_UP);
    }
}

#[test]
fn the_agent_giving_up_is_told_after_the_job_itself() {
    let tries = AtomicUsize::new(0);
    let sends = model(|_, _| refuses());
    let w = world(ScriptedModel::new(move |n, request| {
        // The job's own reminder fails once and is tried again minutes later.
        let first = newest_prompt(request).contains(WAKE)
            && !has_result(request)
            && tries.fetch_add(1, Ordering::SeqCst) == 0;
        match first {
            true => Err(ModelError::Invalid("the connection broke".into())),
            false => sends.script(n, request),
        }
    }));
    w.asks(&["compare the fares"]);
    let mut job = noras_job("Promise-Step: trams#1\n");
    job["tries"] = json!(3);
    w.hand_off(&job);
    for _ in 0..6 {
        w.run_on();
    }
    let sent = w.sent();
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert!(sent[0].contains("All 3 tries are over."), "{}", sent[0]);
    assert_eq!(sent[1], GAVE_UP);
}

#[test]
fn a_step_done_or_with_a_newer_job_is_not_said_to_be_given_up_on() {
    // The follow-up ticks the step, or hands it off again, and is refused after that.
    for (handed_off, says) in [(false, vec![]), (true, vec!["The new job has it."])] {
        let w = world(ScriptedModel::new(move |_, request| {
            // Notes that join a turn come after its prompt.
            let texts = request.messages.iter().map(Message::text);
            let prompt = texts.collect::<Vec<_>>().join("\n");
            if prompt.contains(WAKE) && prompt.contains("The new job has it.") {
                return match has_result(request) {
                    true => Ok(say("Told them.")),
                    false => {
                        let mut to = comparison()["answer_to"].clone();
                        to["text"] = json!("The new job has it.");
                        Ok(call("send", "send_message", to))
                    }
                };
            }
            if prompt.contains(WAKE) || (prompt.contains(CARRIES_ON) && has_result(request)) {
                return refuses();
            }
            if prompt.contains(CARRIES_ON) {
                return match handed_off {
                    true => {
                        let mut job = noras_job("Promise-Step: trams#1\n");
                        job["done_when"] = json!("Second go.");
                        Ok(call("again", "hand_off", job))
                    }
                    false => finishes(request),
                };
            }
            match prompt.contains("Second go.") && !has_result(request) {
                true => finishes(request),
                false if prompt.contains("Second go.") => Ok(say("The new job has it.")),
                false => refuses(),
            }
        }));
        w.hand_off_noras_step();
        for _ in 0..6 {
            w.run_on();
        }
        assert!(w.step_is_done());
        assert_eq!(w.sent(), says);
    }
}

#[test]
fn work_given_up_on_by_another_copy_does_not_hide_a_lost_reminder() {
    let w = world(carried_on(|_| refuses(), |_| refuses()));
    let id = w.hand_off_noras_step();
    while w.carried_on().is_empty() {
        w.clock.advance(1_000);
        w.scheduler.tick();
        assert!(w.model.requests().len() < 9);
    }
    // As another copy that refused it leaves things here: the job isn't marked.
    let jobs = ouro_arc::KIND_HAND_OFFS;
    let job = w.arc().get_record(jobs, &id).unwrap().unwrap();
    let mut body = job.body.clone();
    let wake = body["wake"].as_object_mut().unwrap();
    assert!(wake.remove("gave_up").is_some());
    wake["plain"] = json!("owed");
    let before = w.sent().len();
    w.arc()
        .cas_update(jobs, &id, job.generation, &body)
        .unwrap();
    for _ in 0..4 {
        w.run_on();
    }
    assert_eq!(w.sent()[before..], [STOPPED]);
    assert!(w.board().contains(&format!("- job {id} from ")));
}

#[test]
fn a_job_that_ticked_its_step_and_then_died_is_still_told_of() {
    let w = world(carried_on(
        |request| match has_result(request) {
            true => refuses(),
            false => finishes(request),
        },
        |_| refuses(),
    ));
    w.hand_off_noras_step();
    for _ in 0..4 {
        w.run_on();
    }
    assert!(w.step_is_done());
    assert_eq!(w.carried_on(), Vec::<String>::new());
    assert_eq!(w.sent(), [STOPPED]);
}

#[test]
fn a_step_somebody_finished_hides_no_other_that_nobody_has() {
    let w = world(carried_on(|_| refuses(), finishes));
    w.asks(&["compare the fares", "tell her"]);
    let mut ask = w
        .arc()
        .get_record(KIND_OBLIGATIONS, "trams")
        .unwrap()
        .unwrap();
    ask.body["steps"][0]["done"] = json!("The fares are in.");
    w.arc()
        .cas_update(KIND_OBLIGATIONS, "trams", ask.generation, &ask.body)
        .unwrap();
    // Nobody carries on by itself what was handed off below the agent's own trust.
    let job = noras_job("Promise-Step: trams#1\nPromise-Step: trams#2\n");
    w.hand_off_from_noras_chat(Trust::Friend, &job);
    for _ in 0..4 {
        w.run_on();
    }
    assert_eq!(w.carried_on(), Vec::<String>::new());
    assert_eq!(w.sent().len(), 1, "{:#?}", w.sent());
}

#[test]
fn several_steps_given_up_on_are_told_in_one_line() {
    let w = world(carried_on(|_| refuses(), |_| refuses()));
    w.asks(&["compare the fares", "tell her"]);
    w.hand_off(&noras_job("Promise-Step: trams#1\nPromise-Step: trams#2\n"));
    for _ in 0..6 {
        w.run_on();
    }
    assert_eq!(w.carried_on().len(), 2);
    assert_eq!(w.sent(), [GAVE_UP]);
}
