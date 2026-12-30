//! Handed-off jobs end to end: `hand_off` moves a job out of the chat, and that chat is woken once
//! each when the job ends, asks something or goes quiet.

use crate::lanes_reminders_checkpoints::{
    Reply, ScriptedModel, TeamsSense, call, make_bundle, ms, say,
};
use ouro_arc::{ArcStore, KIND_OBLIGATIONS, TASK_WATCHING};
use ouro_core::{Clock, ManualClock, ModelError, ModelExecutor, ModelRequest, Role, Trust};
use ouro_daemon::heart::monitors::scan;
use ouro_daemon::{
    BackgroundScheduler, Daemon, DaemonTurnRunner, SchedulerConfig, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use ouro_sense_host::runner::{Hold, ReplyTo, TurnRunner};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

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

struct Reserve;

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

/// Lets what waits at it on only once the test says so.
#[derive(Default)]
struct Door {
    /// How many have come to it, and whether it is open.
    state: Mutex<(usize, bool)>,
    moved: Condvar,
}

impl Door {
    fn pass(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        self.moved.notify_all();
        let shut = |state: &mut (usize, bool)| !state.1;
        let (_open, late) = self.moved.wait_timeout_while(state, LONG, shut).unwrap();
        assert!(!late.timed_out(), "nobody opened the door");
    }

    fn wait_for_someone(&self) {
        let state = self.state.lock().unwrap();
        let nobody = |state: &mut (usize, bool)| state.0 == 0;
        let (_state, late) = self.moved.wait_timeout_while(state, LONG, nobody).unwrap();
        assert!(!late.timed_out(), "nobody came to the door");
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.moved.notify_all();
    }
}

const LONG: Duration = Duration::from_secs(60);

/// Lets the job go on however the test ends, so that a failed one doesn't hang.
struct LetGo<'a>(&'a World, &'a Door);

impl Drop for LetGo<'_> {
    fn drop(&mut self) {
        self.1.open();
        self.0.runner().carry_on_jobs("cli");
    }
}

/// A job whose first step waits at the door, and that reads its schedule before it is done.
fn at_the_door() -> (World, Arc<Door>) {
    let door = Arc::new(Door::default());
    let waits = Arc::clone(&door);
    let w = world(model(move |_, request| {
        if has_result(request) {
            return Ok(say("Tram A is 2 euros cheaper."));
        }
        waits.pass();
        Ok(call("look", "list_scheduled_tasks", json!({})))
    }));
    (w, door)
}

impl World {
    /// What the sense host asks of the daemon for a chat.
    fn runner(&self) -> DaemonTurnRunner {
        let model = Arc::clone(&self.model) as Arc<dyn ModelExecutor>;
        DaemonTurnRunner::new(Arc::clone(&self.daemon), model, LaneName::Outward)
    }

    fn paused_work(&self, input: &Value) -> String {
        let (text, is_error) = self.tool(Trust::Family, "paused_work", input);
        assert!(!is_error, "{text}");
        text
    }

    /// Runs `during` while the one job handed off is held in its first step, whose tool call
    /// would come next.
    fn while_held(&self, door: &Door, during: impl FnOnce(&str)) {
        let id = self.hand_off(&comparison()).remove(0);
        std::thread::scope(|threads| {
            threads.spawn(|| self.scheduler.tick());
            let _ends = LetGo(self, door);
            door.wait_for_someone();
            assert!(self.runner().pause_jobs("cli", Hold::All, None));
            assert!(self.runner().jobs("cli").is_empty());
            door.open();
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(self.model.requests().len(), 1, "it went on");
            during(&id);
        });
    }
}

#[test]
fn a_handed_off_job_waits_when_they_say_so_and_carries_on_from_there() {
    let (w, door) = at_the_door();
    w.while_held(&door, |id| {
        let said = w.paused_work(&json!({"do": "carry_on", "job": id}));
        assert!(said.contains(&format!("Carrying on: {id}")), "{said}");
    });
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Tram A is 2 euros cheaper."), "{sent:#?}");
}

#[test]
fn a_bare_carry_on_lets_a_held_job_go_on() {
    let (w, door) = at_the_door();
    w.while_held(&door, |_| w.runner().carry_on_jobs("cli"));
    w.settle();
    assert_eq!(w.sent().len(), 1);
}

#[test]
fn a_held_job_that_is_stopped_or_cancelled_ends_and_wakes_nobody() {
    for tool in ["paused_work", "cancel_scheduled_task"] {
        let (w, door) = at_the_door();
        w.while_held(&door, |id| match tool {
            "paused_work" => {
                let said = w.paused_work(&json!({"do": "stop"}));
                assert!(said.contains(&format!("Stopped: {id}")), "{said}");
                assert!(said.contains("hand it off again"), "{said}");
            }
            _ => {
                let (text, is_error) = w.tool(Trust::Family, tool, &json!({"id": id}));
                assert!(!is_error, "{text}");
            }
        });
        w.settle();
        assert_eq!(w.sent(), Vec::<String>::new(), "{tool}");
        assert!(!w.runner().pause_jobs("cli", Hold::All, None), "{tool}");
    }
}

/// What a side turn started may be what the messages it had asked for.
#[test]
fn a_job_says_which_side_turn_handed_it_off() {
    let (w, door) = at_the_door();
    let mut req = TurnRequest::new("cli#side", &format!("/tool hand_off {}", comparison()));
    req.trust = Trust::Family;
    req.beside = Some(true);
    req.inbound_key = Some("side:k2".into());
    let side = w.daemon.run_turn_arc(&req, Arc::new(SyntheticModel));
    side.unwrap();
    w.hand_off(&comparison());
    std::thread::scope(|threads| {
        threads.spawn(|| w.scheduler.tick());
        door.wait_for_someone();
        let jobs = w.runner().jobs("cli");
        let started: Vec<_> = jobs.iter().map(|job| job.beside.as_deref()).collect();
        assert_eq!(started, [Some("side:k2"), None]);
        door.open();
    });
    w.settle();
}

#[test]
fn only_the_jobs_of_the_chat_that_said_wait_are_held() {
    let (w, door) = at_the_door();
    w.hand_off(&comparison());
    std::thread::scope(|threads| {
        threads.spawn(|| w.scheduler.tick());
        door.wait_for_someone();
        let jobs = w.runner().jobs("cli");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].task, "Compare tram A and tram B.");
        assert!(w.runner().jobs("another-chat").is_empty());
        assert!(!w.runner().pause_jobs("another-chat", Hold::All, None));
        // It only thinks, and that can be undone.
        assert!(!w.runner().pause_jobs("cli", Hold::CannotUndo, None));
        door.open();
    });
    w.settle();
    assert_eq!(w.sent().len(), 1);
}

/// Starts count against a turn that finishes no step, so one on hold must not be started.
#[test]
fn a_job_told_to_wait_is_still_on_hold_after_any_number_of_restarts() {
    let mut w = world(model(|_, _| Ok(say("Tram B, after all."))));
    let id = w.hand_off(&comparison()).remove(0);
    assert!(w.runner().pause_jobs("cli", Hold::All, None));
    for _ in 0..5 {
        w.teams.take().unwrap().close(&w.daemon);
        (w.daemon, w.scheduler) = open(&w.root, &w.clock, &w.model);
        w.teams = Some(TeamsSense::connect(&w.daemon, &w.root));
        w.settle();
        assert_eq!(w.model.requests().len(), 0, "it went on");
        assert!(w.runner().jobs("cli").is_empty());
        assert_eq!(w.sent(), Vec::<String>::new());
    }
    let said = w.paused_work(&json!({"do": "carry_on"}));
    assert!(said.contains(&id), "{said}");
    w.settle();
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("Tram B, after all."));
}

/// The step it was in may still end and be saved, which is no reason not to tell of the hold.
#[test]
fn a_hold_the_turn_could_not_tell_of_is_told_once() {
    let (w, door) = at_the_door();
    let id = w.hand_off(&comparison()).remove(0);
    std::thread::scope(|threads| {
        threads.spawn(|| w.scheduler.tick());
        let _ends = LetGo(&w, &door);
        door.wait_for_someone();
        assert!(w.runner().pause_jobs("cli", Hold::All, None));
        let those = [id.clone()];
        w.runner().say_jobs_held("cli", &those, false, None);
        w.runner().say_jobs_held("cli", &those, false, None);
        door.open();
        std::thread::sleep(Duration::from_millis(500));
        w.settle();
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains("so it is on hold"), "{sent:#?}");
    });
}

#[test]
fn only_the_jobs_named_are_held() {
    let (w, door) = at_the_door();
    let wrong = w.hand_off(&comparison()).remove(0);
    let right = w.hand_off(&comparison()).remove(0);
    door.open();
    assert!(
        w.runner()
            .pause_jobs("cli", Hold::All, Some(std::slice::from_ref(&wrong)))
    );
    let running = w.runner().jobs("cli");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, right);
    w.settle();
    assert_eq!(w.sent().len(), 1);
    w.paused_work(&json!({"do": "stop", "job": wrong}));
}

#[test]
fn a_job_on_hold_does_not_hold_up_a_stop() {
    let (w, door) = at_the_door();
    let scheduler = BackgroundScheduler::new(
        Arc::clone(&w.daemon),
        Arc::clone(&w.model) as Arc<dyn ModelExecutor>,
        SchedulerConfig {
            tick_interval: Duration::from_millis(10),
            ..SchedulerConfig::default()
        },
    );
    let id = w.hand_off(&comparison()).remove(0);
    w.clock.advance(1_000);
    let running = scheduler.spawn();
    door.wait_for_someone();
    assert!(w.runner().pause_jobs("cli", Hold::All, None));
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        running.stop();
        tell.send(()).unwrap();
    });
    told.recv_timeout(LONG).expect("the stop waited for it");
    assert_eq!(w.status(&id), "running", "as after a crash");
    door.open();
    // Its turn is still there in this process, and ends with it.
    w.paused_work(&json!({"do": "stop"}));
}

#[test]
fn a_job_left_on_hold_is_asked_about_once_and_reads_new_words_when_it_goes_on() {
    let (w, door) = at_the_door();
    w.while_held(&door, |id| {
        let (text, is_error) = w.hand_off_as(
            Trust::Family,
            &json!({"id": id, "say": "Student fares too"}),
        );
        assert!(!is_error && text.contains("on hold"), "{text}");
        for _ in 0..2 {
            w.clock.advance(40 * MINUTE);
            w.settle();
        }
        let sent = w.sent();
        assert_eq!(sent.len(), 1, "{sent:#?}");
        assert!(sent[0].contains("still on hold"), "{sent:#?}");
        assert!(sent[0].contains("carry on or be dropped"), "{sent:#?}");
        w.paused_work(&json!({"do": "carry_on"}));
    });
    w.settle();
    // Only the job itself is told so.
    let read = w.model.requests().iter().any(|request| {
        let mut texts = request.messages.iter().map(|m| m.text());
        texts.any(|text| {
            text.contains("this job came from tells you") && text.contains("Student fares too")
        })
    });
    assert!(read, "it never read it: {:#?}", w.model.prompts());
    assert_eq!(w.sent().len(), 2);
}

impl World {
    /// Has a turn of `session` start a sub-agent that waits at the door.
    fn spawn_at(&self, door: &Arc<Door>, session: &str) {
        let mut req = TurnRequest::new(session, "/tool subagent_spawn");
        req.trust = Trust::Family;
        // The sub-agent runs on the model of the turn that starts it.
        let waits = Arc::clone(door);
        let caller = ScriptedModel::new(move |_, request| {
            if has_result(request) {
                return Ok(say("Started."));
            }
            if newest_prompt(request).contains("/tool subagent_spawn") {
                let input = json!({"task": "read the fares"});
                return Ok(call("spawn", "subagent_spawn", input));
            }
            waits.pass();
            Ok(say("Two euros."))
        });
        self.daemon.run_turn_arc(&req, caller).unwrap();
        door.wait_for_someone();
    }

    /// How often a turn was opened to tell that sub-agents are on hold.
    fn told_of_sub_agents(&self) -> usize {
        let requests = self.model.requests();
        let told = requests.iter().filter(|request| {
            newest_prompt(request).contains("sub-agents are on hold")
                && newest_prompt(request).contains("read the fares")
        });
        told.count()
    }
}

/// Its own turn is over, but a sub-agent it started isn't.
#[test]
fn a_job_is_on_hold_while_any_sub_agent_of_it_is() {
    let door = Arc::new(Door::default());
    let w = world(model(|_, _| Ok(say("Tram A."))));
    let id = w.hand_off(&comparison()).remove(0);
    let those = std::slice::from_ref(&id);
    w.spawn_at(&door, &format!("scheduled:{id}"));
    let _ends = LetGo(&w, &door);
    w.clock.advance(1_000);
    w.scheduler.tick();
    assert_eq!(w.status(&id), "completed");
    assert!(w.runner().pause_jobs("cli", Hold::All, None));
    w.runner().say_jobs_held("cli", those, true, None);
    w.settle();
    w.settle();
    assert_eq!(w.told_of_sub_agents(), 1);
    let sent = w.sent();
    assert_eq!(sent.len(), 1, "its result comes too: {sent:#?}");
    assert!(sent[0].contains("Tram A."), "{sent:#?}");
    assert!(w.runner().jobs("cli").is_empty(), "it is shown as running");
    let said = w.paused_work(&json!({"do": "carry_on", "job": id}));
    assert!(said.contains(&format!("Carrying on: {id}")), "{said}");
    assert_eq!(w.runner().jobs("cli").len(), 1);

    // Held again, now that they have the result.
    assert!(w.runner().pause_jobs("cli", Hold::All, None));
    w.runner().say_jobs_held("cli", those, true, None);
    w.settle();
    assert_eq!(w.told_of_sub_agents(), 2);

    // Given more to do, it works while its sub-agent waits, and dropping that doesn't end it.
    let more = json!({"id": id, "say": "Student fares too"});
    let (text, is_error) = w.hand_off_as(Trust::Family, &more);
    assert!(!is_error, "{text}");
    let running = w.runner().jobs("cli");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, id);
    w.paused_work(&json!({"do": "stop"}));
    w.settle();
    assert_eq!(w.sent().len(), 2, "its new work was dropped too");
}

#[test]
fn a_held_sub_agent_nobody_decided_on_stays_held_and_is_told_of_once() {
    let door = Arc::new(Door::default());
    let failed = AtomicBool::new(false);
    // The first wake writes to nobody.
    let w = world(model(move |prompt, request| {
        let Some((_, to)) = prompt.split_once("plus `text`: ") else {
            return Ok(say("Nothing to do."));
        };
        if !failed.swap(true, Ordering::SeqCst) || has_result(request) {
            return Ok(say("Told them."));
        }
        let mut input: Value = serde_json::from_str(to.lines().next().unwrap()).unwrap();
        input["text"] = json!("Your fares are on hold. Carry on?");
        Ok(call("send", "send_message", input))
    }));
    let nora = ReplyTo {
        sense: "teams".into(),
        conversation_id: "conv-nora".into(),
        message_id: Some("msg-7".into()),
        in_reply_to: Some("msg-7".into()),
    };
    w.spawn_at(&door, "cli");
    let _ends = LetGo(&w, &door);
    let those = [w.runner().jobs("cli").remove(0).id];
    assert!(w.runner().pause_jobs("cli", Hold::All, None));
    w.runner().say_jobs_held("cli", &those, true, Some(&nora));
    let wake = json!({"id": format!("wake-handoff-{}-0", those[0])});
    w.clock.advance(1_000);
    w.scheduler.tick();
    let (text, is_error) = w.tool(Trust::Friend, "cancel_scheduled_task", &wake);
    assert!(is_error, "{text}");
    assert_eq!(w.sent(), Vec::<String>::new());
    for _ in 0..3 {
        w.clock.advance(10 * MINUTE);
        w.settle();
    }
    assert_eq!(w.sent(), ["Your fares are on hold. Carry on?"]);
    assert!(w.runner().jobs("cli").is_empty(), "it went on");
    // A turn that read what they wrote has answered since, and let it be.
    w.runner().say_jobs_held("cli", &those, false, None);
    assert_eq!(w.runner().jobs("cli").len(), 1);
}
