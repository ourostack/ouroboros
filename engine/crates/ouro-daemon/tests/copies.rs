//! The same agent on two machines at once, each with its own bundle folder and store, sharing
//! only the bundle's git remote. Whatever starts, stops or sleeps, each piece of work is done
//! once while the copies can tell each other what they did. The last tests count what the people
//! and peers the copies answer see, in the cases where they get two answers too (engine README,
//! "One answer per message").

use ouro_arc::{ArcStore, ScheduledTask};
use ouro_core::redact::SecretRedactor;
use ouro_core::{
    CancelToken, Clock, ManualClock, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason,
};
use ouro_daemon::credentials::CredentialManager;
use ouro_daemon::hands::mcp_client::{McpClientTools, McpEntryTransport, McpServerEntry};
use ouro_daemon::heart::copies::{
    COPIES_ONE_MACHINE, COPIES_TOO_FEW, Copies, Here, Place, health, report, report_at,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, build_sense_host,
    ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_sense_host::host::{Copies as _, Host};
use ouro_sense_sdk::telemetry::NullSink;
use ouro_sense_sdk::transport::{Connection, Connector, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock, DeliveryReceipt, InboundParams, OutboundParams,
    RpcError, SenseClient, SenseHandler,
};
use sense_a2a::crypto::{
    A2AIdentity, BindingOptions, FriendsKind, SealedEnvelope, message_envelope, message_id,
    seal_envelope_as,
};
use sense_a2a::server::verify_and_build_inbound;
use sense_a2a::{MemorySeenLedger, SeenLedger};
use sense_teams::Hub;
use sense_teams::activity::Activity;
use sense_teams::inbound::build_inbound;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use zeroize::Zeroizing;

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const T0: u64 = 1_800_000_000_000;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Answers every turn in words of its own, as two real models never word one answer alike, and
/// remembers what each was asked.
struct Model {
    machine: &'static str,
    asked: Mutex<Vec<String>>,
    /// The next call on any copy hangs while this is set, and takes it.
    hang: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    tool: Arc<Mutex<Option<(&'static str, Value)>>>,
}

impl ModelExecutor for Model {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let asked = request.messages.last().map(|m| format!("{:?}", m.content));
        self.asked.lock().unwrap().push(asked.unwrap_or_default());
        let hang = self.hang.lock().unwrap().take();
        while hang.as_ref().is_some_and(|h| h.load(SeqCst)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some((tool, input)) = self.tool.lock().unwrap().take() {
            let call = ouro_core::ContentBlock::tool_use("call-1", tool, input);
            let events = [
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        }
        let machine = self.machine;
        let answer = SyntheticModel.complete(request, cancel)?;
        Ok(Box::new(answer.map(move |event| match event {
            Ok(ModelEvent::TextDelta(text)) => {
                Ok(ModelEvent::TextDelta(format!("{text} ({machine})")))
            }
            other => other,
        })))
    }
}

struct Phone {
    sent: Arc<Mutex<Vec<String>>>,
    chat: Chat,
    clock: Arc<ManualClock>,
}

/// When each message from the agent landed in the chat, whichever machine sent it.
type Chat = Arc<Mutex<Vec<u64>>>;

impl SenseHandler for Phone {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.sent.lock().unwrap().push(p.text);
        self.chat.lock().unwrap().push(self.clock.now_ms());
        Ok(DeliveryReceipt {
            external_message_id: "sent".into(),
            delivered_at: 1,
        })
    }
    fn answered(&self, _: &str, after_ms: u64) -> Result<bool, RpcError> {
        Ok(self.chat.lock().unwrap().iter().any(|at| *at > after_ms))
    }
}

struct Wire(Host);

impl Connector for Wire {
    fn connect(&self) -> std::io::Result<Connection> {
        let (client, host_end) = duplex();
        let host = self.0.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(client)
    }
}

struct World {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    chat: Chat,
    hang: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    /// The tool call the next model call on any copy makes; it takes it.
    tool: Arc<Mutex<Option<(&'static str, Value)>>>,
    /// Gives each copy [`mock_mcp_server`]'s tools, and calls to it this limit.
    mcp_limit: Option<Duration>,
    /// What the copies' schedulers still do.
    ticks: Mutex<Vec<JoinHandle<()>>>,
    vault: Option<(PathBuf, Vec<String>)>,
}

struct Copy {
    machine: &'static str,
    copies: Arc<Copies>,
    scheduler: Arc<BackgroundScheduler>,
    model: Arc<Model>,
    store: ArcStore,
    host: Host,
    sense: SenseClient,
    sent: Arc<Mutex<Vec<String>>>,
    daemon: Arc<Daemon>,
}

impl World {
    /// Two machines' bundles of one agent, with an hourly habit that has never run.
    fn new() -> Self {
        let world = Self {
            dir: tempfile::tempdir().unwrap(),
            clock: Arc::new(ManualClock::new(T0)),
            chat: Arc::default(),
            hang: Arc::default(),
            tool: Arc::default(),
            mcp_limit: None,
            ticks: Mutex::default(),
            vault: None,
        };
        std::fs::create_dir(world.dir.path().join("remote.git")).unwrap();
        git(
            &world.dir.path().join("remote.git"),
            &["init", "-q", "--bare"],
        );
        for machine in ["mini", "studio"] {
            world.bundle(machine);
        }
        world
    }

    fn root(&self, machine: &str) -> std::path::PathBuf {
        self.dir.path().join(machine).join("twin.ouro")
    }

    fn bundle(&self, machine: &str) {
        let root = self.root(machine);
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        let agent = json!({
            "name": "twin",
            "outward": {"provider": "synthetic", "model": "synthetic-outward"},
            "inner": {"provider": "synthetic", "model": "synthetic-inner"},
            "senses": {
                "imessage": {"enabled": true},
                "teams": {"enabled": true},
                "a2a": {"enabled": true},
            },
            "sync": {"enabled": true},
        });
        std::fs::write(root.join("agent.json"), agent.to_string()).unwrap();
        std::fs::write(root.join(".gitignore"), "state/\n").unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Kind.").unwrap();
        std::fs::write(
            root.join("habits/pulse.md"),
            "---\ntitle: Pulse\ninterval: 1h\nstatus: active\n---\nTake the pulse.\n",
        )
        .unwrap();
        let remote = self.dir.path().join("remote.git");
        // As a second copy is set up: with the first one's key.
        std::fs::create_dir(root.join("state")).unwrap();
        std::fs::write(
            root.join("state/copies.key"),
            format!("{}=", "A".repeat(43)),
        )
        .unwrap();
        git(&root, &["init", "-q"]);
        git(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
    }

    fn start(&self, machine: &'static str) -> Copy {
        self.start_as(machine, machine, &format!("host-{machine}"))
    }

    /// Where `machine`'s copy writes its notes, as machine `id` on host `host`.
    fn place(&self, machine: &str, id: &str, host: &str) -> Place {
        Place {
            bundle: self.root(machine),
            remote: "origin".into(),
            machine: id.into(),
            name: id.into(),
            host: host.into(),
            vault: self.vault.clone(),
        }
    }

    /// Starts the copy in `machine`'s bundle as machine `id` on host `on`.
    fn start_as(&self, machine: &'static str, id: &str, on: &str) -> Copy {
        let root = self.root(machine);
        let clock: Arc<dyn Clock> = self.clock.clone();
        let mut daemon = Daemon::open(&root).unwrap().with_clock(clock.clone());
        if let Some(limit) = self.mcp_limit {
            daemon = daemon.with_tools(Box::new(slow_mcp(&root, limit)));
        }
        let daemon = Arc::new(daemon);
        let model = Arc::new(Model {
            machine,
            asked: Mutex::default(),
            hang: Arc::clone(&self.hang),
            tool: Arc::clone(&self.tool),
        });
        let executor: Arc<dyn ModelExecutor> = model.clone();
        let host =
            build_sense_host(daemon.clone(), executor.clone(), LaneName::Outward, vec![]).unwrap();
        let (seen, asked) = (host.clone(), Arc::downgrade(&daemon));
        let place = self.place(machine, id, on);
        let store = daemon.arc_store().unwrap();
        let copies = Arc::new(Copies::new(
            place,
            store.clone(),
            clock,
            Box::new(move || {
                let on = seen.is_connected("imessage");
                let mut here = Here::of(&asked.upgrade().unwrap(), Some(&seen));
                here.senses = on.then(|| "imessage".to_string()).into_iter().collect();
                here
            }),
            daemon.telemetry_sink(),
        ));
        daemon.set_copies(copies.clone());
        host.set_copies(copies.clone());
        let sent = Arc::default();
        let (_, token) = ensure_sense_token(&root, "imessage").unwrap();
        let sense = SenseClient::start(
            ClientConfig::new("imessage", &token, Capabilities::default()),
            Arc::new(Wire(host.clone())),
            Arc::new(Phone {
                sent: Arc::clone(&sent),
                chat: Arc::clone(&self.chat),
                clock: self.clock.clone(),
            }),
            Arc::new(NullSink),
        );
        assert!(sense.wait_connected(Duration::from_secs(30)));
        Copy {
            machine,
            copies,
            scheduler: Arc::new(BackgroundScheduler::new(
                daemon.clone(),
                executor,
                SchedulerConfig::default(),
            )),
            model,
            store,
            host,
            sense,
            sent,
            daemon,
        }
    }

    /// Lets time pass for the copies that are up, each on a thread of its own as on its own
    /// machine.
    fn pass(&self, ms: u64, up: &[&Copy]) {
        // Long waits go a minute at a time: every step runs git for each copy.
        let step = if ms > 6 * MINUTE { MINUTE } else { 15 * SECOND };
        for _ in 0..ms.div_ceil(step) {
            self.clock.advance(step);
            std::thread::scope(|s| {
                for copy in up {
                    s.spawn(|| {
                        copy.copies.beat();
                        let report = copy.scheduler.tick();
                        assert!(report.errors.is_empty(), "{:?}", report.errors);
                        if step == MINUTE {
                            // A daemon says at once what it began; the next step is too late.
                            copy.copies.beat();
                        }
                    });
                }
            });
        }
    }

    /// Has the next model call, on whichever copy, hang until the answer is set to `false`.
    fn hang_next(&self) -> Arc<AtomicBool> {
        let hangs = Arc::new(AtomicBool::new(true));
        *self.hang.lock().unwrap() = Some(Arc::clone(&hangs));
        hangs
    }

    /// Lets both copies' notes go on while their schedulers work, for up to `steps` of 15 s, half
    /// a second each here. How long after the first run of `what` a second began, if one did.
    fn taken_over_after(&self, a: &Copy, b: &Copy, what: &str, steps: usize) -> Option<u64> {
        let mut began = None;
        let ticking = [a, b].map(|c| (c, Arc::new(AtomicBool::new(false))));
        // Counted from the first run.
        let mut left = steps;
        while left > 0 {
            self.clock.advance(15 * SECOND);
            for (copy, busy) in &ticking {
                copy.copies.beat();
                if !busy.swap(true, SeqCst) {
                    let (scheduler, busy) = (Arc::clone(&copy.scheduler), Arc::clone(busy));
                    self.ticks.lock().unwrap().push(std::thread::spawn(move || {
                        scheduler.tick();
                        busy.store(false, SeqCst);
                    }));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
            match total(&[a, b], what) {
                0 => {}
                1 => {
                    began.get_or_insert(self.clock.now_ms());
                    left -= 1;
                }
                _ => return began.map(|at| self.clock.now_ms() - at),
            }
        }
        None
    }

    /// Waits for the schedulers to end what they do.
    fn settled(&self) {
        for tick in std::mem::take(&mut *self.ticks.lock().unwrap()) {
            tick.join().unwrap();
        }
    }

    /// Like [`Self::pass`], slowly enough for the hosts' own threads to keep up.
    fn pass_for_chats_while_busy(&self, ms: u64, up: &[&Copy]) {
        for _ in 0..ms.div_ceil(30 * SECOND) {
            self.pass(30 * SECOND, up);
            std::thread::sleep(Duration::from_millis(2_200));
        }
    }

    /// The same, then until no copy is working on a chat.
    fn pass_for_chats(&self, ms: u64, up: &[&Copy]) {
        self.pass_for_chats_while_busy(ms, up);
        for copy in up {
            assert!(copy.host.wait_idle(Duration::from_secs(30)));
        }
    }

    fn message(&self, id: &str) -> InboundParams {
        InboundParams {
            idempotency_key: format!("bb:msg:{id}"),
            transport: "imessage".into(),
            conversation_id: "iMessage;-;+15550199".into(),
            thread_id: None,
            sender_external_id: "+15550199".into(),
            sent_at: self.clock.now_ms(),
            content_blocks: vec![ContentBlock::Text {
                text: format!("question {id}"),
            }],
            attachments: vec![],
            transport_meta: json!({}),
        }
    }
}

impl Copy {
    fn asked(&self, what: &str) -> usize {
        let asked = self.model.asked.lock().unwrap();
        asked.iter().filter(|a| a.contains(what)).count()
    }

    /// A reminder made on this copy.
    fn remind(&self, id: &str, at_ms: u64) {
        let task: ScheduledTask = serde_json::from_value(json!({
            "id": id, "title": id, "prompt": format!("remember {id}"),
            "schedule": ouro_arc::format_iso8601_utc(at_ms), "next_run_ms": at_ms,
            "last_run_ms": null, "enabled": true, "one_shot": true, "status": "active",
        }))
        .unwrap();
        self.store.create_scheduled_task(&task).unwrap();
    }

    fn hear(&self, message: InboundParams) {
        assert!(self.sense.send_inbound(&message).unwrap().accepted);
    }

    fn sent(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

fn total(copies: &[&Copy], what: &str) -> usize {
    copies.iter().map(|c| c.asked(what)).sum()
}

#[test]
fn copies_started_together_run_each_habit_and_task_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 3 * MINUTE);
    b.remind("post", T0 + 3 * MINUTE);
    w.pass(6 * MINUTE, &[&a, &b]);
    for once in ["Take the pulse", "remember bins", "remember post"] {
        assert_eq!(total(&[&a, &b], once), 1, "{once}");
    }
    w.pass(74 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "Take the pulse"), 2);
}

#[test]
fn a_copy_that_dies_loses_nothing_and_repeats_nothing_when_it_returns() {
    for (dies, stays) in [("mini", "studio"), ("studio", "mini")] {
        let w = World::new();
        let (gone, left) = (w.start(dies), w.start(stays));
        gone.remind("bins", T0 + 20 * MINUTE);
        w.pass(5 * MINUTE, &[&gone, &left]);
        assert_eq!(total(&[&gone, &left], "Take the pulse"), 1);
        drop(gone);
        w.pass(80 * MINUTE, &[&left]);
        assert_eq!(left.asked("remember bins"), 1, "{dies} died");
        assert!(left.asked("Take the pulse") >= 1, "{dies} died");

        let pulses = left.asked("Take the pulse");
        let back = w.start(dies);
        w.pass(10 * MINUTE, &[&back, &left]);
        assert_eq!(total(&[&back, &left], "remember bins"), 1);
        assert_eq!(total(&[&back, &left], "Take the pulse"), pulses);
        let task = back.store.get_scheduled_task("bins").unwrap().unwrap();
        assert_eq!(task.body.status, "completed");
    }
}

#[test]
fn copies_that_slept_and_wake_together_run_what_fell_due_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    w.clock.advance(8 * 60 * MINUTE);
    w.pass(6 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "Take the pulse"), 2);
}

#[test]
fn a_message_both_copies_hear_is_answered_once_whichever_is_up() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    for c in [&a, &b] {
        c.hear(w.message("one"));
        c.hear(w.message("two"));
    }
    w.pass_for_chats(3 * MINUTE, &[&a, &b]);
    for asked in ["question one", "question two"] {
        assert_eq!(total(&[&a, &b], asked), 1, "{asked}");
    }
    // The second may join the first one's turn, which then answers both.
    assert!((1..=2).contains(&(a.sent() + b.sent())));
    // Each hears alone what the other, being down, never does.
    for (up, id) in [(&a, "three"), (&b, "four")] {
        up.hear(w.message(id));
        w.pass_for_chats(6 * MINUTE, &[up]);
        assert_eq!(up.asked(&format!("question {id}")), 1, "{}", up.machine);
    }
    // A copy that hears it late, back from sleep, finds it answered.
    let sent = b.sent();
    b.hear(w.message("three"));
    w.pass_for_chats(4 * MINUTE, &[&b, &a]);
    assert_eq!((b.asked("question three"), b.sent()), (0, sent));
}

#[test]
fn a_run_whose_trail_stands_still_is_taken_over_though_its_copy_beats_on() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    a.remind("bins", w.clock.now_ms() + 2 * MINUTE);
    w.pass(MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    let took = w.taken_over_after(&a, &b, "remember bins", 60);
    hangs.store(false, SeqCst);
    let took = took.expect("the other copy ran it");
    assert!((3 * MINUTE..=4 * MINUTE).contains(&took), "{took}");
    w.settled();
    assert_eq!((a.asked("remember bins"), b.asked("remember bins")), (1, 1));
}

/// Says nothing until [`go`].
#[cfg(unix)]
const UNTIL_GO: &str = "while [ ! -e go ]; do sleep 0.2; done; echo built";

fn go(w: &World) {
    for machine in ["mini", "studio"] {
        std::fs::write(w.root(machine).join("go"), "").unwrap();
    }
}

/// Two copies, one of them inside a task whose shell command runs `script` with a limit of
/// `limit`.
#[cfg(unix)]
fn in_a_shell_call(script: &str, limit: u64) -> (World, Copy, Copy) {
    let call = json!({"command": script, "timeout_ms": limit});
    in_a_call(World::new(), "shell", call)
}

/// The same, inside a call to an MCP server.
fn in_an_mcp_call(tool: &'static str, limit: u64) -> (World, Copy, Copy) {
    let mut w = World::new();
    w.mcp_limit = Some(Duration::from_millis(limit));
    in_a_call(w, tool, json!({}))
}

fn in_a_call(w: World, tool: &'static str, input: Value) -> (World, Copy, Copy) {
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    a.remind("bins", w.clock.now_ms() + 2 * MINUTE);
    w.pass(MINUTE, &[&a, &b]);
    *w.tool.lock().unwrap() = Some((tool, input));
    (w, a, b)
}

#[test]
#[cfg(unix)]
fn a_tool_that_says_nothing_for_five_minutes_is_left_to_finish() {
    let (w, a, b) = in_a_shell_call(UNTIL_GO, 10 * MINUTE);
    assert_eq!(w.taken_over_after(&a, &b, "remember bins", 20), None);
    assert_eq!(total(&[&a, &b], "built"), 0, "the command still runs");
    go(&w);
    w.settled();
    w.pass(5 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "remember bins"), 1);
    assert_eq!(total(&[&a, &b], "built"), 1);
}

#[test]
#[cfg(unix)]
fn a_silent_tool_past_its_own_limit_is_taken_over_however_often_its_copy_speaks() {
    // 4 minutes pass in seconds for the copies here, so the command overstays them.
    let (w, a, b) = in_a_shell_call(UNTIL_GO, 4 * MINUTE);
    let took = w.taken_over_after(&a, &b, "remember bins", 60);
    let took = took.expect("the other copy ran it");
    go(&w);
    w.settled();
    assert!((7 * MINUTE..=8 * MINUTE).contains(&took), "{took}");
}

#[test]
#[cfg(unix)]
fn a_tool_whose_output_grows_is_left_to_finish_past_its_limit() {
    let script = "while [ ! -e go ]; do echo .; sleep 0.2; done";
    let (w, a, b) = in_a_shell_call(script, MINUTE);
    assert_eq!(w.taken_over_after(&a, &b, "remember bins", 32), None);
    go(&w);
    w.settled();
}

/// Re-entered by the tests below: an MCP server whose tools answer once there is a `go` file, one
/// of them saying meanwhile that it gets on.
#[test]
#[ignore = "child-process helper"]
fn mock_mcp_server() {
    use std::io::BufRead as _;
    println!();
    let go = PathBuf::from(std::env::var("MOCK_GO").unwrap());
    for line in std::io::stdin().lock().lines() {
        let asked: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let (id, params) = (&asked["id"], &asked["params"]);
        let tool = |name| json!({"name": name, "inputSchema": {"type": "object"}});
        let result = match asked["method"].as_str().unwrap() {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "slow", "version": "1"},
            }),
            "tools/list" => json!({"tools": [tool("silent"), tool("telling")]}),
            "tools/call" => {
                while !go.exists() {
                    if params["name"] == "telling" {
                        let told = json!({"progressToken": params["_meta"]["progressToken"],
                            "progress": 1});
                        println!(
                            "{}",
                            json!({"jsonrpc": "2.0", "method": "notifications/progress",
                                "params": told})
                        );
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                json!({"content": [{"type": "text", "text": "browsed"}]})
            }
            _ => continue,
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }
}

fn slow_mcp(root: &Path, limit: Duration) -> McpClientTools {
    let args = [
        "--ignored",
        "--exact",
        "copies::mock_mcp_server",
        "--nocapture",
    ];
    let go = root.join("go").to_string_lossy().into_owned();
    let server = McpServerEntry {
        name: "slow".into(),
        transport: McpEntryTransport::Stdio {
            command: std::env::current_exe().unwrap().to_string_lossy().into(),
            args: args.map(String::from).to_vec(),
            env: vec![("MOCK_GO".into(), go)],
            cwd: None,
        },
        require_approval: false,
        sampling: false,
    };
    let redactor = Arc::new(SecretRedactor::new());
    let credentials = Arc::new(CredentialManager::new("twin", Arc::clone(&redactor)));
    McpClientTools::from_entries(root, vec![server], Vec::new(), credentials, redactor)
        .with_timeout(limit)
}

#[test]
fn an_mcp_call_that_says_nothing_for_five_minutes_is_left_to_finish() {
    let (w, a, b) = in_an_mcp_call("mcp__slow__silent", 10 * MINUTE);
    assert_eq!(w.taken_over_after(&a, &b, "remember bins", 20), None);
    assert_eq!(total(&[&a, &b], "browsed"), 0, "the call still runs");
    go(&w);
    w.settled();
    w.pass(5 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "remember bins"), 1);
    assert_eq!(total(&[&a, &b], "browsed"), 1);
}

#[test]
fn an_mcp_call_that_tells_its_progress_is_left_to_finish_past_its_limit() {
    // 1 minute passes in seconds for the copies here, so the call overstays it.
    let (w, a, b) = in_an_mcp_call("mcp__slow__telling", MINUTE);
    assert_eq!(w.taken_over_after(&a, &b, "remember bins", 32), None);
    go(&w);
    w.settled();
}

#[test]
fn a_slow_answer_whose_trail_grows_is_worked_on_and_sent_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    // A minute and a half, twice what the next copy waits.
    for _ in 0..6 {
        w.pass(15 * SECOND, &[&a, &b]);
        std::thread::sleep(Duration::from_millis(2_200));
    }
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 0);
    hangs.store(false, SeqCst);
    w.pass_for_chats(3 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn an_answer_that_hangs_is_given_by_the_other_copy_and_sent_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    for _ in 0..12 {
        w.pass(30 * SECOND, &[&a, &b]);
        std::thread::sleep(Duration::from_millis(2_200));
    }
    assert_eq!((a.asked("question one"), b.asked("question one")), (1, 1));
    assert_eq!(a.sent() + b.sent(), 1);
    hangs.store(false, SeqCst);
    w.pass_for_chats(MINUTE, &[&a, &b]);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn a_good_morning_sent_meanwhile_does_not_swallow_the_answer() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    std::thread::sleep(Duration::from_millis(500));
    // A habit on one of the copies writes to the same chat.
    w.chat.lock().unwrap().push(w.clock.now_ms() + 1);
    w.pass_for_chats_while_busy(MINUTE, &[&a, &b]);
    hangs.store(false, SeqCst);
    w.pass_for_chats(4 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "question one"), 1);
    assert_eq!(a.sent() + b.sent(), 1);
}

#[test]
fn a_task_cancelled_on_one_copy_runs_on_none() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 8 * MINUTE);
    w.pass(5 * MINUTE, &[&a, &b]);
    b.store.cancel_scheduled_task("bins").unwrap();
    w.pass(8 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "remember bins"), 0);
}

#[test]
fn a_copy_on_its_own_answers_at_once_and_knows_the_others_by_their_notes() {
    let w = World::new();
    let a = w.start("mini");
    w.pass(3 * MINUTE, &[&a]);
    assert!(a.copies.alone());
    a.hear(w.message("one"));
    assert!(a.host.wait_idle(Duration::from_secs(30)));
    assert_eq!((a.asked("question one"), a.sent()), (1, 1));

    // Without its remote it still answers.
    std::fs::rename(w.dir.path().join("remote.git"), w.dir.path().join("away")).unwrap();
    w.pass(5 * MINUTE, &[&a]);
    a.hear(w.message("two"));
    w.pass_for_chats(MINUTE, &[&a]);
    assert_eq!(a.asked("question two"), 1);
}

#[test]
fn a_note_on_the_remote_shows_no_chat_or_prompt_and_a_wrong_key_shows_in_doctor() {
    let w = World::new();
    std::fs::remove_file(w.root("studio").join("state/copies.key")).unwrap();
    // A remote may refuse commits from any other address than the bundle's own.
    git(&w.root("mini"), &["config", "user.email", "twin@work"]);
    git(&w.root("studio"), &["config", "user.email", "twin@work"]);
    let (a, b) = (w.start("mini"), w.start("studio"));
    a.remind("bins", T0 + 60 * MINUTE);
    a.hear(w.message("one"));
    w.pass(2 * MINUTE, &[&a, &b]);
    let out = Command::new("git")
        .arg("-C")
        .arg(w.dir.path().join("remote.git"))
        .args(["log", "--all", "--format=%ae %ce%n%B"])
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.len() > 100);
    assert!(said.contains("twin@work twin@work") && !said.contains("localhost"));
    for private in ["15550199", "bins", "imessage", "mini"] {
        assert!(!said.contains(private), "{private}");
    }
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let seen = report(&w.root("mini"), now);
    let seen = seen.as_array().unwrap();
    assert!(
        seen.iter()
            .any(|c| c["machine"] == "studio" && c["unreadable"] == true)
    );
}

#[test]
fn doctor_hears_of_the_copies_and_a_clean_stop() {
    let w = World::new();
    assert_eq!(
        report(&w.root("mini"), T0),
        json!([]),
        "no notes kept here yet"
    );
    let (a, b) = (w.start("mini"), w.start("studio"));
    // Real beats this time, for the last note.
    let (beat_a, beat_b) = (a.copies.start(), b.copies.start());
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while a.copies.alone()
        || report(&w.root("mini"), T0)
            .as_array()
            .is_none_or(Vec::is_empty)
    {
        assert!(std::time::Instant::now() < until);
        a.copies.beat();
    }
    drop(beat_b);
    a.copies.beat();
    drop(beat_a);
    let said = report(&w.root("mini"), w.clock.now_ms());
    let studio = said.as_array().unwrap().iter();
    let studio = studio.clone().find(|c| c["name"] == "studio").unwrap();
    assert_eq!(
        (&studio["stopped"], &studio["alive"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(studio["senses"], json!(["imessage"]));
}

/// Copies on one machine go down together, and two that share a machine id share one note, so
/// neither pair is the two machines doctor wants.
#[test]
fn doctor_counts_one_machine_once_whatever_its_copies_are_called() {
    for (studio_id, studio_host, problem, live) in [
        ("studio", "host-mini", COPIES_ONE_MACHINE, 2),
        ("mini", "host-studio", COPIES_TOO_FEW, 1),
    ] {
        let w = World::new();
        let a = w.start_as("mini", "mini", "host-mini");
        let b = w.start_as("studio", studio_id, studio_host);
        w.pass(3 * MINUTE, &[&a, &b]);
        let seen = report_at(&w.place("mini", "mini", "host-mini"), w.clock.now_ms());
        let verdict = health(&seen);
        assert_eq!(verdict.problem, Some(problem), "{seen}");
        assert_eq!(
            (verdict.live.len(), verdict.hosts.len()),
            (live, 1),
            "{seen}"
        );
    }
}

#[test]
fn a_run_cut_off_here_and_finished_by_another_copy_is_not_gone_on_with() {
    let w = World::new();
    let b = w.start("studio");
    w.pass(5 * MINUTE, &[&b]);
    let since = w.clock.now_ms() - 10 * MINUTE;
    let runs = b.store.recent_turns(since, 9).unwrap();
    let ran = runs.iter().find(|t| t.chat == "habit:pulse").unwrap();

    // The other machine died in the middle of that run.
    let a = w.start("mini");
    let payload = json!({"session": "habit:pulse", "message": "Take the pulse."});
    let event = ouro_arc::InboundEvent {
        transport: "scheduler",
        idempotency_key: &ran.key,
        payload: &payload,
    };
    a.store.record_inbound(&event, T0).unwrap();
    a.store.begin_turn(&ran.key, 5, T0).unwrap();
    a.store.recover_incomplete(5).unwrap();
    let cut_off = || a.store.cut_off_turns("habit:pulse").unwrap();
    // A newer one of its own doesn't hide it.
    let newer = format!("habit:pulse:{}", w.clock.now_ms());
    cut_off_in(&a.store, "habit:pulse", &newer, w.clock.now_ms());
    assert_eq!(cut_off().len(), 2);

    w.pass(MINUTE, &[&a, &b]);
    assert!(cut_off().iter().all(|(key, _)| *key != ran.key));
}

/// A made-up agent's vault, and an `ouro` that treats it as `ouro vault copies-key` does.
#[cfg(unix)]
fn vault(w: &World) -> (PathBuf, Vec<String>) {
    let script = r#"
cd "$0" && [ ! -e locked ] || exit 1
echo asked >> asked
[ -e vault ] || cat "$1/state/copies.key" > vault 2>/dev/null || head -c 32 /dev/urandom | base64 > vault
cat vault > "$1/state/copies.key""#;
    let dir = w.dir.path().join("vault");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.to_str().unwrap().to_string();
    ("sh".into(), vec!["-c".into(), script.into(), dir])
}

/// Starts `machine` with its bundle as the vault command's last word.
#[cfg(unix)]
fn start_with_vault(w: &mut World, machine: &'static str) -> Copy {
    let (sh, mut args) = vault(w);
    args.push(w.root(machine).to_str().unwrap().into());
    w.vault = Some((sh, args));
    w.start(machine)
}

#[test]
#[cfg(unix)]
fn a_new_copy_gets_the_key_from_the_vault_before_it_does_anything() {
    let mut w = World::new();
    for machine in ["mini", "studio"] {
        std::fs::remove_file(w.root(machine).join("state/copies.key")).unwrap();
    }
    let a = start_with_vault(&mut w, "mini");
    w.pass(4 * MINUTE, &[&a]);
    assert_eq!(total(&[&a], "Take the pulse"), 1);
    let b = start_with_vault(&mut w, "studio");
    w.pass(10 * MINUTE, &[&a, &b]);
    assert_eq!(total(&[&a, &b], "Take the pulse"), 1);
    assert!(!a.copies.alone() && !b.copies.alone());
    let asked = std::fs::read_to_string(w.dir.path().join("vault/asked")).unwrap();
    assert_eq!(asked.lines().count(), 2, "once for each start");
}

#[test]
#[cfg(unix)]
fn a_vault_out_of_reach_at_first_is_asked_again_and_its_key_wins() {
    let mut w = World::new();
    // Notes are dated by git, so this test runs at the real time.
    w.clock = Arc::new(ManualClock::new(
        std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64,
    ));
    let own = format!("{}=", "B".repeat(43));
    std::fs::write(w.root("studio").join("state/copies.key"), own).unwrap();
    let a = start_with_vault(&mut w, "mini");
    w.pass(2 * MINUTE, &[&a]);
    let locked = w.dir.path().join("vault/locked");
    std::fs::write(&locked, "").unwrap();
    let b = start_with_vault(&mut w, "studio");
    w.pass(2 * MINUTE, &[&a, &b]);
    assert!(b.copies.alone(), "it can't read the other's note");
    std::fs::remove_file(&locked).unwrap();
    w.pass(17 * MINUTE, &[&a, &b]);
    assert!(!a.copies.alone() && !b.copies.alone());
}

#[test]
fn a_copy_back_within_a_minute_leaves_the_run_it_was_cut_off_in_to_the_one_that_finished_it() {
    for (dies, stays) in [("mini", "studio"), ("studio", "mini")] {
        let w = World::new();
        let (gone, left) = (w.start(dies), w.start(stays));
        let due = T0 + 6 * MINUTE;
        gone.remind("bins", due);
        w.pass(5 * MINUTE, &[&gone, &left]);

        // It dies just after it began the reminder.
        let store = gone.store.clone();
        drop(gone);
        store
            .claim_due_scheduled_task(due, "cut-off", false, &[])
            .unwrap()
            .unwrap();
        let run = format!("scheduled:bins:{due}");
        let event = ouro_arc::InboundEvent {
            transport: "scheduler",
            idempotency_key: &run,
            payload: &json!({"session": "scheduled:bins", "message": "remember bins"}),
        };
        store.record_inbound(&event, due).unwrap();
        store.begin_turn(&run, 5, due).unwrap();
        store.recover_incomplete(5).unwrap();
        while left.asked("remember bins") == 0 {
            assert!(w.clock.now_ms() < due + 10 * MINUTE, "{dies} died");
            w.pass(15 * SECOND, &[&left]);
        }

        // Back at once, its scheduler looks for work before it has read a note.
        let back = w.start(dies);
        back.scheduler.tick();
        assert_eq!(back.asked("remember bins"), 0, "{dies} died");
        w.pass(5 * MINUTE, &[&back, &left]);
        assert_eq!(total(&[&back, &left], "remember bins"), 1, "{dies} died");
        let turn = back.store.turn_attempt(&run).unwrap().unwrap();
        assert_eq!(turn.status, ouro_arc::TurnStatus::Completed);
    }
}

/// Leaves `store` as a daemon does that a restart cut off in the run `key` of `session`.
fn cut_off_in(store: &ArcStore, session: &str, key: &str, at_ms: u64) {
    let event = ouro_arc::InboundEvent {
        transport: "scheduler",
        idempotency_key: key,
        payload: &json!({"session": session, "message": "go on"}),
    };
    store.record_inbound(&event, at_ms).unwrap();
    store.begin_turn(key, 5, at_ms).unwrap();
    store.recover_incomplete(5).unwrap();
}

#[test]
fn a_cut_off_run_the_notes_no_longer_reach_is_given_up_and_the_next_one_runs() {
    // It was down for long, or next to a copy with much to do.
    for (down, others) in [(26 * 60 * MINUTE, 0), (3 * 60 * MINUTE, 300)] {
        let w = World::new();
        let (gone, left) = (w.start("mini"), w.start("studio"));
        w.pass(5 * MINUTE, &[&gone, &left]);
        let cut = w.clock.now_ms();
        let run = format!("habit:pulse:{cut}");
        cut_off_in(&gone.store, "habit:pulse", &run, cut);
        drop(gone);

        w.clock.advance(down);
        for n in 0..others {
            let key = format!("chat:{n}");
            cut_off_in(&left.store, "chat", &key, w.clock.now_ms());
        }
        w.pass(5 * MINUTE, &[&left]);
        let back = w.start("mini");
        w.pass(5 * MINUTE, &[&back, &left]);
        drop(left);
        w.clock.advance(60 * MINUTE);
        // A copy on its own publishes every 15 minutes.
        w.pass(20 * MINUTE, &[&back]);

        let turn = back.store.turn_attempt(&run).unwrap().unwrap();
        assert_eq!(turn.status, ouro_arc::TurnStatus::Abandoned, "{others}");
        assert!(turn.last_error.unwrap().contains("given up"));
        assert_eq!(
            back.asked("Take the pulse"),
            1,
            "{others}: the next one ran"
        );
        let doctor = ouro_daemon::heart::copies::report(&w.root("mini"), w.clock.now_ms());
        let here = doctor
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "mini");
        assert_eq!(
            here.unwrap()["given_up"],
            json!([{"what": "habit:pulse", "due": ouro_arc::format_iso8601_utc(cut)}])
        );
    }
}

#[test]
fn a_recurring_task_cut_off_long_ago_waits_for_its_next_time() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(5 * MINUTE, &[&a, &b]);
    drop(b);
    // The other copy never heard of this task, so its account of it can't move it on.
    let cut = w.clock.now_ms();
    let task: ScheduledTask = serde_json::from_value(json!({
        "id": "water", "title": "water", "prompt": "remember water", "schedule": "1h",
        "next_run_ms": cut, "last_run_ms": null, "enabled": true, "one_shot": false,
        "status": "active",
    }))
    .unwrap();
    a.store.create_scheduled_task(&task).unwrap();
    let run = format!("scheduled:water:{cut}");
    cut_off_in(&a.store, "scheduled:water", &run, cut);
    w.clock.advance(26 * 60 * MINUTE);
    w.pass(10 * MINUTE, &[&a]);
    let turn = a.store.turn_attempt(&run).unwrap().unwrap();
    assert_eq!(turn.status, ouro_arc::TurnStatus::Abandoned);
    assert_eq!(a.asked("remember water"), 0);
    w.clock.advance(60 * MINUTE);
    w.pass(5 * MINUTE, &[&a]);
    assert_eq!(a.asked("remember water"), 1);
}

#[test]
fn a_copy_that_acts_without_the_remote_logs_it_once_each_time() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let (remote, away) = (w.dir.path().join("remote.git"), w.dir.path().join("away"));
    for times in 1..=2 {
        std::fs::rename(&remote, &away).unwrap();
        w.pass(6 * MINUTE, &[&a, &b]);
        for copy in [&a, &b] {
            let mut said = copy.daemon.telemetry();
            said.retain(|e| e.name == "acting_without_remote");
            assert_eq!(said.len(), times, "{}", copy.machine);
            let age = said[times - 1].attrs["notes_age_s"].as_u64().unwrap();
            assert!((180..300).contains(&age), "{age}");
        }
        std::fs::rename(&away, &remote).unwrap();
        w.pass(3 * MINUTE, &[&a, &b]);
    }
}

#[test]
fn every_old_cut_off_run_is_given_up_at_once_though_a_recent_one_waits() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    let cut_off = |at_ms: u64| {
        let run = format!("habit:pulse:{at_ms}");
        cut_off_in(&a.store, "habit:pulse", &run, at_ms);
        run
    };
    let mut old = [0, 60, 120].map(|m| cut_off(T0 + m * MINUTE)).to_vec();
    w.clock.advance(30 * 60 * MINUTE);
    let recent = cut_off(w.clock.now_ms());

    let mut given_up = a.copies.give_up_old_runs("habit:pulse").unwrap();
    given_up.sort();
    old.sort();
    assert_eq!(given_up, old);
    let left = a.store.cut_off_turns("habit:pulse").unwrap();
    assert_eq!(left, [(recent, w.clock.now_ms())]);
}

/// One message from the agent, as the one it reached saw it.
#[derive(Debug, Clone)]
struct Reply {
    /// The machine whose copy sent it.
    by: &'static str,
    /// The chat it landed in.
    chat: String,
    /// Who it came from, as far as its receiver can tell: the bot in Teams, the signer's DID
    /// over A2A.
    from: String,
    at_ms: u64,
}

/// The machines that sent `replies`, in order.
fn by(replies: &[Reply]) -> Vec<&'static str> {
    replies.iter().map(|r| r.by).collect()
}

/// The bot Teams shows every message from the agent under: each copy's sense-teams posts with
/// the bot's app id.
const BOT: &str = "28:twin-bot";

/// Where the peer reaches the agent.
const ORIGIN: &str = "https://twin.example";

/// A copy's sense-teams, as the person in the chat sees it: each message it posts shows up.
struct Teams {
    machine: &'static str,
    chat: Arc<Mutex<Vec<Reply>>>,
    clock: Arc<ManualClock>,
}

impl SenseHandler for Teams {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let at_ms = self.clock.now_ms();
        self.chat.lock().unwrap().push(Reply {
            by: self.machine,
            chat: p.conversation_id,
            from: BOT.into(),
            at_ms,
        });
        Ok(DeliveryReceipt {
            external_message_id: p.idempotency_key,
            delivered_at: at_ms,
        })
    }
}

/// The agent's peer over A2A. It opens each answer as sense-a2a's server does, and refuses one
/// it has taken before.
struct Peer {
    key: A2AIdentity,
    seen: MemorySeenLedger,
    took: Mutex<Vec<Reply>>,
    /// Who sent each answer it refused, and why.
    refused: Mutex<Vec<(&'static str, &'static str)>>,
}

impl Peer {
    fn take(&self, by: &'static str, sealed: &SealedEnvelope, now: u64) {
        let opts = BindingOptions::default();
        match verify_and_build_inbound(sealed, &self.key, &self.seen, &opts, now, ORIGIN) {
            Ok((answer, seen_key)) => {
                self.seen.mark_seen(&seen_key, now);
                self.took.lock().unwrap().push(Reply {
                    by,
                    chat: answer.conversation_id,
                    from: answer.sender_external_id,
                    at_ms: now,
                });
            }
            Err((_, why)) => self.refused.lock().unwrap().push((by, why)),
        }
    }
}

/// A copy's sense-a2a: it seals each answer with the key it holds, under the id sense-a2a gives
/// it, and posts it to the peer.
struct A2a {
    machine: &'static str,
    key: A2AIdentity,
    peer: Arc<Peer>,
    clock: Arc<ManualClock>,
}

impl SenseHandler for A2a {
    fn outbound(&self, p: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let now = self.clock.now_ms();
        let to = &self.peer.key;
        let id = message_id(&self.key.did, &to.did, &p.idempotency_key, &p.text);
        let plain = message_envelope(&self.key.did, &p.text, now);
        let kind = FriendsKind::Message;
        let sealed = seal_envelope_as(&plain, kind, &self.key, &to.did, &to.x25519_public, &id)
            .map_err(|e| RpcError::new(ouro_sense_sdk::code::INTERNAL_ERROR, e))?;
        self.peer.take(self.machine, &sealed, now);
        Ok(DeliveryReceipt {
            external_message_id: format!("direct:{}", p.idempotency_key),
            delivered_at: now,
        })
    }
}

/// Teams and A2A on each copy, with the person in Teams and the peer they reach.
struct Reach {
    /// What the person sees in Teams, every chat together.
    teams: Arc<Mutex<Vec<Reply>>>,
    peer: Arc<Peer>,
    /// The agent's A2A key, copied to every machine.
    agent: A2AIdentity,
    /// Each machine's sense-teams and sense-a2a, and what that sense-a2a has taken: each keeps
    /// its own ledger.
    senses: HashMap<&'static str, (SenseClient, SenseClient, MemorySeenLedger)>,
}

impl World {
    /// Teams and A2A on each of `copies`, every one holding the agent's A2A key.
    fn reach(&self, copies: &[&Copy]) -> Reach {
        let agent = A2AIdentity::from_seed(Zeroizing::new([7; 32]));
        let peer = Arc::new(Peer {
            key: A2AIdentity::from_seed(Zeroizing::new([9; 32])),
            seen: MemorySeenLedger::default(),
            took: Mutex::default(),
            refused: Mutex::default(),
        });
        let teams: Arc<Mutex<Vec<Reply>>> = Arc::default();
        let mut senses = HashMap::new();
        for copy in copies {
            let posts = Teams {
                machine: copy.machine,
                chat: Arc::clone(&teams),
                clock: self.clock.clone(),
            };
            let seals = A2a {
                machine: copy.machine,
                key: agent.clone(),
                peer: Arc::clone(&peer),
                clock: self.clock.clone(),
            };
            let both = (
                self.connect(copy, "teams", Arc::new(posts)),
                self.connect(copy, "a2a", Arc::new(seals)),
                MemorySeenLedger::default(),
            );
            senses.insert(copy.machine, both);
        }
        Reach {
            teams,
            peer,
            agent,
            senses,
        }
    }

    /// Connects `copy`'s sense `id`, run by `handler`.
    fn connect(&self, copy: &Copy, id: &str, handler: Arc<dyn SenseHandler>) -> SenseClient {
        let (_, token) = ensure_sense_token(&self.root(copy.machine), id).unwrap();
        let sense = SenseClient::start(
            ClientConfig::new(id, &token, Capabilities::default()),
            Arc::new(Wire(copy.host.clone())),
            handler,
            Arc::new(NullSink),
        );
        assert!(sense.wait_connected(Duration::from_secs(30)), "{id}");
        sense
    }
}

impl Reach {
    /// Has Bot Framework post `message` to `copy`'s sense-teams, and returns the id sense-teams
    /// gives it.
    fn teams_to(&self, copy: &Copy, message: &Activity, now: u64) -> String {
        let inbound = build_inbound(message, &Hub::new(), now, vec![], vec![]).unwrap();
        assert!(
            self.senses[copy.machine]
                .0
                .send_inbound(&inbound)
                .unwrap()
                .accepted
        );
        inbound.idempotency_key
    }

    /// Has the peer post `sealed` to `copy`'s sense-a2a, which opens it with the agent's key and
    /// checks it against its own ledger, and returns the id it gives it.
    fn a2a_to(&self, copy: &Copy, sealed: &SealedEnvelope, now: u64) -> String {
        let (_, sense, seen) = &self.senses[copy.machine];
        let opts = BindingOptions::default();
        let opened = verify_and_build_inbound(sealed, &self.agent, seen, &opts, now, ORIGIN);
        let (inbound, seen_key) = opened.unwrap();
        seen.mark_seen(&seen_key, now);
        assert!(sense.send_inbound(&inbound).unwrap().accepted);
        inbound.idempotency_key
    }

    /// The peer's message `text`, sealed to the agent as its sense-a2a seals one.
    fn peer_message(&self, text: &str, now: u64) -> SealedEnvelope {
        let (peer, to) = (&self.peer.key, &self.agent);
        let id = message_id(&peer.did, &to.did, text, text);
        let plain = message_envelope(&peer.did, text, now);
        let kind = FriendsKind::Message;
        seal_envelope_as(&plain, kind, peer, &to.did, &to.x25519_public, &id).unwrap()
    }

    /// What the person has seen in Teams.
    fn teams(&self) -> Vec<Reply> {
        self.teams.lock().unwrap().clone()
    }

    /// The answers the peer took, and those it refused.
    fn peer(&self) -> (Vec<Reply>, Vec<(&'static str, &'static str)>) {
        let took = self.peer.took.lock().unwrap().clone();
        (took, self.peer.refused.lock().unwrap().clone())
    }
}

/// Ari's message `id` in his own Teams chat with the agent, as Bot Framework posts it.
fn teams_message(id: &str) -> Activity {
    serde_json::from_value(json!({
        "type": "message",
        "id": id,
        "serviceUrl": "https://smba.trafficmanager.net/amer/",
        "from": {"id": "29:1-ari", "aadObjectId": "aad-ari", "name": "Ari"},
        "recipient": {"id": BOT, "name": "twin"},
        "conversation": {"id": format!("a:1-chat-{id}"), "conversationType": "personal"},
        "text": format!("question {id}"),
    }))
    .unwrap()
}

/// The turn `copy` ran for the message its sense gave the id `id`, if it ran one.
fn turn_for(copy: &Copy, id: &str) -> Option<String> {
    let turns = copy.store.recent_turns(T0, 50).unwrap();
    turns
        .into_iter()
        .map(|t| t.key)
        .find(|key| key.ends_with(id))
}

/// Bot Framework posts each Teams message to the bot's one address, and a peer each A2A message
/// to the one address it has for the agent, so each reaches one copy. That copy answers it once
/// and at once, and nothing holds the other copy back: two copies answer two people at the same
/// moment, so there is no one copy the agent answers from.
#[test]
fn each_teams_or_a2a_message_is_answered_once_where_it_arrived_and_both_copies_answer_at_once() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let reach = w.reach(&[&a, &b]);
    w.pass(3 * MINUTE, &[&a, &b]);
    let now = w.clock.now_ms();
    let sealed = reach.peer_message("question two", now);
    let teams = reach.teams_to(&a, &teams_message("one"), now);
    let a2a = reach.a2a_to(&b, &sealed, now);
    for copy in [&a, &b] {
        assert!(
            copy.host.wait_idle(Duration::from_secs(30)),
            "{}",
            copy.machine
        );
    }
    let (chat, (took, refused)) = (reach.teams(), reach.peer());
    assert_eq!(by(&chat), ["mini"]);
    assert_eq!(by(&took), ["studio"]);
    assert_eq!(
        (chat[0].at_ms, took[0].at_ms),
        (now, now),
        "at the same moment"
    );
    assert_eq!(chat[0].chat, "a:1-chat-one");
    assert_eq!((&took[0].from, refused.len()), (&reach.agent.did, 0));
    // Each message keeps the id the platform gave it, and only the copy it reached ran it.
    assert_eq!(teams, "teams:a:1-chat-one:one");
    assert!(
        a2a.starts_with(&format!("a2a:mid:{}:", reach.peer.key.did)),
        "{a2a}"
    );
    assert!(turn_for(&a, &teams).is_some() && turn_for(&b, &teams).is_none());
    assert!(turn_for(&b, &a2a).is_some() && turn_for(&a, &a2a).is_none());
    // A copy that made an A2A key of its own is another agent to the peer, and can't read a
    // message sealed to this one.
    let own = A2AIdentity::from_seed(Zeroizing::new([8; 32]));
    let seen = MemorySeenLedger::default();
    let opts = BindingOptions::default();
    let opened = verify_and_build_inbound(&sealed, &own, &seen, &opts, now, ORIGIN);
    assert_eq!(opened.err(), Some((401, "unseal_failed")));
}

/// The same Teams or A2A message reaches a second copy if a delivery is retried after the bot was
/// pointed at another machine, or a peer tries it again at the agent's new address. The copies
/// don't look in each other's notes for Teams or A2A messages, so the second copy answers it too,
/// though the first copy's note says it was answered: the person and the peer each get two
/// answers.
#[test]
fn a_teams_or_a2a_message_that_reaches_both_copies_is_answered_by_both() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let reach = w.reach(&[&a, &b]);
    w.pass(3 * MINUTE, &[&a, &b]);
    let now = w.clock.now_ms();
    let (message, sealed) = (
        teams_message("one"),
        reach.peer_message("question two", now),
    );
    let teams = reach.teams_to(&a, &message, now);
    let a2a = reach.a2a_to(&a, &sealed, now);
    assert!(a.host.wait_idle(Duration::from_secs(30)));
    w.pass(2 * MINUTE, &[&a, &b]);
    for id in [&teams, &a2a] {
        let turn = turn_for(&a, id).unwrap();
        assert!(
            b.copies.done(&turn),
            "the studio read that the mini answered {id}"
        );
    }

    let later = w.clock.now_ms();
    assert_eq!(reach.teams_to(&b, &message, later), teams);
    assert_eq!(reach.a2a_to(&b, &sealed, later), a2a);
    assert!(b.host.wait_idle(Duration::from_secs(30)));
    let (chat, (took, refused)) = (reach.teams(), reach.peer());
    assert_eq!(by(&chat), ["mini", "studio"]);
    assert_eq!(by(&took), ["mini", "studio"]);
    assert!(took.iter().all(|r| r.from == reach.agent.did), "{took:?}");
    assert!(refused.is_empty(), "{refused:?}");
}

/// Only the copy a Teams message reached knows of it. While that copy is stuck on the answer, no
/// other copy takes it over: the answer comes late, once, from that copy.
#[test]
fn a_teams_message_whose_copy_is_stuck_is_answered_late_by_that_copy_alone() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    let reach = w.reach(&[&a, &b]);
    w.pass(3 * MINUTE, &[&a, &b]);
    let hangs = w.hang_next();
    let now = w.clock.now_ms();
    reach.teams_to(&a, &teams_message("one"), now);
    // Twice as long as a copy waits on work it knows another copy is stuck on.
    w.pass_for_chats_while_busy(6 * MINUTE, &[&a, &b]);
    assert_eq!((a.asked("question one"), b.asked("question one")), (1, 0));
    assert!(reach.teams().is_empty());
    hangs.store(false, SeqCst);
    assert!(a.host.wait_idle(Duration::from_secs(30)));
    let chat = reach.teams();
    assert_eq!(by(&chat), ["mini"]);
    assert!(chat[0].at_ms >= now + 6 * MINUTE, "{chat:?}");
}

/// Waits, with no time passing for the copies, until one of `copies` has answered: the first in
/// line answers at once.
fn until_answered(copies: &[&Copy]) {
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while copies.iter().all(|c| c.sent() == 0) {
        assert!(std::time::Instant::now() < until, "nobody answered");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Without the git remote the copies can't tell each other what they did. The first in line
/// answers a message both hear at once, and the other answers it again once the first has been
/// silent for 3 minutes: the person gets two answers.
#[test]
fn with_the_remote_out_of_reach_a_message_both_copies_hear_is_answered_by_both() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    std::fs::rename(w.dir.path().join("remote.git"), w.dir.path().join("away")).unwrap();
    let lost = w.clock.now_ms();
    w.pass(MINUTE, &[&a, &b]);
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    until_answered(&[&a, &b]);
    w.pass_for_chats(6 * MINUTE, &[&a, &b]);
    assert_eq!((a.sent(), b.sent()), (1, 1));
    let chat = w.chat.lock().unwrap().clone();
    assert_eq!(chat[0], lost + MINUTE, "the first in line at once");
    let (gap, after) = (chat[1] - chat[0], chat[1] - lost);
    assert!(gap >= MINUTE && after <= 4 * MINUTE, "{chat:?}");
}

/// A copy publishes its note every 30 seconds. One that answers and stops before its next note
/// reaches the remote leaves the others no word of the answer, so the next in line answers
/// again: the person gets two answers.
#[test]
fn an_answer_sent_just_before_its_copy_stops_is_given_again_by_the_other_copy() {
    let w = World::new();
    let (a, b) = (w.start("mini"), w.start("studio"));
    w.pass(3 * MINUTE, &[&a, &b]);
    for c in [&a, &b] {
        c.hear(w.message("one"));
    }
    // No time passes, so no note goes out.
    until_answered(&[&a, &b]);
    let (first, second) = if a.sent() == 1 { (a, b) } else { (b, a) };
    assert!(first.host.wait_idle(Duration::from_secs(30)));
    let (stopped, answered) = (w.clock.now_ms(), first.sent());
    drop(first);
    w.pass_for_chats(5 * MINUTE, &[&second]);
    assert_eq!((answered, second.sent()), (1, 1));
    let chat = w.chat.lock().unwrap().clone();
    assert_eq!(chat.len(), 2);
    assert!(chat[1] - stopped <= 4 * MINUTE, "{chat:?}");
}
