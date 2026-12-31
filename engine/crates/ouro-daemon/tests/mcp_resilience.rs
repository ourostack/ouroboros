//! An MCP server that stops is reaped, restarted under the restart policy and reported
//! truthfully. Each test runs a small stdio MCP server (this test binary, re-entered as
//! `mock_mcp_server`) that fails in the way its `MOCK_MODE` says, and logs every start and
//! every tool call to its `MOCK_DIR`, so the tests can count processes and side effects.

use ouro_core::policy::ApprovalAnswer;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{MemorySink, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, ToolCall, ToolContext, ToolExecutor, ToolOutcome, Trust,
};
use ouro_daemon::credentials::{CredentialManager, MemoryKeychain, VaultSecretBackend};
use ouro_daemon::hands::mcp_client::{
    McpClientTools, McpEntryTransport, McpServerEntry, RestartPolicy,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest};
use ouro_mind::LaneName;
use ouro_mind::testing::ScriptedModel;
use ouro_providers::chat::ChatOptions;
use ouro_providers::{MaxTokensField, anthropic, chat, responses};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Starts then exits with status 3, saying why on stderr.
const CRASH_AT_STARTUP: &str = "crash_at_startup";
/// The first process exits by itself after answering its first tool call.
const EXIT_AFTER_FIRST_CALL: &str = "exit_after_first_call";
/// Like `EXIT_AFTER_FIRST_CALL`, and every later process crashes at startup.
const CRASH_ON_RESTART: &str = "crash_on_restart";
/// The first process takes its first tool call (logging it, as if it acted) and exits with
/// status 1 before answering.
const DIE_MID_CALL: &str = "die_mid_call";
/// The first four processes crash at startup like `CRASH_AT_STARTUP`, as a package that isn't
/// published yet would; the fifth serves.
const CRASH_UNTIL_FIFTH: &str = "crash_until_fifth";
/// Like `EXIT_AFTER_FIRST_CALL`, and every later process is slow: it lists its tools once the test
/// writes `release`.
const SLOW_RESTART: &str = "slow_restart";
/// Every tool answers with a picture, [`PNG`], after its text.
const SCREENSHOT: &str = "screenshot";
const PNG: &str = "iVBORw0KGgo=";

/// Re-entered by these tests: a stdio MCP server that answers `initialize`, `tools/list` and
/// `tools/call`, and fails as `MOCK_MODE` says.
#[test]
#[ignore = "child-process helper; run by the MCP resilience tests"]
fn mock_mcp_server() {
    // libtest has written this test's name without ending the line; end it so the first
    // message starts on a line of its own.
    println!();
    let dir = PathBuf::from(std::env::var("MOCK_DIR").unwrap());
    let mode = std::env::var("MOCK_MODE").unwrap_or_default();
    if mode == "stdin_only" {
        std::io::Read::read_exact(&mut std::io::stdin(), &mut [0]).unwrap();
        append_line(&dir.join("waiting"), &std::process::id().to_string());
        eventually("test releasing the reader", || dir.join("release").exists());
        return;
    }
    if mode == "leaf" {
        append_line(&dir.join("leaf.log"), &std::process::id().to_string());
        // #5119: stay stalled beyond the parent's healthy startup budget.
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let start = record_start(&dir);
    if mode == CRASH_AT_STARTUP
        || (mode == CRASH_ON_RESTART && start > 1)
        || (mode == CRASH_UNTIL_FIFTH && start < 5)
    {
        eprintln!("mock: starting");
        eprintln!("mock: fatal: cannot open its database");
        std::process::exit(3);
    }
    let mut out = std::io::stdout();
    let mut input = std::io::stdin().lock();
    while let Some(line) = (&mut input).lines().next() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications (`notifications/initialized`, `notifications/cancelled`) need no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or_default();
        if (mode == "hold_list" && method == "tools/list")
            || (mode == SLOW_RESTART && start > 1 && method == "tools/list")
            || (matches!(mode.as_str(), "hold_call" | "hold_then_exit") && method == "tools/call")
        {
            append_line(&dir.join("waiting"), method);
            eventually("test releasing the server", || dir.join("release").exists());
            if mode == "hold_then_exit" {
                std::process::exit(1);
            }
        }
        if matches!(mode.as_str(), "stall" | "launcher" | "stdin_launcher")
            && method == "tools/list"
        {
            eprintln!("private-stderr");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--ignored",
                    "--exact",
                    "mcp_resilience::mock_mcp_server",
                    "--nocapture",
                ])
                .env("MOCK_MODE", "leaf");
            if mode == "stdin_launcher" {
                command
                    .env("MOCK_MODE", "stdin_only")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
            let mut child = command.spawn().unwrap();
            if mode != "stall" {
                std::process::exit(0);
            }
            let _ = child.wait();
            return;
        }
        if mode == "reject" {
            eprintln!("private-stderr");
            writeln!(out, "{}", json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32000,"message":"private-payload"}})).unwrap();
            out.flush().unwrap();
            continue;
        }
        let result = match method {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock", "version": "1.0.0"},
            }),
            "tools/list" if mode.starts_with("auth:") => json!({"tools": [{
                "name": "auth_status",
                "inputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": mode != "auth:writes"},
            }]}),
            "tools/call" if mode.starts_with("auth:") => json!({
                "content": [{"type": "text", "text": &mode["auth:".len()..]}],
                "isError": mode == "auth:401",
            }),
            "tools/list" => json!({"tools": [
                {
                    "name": "echo",
                    "description": "Echo text back",
                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
                },
                {
                    "name": "peek",
                    "description": "Read something without changing it",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": true},
                },
                {
                    "name": "poke",
                    "description": "Change something",
                    "inputSchema": {"type": "object"},
                    "annotations": {"destructiveHint": mode == "confirm"},
                },
            ]}),
            "tools/call" => {
                let tool = message["params"]["name"].as_str().unwrap_or_default();
                append_line(&dir.join("calls.log"), &format!("{start} {tool}"));
                if mode == DIE_MID_CALL && start == 1 {
                    std::process::exit(1);
                }
                let text = message["params"]["arguments"]["text"]
                    .as_str()
                    .unwrap_or_default();
                let mut content =
                    vec![json!({"type": "text", "text": format!("{tool} #{start}: {text}")})];
                if mode == SCREENSHOT {
                    content.push(json!({"type": "image", "data": PNG, "mimeType": "image/png"}));
                }
                json!({
                    "content": content,
                    "isError": false,
                })
            }
            "ping" => json!({}),
            other => {
                let error = json!({"code": -32601, "message": format!("no method `{other}`")});
                writeln!(
                    out,
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": error})
                )
                .unwrap();
                out.flush().unwrap();
                continue;
            }
        };
        writeln!(
            out,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "result": result})
        )
        .unwrap();
        out.flush().unwrap();
        if mode == "blocked_input" && method == "tools/list" {
            // A byte of the next request proves the client has begun writing into the pipe.
            std::io::Read::read_exact(&mut input, &mut [0]).unwrap();
            append_line(&dir.join("waiting"), "writing");
            eventually("test releasing stdin", || dir.join("release").exists());
            return;
        }
        let exits_now =
            [EXIT_AFTER_FIRST_CALL, CRASH_ON_RESTART, SLOW_RESTART].contains(&mode.as_str());
        if method == "tools/call" && start == 1 && exits_now {
            std::process::exit(0);
        }
    }
}

fn append_line(path: &Path, line: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Logs this process's start and returns which start it is, from 1. Ouro runs one process
/// per server at a time, so the count is exact.
fn record_start(dir: &Path) -> usize {
    let log = dir.join("starts.log");
    append_line(&log, &std::process::id().to_string());
    read_lines(&log).len()
}

/// The process ids of every start of the server logging to `dir`, in order.
fn started_pids(dir: &Path) -> Vec<u32> {
    read_lines(&dir.join("starts.log"))
        .iter()
        .map(|l| l.parse().unwrap())
        .collect()
}

fn calls(dir: &Path) -> Vec<String> {
    read_lines(&dir.join("calls.log"))
}

fn mock_entry(name: &str, dir: &Path, mode: &str) -> McpServerEntry {
    let exe = std::env::current_exe().unwrap();
    McpServerEntry {
        name: name.into(),
        transport: McpEntryTransport::Stdio {
            command: exe.to_string_lossy().into_owned(),
            args: [
                "--ignored",
                "--exact",
                "mcp_resilience::mock_mcp_server",
                "--nocapture",
                "--test-threads=1",
            ]
            .map(String::from)
            .to_vec(),
            env: vec![
                ("MOCK_DIR".into(), dir.to_string_lossy().into_owned()),
                ("MOCK_MODE".into(), mode.into()),
            ],
            cwd: None,
        },
        require_approval: false,
        sampling: false,
    }
}

/// Restarts 10ms apart, at most 3 a minute: the default cap, without slow tests. A server that
/// never started waits the default minute before its next try, longer than any test here.
fn quick_policy() -> RestartPolicy {
    RestartPolicy {
        backoff: Duration::from_millis(10),
        max_restarts: 3,
        window: Duration::from_secs(60),
        ..RestartPolicy::default()
    }
}

/// Like [`quick_policy`], with a server that never started tried again after 300ms, then 600ms.
const BOOT_RETRY: Duration = Duration::from_secs(5);

fn quick_boot_retry() -> RestartPolicy {
    RestartPolicy {
        // Long enough that a busy CI machine is still inside it when the test looks.
        boot_retry: BOOT_RETRY,
        boot_retry_max: BOOT_RETRY,
        ..quick_policy()
    }
}

fn mcp_tools(root: &Path, entries: Vec<McpServerEntry>, policy: RestartPolicy) -> McpClientTools {
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
    McpClientTools::from_entries(root, entries, Vec::new(), credentials, redactor)
        .with_timeout(Duration::from_secs(20))
        .with_restart_policy(policy)
}

fn call(mcp: &McpClientTools, tool: &str, text: &str) -> ToolOutcome {
    cancellable_call(mcp, tool, text, &CancelToken::new())
}

fn cancellable_call(
    mcp: &McpClientTools,
    tool: &str,
    text: &str,
    cancel: &CancelToken,
) -> ToolOutcome {
    mcp.execute_cancellable(
        &ToolCall {
            id: "call".into(),
            name: tool.into(),
            input: json!({"text": text}),
        },
        &ToolContext {
            bundle_id: "mock".into(),
            session_id: "cli:resilience".into(),
            trust: Trust::Own,
            approved: false,
            subagent_depth: 0,
            action_key: None,
        },
        cancel,
    )
}

/// The server's entry in `status_snapshot()`.
fn server(mcp: &McpClientTools, name: &str) -> Value {
    let snapshot = mcp.status_snapshot();
    snapshot["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("no server `{name}` in {snapshot}"))
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The process was reaped: it is gone, not a zombie waiting for its parent.
#[cfg(unix)]
fn assert_reaped(pid: u32) {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stat.trim_start().starts_with('Z'),
        "process {pid} is a zombie: {stat}"
    );
}

#[cfg(not(unix))]
fn assert_reaped(_pid: u32) {}

/// Holds every lookup until the test sends on the channel or ends.
struct BlockedVault(Mutex<mpsc::Receiver<()>>);

impl VaultSecretBackend for BlockedVault {
    fn get_secret(&self, _: &str, _: &str) -> Result<Option<String>, String> {
        let _ = self.0.lock().unwrap().recv();
        Ok(Some("private-value".into()))
    }

    fn set_secret(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        unreachable!()
    }

    fn delete_secret(&self, _: &str, _: &str) -> Result<(), String> {
        unreachable!()
    }

    fn backend_name(&self) -> &'static str {
        "blocked"
    }
}

#[test]
fn startup_deadline_includes_secret_lookup_and_publishes_healthy_tools_first() {
    let root = tempfile::tempdir().unwrap();
    let slow = tempfile::tempdir().unwrap();
    let mut entry = mock_entry("slow", slow.path(), "unused");
    if let McpEntryTransport::Stdio { env, .. } = &mut entry.transport {
        env.push(("PRIVATE_KEY".into(), "vault?:private-item/field".into()));
    }
    let (release, gate) = mpsc::channel();
    let log = Arc::new(MemorySink::default());
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(
        CredentialManager::new("mock", redactor.clone())
            .with_keychain(Arc::new(MemoryKeychain::new()))
            .with_vault(Arc::new(BlockedVault(Mutex::new(gate)))),
    );
    let mcp = Arc::new(
        McpClientTools::from_entries(
            root.path(),
            vec![entry, mock_entry("healthy", root.path(), "")],
            vec![],
            credentials.clone(),
            redactor,
        )
        .with_startup_log(log.clone())
        // #5119, 2026-12-29: healthy startup and inspection must precede the blocked lookup.
        .with_timeout(Duration::from_secs(20)),
    );
    let boot = mcp.clone();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || tx.send(boot.descriptors()).unwrap());
    eventually("healthy tools", || {
        server(&mcp, "healthy")["connected"] == true
    });
    assert_eq!(server(&mcp, "slow")["status"], "starting");
    assert_eq!(mcp.status_snapshot()["attempted"], true);
    assert!(
        log.events()
            .iter()
            .any(|e| e.name == "mcp_server_start" && e.attrs["server"] == "slow" && e.ts_ms > 0)
    );
    assert_eq!(
        call(&mcp, "mcp__healthy__echo", "one").content,
        "echo #1: one"
    );
    assert!(rx.try_recv().is_err(), "the slow server is still starting");
    assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap().len(), 3);
    worker.join().unwrap();
    let failure = server(&mcp, "slow");
    assert_eq!(failure["status"], "failed");
    assert!(text(&failure["error"]).contains("timed out"), "{failure}");
    assert!(text(&failure["error"]).contains("still hangs"), "{failure}");
    assert_eq!(failure["retry_after_secs"], Value::Null, "{failure}");
    let report = format!("{} {:?}", mcp.status_snapshot(), log.events());
    assert!(!report.contains("PRIVATE_KEY") && !report.contains("private-"));
    release.send(()).unwrap();
    eventually("late startup to return", || {
        Arc::strong_count(&credentials) == 2
    });
    let ended = server(&mcp, "slow");
    assert!(!text(&ended["error"]).contains("hangs"), "{ended}");
    assert!(ended["retry_after_secs"].is_u64(), "{ended}");
    assert!(started_pids(slow.path()).is_empty());
    assert_eq!(
        call(&mcp, "mcp__healthy__echo", "two").content,
        "echo #1: two"
    );
    assert_eq!(started_pids(root.path()).len(), 1);
}

/// What a turn waits in the tests of servers slower than that. The test ends each start itself.
const SHORT_WAIT: Duration = Duration::from_millis(200);

/// Tools whose servers have a minute to start, however little of it a turn waits.
fn slow_tools(root: &Path, entries: Vec<McpServerEntry>, turn_wait: Duration) -> McpClientTools {
    mcp_tools(root, entries, quick_policy())
        .with_timeout(Duration::from_secs(60))
        .with_turn_wait(turn_wait)
}

#[test]
fn a_server_slower_than_a_turn_waits_comes_up_by_itself() {
    let healthy = tempfile::tempdir().unwrap();
    let slow = tempfile::tempdir().unwrap();
    let log = Arc::new(MemorySink::default());
    let entries = vec![
        mock_entry("slow", slow.path(), "hold_list"),
        mock_entry("healthy", healthy.path(), ""),
    ];
    let mcp = slow_tools(healthy.path(), entries, SHORT_WAIT).with_startup_log(log.clone());

    mcp.ensure_connected();
    eventually("the healthy server", || {
        server(&mcp, "healthy")["connected"] == true
    });
    let answer = call(&mcp, "mcp__healthy__echo", "one").content;
    assert_eq!(answer, "echo #1: one");
    let starting = server(&mcp, "slow");
    assert_eq!(starting["status"], "starting", "{starting}");
    assert_eq!(starting["start_limit_secs"], 60, "{starting}");
    assert!(starting["starting_for_secs"].is_u64(), "{starting}");
    let why = mcp.why_missing("mcp__slow__echo").unwrap();
    assert!(why.contains("still starting"), "{why}");
    assert!(mcp.diagnostics().is_empty(), "a slow start is not a fault");

    append_line(&slow.path().join("release"), "go");
    eventually("the slow server", || {
        server(&mcp, "slow")["connected"] == true
    });
    let answer = call(&mcp, "mcp__slow__echo", "two").content;
    assert_eq!(answer, "echo #1: two");
    assert_eq!(started_pids(slow.path()).len(), 1);
    assert_eq!(mcp.why_missing("mcp__slow__echo"), None);
    assert!(log.events().iter().any(|e| {
        let took = e.attrs.get("took_ms").and_then(Value::as_u64);
        e.name == "mcp_server_connected" && e.attrs["server"] == "slow" && took.is_some()
    }));
}

#[test]
fn a_call_to_a_server_that_restarts_slowly_says_so_and_a_later_one_works() {
    let dir = tempfile::tempdir().unwrap();
    let entries = vec![mock_entry("mock", dir.path(), SLOW_RESTART)];
    let turn_wait = Duration::from_secs(3);
    let mcp = slow_tools(dir.path(), entries, turn_wait);
    mcp.ensure_connected();
    eventually("the first start", || {
        server(&mcp, "mock")["connected"] == true
    });
    assert_eq!(call(&mcp, "mcp__mock__echo", "one").content, "echo #1: one");
    eventually("the server to exit", || {
        server(&mcp, "mock")["connected"] != true
    });

    // The first call starts it again and waits. The second finds that start going on, with the
    // turn's wait for it used up.
    let too_soon = || {
        let since = Instant::now();
        let told = call(&mcp, "mcp__mock__echo", "too soon");
        assert!(told.is_error, "{told:?}");
        assert!(told.content.contains("still starting"), "{told:?}");
        since.elapsed()
    };
    too_soon();
    let again = too_soon();
    assert!(again < turn_wait, "the second call waited {again:?}");
    assert_eq!(server(&mcp, "mock")["status"], "starting");

    append_line(&dir.path().join("release"), "go");
    eventually("the restart", || server(&mcp, "mock")["connected"] == true);
    assert_eq!(call(&mcp, "mcp__mock__echo", "two").content, "echo #2: two");
    assert_eq!(started_pids(dir.path()).len(), 2);
    assert_eq!(calls(dir.path()), ["1 echo", "2 echo"]);
}

/// A log that panics as a start begins, while it is set to.
struct Faulty(AtomicBool);

impl TelemetrySink for Faulty {
    fn emit(&self, event: TelemetryEvent) {
        let fails = event.name == "mcp_server_start" && self.0.load(Ordering::SeqCst);
        assert!(!fails, "a fault for the test");
    }
}

#[test]
fn a_start_that_panics_has_failed_and_is_not_still_starting() {
    let fault = "a fault of its own";
    for on_restart in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Faulty(AtomicBool::new(!on_restart)));
        let entries = vec![mock_entry("mock", dir.path(), EXIT_AFTER_FIRST_CALL)];
        let mcp = mcp_tools(dir.path(), entries, quick_policy()).with_startup_log(log.clone());
        mcp.ensure_connected();
        if on_restart {
            assert_eq!(call(&mcp, "mcp__mock__echo", "one").content, "echo #1: one");
            eventually("the server to exit", || {
                server(&mcp, "mock")["connected"] != true
            });
            log.0.store(true, Ordering::SeqCst);
            let told = call(&mcp, "mcp__mock__echo", "two").content;
            assert!(told.contains(fault), "{told}");
        }
        let failed = server(&mcp, "mock");
        assert_ne!(failed["status"], "starting", "{failed}");
        assert!(text(&failed["error"]).contains(fault), "{failed}");
        if on_restart {
            log.0.store(false, Ordering::SeqCst);
            let told = call(&mcp, "mcp__mock__echo", "three").content;
            assert!(told.contains("three"), "{told}");
        }
    }
}

#[test]
fn dropping_the_registry_stops_a_start_that_outlived_the_turns_wait() {
    let dir = tempfile::tempdir().unwrap();
    let entries = vec![mock_entry("slow", dir.path(), "hold_list")];
    let mcp = slow_tools(dir.path(), entries, SHORT_WAIT);
    mcp.ensure_connected();
    eventually("the server listing its tools", || {
        dir.path().join("waiting").exists()
    });
    assert_eq!(server(&mcp, "slow")["status"], "starting");
    drop(mcp);
    let pid = started_pids(dir.path())[0];
    eventually("the server to stop", || !ouro_sandbox::is_alive(pid));
}

#[test]
fn dropping_the_registry_ends_a_start_whose_http_server_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let entry = McpServerEntry {
        name: "silent".into(),
        transport: McpEntryTransport::Http {
            url: format!("http://{}/mcp", silent.local_addr().unwrap()),
            headers: Vec::new(),
        },
        require_approval: false,
        sampling: false,
    };
    let log = Arc::new(MemorySink::default());
    let mcp = mcp_tools(dir.path(), vec![entry], quick_policy())
        .with_timeout(Duration::from_secs(600))
        .with_turn_wait(SHORT_WAIT)
        .with_startup_log(log.clone());
    mcp.ensure_connected();
    // The request arrived, and nobody answers it.
    let _request = silent.accept().unwrap();
    assert_eq!(server(&mcp, "silent")["status"], "starting");
    drop(mcp);
    eventually("the start to let go", || Arc::strong_count(&log) == 1);
}

#[test]
fn a_turn_and_status_can_run_while_all_mcp_servers_wait_for_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("mock.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
    std::fs::write(root.join("agent.json"), json!({
        "name":"mock",
        "outward":{"provider":"synthetic","model":"synthetic-1"},
        "inner":{"provider":"synthetic","model":"synthetic-1"},
        "senses":{"cli":{"enabled":true}},
        "mcpServers":{"slow":{"command":"missing-test-process","args":["private-arg"],"env":{"KEY":"vault:private-item/field"}}}
    }).to_string()).unwrap();
    let (release, gate) = mpsc::channel();
    let daemon = Daemon::open(&root).unwrap();
    daemon.capture_test_telemetry();
    let credentials = CredentialManager::new("mock", daemon.redactor())
        .with_keychain(Arc::new(MemoryKeychain::new()))
        .with_vault(Arc::new(BlockedVault(Mutex::new(gate))));
    let mut daemon = daemon.with_credentials(Arc::new(credentials));
    // An hour, so that only the test ends the wait, however slow the turn is (#3519).
    let servers = daemon.mcp_tools_mut().unwrap();
    servers.set_timeout(Duration::from_secs(3600));
    let tools = daemon.mcp_tools().clone();
    let worker = std::thread::spawn(move || tools.ensure_connected());
    eventually("startup log", || {
        daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "mcp_server_start")
    });
    let turn = daemon
        .run_turn(&TurnRequest::new("cli", "Hello"), &SyntheticModel)
        .unwrap();
    assert_eq!(turn.status, "completed");
    assert_eq!(
        daemon.status().unwrap()["mcp_servers"]["servers"][0]["status"],
        "starting"
    );
    release.send(()).unwrap();
    worker.join().unwrap();
    let status = daemon.status().unwrap();
    let error = &status["mcp_servers"]["servers"][0]["error"];
    assert!(text(error).contains("cannot start"));
    let events = daemon.telemetry();
    assert!(events.iter().any(|e| e.name == "mcp_server_error"
        && e.attrs["server"] == "slow"
        && &e.attrs["error"] == error));
    assert!(!format!("{} {events:?}", status["mcp_servers"]).contains("private-"));
}

/// Asks for a screenshot, then refuses the first request that carries one, as a model that
/// takes no pictures does. Keeps every request.
struct Refuses(Mutex<Vec<ModelRequest>>);

impl ModelExecutor for Refuses {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let mut seen = self.0.lock().unwrap();
        seen.push(request.clone());
        let events = match seen.len() {
            1 => vec![
                ModelEvent::Block(ContentBlock::tool_use("shot", "mcp__mock__peek", json!({}))),
                ModelEvent::Stop(StopReason::ToolUse),
            ],
            2 => return Err(ModelError::InvalidRequest("no image input".into())),
            _ => vec![
                ModelEvent::TextDelta("I can't see it.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

#[test]
fn a_picture_from_an_mcp_tool_reaches_the_model_and_a_model_that_refuses_it_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("mock.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "mock", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let entries = vec![mock_entry("mock", dir.path(), SCREENSHOT)];
    let daemon = Daemon::open(&root).unwrap().with_tools(Box::new(mcp_tools(
        dir.path(),
        entries,
        quick_policy(),
    )));
    let model = Refuses(Mutex::new(Vec::new()));

    let mut turn = TurnRequest::new("cli", "What's on the screen?");
    turn.trust = Trust::Family;
    let report = daemon.run_turn(&turn, &model).unwrap();

    assert_eq!(report.text, "I can't see it.");
    let seen = model.0.lock().unwrap();
    let options = ChatOptions {
        max_tokens_field: MaxTokensField::MaxTokens,
        reasoning_effort: None,
        max_output_tokens_limit: None,
    };
    let wires = |request: &ModelRequest| {
        [
            anthropic::build_body(request).unwrap(),
            chat::build_body(request, &options).unwrap(),
            responses::build_body(request, None).unwrap(),
        ]
        .map(|body| body.to_string())
    };
    let url = format!("data:image/png;base64,{PNG}");
    let [messages, chat, responses] = wires(&seen[1]);
    assert!(
        messages.contains(&format!(r#""data":"{PNG}""#)),
        "{messages}"
    );
    assert!(chat.contains(&url), "{chat}");
    assert!(responses.contains(&url), "{responses}");
    for body in wires(&seen[2]) {
        assert!(!body.contains(PNG), "{body}");
        assert!(body.contains("this model may not take pictures"), "{body}");
    }
}

/// A server's name can say which services the owner uses.
#[test]
fn a_guests_turn_and_its_sub_agent_are_never_sent_a_tool_servers_name() {
    const SERVER: &str = "quillfeather";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("mock.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let entry = mock_entry(SERVER, dir.path(), "");
    let McpEntryTransport::Stdio {
        command, args, env, ..
    } = entry.transport
    else {
        unreachable!()
    };
    let env: serde_json::Map<_, _> = env.into_iter().map(|(k, v)| (k, v.into())).collect();
    let agent = json!({"name": "mock", "outward": lane, "inner": lane,
        "mcpServers": {SERVER: {"command": command, "args": args, "env": env}}});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    let daemon = Daemon::open(&root).unwrap();
    let tools = |r: &ModelRequest| -> Vec<String> {
        let of_server = r.tools.iter().filter(|t| t.name.contains(SERVER));
        of_server.map(|t| t.name.clone()).collect()
    };
    let mut held = daemon.mcp_tools().descriptors();
    held.sort_by(|a, b| a.name.cmp(&b.name));
    let held: Vec<String> = held.into_iter().map(|d| d.name).collect();
    assert!(held.len() > 1, "{held:?}");

    for trust in [
        Trust::Stranger,
        Trust::Acquaintance,
        Trust::Friend,
        Trust::Own,
        Trust::Family,
    ] {
        // Its first request starts a sub-agent, whose reply lists the tools it was given.
        let model = Arc::new(ScriptedModel::new(Box::new(|_, step| {
            Ok(if step == 0 {
                let input = json!({"task": "Look into it."});
                vec![
                    ModelEvent::Block(ContentBlock::tool_use("s", "subagent_spawn", input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                vec![
                    ModelEvent::TextDelta("Hi.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            })
        })));
        let mut turn = TurnRequest::new(&format!("chat:{}", trust.as_str()), "Hello");
        turn.trust = trust;
        daemon.run_turn_arc(&turn, model.clone()).unwrap();
        let child = Arc::new(ScriptedModel::new(Box::new(|_, _| {
            Ok(vec![
                ModelEvent::TextDelta("Done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
        daemon
            .delegate_subagent(
                &turn.session,
                "Look.",
                LaneName::Outward,
                trust,
                child.clone(),
            )
            .unwrap();

        let (asked, child) = (model.requests(), child.requests());
        let sent = format!("{asked:?} {child:?}");
        assert!(sent.contains("call subagent_wait with this id"), "{sent}");
        if trust.is_guest() {
            assert!(!sent.contains(SERVER), "{trust:?}: {sent}");
        } else {
            assert_eq!(tools(&asked[0]), held, "{trust:?}");
            assert_eq!(tools(&child[0]), held, "{trust:?}");
        }
    }
}

#[test]
#[cfg(unix)]
fn closing_after_the_launcher_exits_stops_the_child_holding_its_pipes() {
    use ouro_mcp::{StdioTransport, Transport};
    let dir = tempfile::tempdir().unwrap();
    let transport = StdioTransport::spawn(
        "sh",
        &["-c".into(), "sleep 10 & echo $! > helper.pid".into()],
        &[],
        Some(dir.path()),
    )
    .unwrap();
    eventually("launcher to exit", || transport.exit_status().is_some());
    let leaf = read_lines(&dir.path().join("helper.pid"))[0]
        .parse()
        .unwrap();
    assert!(ouro_sandbox::is_alive(leaf));
    transport.close();
    assert_stopped(leaf);
}

#[test]
#[cfg(unix)]
fn retirement_releases_a_writer_when_only_the_launchers_stdin_survives() {
    use ouro_mcp::{StdioTransport, Transport};
    let dir = tempfile::tempdir().unwrap();
    let McpEntryTransport::Stdio {
        command, args, env, ..
    } = mock_entry("launcher", dir.path(), "stdin_launcher").transport
    else {
        unreachable!()
    };
    let transport = StdioTransport::spawn(&command, &args, &env, Some(dir.path())).unwrap();
    transport
        .send(&json!({"method": "tools/list", "id": 1}))
        .unwrap();
    eventually("launcher to exit", || transport.exit_status().is_some());
    let (finished, done) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = transport.send(&json!({"text": "x".repeat(2 * 1024 * 1024)}));
            finished.send(result).unwrap();
        });
        eventually("reader to hold the pipe", || {
            !read_lines(&dir.path().join("waiting")).is_empty()
        });
        let pid = read_lines(&dir.path().join("waiting"))[0].parse().unwrap();
        transport.close();
        let sent = done.recv_timeout(Duration::from_secs(5));
        append_line(&dir.path().join("release"), "go");
        assert_stopped(pid);
        assert!(
            sent.expect("stdin-only helper kept the writer blocked")
                .is_err()
        );
    });
}

fn assert_stopped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while ouro_sandbox::is_alive(pid) {
        assert!(Instant::now() < deadline, "left child {pid} running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn configure_servers(root: &Path, servers: &[(&str, &Path, &str)]) {
    let mut entries = json!({});
    for &(name, dir, mode) in servers {
        let McpEntryTransport::Stdio { command, args, .. } = mock_entry(name, dir, mode).transport
        else {
            unreachable!()
        };
        entries[name] = json!({"command": command, "args": args,
            "requireApproval": mode == "confirm", "env": {"MOCK_DIR": dir, "MOCK_MODE": mode}});
    }
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "mock",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "mcpServers": entries
        })
        .to_string(),
    )
    .unwrap();
}

fn refresh(daemon: &Daemon) {
    daemon
        .run_turn(&TurnRequest::new("refresh", "hello"), &SyntheticModel)
        .unwrap();
}

#[test]
fn an_approval_and_its_siblings_cannot_cross_server_edits() {
    struct Batch;
    impl ModelExecutor for Batch {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if !req.tools.iter().any(|t| t.name == "subagent_spawn") {
                return SyntheticModel.complete(req, cancel);
            }
            let results: Vec<_> = req
                .messages
                .last()
                .unwrap()
                .content
                .iter()
                .filter_map(|block| {
                    if let ContentBlock::ToolResult { content, .. } = block {
                        Some(content.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            let events = if results.is_empty() {
                let mut calls: Vec<_> = [
                    "original__poke",
                    "peer__poke",
                    "original__peek",
                    "changed__peek",
                    "peer__peek",
                ]
                .into_iter()
                .map(|name| {
                    ModelEvent::Block(ContentBlock::tool_use(
                        name,
                        format!("mcp__{name}"),
                        json!({}),
                    ))
                })
                .collect();
                for (id, target, explicit) in [
                    ("named", "child", true),
                    ("inherited", "child", false),
                    ("kept", "peer", true),
                ] {
                    let tool = format!("mcp__{target}__peek");
                    let mut input = json!({"task": format!("/tool {tool} {{}}")});
                    if explicit {
                        input["allowed_tools"] = json!([tool]);
                    }
                    calls.push(ModelEvent::Block(ContentBlock::tool_use(
                        id,
                        "subagent_spawn",
                        input,
                    )));
                }
                calls.push(ModelEvent::Stop(StopReason::ToolUse));
                calls
            } else {
                vec![
                    ModelEvent::TextDelta(results.join("\n")),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            };
            Ok(Box::new(events.into_iter().map(Ok)))
        }
    }
    let root = tempfile::tempdir().unwrap();
    let original = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    let changed = tempfile::tempdir().unwrap();
    let child = tempfile::tempdir().unwrap();
    let inherited = ("child", child.path(), "");
    let first = ("original", original.path(), "confirm");
    let kept = ("peer", peer.path(), "confirm");
    configure_servers(
        root.path(),
        &[first, kept, inherited, ("changed", changed.path(), "")],
    );
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let mut req = TurnRequest::new("approval", "run the batch");
    req.trust = Trust::Own;
    let approve = |card: Value| {
        let answer = ApprovalAnswer {
            checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
            digest: card["digest"].as_str().unwrap().into(),
            approved: true,
            actor_trust: Trust::Family,
        };
        daemon
            .resume_with_cancel_arc(&req, &answer, Arc::new(Batch), CancelToken::new())
            .unwrap()
    };
    let card = daemon
        .run_turn_arc(&req, Arc::new(Batch))
        .unwrap()
        .approval
        .unwrap();
    assert_eq!(card["tool"], "mcp__original__poke");
    configure_servers(root.path(), &[kept, ("changed", root.path(), "")]);
    refresh(&daemon);
    configure_servers(
        root.path(),
        &[
            ("original", root.path(), "confirm"),
            kept,
            ("child", root.path(), ""),
            ("changed", root.path(), ""),
        ],
    );
    let next = approve(card).approval.unwrap();
    assert_eq!(next["tool"], "mcp__peer__poke");
    let report = approve(next);
    for line in report.text.lines() {
        if let Ok(spawned) = serde_json::from_str::<Value>(line) {
            let id = spawned["id"].as_str().unwrap();
            let mut wait = req.clone();
            wait.message = format!(r#"/tool subagent_wait {{"id":"{id}"}}"#);
            let result = daemon
                .run_turn_arc(&wait, Arc::new(SyntheticModel))
                .unwrap();
            assert!(result.text.contains("completed"), "{}", result.text);
        } else {
            println!("{line}");
        }
    }
    assert!(calls(original.path()).is_empty(), "{}", report.text);
    assert!(calls(root.path()).is_empty());
    assert!(
        calls(child.path()).is_empty(),
        "a child ran on the replacement"
    );
    assert_eq!(calls(peer.path()), ["1 poke", "1 peek", "1 peek"]);
    assert_eq!(report.text.matches("did not run").count(), 3);
}

/// Approves a call after the daemon restarted, on the servers `edit` leaves. Returns the call's
/// result, and the tools offered to the step after it.
fn approve_after_a_restart(root: &Path, edit: impl FnOnce()) -> (String, Vec<String>) {
    struct Listing(Mutex<Vec<String>>);
    impl ModelExecutor for Listing {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            *self.0.lock().unwrap() = req.tools.iter().map(|t| t.name.clone()).collect();
            SyntheticModel.complete(req, cancel)
        }
    }
    let open = || Daemon::open(root).unwrap().with_machine("test");
    let mut req = TurnRequest::new("approval", "/tool mcp__mock__poke {}");
    req.trust = Trust::Own;
    let asked = open().run_turn_arc(&req, Arc::new(SyntheticModel)).unwrap();
    let card = asked.approval.unwrap();
    edit();
    let answer = ApprovalAnswer {
        checkpoint_id: card["checkpoint_id"].as_str().unwrap().into(),
        digest: card["digest"].as_str().unwrap().into(),
        approved: true,
        actor_trust: Trust::Family,
    };
    let model = Arc::new(Listing(Mutex::default()));
    let text = open()
        .resume_with_cancel_arc(&req, &answer, model.clone(), CancelToken::new())
        .unwrap()
        .text;
    println!("{text}");
    let listed = model.0.lock().unwrap().clone();
    (text, listed)
}

#[test]
fn an_approval_outlives_a_daemon_restart_but_not_an_edit_to_its_server() {
    let root = tempfile::tempdir().unwrap();
    let server = tempfile::tempdir().unwrap();
    configure_servers(root.path(), &[("mock", server.path(), "confirm")]);
    let (text, _) = approve_after_a_restart(root.path(), || ());
    assert_eq!(calls(server.path()).len(), 1, "{text}");

    let changed = tempfile::tempdir().unwrap();
    let (text, listed) = approve_after_a_restart(root.path(), || {
        configure_servers(root.path(), &[("mock", changed.path(), "confirm")]);
    });
    assert!(text.contains("its settings changed"), "{text}");
    assert_eq!(calls(server.path()).len(), 1);
    assert!(calls(changed.path()).is_empty());
    // It can ask again in the same turn.
    assert!(listed.iter().any(|t| t == "mcp__mock__poke"), "{listed:?}");
}

#[test]
fn retiring_a_server_with_a_cancelled_blocked_write_does_not_stall_turns() {
    let root = tempfile::tempdir().unwrap();
    let old = tempfile::tempdir().unwrap();
    configure_servers(root.path(), &[("old", old.path(), "blocked_input")]);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let tools = daemon.mcp_tools();
    let cancel = CancelToken::new();
    let (finished, done) = mpsc::channel();
    std::thread::scope(|scope| {
        // Larger than the stdio pipe: the stand-in reads a single byte and stops.
        let write = scope.spawn(|| {
            cancellable_call(
                tools,
                "mcp__old__echo",
                &"x".repeat(2 * 1024 * 1024),
                &cancel,
            )
        });
        eventually("the stalled writer", || old.path().join("waiting").exists());
        cancel.cancel();
        assert!(write.join().unwrap().is_error);
        configure_servers(root.path(), &[("peer", root.path(), "")]);
        scope.spawn(|| {
            refresh(&daemon);
            finished
                .send(call(tools, "mcp__peer__peek", "ready"))
                .unwrap();
        });
        // Release even a broken implementation so the test itself can always join.
        let result = done.recv_timeout(Duration::from_secs(20));
        append_line(&old.path().join("release"), "go");
        let reply = result.expect("the next turn waited on the old server's stdin");
        println!("{}", reply.content);
        assert_eq!(reply.content, "peek #1: ready");
    });
    assert_stopped(started_pids(old.path())[0]);
}

#[test]
fn independent_delegations_refresh_servers_without_an_ordinary_turn() {
    let root = tempfile::tempdir().unwrap();
    configure_servers(root.path(), &[]);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let ask = || {
        let result = daemon
            .delegate_subagent(
                "parent",
                "/tool mcp__sample__peek {}",
                ouro_mind::LaneName::Inner,
                Trust::Own,
                Arc::new(SyntheticModel),
            )
            .unwrap();
        let reply = result["result"]["summary"].as_str().unwrap().to_string();
        println!("{reply}");
        reply
    };
    assert!(ask().contains("unknown tool"));
    configure_servers(root.path(), &[("sample", root.path(), "")]);
    assert!(ask().contains("peek #1"));
    configure_servers(root.path(), &[]);
    assert!(ask().contains("unknown tool"));
    assert_eq!(calls(root.path()), ["1 peek"]);
}

#[test]
fn running_calls_finish_on_their_original_process_across_an_edit() {
    let root = tempfile::tempdir().unwrap();
    let original = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    let replacement = tempfile::tempdir().unwrap();
    let unchanged = ("z", peer.path(), "hold_call");
    configure_servers(
        root.path(),
        &[("sample", original.path(), "hold_call"), unchanged],
    );
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    refresh(&daemon);
    let tools = daemon.mcp_tools();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| call(tools, "mcp__sample__echo", "first"));
        let other = scope.spawn(|| call(tools, "mcp__z__echo", "peer"));
        for dir in [&original, &peer] {
            eventually("call on original process", || {
                dir.path().join("waiting").exists()
            });
        }
        configure_servers(
            root.path(),
            &[
                ("a", root.path(), ""),
                ("sample", replacement.path(), ""),
                unchanged,
            ],
        );
        refresh(&daemon);
        assert_eq!(
            call(tools, "mcp__sample__echo", "new").content,
            "echo #1: new"
        );
        assert_eq!(server(tools, "z")["pid"], started_pids(peer.path())[0]);
        for dir in [&original, &peer] {
            append_line(&dir.path().join("release"), "go");
        }
        assert_eq!(running.join().unwrap().content, "echo #1: first");
        assert_eq!(other.join().unwrap().content, "echo #1: peer");
    });
    assert_eq!(calls(original.path()), ["1 echo"]);
    assert_eq!(calls(replacement.path()), ["1 echo"]);
    assert_stopped(started_pids(original.path())[0]);
    assert_eq!(
        call(tools, "mcp__z__peek", "still here").content,
        "peek #1: still here"
    );
    assert_eq!(started_pids(peer.path()).len(), 1);
}

#[test]
fn a_read_lost_on_a_retiring_server_is_not_retried_on_its_replacement() {
    let root = tempfile::tempdir().unwrap();
    let old = tempfile::tempdir().unwrap();
    configure_servers(root.path(), &[("sample", old.path(), "hold_then_exit")]);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let tools = daemon.mcp_tools();
    std::thread::scope(|scope| {
        let read = scope.spawn(|| call(tools, "mcp__sample__peek", "first"));
        eventually("call before the edit", || {
            old.path().join("waiting").exists()
        });
        configure_servers(root.path(), &[("sample", root.path(), "")]);
        refresh(&daemon);
        append_line(&old.path().join("release"), "go");
        let result = read.join().unwrap();
        println!("{}", result.content);
        assert!(
            result.is_error && result.content.contains("did not repeat"),
            "{result:?}"
        );
    });
    assert_stopped(started_pids(old.path())[0]);
    assert_eq!(started_pids(old.path()).len(), 1);
    assert!(calls(root.path()).is_empty());
}

#[test]
fn removing_a_starting_server_cannot_publish_over_its_replacement() {
    let root = tempfile::tempdir().unwrap();
    let old = tempfile::tempdir().unwrap();
    let new = tempfile::tempdir().unwrap();
    configure_servers(root.path(), &[("slow", old.path(), "hold_list")]);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let tools = daemon.mcp_tools();
    std::thread::scope(|scope| {
        let start = scope.spawn(|| call(tools, "mcp__slow__poke", "queued"));
        eventually("the server listing its tools", || {
            old.path().join("waiting").exists()
        });
        configure_servers(root.path(), &[("slow", new.path(), "")]);
        refresh(&daemon);
        assert!(start.join().unwrap().is_error);
    });
    assert_stopped(started_pids(old.path())[0]);
    assert!(calls(new.path()).is_empty());
    assert_eq!(server(tools, "slow")["pid"], started_pids(new.path())[0]);
    assert!(tools.diagnostics().is_empty());
    assert!(
        !daemon
            .telemetry()
            .iter()
            .any(|e| e.name == "mcp_server_error")
    );
    assert_eq!(
        call(tools, "mcp__slow__peek", "now").content,
        "peek #1: now"
    );
}

#[test]
fn a_call_waiting_on_discovery_never_crosses_to_a_replacement() {
    let root = tempfile::tempdir().unwrap();
    let gate = tempfile::tempdir().unwrap();
    let old = tempfile::tempdir().unwrap();
    let slow = ("slow", gate.path(), "hold_list");
    configure_servers(root.path(), &[slow, ("target", old.path(), "")]);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let tools = daemon.mcp_tools();
    std::thread::scope(|scope| {
        let queued = scope.spawn(|| call(tools, "mcp__target__poke", "queued"));
        eventually("one server still starting", || {
            gate.path().join("waiting").exists() && server(tools, "target")["connected"] == true
        });
        configure_servers(root.path(), &[slow, ("target", root.path(), "")]);
        refresh(&daemon);
        assert_stopped(started_pids(old.path())[0]);
        assert_eq!(server(tools, "target")["connected"], true);
        append_line(&gate.path().join("release"), "go");
        assert!(queued.join().unwrap().is_error);
    });
    assert!(calls(old.path()).is_empty());
    assert!(calls(root.path()).is_empty());
    assert_eq!(started_pids(gate.path()).len(), 1);
    assert_eq!(server(tools, "slow")["connected"], true);
}

fn run_across_readd(message: &str) -> String {
    struct Waiting {
        listed: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl ModelExecutor for Waiting {
        fn complete(
            &self,
            req: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            if let Some(listed) = self.listed.lock().unwrap().take() {
                assert!(req.tools.iter().any(|t| t.name == "mcp__mock__poke"));
                listed.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap();
            }
            SyntheticModel.complete(req, cancel)
        }
    }
    let root = tempfile::tempdir().unwrap();
    let config = [("mock", root.path(), "")];
    configure_servers(root.path(), &config);
    let daemon = Daemon::open(root.path()).unwrap().with_machine("test");
    let (listed, ready) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let model = Waiting {
        listed: Mutex::new(Some(listed)),
        release: Mutex::new(gate),
    };
    let mut request = TurnRequest::new("original", message);
    request.trust = Trust::Own;
    let reply = std::thread::scope(|scope| {
        let queued = scope.spawn(|| daemon.run_turn_arc(&request, Arc::new(model)).unwrap());
        ready.recv_timeout(Duration::from_secs(20)).unwrap();
        configure_servers(root.path(), &[]);
        refresh(&daemon);
        assert_stopped(started_pids(root.path())[0]);
        configure_servers(root.path(), &config);
        refresh(&daemon);
        release.send(()).unwrap();
        queued.join().unwrap().text
    });
    let result = reply.strip_prefix("synthetic: tool result: ").unwrap();
    let reply = if let Ok(spawned) = serde_json::from_str::<Value>(result) {
        let id = spawned["id"].as_str().unwrap();
        request.message = format!(r#"/tool subagent_wait {{"id":"{id}"}}"#);
        daemon
            .run_turn_arc(&request, Arc::new(SyntheticModel))
            .unwrap()
            .text
    } else {
        reply
    };
    assert_eq!(started_pids(root.path()).len(), 2);
    assert!(calls(root.path()).is_empty());
    println!("{reply}");
    reply
}

#[test]
fn a_turn_cannot_send_a_queued_call_to_a_readded_server_of_the_same_name() {
    let reply = run_across_readd("/tool mcp__mock__poke {}");
    assert!(
        reply.contains("server was removed or reconfigured"),
        "{reply}"
    );
}

#[test]
fn a_child_keeps_the_view_of_the_parent_that_spawns_it() {
    let reply = run_across_readd(
        r#"/tool subagent_spawn {"task":"/tool mcp__mock__peek {}","allowed_tools":["mcp__mock__peek"]}"#,
    );
    assert!(
        reply.contains("server was removed or reconfigured"),
        "{reply}"
    );
}

#[test]
fn startup_deadline_reaps_a_stalled_server_and_its_child_without_showing_payloads() {
    let root = tempfile::tempdir().unwrap();
    let rejected = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let launcher = tempfile::tempdir().unwrap();
    let log = Arc::new(MemorySink::default());
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("stalled", root.path(), "stall"),
            mock_entry("rejected", rejected.path(), "reject"),
            #[cfg(unix)]
            mock_entry("launcher", launcher.path(), "launcher"),
        ],
        quick_policy(),
    )
    // #5119, 2026-12-29: allow the server and its child healthy process-start time.
    .with_timeout(Duration::from_secs(20))
    .with_startup_log(log.clone());
    mcp.ensure_connected();
    let stalled = server(&mcp, "stalled");
    assert_eq!(stalled["status"], "failed");
    assert!(text(&stalled["error"]).contains("timed out"), "{stalled}");
    assert_eq!(started_pids(root.path()).len(), 1);
    let pid = started_pids(root.path())[0];
    assert!(!ouro_sandbox::is_alive(pid));
    assert_reaped(pid);
    let leaf = |dir: &Path| read_lines(&dir.join("leaf.log"))[0].parse().unwrap();
    assert_stopped(leaf(root.path()));
    #[cfg(unix)]
    assert_stopped(leaf(launcher.path()));
    assert_eq!(server(&mcp, "rejected")["status"], "failed");
    let events = log.events();
    assert!(events.iter().any(|e| e.name == "mcp_server_error"
        && e.attrs["server"] == "stalled"
        && e.attrs["error"] == stalled["error"]));
    assert!(!format!("{} {events:?}", mcp.status_snapshot()).contains("private-"));
}

#[test]
fn a_crash_does_not_reset_the_startup_deadline_for_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("crashy", dir.path(), CRASH_AT_STARTUP)],
        RestartPolicy {
            backoff: Duration::from_secs(60),
            ..quick_policy()
        },
    )
    // #5119, 2026-12-29: two process starts fit; the next backoff still cannot.
    .with_timeout(Duration::from_secs(20));
    mcp.ensure_connected();
    // The first restart is immediate. The next one is outside the startup budget.
    assert_eq!(server(&mcp, "crashy")["restarts"], 1);
    assert_eq!(started_pids(dir.path()).len(), 2);
}

#[test]
fn a_server_that_exits_after_a_call_is_reaped_and_restarted_for_the_next_call() {
    let dir = tempfile::tempdir().unwrap();
    // The default policy: the first restart needs no wait.
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("mock", dir.path(), EXIT_AFTER_FIRST_CALL)],
        RestartPolicy::default(),
    );

    let first = call(&mcp, "mcp__mock__echo", "one");
    assert!(!first.is_error, "{}", first.content);
    assert_eq!(first.content, "echo #1: one");
    let first_pid = started_pids(dir.path())[0];

    // The process exits after answering. Status stops calling it connected.
    // Status calls it disconnected as soon as its output ends, and names the exit once the
    // process has finished exiting, a moment later.
    eventually("status to see the server exit", || {
        text(&server(&mcp, "mock")["error"]).starts_with("the server process exited (")
    });
    let down = server(&mcp, "mock");
    assert_eq!(down["status"], "down", "{down}");
    assert!(
        text(&down["error"]).starts_with("the server process exited ("),
        "{down}"
    );
    assert_eq!(down["last_error"], down["error"], "{down}");
    assert!(down.get("pid").is_none(), "{down}");
    assert_eq!(down["restarts"], 0, "{down}");
    let snapshot = mcp.status_snapshot();
    assert_eq!(snapshot["connected"], 0, "{snapshot}");
    assert_eq!(snapshot["down"], 1, "{snapshot}");
    let diagnostics = mcp.diagnostics();
    assert!(
        diagnostics.iter().any(|d| d
            .starts_with("mcpServers.mock: down: the server process exited (")
            && d.ends_with("The next call to one of its tools will restart it.")),
        "{diagnostics:?}"
    );
    // Reading its status reaped it.
    assert_reaped(first_pid);

    // The next call restarts it, handshakes again and runs, all without a new daemon.
    let second = call(&mcp, "mcp__mock__echo", "two");
    assert!(!second.is_error, "{}", second.content);
    assert!(
        second.content.starts_with("echo #2: two\n\n[Ouro restarted the `mock` MCP server for this call because it was down: the server process exited ("),
        "{}",
        second.content
    );
    assert!(
        second
            .content
            .ends_with("Anything it held in memory, such as open pages or sessions, is gone.]"),
        "{}",
        second.content
    );

    let pids = started_pids(dir.path());
    assert_eq!(pids.len(), 2, "{pids:?}");
    assert_ne!(pids[0], pids[1]);
    assert_reaped(pids[0]);
    let up = server(&mcp, "mock");
    assert_eq!(up["status"], "connected", "{up}");
    assert_eq!(up["connected"], true, "{up}");
    assert_eq!(up["restarts"], 1, "{up}");
    assert_eq!(up["pid"], json!(pids[1]), "{up}");
    assert!(
        text(&up["last_error"]).starts_with("the server process exited ("),
        "{up}"
    );
    assert!(up.get("error").is_none(), "{up}");
    let diagnostics = mcp.diagnostics();
    assert!(
        diagnostics.iter().any(|d| d.starts_with(
            "mcpServers.mock: Ouro has restarted it once since the daemon started; the last failure: the server process exited ("
        )),
        "{diagnostics:?}"
    );

    // The new process keeps serving, with nothing more to say.
    let third = call(&mcp, "mcp__mock__echo", "three");
    assert_eq!(third.content, "echo #2: three");
    assert_eq!(started_pids(dir.path()).len(), 2);

    mcp.close();
    assert_reaped(pids[1]);
}

#[test]
fn a_server_whose_program_went_away_gets_it_back_for_the_next_call() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("program");
    let mut entry = mock_entry("mock", dir.path(), EXIT_AFTER_FIRST_CALL);
    let McpEntryTransport::Stdio { cwd, .. } = &mut entry.transport else {
        panic!("the mock runs as a command");
    };
    *cwd = Some(program.clone());
    let fetched = program.clone();
    let mcp = mcp_tools(dir.path(), vec![entry], quick_policy()).with_before_start(Arc::new(
        move |entry| {
            assert_eq!(entry.name, "mock");
            std::fs::create_dir(&fetched).map_err(|e| format!("cannot fetch it: {e}"))
        },
    ));
    let first = call(&mcp, "mcp__mock__echo", "one");
    assert!(!first.is_error, "{}", first.content);
    eventually("the server to exit", || {
        server(&mcp, "mock")["status"] == "down"
    });
    std::fs::remove_dir(&program).unwrap();
    let second = call(&mcp, "mcp__mock__echo", "two");
    assert!(!second.is_error, "{}", second.content);
    assert!(program.is_dir());
}

#[test]
fn a_server_that_cannot_be_made_ready_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let entry = mock_entry("mock", dir.path(), "");
    let mcp = mcp_tools(dir.path(), vec![entry], quick_policy())
        .with_before_start(Arc::new(|_| Err("cannot fetch it: offline".into())));
    mcp.ensure_connected();
    let down = server(&mcp, "mock");
    assert_eq!(
        text(&down["last_error"]),
        "cannot fetch it: offline",
        "{down}"
    );
    assert!(started_pids(dir.path()).is_empty());
}

#[test]
fn a_server_that_crashes_on_every_start_stops_at_the_restart_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("crashy", dir.path(), CRASH_AT_STARTUP)],
        quick_policy(),
    );

    let descriptors = mcp.descriptors();
    assert!(descriptors.is_empty(), "{descriptors:?}");
    let pids = started_pids(dir.path());
    assert_eq!(
        pids.len(),
        4,
        "the first start and 3 restarts, then no more: {pids:?}"
    );
    for pid in &pids {
        assert_reaped(*pid);
    }

    let crashy = server(&mcp, "crashy");
    assert_eq!(crashy["status"], "failed", "{crashy}");
    assert_eq!(crashy["connected"], false, "{crashy}");
    assert_eq!(crashy["restarts"], 3, "{crashy}");
    assert_eq!(crashy["tools_count"], 0, "{crashy}");
    let error = text(&crashy["error"]);
    assert!(
        error.starts_with("the server process exited during startup (") && error.contains('3'),
        "{crashy}"
    );
    assert_eq!(crashy["last_error"], crashy["error"], "{crashy}");
    assert!(crashy.get("stderr").is_none(), "{crashy}");
    let snapshot = mcp.status_snapshot();
    assert_eq!(snapshot["connected"], 0, "{snapshot}");
    assert_eq!(snapshot["failed"], 1, "{snapshot}");

    let diagnostics = mcp.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let line = &diagnostics[0];
    assert!(
        line.starts_with("mcpServers.crashy: the server process exited during startup ("),
        "{line}"
    );
    // It says when Ouro tries again and where what the server printed is, without quoting it.
    let stderr_file = dir.path().join("state").join("mcp").join("crashy.stderr");
    assert!(
        line.contains(
            ". Ouro restarted it 3 times and every start failed. The first turn after 60s tries it again, waiting longer after each failure, up to 1800s"
        ),
        "{line}"
    );
    assert!(
        line.ends_with(&format!(
            "; what it printed is in {}",
            stderr_file.display()
        )),
        "{line}"
    );
    assert!(!line.contains("cannot open its database"), "{line}");
    assert_eq!(crashy["retry_after_secs"], 60, "{crashy}");
    assert_eq!(
        crashy["stderr_file"],
        json!(stderr_file.display().to_string())
    );
    let printed = std::fs::read_to_string(&stderr_file).unwrap();
    assert!(
        printed.contains("mock: fatal: cannot open its database"),
        "{printed}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&stderr_file)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    // Nothing starts it again before its wait is over, and a call can't reach it.
    std::thread::sleep(Duration::from_millis(200));
    assert!(mcp.descriptors().is_empty());
    let refused = call(&mcp, "mcp__crashy__echo", "hello");
    assert!(refused.is_error, "{}", refused.content);
    let why = &refused.content;
    assert!(
        why.contains("the server process exited during startup (")
            && why.contains("tries it again")
            && why.contains(&stderr_file.display().to_string()),
        "{why}"
    );
    let unknown = call(&mcp, "mcp__nobody__echo", "hello").content;
    assert!(unknown.starts_with("unknown"), "{unknown}");
    assert_eq!(server(&mcp, "crashy")["restarts"], 3);
    assert_eq!(started_pids(dir.path()).len(), 4);
}

/// The turn refuses a tool it doesn't list before any executor sees the call.
#[test]
fn a_turn_that_calls_a_server_that_never_started_is_told_why_unless_it_is_a_guests() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("mock.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Helpful.").unwrap();
    let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
    let agent = json!({"name": "mock", "outward": lane, "inner": lane});
    std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
    // An experiment adds the outermost of the wrappers a turn's tools can have.
    std::fs::create_dir_all(root.join("experiments")).unwrap();
    let experiment = json!({"tool": "list_skills", "variants": {"b": {"description": "Skills."}}});
    std::fs::write(root.join("experiments/skills.json"), experiment.to_string()).unwrap();
    let entries = vec![mock_entry("crashy", dir.path(), CRASH_AT_STARTUP)];
    // Beside the daemon's own tools, where `with_tools` would replace them and their wrappers.
    let daemon = Daemon::open(&root)
        .unwrap()
        .with_extra_tools(Arc::new(mcp_tools(dir.path(), entries, quick_policy())));
    let answer = |trust: Trust| {
        let model = Arc::new(ScriptedModel::new(Box::new(|_, step| {
            Ok(if step == 0 {
                let call = ContentBlock::tool_use("c", "mcp__crashy__echo", json!({}));
                vec![
                    ModelEvent::Block(call),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            } else {
                vec![
                    ModelEvent::TextDelta("It's down.".into()),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            })
        })));
        let mut turn = TurnRequest::new(&format!("chat:{}", trust.as_str()), "Hello");
        turn.trust = trust;
        daemon.run_turn_arc(&turn, model.clone()).unwrap();
        format!("{:?}", model.requests()[1].messages)
    };

    let own = answer(Trust::Own);
    assert!(
        own.contains("`mcp__crashy__echo` did not run, because its MCP server hasn't started.")
            && own.contains("the server process exited during startup (")
            && own.contains("tries it again"),
        "{own}"
    );
    let guest = answer(Trust::Friend);
    assert!(
        guest.contains("denied: unknown tool `mcp__crashy__echo`")
            && !guest.contains("during startup"),
        "{guest}"
    );
}

#[test]
fn a_server_that_never_started_comes_up_on_a_later_turn_without_a_daemon_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("late", dir.path(), CRASH_UNTIL_FIFTH)],
        quick_boot_retry(),
    );
    let stderr_file = dir.path().join("state").join("mcp").join("late.stderr");

    // The first turn: a start and 3 restarts, all crashing.
    assert!(mcp.descriptors().is_empty());
    assert_eq!(started_pids(dir.path()).len(), 4);
    assert!(stderr_file.exists());
    let late = server(&mcp, "late");
    assert_eq!(late["status"], "failed", "{late}");
    assert!(late["retry_after_secs"].as_u64().unwrap() >= 1, "{late}");

    // A turn before the wait is over starts nothing.
    assert!(mcp.descriptors().is_empty());
    assert_eq!(started_pids(dir.path()).len(), 4);

    // The first turn after it starts the server once, and it serves.
    std::thread::sleep(BOOT_RETRY);
    let descriptors = mcp.descriptors();
    assert!(
        descriptors.iter().any(|d| d.name == "mcp__late__echo"),
        "{descriptors:?}"
    );
    assert_eq!(started_pids(dir.path()).len(), 5);
    let reply = call(&mcp, "mcp__late__echo", "hello");
    assert!(!reply.is_error, "{}", reply.content);
    assert_eq!(reply.content, "echo #5: hello");

    let up = server(&mcp, "late");
    assert_eq!(up["status"], "connected", "{up}");
    assert_eq!(up["restarts"], 4, "{up}");
    assert!(up.get("retry_after_secs").is_none(), "{up}");
    assert!(up.get("stderr_file").is_none(), "{up}");
    assert!(!stderr_file.exists(), "the old failure's output is gone");
    mcp.close();
}

#[test]
fn a_server_that_crashes_on_restart_is_capped_and_says_when_it_will_try_again() {
    let dir = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        dir.path(),
        vec![mock_entry("flaky", dir.path(), CRASH_ON_RESTART)],
        quick_policy(),
    );
    assert_eq!(
        call(&mcp, "mcp__flaky__echo", "one").content,
        "echo #1: one"
    );
    // Status calls it disconnected as soon as its output ends, and names the exit once the
    // process has finished exiting, a moment later.
    eventually("status to see the server exit", || {
        text(&server(&mcp, "flaky")["error"]).starts_with("the server process exited (")
    });

    for attempt in 1..=3 {
        let out = call(&mcp, "mcp__flaky__echo", "again");
        assert!(out.is_error, "{}", out.content);
        // Down first because the process exited after its call, then because restarting it failed.
        let why = if attempt == 1 {
            "the server process exited ("
        } else {
            "the server process exited during startup ("
        };
        assert!(
            out.content.starts_with(&format!(
                "`mcp__flaky__echo` did not run because the `flaky` MCP server is down: {why}"
            )),
            "attempt {attempt}: {}",
            out.content
        );
        assert!(
            out.content.contains(
                ". Ouro tried to restart it, and that failed: the server process exited during startup ("
            ),
            "{}",
            out.content
        );
        assert!(!out.content.contains("mock: fatal"), "{}", out.content);
        let next = if attempt < 3 {
            "The next call to one of its tools will try again."
        } else {
            "Ouro has restarted it 3 times in the last 60s, the most it allows; a call after "
        };
        assert!(
            out.content.contains(next),
            "attempt {attempt}: {}",
            out.content
        );
    }

    // Capped: the call says why and when, and starts nothing.
    let capped = call(&mcp, "mcp__flaky__echo", "again");
    assert!(capped.is_error, "{}", capped.content);
    assert!(
        capped.content.starts_with(
            "`mcp__flaky__echo` did not run because the `flaky` MCP server is down: the server process exited during startup ("
        ),
        "{}",
        capped.content
    );
    assert!(
        capped.content.contains(
            ". Ouro has restarted it 3 times in the last 60s, the most it allows; a call after "
        ) && capped.content.ends_with(" will restart it."),
        "{}",
        capped.content
    );
    let pids = started_pids(dir.path());
    assert_eq!(pids.len(), 4, "{pids:?}");
    for pid in &pids {
        assert_reaped(*pid);
    }

    let flaky = server(&mcp, "flaky");
    assert_eq!(flaky["status"], "failed", "{flaky}");
    assert_eq!(flaky["connected"], false, "{flaky}");
    assert_eq!(flaky["restarts"], 3, "{flaky}");
    let after = flaky["restart_after_secs"].as_u64().unwrap();
    assert!((1..=60).contains(&after), "{flaky}");
    assert!(
        text(&flaky["error"]).starts_with("the server process exited during startup ("),
        "{flaky}"
    );
    assert!(flaky.get("stderr").is_none(), "{flaky}");
    // Its tools stay listed: once the window allows, calling one restarts it.
    assert_eq!(flaky["tools_count"], 3, "{flaky}");
    assert!(
        mcp.descriptors()
            .iter()
            .any(|d| d.name == "mcp__flaky__echo")
    );
    let diagnostics = mcp.diagnostics();
    assert!(
        diagnostics.iter().any(|d| d
            .starts_with("mcpServers.flaky: down: the server process exited during startup (")
            && d.contains(
                ". Ouro has restarted it 3 times in the last 60s, the most it allows; a call after "
            )
            && !d.contains("mock: fatal")),
        "{diagnostics:?}"
    );
}

#[test]
fn a_call_the_server_died_during_runs_again_only_when_it_is_safe_to_repeat() {
    let root = tempfile::tempdir().unwrap();
    let reader = tempfile::tempdir().unwrap();
    let writer = tempfile::tempdir().unwrap();
    let mcp = mcp_tools(
        root.path(),
        vec![
            mock_entry("reader", reader.path(), DIE_MID_CALL),
            mock_entry("writer", writer.path(), DIE_MID_CALL),
        ],
        quick_policy(),
    );

    // `peek` is read-only, so running it again on the restarted server is safe.
    let peek = call(&mcp, "mcp__reader__peek", "look");
    assert!(!peek.is_error, "{}", peek.content);
    assert!(
        peek.content.starts_with(
            "peek #2: look\n\n[The `reader` MCP server stopped during this call: the server process exited ("
        ),
        "{}",
        peek.content
    );
    assert!(
        peek.content.ends_with(". Ouro restarted it and ran the call again, which is safe because `mcp__reader__peek` is marked read-only or idempotent. Anything it held in memory, such as open pages or sessions, is gone.]"),
        "{}",
        peek.content
    );
    assert_eq!(calls(reader.path()), ["1 peek", "2 peek"]);
    assert_eq!(server(&mcp, "reader")["restarts"], 1);

    // `poke` may have acted before the server died, so Ouro restarts the server but leaves
    // repeating the call to the caller.
    let poke = call(&mcp, "mcp__writer__poke", "change");
    assert!(poke.is_error, "{}", poke.content);
    assert!(
        poke.content.starts_with(
            "`mcp__writer__poke` may not have finished, because the `writer` MCP server stopped during the call: the server process exited ("
        ),
        "{}",
        poke.content
    );
    assert!(
        poke.content.ends_with(". Ouro restarted it and it is running again, but did not run the call again, because `mcp__writer__poke` is not marked read-only or idempotent. Check whether it took effect before you call it again."),
        "{}",
        poke.content
    );
    assert_eq!(calls(writer.path()), ["1 poke"]);
    let pids = started_pids(writer.path());
    assert_eq!(pids.len(), 2, "{pids:?}");
    assert_reaped(pids[0]);
    let restarted = server(&mcp, "writer");
    assert_eq!(restarted["connected"], true, "{restarted}");
    assert_eq!(restarted["restarts"], 1, "{restarted}");
    assert_eq!(restarted["pid"], json!(pids[1]), "{restarted}");

    let again = call(&mcp, "mcp__writer__poke", "change");
    assert_eq!(again.content, "poke #2: change");
    assert_eq!(calls(writer.path()), ["1 poke", "2 poke"]);
}

/// Each connected server that can say whether it is signed in is asked. One that can't answer is
/// not called signed out, and a tool of that name that isn't read-only is never called.
#[test]
fn servers_that_can_say_whether_they_are_signed_in_are_asked() {
    let dir = tempfile::tempdir().unwrap();
    let entries = [
        ("in", r#"auth:{"authenticated": true}"#),
        (
            "dated",
            r#"auth:{"authenticated": true, "signInEndsAt": "2027-01-15T08:00:00Z"}"#,
        ),
        (
            "endless",
            r#"auth:{"authenticated": true, "signInEndsAt": null}"#,
        ),
        ("out", r#"auth:{"authenticated": false}"#),
        ("odd", "auth:hello"),
        ("refused", "auth:401"),
        ("writes", "auth:writes"),
        ("plain", ""),
    ]
    .map(|(name, mode)| {
        let home = dir.path().join(name);
        std::fs::create_dir_all(&home).unwrap();
        mock_entry(name, &home, mode)
    });
    let mcp = mcp_tools(dir.path(), entries.to_vec(), quick_policy());
    assert_eq!(mcp.sign_ins(), json!({}), "nothing is started to be asked");
    mcp.ensure_connected();
    assert_eq!(
        mcp.sign_ins(),
        json!({
            "in": {"authenticated": true},
            "dated": {"authenticated": true, "ends_at": "2027-01-15T08:00:00Z"},
            "endless": {"authenticated": true, "ends_at": null},
            "out": {"authenticated": false},
            "odd": {"error": "`auth_status` didn't say"},
            "refused": {"error": "401"},
        })
    );
}
