#![cfg(unix)]
//! A foreground `shell` call reports a failed, timed-out or cancelled command as an error result
//! that keeps its structured body, and cancelling the turn stops the command it is running.
//! Each test returns early on a host that cannot enforce the sandbox profile.

use ouro_arc::ArcStore;
use ouro_core::exec::*;
use ouro_core::hooks::Hooks;
use ouro_core::message::*;
use ouro_core::policy::*;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::*;
use ouro_core::turn::*;
use ouro_hands::*;
use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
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
    serde_json::from_str(&out.content).unwrap()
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

/// Runs `command` in the shell while `held`, on its own thread, does what the test says to it.
fn with_a_hand_on(
    shell: &ShellTools,
    input: Value,
    held: impl FnOnce(&CancelToken) + Send,
) -> Value {
    let turn = CancelToken::new();
    std::thread::scope(|scope| {
        let hand = scope.spawn(|| held(&turn));
        let call = turn.in_call();
        let out = shell.execute_cancellable(&shell_call(input), &ctx(), &turn);
        drop(call);
        hand.join().unwrap();
        body(&out)
    })
}

#[test]
fn a_command_they_paused_stands_still_and_carries_on_where_it_was() {
    paused_and_carried_on("for i in 1 2 3 4 5 6; do printf x >> out/ticks; sleep 0.2; done");
}

/// The `timeout` that comes with Ouro doesn't count the time it stood still.
#[cfg(target_os = "macos")]
#[test]
fn a_timeout_in_the_command_waits_too() {
    paused_and_carried_on(
        "timeout 4 sh -c 'for i in 1 2 3 4 5 6; do printf x >> out/ticks; sleep 0.2; done'",
    );
}

/// As `timeout` gives its command.
#[test]
fn so_does_one_in_a_process_group_of_its_own() {
    paused_and_carried_on(
        "perl -e 'setpgrp(0, 0); exec @ARGV' sh -c \
         'for i in 1 2 3 4 5 6; do printf x >> out/ticks; sleep 0.2; done'; true",
    );
}

fn paused_and_carried_on(command: &str) {
    let Some((shell, work, _state)) = sandboxed() else {
        return;
    };
    // The workspace is the bundle here: a turn can't add to its top folder.
    std::fs::create_dir(work.path().join("out")).unwrap();
    let ticks = || std::fs::read_to_string(work.path().join("out/ticks")).map_or(0, |t| t.len());
    // Held for longer than its time limit, which doesn't count that.
    let input = json!({"command": command, "timeout_ms": 5_000});
    let v = with_a_hand_on(&shell, input, |turn| {
        let started = Instant::now();
        while ticks() == 0 && started.elapsed() < STOPPED_WITHIN {
            std::thread::sleep(Duration::from_millis(10));
        }
        turn.pause();
        std::thread::sleep(Duration::from_secs(1));
        let then = ticks();
        std::thread::sleep(Duration::from_millis(4_500));
        assert_eq!(ticks(), then, "it went on while it was paused");
        assert!(then < 6, "it had finished before it was paused");
        turn.carry_on();
    });
    assert_eq!((&v["exit_code"], ticks()), (&json!(0), 6), "{v}");
}

/// `OURO_TURN` says when the command's time is up, and a pause moves that on.
#[test]
fn a_command_carried_on_past_its_first_limit_keeps_its_turns_trust_until_it_ends() {
    let Some((shell, work, _state)) = sandboxed() else {
        return;
    };
    let out = work.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let command = "printf %s \"$OURO_TURN\" > out/new && mv out/new out/turn; \
                   while [ ! -e out/seen ]; do sleep 0.1; done";
    let turn_of = || std::fs::read_to_string(out.join("turn")).unwrap_or_default();
    let trust = |later_ms| Trust::of_shell(&turn_of(), SystemClock.now_ms() + later_ms);
    let input = json!({"command": command, "timeout_ms": 3_000});
    let mut carried_on = None;
    let v = with_a_hand_on(&shell, input, |turn| {
        let started = Instant::now();
        while turn_of().is_empty() && started.elapsed() < STOPPED_WITHIN {
            std::thread::sleep(Duration::from_millis(10));
        }
        turn.pause();
        std::thread::sleep(Duration::from_secs(4));
        // Windows can't freeze it, so it may ask now too.
        let paused = trust(0);
        turn.carry_on();
        // Long enough for the command to be let go.
        std::thread::sleep(Duration::from_millis(500));
        carried_on = Some((paused, trust(0), trust(3_000)));
        std::fs::write(out.join("seen"), "").unwrap();
    });
    assert_eq!(v["exit_code"], 0, "{v}");
    let lost = Err(Trust::Friend);
    assert_eq!(
        carried_on,
        Some((Ok(Trust::Own), Ok(Trust::Own), lost)),
        "{}",
        turn_of()
    );
    assert_eq!(trust(0), lost, "what it left running kept its turn's trust");
}

#[test]
fn a_paused_command_they_stop_ends_without_its_turn() {
    let Some((shell, _work, _state)) = sandboxed() else {
        return;
    };
    let started = Instant::now();
    let v = with_a_hand_on(&shell, json!({"command": "sleep 30"}), |turn| {
        std::thread::sleep(Duration::from_millis(300));
        turn.pause();
        std::thread::sleep(Duration::from_millis(300));
        turn.stop_calls();
        while turn.has_call() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!turn.is_cancelled() && !turn.call_stopped());
    });
    assert!(started.elapsed() < STOPPED_WITHIN);
    assert_eq!(v["cancelled"], true, "{v}");
    assert!(
        v["note"].as_str().unwrap().contains("because they asked"),
        "{v}"
    );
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
        serde_json::from_str::<Value>(content).unwrap()["cancelled"],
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
        let ctx = ToolContext { trust, ..ctx() };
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
