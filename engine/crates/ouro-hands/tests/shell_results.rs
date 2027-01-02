#![cfg(unix)]
//! A foreground `shell` call reports a failed, timed-out or cancelled command as an error result
//! that keeps its structured body, and cancelling the turn stops the command it is running.
//! Each test returns early on a host that cannot enforce the sandbox profile.

use crate::patience::until;
use ouro_arc::{ArcStore, MadeFor};
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_hands::*;
use ouro_sandbox::{
    Apart, Asked, Capabilities, CommandSpec, HostOs, NetworkScope, Sandbox, SandboxSpec,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Far below the 30 s the test commands would take if nothing stopped them.
const STOPPED_WITHIN: Duration = Duration::from_secs(15);

fn ctx() -> ToolContext {
    ToolContext {
        bundle_id: "b".into(),
        session_id: "s".into(),
        trust: Trust::Own,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    }
}

fn spec() -> SandboxSpec {
    SandboxSpec::locked_down("workspace").network(NetworkScope::Deny)
}

/// The shell for a fresh workspace, with the directories it lives in, or `None` when this host
/// cannot enforce the sandbox profile.
fn sandboxed() -> Option<(ShellTools, tempfile::TempDir, tempfile::TempDir)> {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let sandbox = Arc::new(Sandbox::detect());
    if sandbox
        .select(&spec().reads(work.path()).writes(work.path()))
        .is_err()
    {
        return None;
    }
    let store = Arc::new(ArcStore::open(&state.path().join("state/ouro.db")).unwrap());
    let jobs = Arc::new(JobManager::new(
        store,
        sandbox.clone(),
        state.path().join("jobs"),
    ));
    Some((
        ShellTools::new(work.path(), spec(), sandbox, jobs),
        work,
        state,
    ))
}

fn shell_call(input: Value) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: "shell".into(),
        input,
    }
}

fn body(out: &ToolOutcome) -> Value {
    // An error on the way, such as a command that didn't start, answers in plain words.
    serde_json::from_str(&out.content).unwrap_or_else(|e| panic!("{e}: {}", out.content))
}

/// Cancels `turn` shortly after the call it guards has started.
fn cancel_soon(turn: &CancelToken) -> std::thread::JoinHandle<()> {
    let turn = turn.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        turn.cancel();
    })
}

/// A spawner with no children: these tests only route shell calls past the sub-agent tools.
struct NoChildren;

impl SubagentSpawner for NoChildren {
    fn spawn(&self, _: SubagentSpec, _: &ToolContext) -> Result<SubagentHandle, SpawnError> {
        Err(SpawnError::DepthLimit)
    }

    fn status(&self, _: &SubagentHandle) -> Option<SubagentResult> {
        None
    }

    fn cancel(&self, _: &SubagentHandle) -> bool {
        false
    }
}

#[test]
fn a_failing_command_is_an_error_result_that_keeps_its_structured_body() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let out = shell.execute(
        &shell_call(json!({"command": "echo out; echo err >&2; exit 3"})),
        &ctx(),
    );
    assert!(out.is_error, "{}", out.content);
    let v = body(&out);
    assert_eq!(v["exit_code"], 3);
    assert!(v["stdout"].as_str().unwrap().contains("out"), "{v}");
    assert!(v["stderr"].as_str().unwrap().contains("err"), "{v}");
    assert_eq!(
        (v["timed_out"].clone(), v["cancelled"].clone()),
        (json!(false), json!(false))
    );
    assert!(v.get("note").is_none(), "{v}");

    let ok = shell.execute(&shell_call(json!({"command": "true"})), &ctx());
    assert!(!ok.is_error, "{}", ok.content);
    assert_eq!(body(&ok)["exit_code"], 0);
}

#[test]
fn a_command_past_its_time_limit_is_an_error_that_says_how_to_allow_longer() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let started = Instant::now();
    let out = shell.execute(
        &shell_call(json!({"command": "sleep 30", "timeout_ms": 300})),
        &ctx(),
    );
    assert!(started.elapsed() < STOPPED_WITHIN);
    assert!(out.is_error, "{}", out.content);
    let v = body(&out);
    assert_eq!(
        (v["timed_out"].clone(), v["cancelled"].clone()),
        (json!(true), json!(false))
    );
    let note = v["note"].as_str().unwrap();
    for hint in ["300 ms", "timeout_ms", "background: true"] {
        assert!(note.contains(hint), "{note}");
    }
}

#[test]
fn the_turns_token_stops_a_foreground_command_through_every_tool_set() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let shell: Arc<dyn ToolExecutor> = Arc::new(shell);
    let routes: [(&str, Arc<dyn ToolExecutor>); 3] = [
        ("shell tools", shell.clone()),
        (
            "composite tools",
            Arc::new(CompositeTools::new(vec![shell.clone()])),
        ),
        (
            "sub-agent tools",
            with_subagents(shell, Arc::new(NoChildren)),
        ),
    ];
    for (route, tools) in routes {
        let turn = CancelToken::new();
        let canceller = cancel_soon(&turn);
        let started = Instant::now();
        let out =
            tools.execute_cancellable(&shell_call(json!({"command": "sleep 30"})), &ctx(), &turn);
        canceller.join().unwrap();
        assert!(
            started.elapsed() < STOPPED_WITHIN,
            "{route}: the command outlived the cancel"
        );
        assert!(out.is_error, "{route}: {}", out.content);
        let v = body(&out);
        assert_eq!(v["cancelled"], true, "{route}: {v}");
        assert_eq!(
            v["note"], "stopped because the turn was cancelled",
            "{route}"
        );
    }
}

/// Replays one tool call, then ends the turn.
struct OneCall(Mutex<VecDeque<Vec<ModelEvent>>>);

impl ModelExecutor for OneCall {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let next = self.0.lock().unwrap().pop_front().unwrap_or_else(|| {
            vec![
                ModelEvent::TextDelta("done".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        });
        Ok(Box::new(next.into_iter().map(Ok)))
    }
}

#[test]
fn cancelling_a_turn_stops_the_shell_command_it_is_running() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let model = OneCall(Mutex::new(VecDeque::from([vec![
        ModelEvent::Block(ContentBlock::tool_use(
            "s1",
            "shell",
            json!({"command": "sleep 30"}),
        )),
        ModelEvent::Stop(StopReason::ToolUse),
    ]])));
    let (hooks, policy, approvals, sink) = (
        Hooks::empty(),
        PolicyEngine::default(),
        MemoryApprovalStore::default(),
        MemorySink::default(),
    );
    let (redactor, clock, rng, cancel) = (
        Arc::new(SecretRedactor::new()),
        ManualClock::new(0),
        SeqRng::default(),
        CancelToken::new(),
    );
    let deps = TurnDeps {
        model: &model,
        tools: &shell,
        hooks: &hooks,
        policy: &policy,
        approvals: &approvals,
        telemetry: &sink,
        redactor: &redactor,
        clock: &clock,
        rng: &rng,
        cancel: &cancel,
    };
    let canceller = cancel_soon(&cancel);
    let started = Instant::now();
    let mut history = Vec::new();
    let out = run_turn(
        &deps,
        &TurnConfig::new("b", "s", "outward", "m"),
        &mut history,
        Message::user_text("go"),
    )
    .unwrap();
    canceller.join().unwrap();
    assert_eq!(out, TurnOutcome::Cancelled);
    assert!(started.elapsed() < STOPPED_WITHIN);
    let Some(ContentBlock::ToolResult {
        content, is_error, ..
    }) = history[2].content.first()
    else {
        panic!("expected the shell result: {history:?}");
    };
    assert!(*is_error, "{content}");
    assert_eq!(
        serde_json::from_str::<Value>(ouro_core::outside::unmarked(content)).unwrap()["cancelled"],
        true
    );
}

/// A background job's record and `job_status` say what the job could really reach.
#[test]
fn a_background_job_is_recorded_with_the_access_it_had() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let elsewhere = tempfile::tempdir().unwrap();
    for (trust, owner) in [(Trust::Family, true), (Trust::Friend, false)] {
        let ctx = ToolContext {
            trust,
            session_id: "teams:room/sub-1".into(),
            subagent_depth: 1,
            ..ctx()
        };
        let file = elsewhere.path().canonicalize().unwrap().join("made");
        let command = format!("echo started; echo made > '{}'", file.display());
        let started = body(&shell.execute(
            &shell_call(json!({"command": command, "background": true})),
            &ctx,
        ));
        let id = started["job_id"].as_str().unwrap();
        let status = ToolCall {
            name: "job_status".into(),
            ..shell_call(json!({"job_id": id}))
        };
        let deadline = Instant::now() + STOPPED_WITHIN;
        let mut shown = body(&shell.execute(&status, &ctx));
        while shown["status"] == "running" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            shown = body(&shell.execute(&status, &ctx));
        }
        assert_eq!(shown["status"], "exited", "{shown}");
        let log = shown["log_tail"].as_str().unwrap();
        assert!(log.starts_with("started"), "{shown}");
        assert_eq!(file.exists(), owner, "{shown}");
        assert_eq!(shown["sandbox"], started["sandbox"], "{shown}");
        let says = shown["sandbox"].as_str().unwrap();
        // Its place is the chat its helper works for, kept where nobody is shown it.
        let source = shell.jobs().store().job_source(id).unwrap();
        assert_eq!(source.place, ouro_arc::Place::Chat("teams:room".into()));
        assert!(!shown.to_string().contains("teams:room"), "{shown}");
        let record = shell.jobs().status(id).unwrap().sandbox_profile;
        if owner {
            assert_eq!(record, "none:owner");
            assert!(says.starts_with("none: "), "{says}");
            std::fs::remove_file(&file).unwrap();
        } else {
            assert!(!record.starts_with("none:"), "{record}");
            assert!(
                says.ends_with(": workspace files only, no network"),
                "{says}"
            );
        }
    }
}

/// An agent told only the end of a log would take it for all the job said.
#[test]
fn a_job_whose_log_is_longer_than_shown_says_so_and_names_the_file() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    for (trust, lines, cut) in [
        (Trust::Family, 3000, true),
        (Trust::Friend, 3000, true),
        (Trust::Family, 3, false),
    ] {
        let ctx = ToolContext { trust, ..ctx() };
        let command = format!("i=0; while [ $i -lt {lines} ]; do echo line $i; i=$((i+1)); done");
        let started = shell_call(json!({"command": command, "background": true}));
        let started = body(&shell.execute(&started, &ctx));
        let status = ToolCall {
            name: "job_status".into(),
            ..shell_call(json!({"job_id": started["job_id"]}))
        };
        let deadline = Instant::now() + STOPPED_WITHIN;
        let mut shown = body(&shell.execute(&status, &ctx));
        while shown["status"] == "running" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            shown = body(&shell.execute(&status, &ctx));
        }
        let first = shown["log_tail"].as_str().unwrap().contains("line 0\n");
        assert_eq!(!first, cut, "{shown}");
        assert_eq!(shown.get("log_note").is_some(), cut, "{shown}");
        let full = shown["full_log"].as_str();
        assert_eq!(full.is_some(), cut && trust == Trust::Family, "{shown}");
        if let Some(full) = full {
            let log = std::fs::read_to_string(full).unwrap();
            assert!(log.starts_with("line 0\n"), "{full}");
        }
    }
}

#[test]
fn what_a_command_of_unknown_end_printed_does_not_stay() {
    use ouro_sandbox::{Apart, Asked, Capabilities, CommandSpec, Ended, HostOs, RunOutput};
    let dir = tempfile::tempdir().unwrap();
    let asked = Asked {
        turn: "k".into(),
        session: "s".into(),
        call: "c".into(),
        spec: SandboxSpec::unsandboxed("owner"),
        command: CommandSpec::new("/bin/sh", &["-c", "true"], dir.path()),
        capabilities: Capabilities {
            os: HostOs::current(),
            native: None,
            containers: Vec::new(),
        },
        overflow_dir: None,
    };
    let command = Apart::ask(&dir.path().join("commands/c"), &asked).unwrap();
    let full = dir.path().join("full.log");
    std::fs::write(&full, "as it was printed").unwrap();
    // Stopped for being late by a daemon that didn't live to say so.
    let ended: Ended = Ok(RunOutput {
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: true,
        stderr_truncated: false,
        timed_out: false,
        cancelled: true,
        backend: String::new(),
        fell_back: false,
        overflow_artifact: Some(full.clone()),
        cut_streams: Vec::new(),
    });
    let ended = serde_json::to_string(&ended).unwrap();
    std::fs::write(command.folder().join("ended.json"), ended).unwrap();
    let place = Place::new(dir.path(), dir.path(), None);
    let asks = AsksApart::new(|| false);
    let (turn, redactor) = (CancelToken::new(), SecretRedactor::new());
    let told = wait_for(&command, &asked, &asks, false, &turn, &place, &redactor);
    assert!(told.is_error && told.content.contains("may or may not have finished"));
    assert!(!full.exists() && !command.folder().exists());
    // Its folder is gone, as when somebody ended it, so nobody may call it unstarted.
    let told = wait_for(&command, &asked, &asks, false, &turn, &place, &redactor);
    assert!(
        told.content.contains("may or may not have finished"),
        "{told:?}"
    );
}

#[test]
fn a_command_that_runs_apart_stands_still_goes_on_and_ends_as_its_turn_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let ticks = || std::fs::metadata(dir.path().join("ticks")).map_or(0, |ticks| ticks.len());
    let endless = "while :; do printf x >> ticks; sleep 0.05; done";
    let asked = Asked {
        turn: "k".into(),
        session: "s".into(),
        call: "c".into(),
        spec: SandboxSpec::unsandboxed("owner"),
        command: CommandSpec::new("/bin/sh", &["-c", endless], dir.path()),
        capabilities: Capabilities {
            os: HostOs::current(),
            native: None,
            containers: Vec::new(),
        },
        overflow_dir: None,
    };
    let command = Apart::ask(&dir.path().join("commands/c"), &asked).unwrap();
    let place = Place::new(dir.path(), dir.path(), None);
    let (asks, redactor) = (AsksApart::new(|| false), SecretRedactor::new());
    let (turn, pause) = (CancelToken::new(), Arc::new(Pause::default()));
    turn.heed_pause(&pause);
    let goes_on = |what: &str| {
        let before = ticks();
        until(what, || ticks() > before + 3);
    };
    let stands_still = || {
        let mut last = ticks();
        until("the command stands still", || {
            std::thread::sleep(Duration::from_millis(500));
            std::mem::replace(&mut last, ticks()) == last
        });
    };
    let told = std::thread::scope(|scope| {
        // As the process of its own that runs it does.
        scope.spawn(|| Apart::at(command.folder()).run());
        let told =
            scope.spawn(|| wait_for(&command, &asked, &asks, false, &turn, &place, &redactor));
        goes_on("the command starts");
        pause.pause();
        stands_still();
        pause.carry_on();
        goes_on("the command goes on");
        pause.pause();
        stands_still();
        pause.stop_commands();
        told.join().unwrap()
    });
    assert!(told.is_error, "{told:?}");
    assert!(
        told.content.contains("because of what they just wrote"),
        "{told:?}"
    );
}

/// The shell of an owner's turn whose commands run apart, started by `program`.
fn shell_apart(program: &str, dir: &std::path::Path, asks: &Arc<AsksApart>) -> ShellTools {
    let sandbox = Arc::new(Sandbox::detect());
    let store = Arc::new(ArcStore::open(&dir.join("state/ouro.db")).unwrap());
    let jobs = Arc::new(JobManager::new(store, sandbox.clone(), dir.join("jobs")));
    let (program, folders, asks) = (program.into(), dir.join("commands"), Arc::clone(asks));
    let owner = SandboxSpec::unsandboxed("owner");
    ShellTools::new(dir, owner, sandbox, jobs).with_apart(Some(Arc::new(move |_| {
        Some(RunsApart {
            program: std::path::PathBuf::clone(&program),
            dir: folders.clone(),
            turn: "k".into(),
            asks: Arc::clone(&asks),
        })
    })))
}

#[test]
fn a_command_runs_here_when_the_program_that_should_run_it_apart_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let asks = Arc::new(AsksApart::new(|| false));
    let family = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    // A version without `run-command`, and a file that isn't there any more.
    for program in ["false", "/nowhere/ouro-v2"] {
        let shell = shell_apart(program, dir.path(), &asks);
        let began = Instant::now();
        let out = shell.execute(&shell_call(json!({"command": "echo made it"})), &family);
        assert!(began.elapsed() < Duration::from_secs(10), "it waited");
        assert!(!out.is_error && out.content.contains("made it"), "{out:?}");
    }
    assert!(ouro_sandbox::Apart::all(&dir.path().join("commands")).is_empty());
    assert_eq!(asks.waiting(), 0);
}

#[test]
fn a_turn_whose_process_leaves_goes_no_further_than_its_command_unless_it_is_stopped() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let leaves = Arc::new(AtomicBool::new(false));
    let asks = Arc::new(AsksApart::new({
        let leaves = Arc::clone(&leaves);
        move || leaves.load(Ordering::SeqCst)
    }));
    let cancel = CancelToken::new();
    assert_eq!(asks.hears(&cancel, || asks.waiting()), 1);
    assert_eq!(asks.waiting(), 0, "it goes on, so a restart waits for it");
    leaves.store(true, Ordering::SeqCst);
    let turn = std::thread::spawn({
        let (asks, cancel) = (Arc::clone(&asks), cancel.clone());
        move || asks.hears(&cancel, || "ended")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(!turn.is_finished(), "its next call would be cut off");
    assert_eq!(asks.waiting(), 1);
    cancel.cancel();
    assert_eq!(turn.join().unwrap(), "ended");
}

#[test]
fn a_process_that_ended_its_commands_starts_no_other_apart_and_tells_no_turn() {
    let dir = tempfile::tempdir().unwrap();
    let asks = Arc::new(AsksApart::new(|| false));
    let folders = dir.path().join("commands");
    let turn = std::thread::spawn({
        let asks = Arc::clone(&asks);
        let (began, cancel) = (dir.path().join("began"), CancelToken::new());
        move || {
            asks.hears(&cancel, || {
                std::fs::write(began, "").unwrap();
                std::thread::sleep(Duration::from_millis(300));
            });
        }
    });
    while !dir.path().join("began").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
    asks.end_all(&folders);
    std::thread::sleep(Duration::from_millis(600));
    assert!(!turn.is_finished(), "it heard what came of its command");
    let shell = shell_apart("false", dir.path(), &asks);
    let family = ToolContext {
        trust: Trust::Family,
        ..ctx()
    };
    let ran = dir.path().join("ran");
    let touch = shell_call(json!({"command": format!("touch {}", ran.display())}));
    let later = std::thread::spawn(move || shell.execute(&touch, &family));
    std::thread::sleep(Duration::from_millis(600));
    assert!(!later.is_finished() && !ran.exists() && !folders.exists());
}

/// A guest's turn sees the jobs of the person it runs for, and of a chat whose jobs don't say whose
/// they are, as those saved by an older build.
#[test]
fn a_guests_job_is_kept_for_the_person_it_was_started_for() {
    let Some((_, work, state)) = sandboxed() else {
        return;
    };
    let sandbox = Arc::new(Sandbox::detect());
    let store = Arc::new(ArcStore::open(&state.path().join("state/ouro.db")).unwrap());
    let jobs = Arc::new(JobManager::new(
        store,
        sandbox.clone(),
        state.path().join("jobs"),
    ));
    let made_for = |agent: Option<&str>, whose: &str| MadeFor {
        asked: json!({}),
        agent: agent.map(Into::into),
        whose: whose.into(),
        chat: "s".into(),
        reply: None,
    };
    let place = Place::from(work.path()).with_runs_for(Arc::new(move |ctx| {
        Some(match ctx.action_key.as_deref()? {
            "sam" => made_for(None, "sam"),
            who => made_for(Some("biscuit"), who),
        })
    }));
    let shell = ShellTools::new(place, spec(), sandbox, jobs);
    let guest = |who: Option<&str>| ToolContext {
        trust: Trust::Friend,
        action_key: who.map(Into::into),
        ..ctx()
    };
    let started = [None, Some("sam"), Some("kit"), Some("zoe")].map(|who| {
        let call = shell_call(json!({"command": "exit 0", "background": true}));
        let job = body(&shell.execute(&call, &guest(who)));
        (who, job["job_id"].clone())
    });
    for (whose, job) in &started {
        for who in [None, Some("sam"), Some("kit"), Some("zoe")] {
            // Nobody in the chat is told apart from the rest of it, only those an agent asks for.
            let own = |who: Option<&str>| matches!(who, None | Some("sam"));
            let sees = whose.is_none() || *whose == who || own(*whose) && own(who);
            for name in ["job_status", "job_kill"] {
                let call = ToolCall {
                    name: name.into(),
                    ..shell_call(json!({"job_id": job}))
                };
                let said = shell.execute(&call, &guest(who));
                assert_eq!(!said.is_error, sees, "{who:?}, {whose:?}: {}", said.content);
            }
        }
    }
    // A folder closed to a chat stops what runs there for anyone, whoever it was asked for.
    let running = [Some("sam"), Some("kit"), Some("zoe")].map(|who| {
        let call = shell_call(json!({"command": "sleep 60", "background": true}));
        body(&shell.execute(&call, &guest(who)))["job_id"].clone()
    });
    let (stopped, left) = shell.jobs().stop_guests("s").unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(stopped.len(), running.len(), "{stopped:?}");
    assert!(running.iter().all(|id| stopped.iter().any(|s| id == s)));
    let temp = |who| shell.effective_spec(&guest(who)).temp_dir;
    assert_eq!(temp(None), temp(Some("sam")));
    assert_ne!(temp(None), temp(Some("kit")));
    assert_ne!(temp(Some("zoe")), temp(Some("kit")));
}
