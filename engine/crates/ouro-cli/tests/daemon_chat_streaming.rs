//! `ouro-v2 chat` beside a running daemon: a turn streams from `POST /v1/turns/stream` while it
//! runs, and Ctrl-C (or `/cancel`) stops it in the daemon with `POST /v1/turns/{session}/cancel`.
//!
//! Most tests run a real `ControlServer` on loopback with a scripted model, type into the chat
//! as a person would, and read back what a terminal shows: a small VT100 replays the chat's
//! output. Stand-ins answer for a daemon slow to take a turn and for an older daemon, which has
//! neither endpoint.

use ouro_cli::chat::{ChatBackend, ChatOptions, ChatSummary, Keyboard, run_chat_with};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust, Usage,
};
use ouro_daemon::control_api::{TurnStream, TurnStreamEvent};
use ouro_daemon::{ControlClient, ControlConfig, ControlServer, Daemon, SyntheticModel};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// How long a test waits for something to happen before it fails.
const PATIENCE: Duration = Duration::from_secs(60);
/// How soon a stopped turn must end: at its current step, not when the whole turn would have.
const PROMPTLY: Duration = Duration::from_secs(20);

// ---- A daemon ------------------------------------------------------------------------------------

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("stream.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "stream",
            "outward": {"provider": "synthetic", "model": "synthetic-1"},
            "inner": {"provider": "synthetic", "model": "synthetic-1"},
            "senses": {"cli": {"enabled": true}},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
    root
}

/// A daemon serving its Control API on loopback, as `ouro-v2 up` runs it. The server stops
/// before the bundle goes.
struct Served {
    server: ControlServer,
    daemon: Arc<Daemon>,
    root: PathBuf,
    _dir: TempDir,
}

/// Serves a fresh bundle whose turns run on `model`, with `tools` when given.
fn serve(model: Arc<dyn ModelExecutor>, tools: Option<Box<dyn ToolExecutor>>) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let mut daemon = Daemon::open(&root).unwrap();
    if let Some(tools) = tools {
        daemon = daemon.with_tools(tools);
    }
    let daemon = Arc::new(daemon);
    let server = ControlServer::start(
        Arc::clone(&daemon),
        model,
        None,
        ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    Served {
        server,
        daemon,
        root,
        _dir: dir,
    }
}

/// The chat beside the daemon `client` reaches, reading the bundle through `reader` as
/// `ouro-v2 chat` does beside a running daemon.
fn beside(reader: &Daemon, client: ControlClient, addr: String) -> ChatBackend<'_> {
    ChatBackend::Live {
        daemon: reader,
        client: Box::new(client),
        addr,
    }
}

fn usage() -> ModelEvent {
    ModelEvent::Usage(Usage {
        input_tokens: 300,
        output_tokens: 20,
        cache_read_tokens: 100,
        cache_write_tokens: 0,
        ..Default::default()
    })
}

/// Reads a note, then writes its answer in pieces and stops part-way until the test lets it
/// go; later calls answer like the synthetic model.
struct Paced {
    calls: AtomicUsize,
    /// Told when the answer is part-way written.
    holding: Mutex<Sender<()>>,
    release: Arc<Mutex<Receiver<()>>>,
}

impl ModelExecutor for Paced {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(Box::new(
                vec![
                    ModelEvent::TextDelta("Let me look.".into()),
                    ModelEvent::Block(ContentBlock::tool_use(
                        "t1",
                        "read_file",
                        json!({"path": "notes.md"}),
                    )),
                    usage(),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
                .into_iter()
                .map(Ok),
            )),
            1 => {
                let holding = self.holding.lock().unwrap().clone();
                let release = Arc::clone(&self.release);
                let mut written = 0;
                Ok(Box::new(std::iter::from_fn(move || {
                    written += 1;
                    let event = match written {
                        1 => ModelEvent::TextDelta("Found ".into()),
                        2 => ModelEvent::TextDelta("it ".into()),
                        3 => {
                            let _ = holding.send(());
                            let _ = release.lock().unwrap().recv_timeout(PATIENCE);
                            ModelEvent::TextDelta("in your notes.".into())
                        }
                        4 => usage(),
                        5 => ModelEvent::Stop(StopReason::EndTurn),
                        _ => return None,
                    };
                    Some(Ok(event))
                })))
            }
            _ => SyntheticModel.complete(request, cancel),
        }
    }
}

/// `read_file`, which runs until the test lets it go, so the call is seen while it runs.
struct SlowNotes {
    running: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl ToolExecutor for SlowNotes {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor::new(
            "read_file",
            "Read a file.",
            json!({"type": "object"}),
        )]
    }

    fn execute(&self, _: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let _ = self.running.lock().unwrap().send(());
        let _ = self.release.lock().unwrap().recv_timeout(PATIENCE);
        ToolOutcome::ok("milk, eggs")
    }
}

/// Starts to answer, then keeps going until its call is cancelled. Its first `stalling` calls
/// do; later ones answer like the synthetic model.
struct Stalls {
    /// The latest message each call was asked to answer.
    asked: Mutex<Vec<String>>,
    stalling: usize,
    started: Mutex<Sender<()>>,
    /// A stalled call saw it was cancelled.
    stopped: Arc<AtomicBool>,
}

impl Stalls {
    /// The model, and word of each stalled call as it starts waiting for cancellation.
    fn new(stalling: usize) -> (Arc<Self>, Receiver<()>) {
        let (started, starts) = mpsc::channel();
        let model = Arc::new(Self {
            asked: Mutex::default(),
            stalling,
            started: Mutex::new(started),
            stopped: Arc::new(AtomicBool::new(false)),
        });
        (model, starts)
    }

    fn saw_the_stop(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

impl ModelExecutor for Stalls {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let earlier = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(request.messages.last().unwrap().text());
            asked.len() - 1
        };
        if earlier >= self.stalling {
            return SyntheticModel.complete(request, cancel);
        }
        let started = self.started.lock().unwrap().clone();
        let (cancel, stopped) = (cancel.clone(), Arc::clone(&self.stopped));
        let mut said = false;
        Ok(Box::new(std::iter::from_fn(move || {
            if !said {
                said = true;
                return Some(Ok(ModelEvent::TextDelta("Thinking it over".into())));
            }
            // A stop between polls lets TurnModelStream skip this poll entirely.
            let _ = started.send(());
            let since = Instant::now();
            while !cancel.is_cancelled() {
                if since.elapsed() > PATIENCE {
                    return Some(Err(ModelError::Unavailable("never cancelled".into())));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            stopped.store(true, Ordering::SeqCst);
            Some(Err(ModelError::Cancelled))
        })))
    }
}

// ---- The terminal --------------------------------------------------------------------------------

/// What the chat wrote to its terminal, shared with the test.
#[derive(Clone, Default)]
struct Tty(Arc<Mutex<Vec<u8>>>);

impl Write for Tty {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Tty {
    /// The terminal's rows as a person reads them.
    fn screen(&self) -> Vec<String> {
        screen(&String::from_utf8_lossy(&self.0.lock().unwrap()))
    }

    fn shows(&self, text: &str) -> bool {
        self.screen().iter().any(|row| row.contains(text))
    }

    /// Waits until a row of the screen holds `text`.
    fn wait_for(&self, text: &str) {
        let since = Instant::now();
        while !self.shows(text) {
            if since.elapsed() > PATIENCE {
                panic!(
                    "the terminal never showed {text:?}:\n{}",
                    self.screen().join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Replays `raw` on a terminal as wide as it needs to be: enough of a VT100 for what the chat
/// draws (cursor moves, line and screen clears), with colors and modes ignored. A new line also
/// returns the cursor, as a terminal's output processing makes it.
fn screen(raw: &str) -> Vec<String> {
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    let (mut row, mut col) = (0usize, 0usize);
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => col = 0,
            '\n' => {
                row += 1;
                col = 0;
            }
            '\x1b' => {
                if chars.peek() != Some(&'[') {
                    chars.next();
                    continue;
                }
                chars.next();
                let mut params = String::new();
                let mut command = ' ';
                for f in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&f) {
                        command = f;
                        break;
                    }
                    params.push(f);
                }
                let n = params.parse::<usize>().unwrap_or(1).max(1);
                match command {
                    'A' => row = row.saturating_sub(n),
                    'B' => row += n,
                    'C' => col += n,
                    'D' => col = col.saturating_sub(n),
                    'K' => {
                        if let Some(line) = rows.get_mut(row) {
                            line.clear();
                        }
                    }
                    'J' => rows = vec![Vec::new()],
                    'H' => (row, col) = (0, 0),
                    _ => {}
                }
            }
            c => {
                while rows.len() <= row {
                    rows.push(Vec::new());
                }
                let line = &mut rows[row];
                while line.len() < col {
                    line.push(' ');
                }
                if col < line.len() {
                    line[col] = c;
                } else {
                    line.push(c);
                }
                col += 1;
            }
        }
        while rows.len() <= row {
            rows.push(Vec::new());
        }
    }
    rows.into_iter()
        .map(|r| r.into_iter().collect::<String>().trim_end().to_string())
        .collect()
}

/// Keys typed into the chat as the test goes; the keyboard closes when the test lets go.
struct Typist(Receiver<Vec<u8>>);

impl Read for Typist {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.0.recv() {
            Ok(bytes) => {
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            Err(_) => Ok(0),
        }
    }
}

struct Keys(Sender<Vec<u8>>);

impl Keys {
    fn press(&self, keys: &str) {
        self.0.send(keys.as_bytes().to_vec()).unwrap();
    }
}

/// Runs a chat at a terminal 80 columns wide, built by `backend` on the chat's own thread,
/// while `drive` types into it and watches the screen.
fn at_terminal<'d>(
    session: &str,
    backend: impl FnOnce() -> ChatBackend<'d> + Send,
    drive: impl FnOnce(&Tty, &Keys),
) -> (ChatSummary, Tty) {
    let tty = Tty::default();
    let (tx, rx) = mpsc::channel();
    let opts = ChatOptions {
        session: session.into(),
        lane: LaneName::Outward,
        trust: Trust::Family,
        interactive: true,
        stream_output: true,
        synthetic: false,
    };
    let summary = std::thread::scope(|s| {
        let mut writer = tty.clone();
        let chat = s.spawn(move || {
            let backend = backend();
            let keyboard = Keyboard::Keys {
                keys: Box::new(Typist(rx)),
                width: 80,
            };
            run_chat_with(&backend, opts, keyboard, Some(&mut writer))
        });
        let keys = Keys(tx);
        drive(&tty, &keys);
        drop(keys);
        chat.join().unwrap()
    });
    (summary, tty)
}

fn turn_entries(summary: &ChatSummary) -> Vec<&Value> {
    summary
        .transcript
        .iter()
        .filter(|t| t["type"] == "turn")
        .collect()
}

/// Where `row` is on the screen, exactly.
fn position(screen: &[String], row: &str) -> usize {
    screen
        .iter()
        .position(|r| r == row)
        .unwrap_or_else(|| panic!("no row {row:?}:\n{}", screen.join("\n")))
}

// ---- A daemon's turn, as it runs -----------------------------------------------------------------

#[test]
fn a_daemon_turn_shows_its_reply_and_tool_calls_while_it_runs() {
    let (holding_tx, holding) = mpsc::channel();
    let (release_model, model_gate) = mpsc::channel();
    let (running_tx, running) = mpsc::channel();
    let (release_tool, tool_gate) = mpsc::channel();
    let model = Arc::new(Paced {
        calls: AtomicUsize::new(0),
        holding: Mutex::new(holding_tx),
        release: Arc::new(Mutex::new(model_gate)),
    });
    let tools = SlowNotes {
        running: Mutex::new(running_tx),
        release: Mutex::new(tool_gate),
    };
    let served = serve(model, Some(Box::new(tools)));
    let reader = Daemon::open(&served.root).unwrap();
    let reader = &reader;
    let (client, addr) = (
        served.server.client(),
        served.server.local_addr().to_string(),
    );
    let (summary, tty) = at_terminal(
        "notes",
        move || beside(reader, client, addr),
        |tty, keys| {
            keys.press("what's in my notes?\r");
            running.recv_timeout(PATIENCE).unwrap();
            // The tool runs in the daemon now, and the chat already shows the turn so far.
            tty.wait_for("Let me look.");
            tty.wait_for("▸ read_file notes.md");
            tty.wait_for("running tools");
            tty.wait_for("Ctrl-C stops it; type to steer");
            assert_eq!(served.daemon.active_turns(None).len(), 1);
            release_tool.send(()).unwrap();

            // The model has written part of its answer and holds the rest.
            holding.recv_timeout(PATIENCE).unwrap();
            tty.wait_for("✓ read_file notes.md (");
            tty.wait_for("Found it");
            assert!(
                !tty.shows("in your notes.") && !tty.shows("tokens: "),
                "the turn has not ended, yet its reply shows as it is written:\n{}",
                tty.screen().join("\n")
            );
            assert_eq!(served.daemon.active_turns(None).len(), 1);
            release_model.send(()).unwrap();

            tty.wait_for("tokens: ");
            keys.press("/quit\r");
            tty.wait_for("goodbye.");
        },
    );

    let screen = tty.screen();
    let at = position(&screen, "ouro[notes]> what's in my notes?");
    assert_eq!(screen[at + 1], "Let me look.", "{}", screen.join("\n"));
    assert!(
        screen[at + 2].starts_with("✓ read_file notes.md (") && screen[at + 2].ends_with(')'),
        "the tool line was redrawn with how it ended:\n{}",
        screen.join("\n")
    );
    assert_eq!(screen[at + 3], "Found it in your notes.");
    assert!(
        screen[at + 4].starts_with("tokens: "),
        "a line under the turn says what it cost:\n{}",
        screen.join("\n")
    );
    assert!(
        !screen.iter().any(|r| r.contains('▸')
            || r.contains("running tools")
            || r.contains("waiting for the daemon")),
        "no stale progress is left behind:\n{}",
        screen.join("\n")
    );
    let turn = turn_entries(&summary)[0];
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["assistant"], "Found it in your notes.");
    assert_eq!(turn["tools"], json!(["read_file"]));
    assert_eq!(turn["steps"], 2);
    let kept = served.daemon.read_conversation("notes").unwrap();
    assert!(
        kept["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["text"] == "Found it in your notes."),
        "the daemon saved the reply: {kept}"
    );
}

// ---- Stopping a daemon's turn --------------------------------------------------------------------

#[test]
fn ctrl_c_stops_the_daemon_turn_where_it_is_and_the_chat_carries_on() {
    let (model, started) = Stalls::new(1);
    let served = serve(Arc::clone(&model) as Arc<dyn ModelExecutor>, None);
    let reader = Daemon::open(&served.root).unwrap();
    let reader = &reader;
    let (client, addr) = (
        served.server.client(),
        served.server.local_addr().to_string(),
    );
    let (summary, tty) = at_terminal(
        "stop",
        move || beside(reader, client, addr),
        |tty, keys| {
            keys.press("plan the whole quarter\r");
            started.recv_timeout(PATIENCE).unwrap();
            tty.wait_for("Thinking it over");
            assert_eq!(served.daemon.active_turns(None).len(), 1);
            let pressed = Instant::now();
            keys.press("\x03");
            tty.wait_for("⏹ stopped: the turn ended where it was");
            assert!(pressed.elapsed() < PROMPTLY);
            assert!(
                model.saw_the_stop(),
                "the daemon's model call was cancelled"
            );
            assert!(
                served.daemon.active_turns(None).is_empty(),
                "nothing runs in the daemon any more"
            );
            keys.press("again\r");
            tty.wait_for("synthetic reply: again");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );

    let screen = tty.screen();
    let stopped = position(
        &screen,
        "⏹ stopped: the turn ended where it was; send a message to carry on",
    );
    assert_eq!(screen[stopped - 1], "Thinking it over");
    assert!(
        !screen.iter().any(|r| r.contains("stopped waiting")),
        "the chat stopped the turn rather than leaving it to run:\n{}",
        screen.join("\n")
    );
    let turns = turn_entries(&summary);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["status"], "cancelled");
    assert_eq!(turns[0]["ok"], false);
    assert_eq!(turns[1]["status"], "completed");
    let cancels = served
        .daemon
        .telemetry()
        .into_iter()
        .filter(|e| e.component == "control_api" && e.name == "turn_cancelled")
        .count();
    assert_eq!(cancels, 1, "the daemon recorded the stop");
}

#[test]
fn slash_cancel_during_a_daemon_turn_stops_it_too() {
    let (model, started) = Stalls::new(1);
    let served = serve(Arc::clone(&model) as Arc<dyn ModelExecutor>, None);
    let reader = Daemon::open(&served.root).unwrap();
    let reader = &reader;
    let (client, addr) = (
        served.server.client(),
        served.server.local_addr().to_string(),
    );
    let (summary, tty) = at_terminal(
        "typed",
        move || beside(reader, client, addr),
        |tty, keys| {
            keys.press("draft the memo\r");
            started.recv_timeout(PATIENCE).unwrap();
            tty.wait_for("Thinking it over");
            keys.press("/cancel\r");
            tty.wait_for("⏹ stopped: the turn ended where it was");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    assert!(model.saw_the_stop(), "{}", tty.screen().join("\n"));
    assert_eq!(turn_entries(&summary)[0]["status"], "cancelled");
    assert!(served.daemon.active_turns(None).is_empty());
}

#[test]
fn the_cancel_endpoint_stops_a_held_turn_promptly_and_says_what_it_did() {
    let (model, started) = Stalls::new(2);
    let served = serve(Arc::clone(&model) as Arc<dyn ModelExecutor>, None);
    let client = served.server.client();
    assert_eq!(
        client.cancel_turn("held").unwrap(),
        json!({
            "ok": true,
            "session": "held",
            "cancelled": false,
            "summary": "No turn is running in session `held`, so there was nothing to stop.",
        })
    );

    // A streamed turn, held part-way through its answer.
    let streaming = std::thread::spawn({
        let client = client.clone();
        move || {
            let opened = client
                .stream_turn(&json!({"session": "held", "message": "plan the quarter"}))
                .unwrap();
            let TurnStream::Events(events) = opened else {
                panic!("a current daemon streams turns: {opened:?}");
            };
            events.map(Result::unwrap).collect::<Vec<TurnStreamEvent>>()
        }
    });
    started.recv_timeout(PATIENCE).unwrap();
    let asked = Instant::now();
    let running = served.daemon.active_turns(None);
    let mut said = client.cancel_turn("held").unwrap();
    let stopped = said["stopped"].take();
    assert_eq!(stopped["session_id"], "held");
    assert_eq!(stopped["started_ms"], running[0].started_ms);
    assert_eq!(
        said,
        json!({
            "ok": true,
            "session": "held",
            "cancelled": true,
            "stopped": null,
            "waiting": 0,
            "summary": "Stopping the turn in session `held`: it ends at its current step.",
        })
    );
    let events = streaming.join().unwrap();
    assert!(asked.elapsed() < PROMPTLY);
    let names: Vec<&str> = events.iter().map(|e| e.event.as_str()).collect();
    assert_eq!(names, ["delta", "error"], "{events:?}");
    assert_eq!(events[0].data, json!({"text": "Thinking it over"}));
    assert_eq!(
        events[1].data,
        json!({"ok": false, "error": {
            "code": "cancelled",
            "message": "the turn was stopped before it finished",
        }})
    );
    assert!(model.saw_the_stop());
    assert!(served.daemon.active_turns(None).is_empty());
    assert_eq!(client.cancel_turn("held").unwrap()["cancelled"], false);

    // A turn sent whole, the old way, stops the same way and answers as it always has.
    let whole = std::thread::spawn({
        let client = client.clone();
        move || client.post_message("held", &json!({"message": "and the year"}))
    });
    started.recv_timeout(PATIENCE).unwrap();
    assert_eq!(client.cancel_turn("held").unwrap()["cancelled"], true);
    assert_eq!(
        whole.join().unwrap().unwrap_err(),
        "HTTP 500: turn failed: cancelled"
    );
    assert!(served.daemon.active_turns(None).is_empty());
}

#[test]
fn a_turn_waiting_for_its_session_is_stopped_before_it_reaches_the_model() {
    let (model, started) = Stalls::new(1);
    let served = serve(Arc::clone(&model) as Arc<dyn ModelExecutor>, None);
    let client = served.server.client();
    let stream = |message: &str| {
        let opened = client
            .stream_turn(&json!({"session": "busy", "message": message, "inbound_key": message}))
            .unwrap();
        let TurnStream::Events(events) = opened else {
            panic!("a current daemon streams turns: {opened:?}");
        };
        std::thread::spawn(move || events.map(Result::unwrap).collect::<Vec<TurnStreamEvent>>())
    };
    let first = stream("the first job");
    started.recv_timeout(PATIENCE).unwrap();
    // Its stream is open, so the daemon has it, waiting behind the first for the session.
    let second = stream("the second job");
    // Whoever sent it takes it back. The turn ahead of it runs on.
    let (_, said) = client
        .post(
            "/v1/turns/busy/cancel",
            &json!({"inbound_key": "the second job"}),
        )
        .unwrap();
    assert_eq!(
        said["summary"],
        "Your message waiting for session `busy` is taken back. Nothing else there was stopped."
    );
    let cancelled = |turn: std::thread::JoinHandle<Vec<TurnStreamEvent>>| {
        let events = turn.join().unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.event, "error", "{events:?}");
        assert_eq!(last.data["error"]["code"], "cancelled", "{events:?}");
    };
    cancelled(second);
    assert!(!model.saw_the_stop(), "the first is still at work");

    // One that waits while the running turn is stopped is answered.
    let third = stream("the third job");
    assert_eq!(
        client.cancel_turn("busy").unwrap()["summary"],
        "Stopping the turn in session `busy`: it ends at its current step. The message waiting behind it is kept and answered next."
    );
    cancelled(first);
    let events = third.join().unwrap();
    assert_eq!(events.last().unwrap().event, "done", "{events:?}");
    let asked = model.asked.lock().unwrap();
    let times = |job: &str| asked.iter().filter(|a| a.contains(job)).count();
    assert_eq!(times("the first job"), 1, "{asked:?}");
    assert_eq!(
        times("the second job"),
        0,
        "the second turn never reached the model: {asked:?}"
    );
}

// ---- Stand-in daemons ----------------------------------------------------------------------------

/// A request a stand-in daemon got.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    body: Value,
}

type Answer = dyn Fn(&Seen, TcpStream) + Send + Sync;

/// A loopback stand-in for a daemon: `answer` writes the reply to each request itself, on a
/// thread of its own, so it can hold a reply back or stream it. Every request is recorded.
struct StandIn {
    addr: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl StandIn {
    fn start(answer: impl Fn(&Seen, TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Answer> = Arc::new(answer);
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (answer, log) = (Arc::clone(&answer), Arc::clone(&log));
                std::thread::spawn(move || {
                    let request = read_request(&stream);
                    log.lock().unwrap().push(request.clone());
                    answer(&request, stream);
                });
            }
        });
        Self { addr, seen }
    }

    fn client(&self) -> ControlClient {
        ControlClient::new(format!("http://{}", self.addr), "test-token")
    }

    /// Each POST so far, in order: its path and body.
    fn posts(&self) -> Vec<(String, Value)> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.method == "POST")
            .map(|s| (s.path.clone(), s.body.clone()))
            .collect()
    }

    fn posts_to(&self, path: &str) -> usize {
        self.posts().iter().filter(|(p, _)| p == path).count()
    }

    fn wait_for_posts(&self, path: &str, count: usize) {
        let since = Instant::now();
        while self.posts_to(path) < count {
            assert!(
                since.elapsed() < PATIENCE,
                "no POST {path}: {:?}",
                self.posts()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn read_request(stream: &TcpStream) -> Seen {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default().to_string(),
        parts.next().unwrap_or_default().to_string(),
    );
    let mut len = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).unwrap();
    Seen {
        method,
        path,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    }
}

fn reply(mut stream: TcpStream, code: u16, body: &Value) {
    let text = body.to_string();
    let head = format!(
        "HTTP/1.1 {code} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        text.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(text.as_bytes());
}

/// What a daemon answers for a route it does not have.
fn not_found(seen: &Seen) -> Value {
    json!({"ok": false, "error": {"code": "not_found",
        "message": format!("no route for {} {}", seen.method, seen.path)}})
}

fn turn_report(text: &str) -> Value {
    json!({
        "status": "completed",
        "text": text,
        "steps": 1,
        "usage": {"input_tokens": 300, "output_tokens": 20, "cache_read_tokens": 100,
            "cache_write_tokens": 0},
        "approval": null,
        "undelivered_guidance": 0,
    })
}

#[test]
fn ctrl_c_before_the_daemon_has_the_turn_stops_it_as_soon_as_it_does() {
    let (take, taking) = mpsc::channel::<()>();
    let taking = Mutex::new(taking);
    let (stop, stopping) = mpsc::channel::<()>();
    let (stop, stopping) = (Mutex::new(stop), Mutex::new(stopping));
    let slow = StandIn::start(move |seen, mut stream| {
        match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/turns/stream") => {
                // Takes the turn when the test says so, then runs it until it is stopped.
                let _ = taking.lock().unwrap().recv_timeout(PATIENCE);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                     event: delta\ndata: {}\n\n",
                    json!({"text": "Thinking it over"})
                );
                let _ = stopping.lock().unwrap().recv_timeout(PATIENCE);
                let stopped = json!({"ok": false, "error": {"code": "cancelled",
                    "message": "the turn was stopped before it finished"}});
                let _ = write!(stream, "event: error\ndata: {stopped}\n\n");
            }
            ("POST", "/v1/turns/early/cancel") => {
                let _ = stop.lock().unwrap().send(());
                let summary = "Stopping the turn in session `early`: it ends at its current step.";
                reply(
                    stream,
                    200,
                    &json!({"ok": true, "session": "early", "cancelled": true, "summary": summary}),
                );
            }
            ("GET", "/v1/approvals") => reply(stream, 200, &json!({"approvals": []})),
            _ => reply(stream, 404, &not_found(seen)),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let reader = Daemon::open(bundle(dir.path())).unwrap();
    let reader = &reader;
    let (client, addr) = (slow.client(), slow.addr.clone());
    let (summary, tty) = at_terminal(
        "early",
        move || beside(reader, client, addr),
        |tty, keys| {
            keys.press("start the report\r");
            slow.wait_for_posts("/v1/turns/stream", 1);
            keys.press("\x03");
            tty.wait_for("stopping");
            assert_eq!(
                slow.posts_to("/v1/turns/early/cancel"),
                0,
                "the daemon does not have the turn yet, so there is nothing to stop"
            );
            take.send(()).unwrap();
            tty.wait_for("⏹ stopped: the turn ended where it was");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    assert_eq!(
        slow.posts_to("/v1/turns/early/cancel"),
        1,
        "{}",
        tty.screen().join("\n")
    );
    assert_eq!(turn_entries(&summary)[0]["status"], "cancelled");
}

#[test]
fn an_older_daemon_gets_each_turn_once_the_old_way_and_ctrl_c_only_stops_waiting() {
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let older =
        StandIn::start(
            move |seen, stream| match (seen.method.as_str(), seen.path.as_str()) {
                ("POST", "/v1/conversations/old/messages") => {
                    let message = seen.body["message"].as_str().unwrap_or_default();
                    if message == "take your time" {
                        let _ = gate.lock().unwrap().recv_timeout(PATIENCE);
                    }
                    reply(
                        stream,
                        200,
                        &turn_report(&format!("all at once: {message}")),
                    );
                }
                ("GET", "/v1/approvals") => reply(stream, 200, &json!({"approvals": []})),
                _ => reply(stream, 404, &not_found(seen)),
            },
        );
    let dir = tempfile::tempdir().unwrap();
    let reader = Daemon::open(bundle(dir.path())).unwrap();
    let reader = &reader;
    let (client, addr) = (older.client(), older.addr.clone());
    let (summary, tty) = at_terminal(
        "old",
        move || beside(reader, client, addr),
        |tty, keys| {
            keys.press("hello\r");
            tty.wait_for("all at once: hello");
            keys.press("take your time\r");
            older.wait_for_posts("/v1/conversations/old/messages", 2);
            tty.wait_for("waiting for the daemon");
            tty.wait_for("Ctrl-C stops waiting; type to steer");
            keys.press("\x03");
            tty.wait_for("⏹ stopped waiting; the daemon still finishes this turn");
            release.send(()).unwrap();
            tty.wait_for("all at once: take your time");
            keys.press("/quit\r");
            tty.wait_for("goodbye.");
        },
    );

    let asked = |message: &str| json!({"message": message, "lane": "outward", "trust": "family"});
    let mut streamed = asked("hello");
    streamed["session"] = json!("old");
    let mut posts = older.posts();
    let mut keys = posts.iter_mut().map(|(_, body)| {
        let key = body.as_object_mut().unwrap().remove("inbound_key");
        key.unwrap()
    });
    let (stream, resent, next) = (keys.next(), keys.next(), keys.next());
    drop(keys);
    assert_eq!(stream, resent, "one message keeps its key");
    assert_ne!(stream, next);
    assert_eq!(
        posts,
        [
            ("/v1/turns/stream".to_string(), streamed),
            ("/v1/conversations/old/messages".to_string(), asked("hello")),
            (
                "/v1/conversations/old/messages".to_string(),
                asked("take your time")
            ),
        ],
        "only the first turn tried the stream, each turn ran once, and nothing asked the older \
         daemon to stop a turn"
    );
    position(&tty.screen(), "↳ the reply to “take your time” came in:");
    let turns = turn_entries(&summary);
    assert_eq!(turns[0]["status"], "completed");
    assert_eq!(turns[0]["assistant"], "all at once: hello");
    assert_eq!(turns[1]["status"], "detached");
}
