#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `ouro-v2 chat` as a person at a terminal and a script on a pipe meet it.
//!
//! The terminal tests type keys into the chat as time goes by and read back what a terminal
//! would show: a small VT100 replays the chat's output, so redrawn tool lines, the spinner and
//! the prompt are checked the way a person sees them. Daemon tests run against a loopback
//! stand-in for the Control API and record every request it gets.

use ouro_arc::{ArcStore, bundle_db_path};
use ouro_cli::chat::{
    ChatBackend, ChatOptions, ChatSummary, Keyboard, Summarizer, run_chat, run_chat_with,
};
use ouro_core::{
    CancelToken, ContentBlock, Effect, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome,
    Trust, Usage,
};
use ouro_daemon::tools::SUBAGENT_ARC_KIND;
use ouro_daemon::{
    ControlClient, ControlConfig, ControlServer, Daemon, SyntheticModel, TurnRequest,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a test waits for the chat to show something before it fails.
const PATIENCE: Duration = Duration::from_secs(60);

// ---- A bundle and its tools ----------------------------------------------------------------------

fn bundle(dir: &Path) -> PathBuf {
    let root = dir.join("repl.ouro");
    std::fs::create_dir_all(root.join("psyche")).unwrap();
    std::fs::write(
        root.join("agent.json"),
        json!({
            "name": "repl",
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

/// `read_file`, which reads, and `wire_money`, which waits for a person's approval.
struct Tools {
    wired: Arc<AtomicUsize>,
}

impl ToolExecutor for Tools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new("read_file", "Read a file.", json!({"type": "object"})),
            ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                .with_effect(Effect::Consequential, true),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        match call.name.as_str() {
            "wire_money" => {
                self.wired.fetch_add(1, Ordering::SeqCst);
                ToolOutcome::ok("sent")
            }
            _ => ToolOutcome::ok("milk, eggs"),
        }
    }
}

fn daemon_with_tools(root: &Path) -> (Daemon, Arc<AtomicUsize>) {
    let wired = Arc::new(AtomicUsize::new(0));
    let daemon = Daemon::open(root).unwrap().with_tools(Box::new(Tools {
        wired: Arc::clone(&wired),
    }));
    (daemon, wired)
}

// ---- Models ------------------------------------------------------------------------------------

fn usage(input: u64, output: u64, cache_read: u64) -> ModelEvent {
    ModelEvent::Usage(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
    })
}

/// Answers each call with the next scripted list of events, then like the synthetic model.
struct Scripted(Mutex<VecDeque<Vec<ModelEvent>>>);

impl Scripted {
    fn new(calls: Vec<Vec<ModelEvent>>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(calls.into())))
    }
}

impl ModelExecutor for Scripted {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        match self.0.lock().unwrap().pop_front() {
            Some(events) => Ok(Box::new(events.into_iter().map(Ok))),
            None => SyntheticModel.complete(request, cancel),
        }
    }
}

/// Reads a note, then says what it found: two steps, one tool call, tokens from the cache.
fn note_reader() -> Arc<Scripted> {
    Scripted::new(vec![
        vec![
            ModelEvent::TextDelta("Let me look.".into()),
            ModelEvent::Block(ContentBlock::tool_use(
                "t1",
                "read_file",
                json!({"path": "notes.md"}),
            )),
            usage(1_000, 10, 400),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        vec![
            ModelEvent::TextDelta("Found ".into()),
            ModelEvent::TextDelta("it.".into()),
            usage(200, 20, 1_100),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
    ])
}

/// Starts to answer, then waits until its call is cancelled; later calls answer at once.
struct Stalls {
    calls: AtomicUsize,
    started: Mutex<Sender<()>>,
}

impl ModelExecutor for Stalls {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return SyntheticModel.complete(request, cancel);
        }
        let _ = self.started.lock().unwrap().send(());
        let cancel = cancel.clone();
        let mut said = false;
        Ok(Box::new(std::iter::from_fn(move || {
            if !said {
                said = true;
                return Some(Ok(ModelEvent::TextDelta("Thinking it over".into())));
            }
            let since = Instant::now();
            while !cancel.is_cancelled() {
                if since.elapsed() > PATIENCE {
                    return Some(Err(ModelError::Unavailable("never cancelled".into())));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Some(Err(ModelError::Cancelled))
        })))
    }
}

/// Holds its first call until released, then reads a file; its second call says whether the
/// guidance sent meanwhile reached it.
struct Steerable {
    calls: AtomicUsize,
    started: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl ModelExecutor for Steerable {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let events = match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                let _ = self.started.lock().unwrap().send(());
                let _ = self.release.lock().unwrap().recv_timeout(PATIENCE);
                vec![
                    ModelEvent::TextDelta("Working on it.".into()),
                    ModelEvent::Block(ContentBlock::tool_use(
                        "t1",
                        "read_file",
                        json!({"path": "chores.md"}),
                    )),
                    usage(10, 5, 0),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            }
            1 => {
                let heard = request
                    .messages
                    .iter()
                    .flat_map(|m| &m.content)
                    .any(|b| matches!(b, ContentBlock::Text { text, .. } if text.contains("also check the fridge")));
                let reply = if heard {
                    "Done, and I checked the fridge too."
                } else {
                    "Done; no guidance reached me."
                };
                vec![
                    ModelEvent::TextDelta(reply.into()),
                    usage(10, 5, 0),
                    ModelEvent::Stop(StopReason::EndTurn),
                ]
            }
            _ => return SyntheticModel.complete(request, cancel),
        };
        Ok(Box::new(events.into_iter().map(Ok)))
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
    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The terminal's rows as a person reads them.
    fn screen(&self) -> Vec<String> {
        screen(&self.raw())
    }

    /// Waits until a row of the screen holds `text`.
    fn wait_for(&self, text: &str) {
        let since = Instant::now();
        loop {
            if self.screen().iter().any(|row| row.contains(text)) {
                return;
            }
            if since.elapsed() > PATIENCE {
                panic!(
                    "the terminal never showed {text:?}:\n{}",
                    self.screen().join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until `n` rows start with `prefix`: the `n`th turn has drawn the line under it.
    fn wait_for_rows(&self, prefix: &str, n: usize) {
        let since = Instant::now();
        loop {
            let screen = self.screen();
            if screen.iter().filter(|row| row.starts_with(prefix)).count() >= n {
                return;
            }
            if since.elapsed() > PATIENCE {
                panic!(
                    "fewer than {n} rows start {prefix:?}:\n{}",
                    screen.join("\n")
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

fn terminal_opts(session: &str) -> ChatOptions {
    ChatOptions {
        session: session.into(),
        lane: LaneName::Outward,
        trust: Trust::Family,
        interactive: true,
        stream_output: true,
        synthetic: false,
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
    let opts = terminal_opts(session);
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

fn local<'d>(daemon: &'d Daemon, model: Arc<dyn ModelExecutor>) -> ChatBackend<'d> {
    ChatBackend::Local { daemon, model }
}

fn row_starting<'s>(screen: &'s [String], prefix: &str) -> &'s str {
    screen
        .iter()
        .find(|r| r.starts_with(prefix))
        .unwrap_or_else(|| panic!("no row starts {prefix:?}:\n{}", screen.join("\n")))
}

/// The last row with anything on it.
fn last_row(screen: &[String]) -> &str {
    screen
        .iter()
        .rev()
        .find(|r| !r.is_empty())
        .map_or("", String::as_str)
}

fn turn_entries(summary: &ChatSummary) -> Vec<&Value> {
    summary
        .transcript
        .iter()
        .filter(|t| t["type"] == "turn")
        .collect()
}

// ---- A daemon stand-in ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    body: Value,
}

type Route = dyn Fn(&Seen) -> (u16, Value) + Send + Sync;

/// A loopback Control API: `route` answers each request (on a thread of its own, so a held
/// reply blocks nothing else) and every request is recorded.
struct Mock {
    addr: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    fn start(route: impl Fn(&Seen) -> (u16, Value) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let route: Arc<Route> = Arc::new(route);
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let route = Arc::clone(&route);
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let request = read_request(&stream);
                    log.lock().unwrap().push(request.clone());
                    let (code, body) = route(&request);
                    respond(stream, code, &body);
                });
            }
        });
        Self { addr, seen }
    }

    fn client(&self) -> ControlClient {
        ControlClient::new(format!("http://{}", self.addr), "test-token")
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn posts_to(&self, path: &str) -> Vec<Seen> {
        self.requests()
            .into_iter()
            .filter(|s| s.method == "POST" && s.path == path)
            .collect()
    }

    fn wait_for_post(&self, path: &str, count: usize) {
        let since = Instant::now();
        while self.posts_to(path).len() < count {
            assert!(
                since.elapsed() < PATIENCE,
                "no POST {path}: {:?}",
                self.requests()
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

fn respond(mut stream: TcpStream, code: u16, body: &Value) {
    let text = body.to_string();
    let head = format!(
        "HTTP/1.1 {code} Reply\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(text.as_bytes());
}

fn live<'d>(daemon: &'d Daemon, mock: &Mock) -> ChatBackend<'d> {
    ChatBackend::Live {
        daemon,
        client: mock.client(),
        addr: mock.addr.clone(),
        summarizer: Summarizer::new(|| Err("the chat needs no model beside a daemon".into())),
    }
}

fn not_found(seen: &Seen) -> (u16, Value) {
    (
        404,
        json!({"ok": false, "error": {"code": "not_found",
            "message": format!("no route for {} {}", seen.method, seen.path)}}),
    )
}

fn turn_report(text: &str) -> Value {
    json!({
        "status": "completed",
        "text": text,
        "steps": 1,
        "usage": {"input_tokens": 300, "output_tokens": 20, "cache_read_tokens": 1_100,
            "cache_write_tokens": 0},
        "approval": null,
        "undelivered_guidance": 0,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

// ---- At a terminal -------------------------------------------------------------------------------

#[test]
fn a_reply_streams_in_with_each_tool_call_and_a_line_saying_what_the_turn_cost() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _) = daemon_with_tools(&root);
    let (summary, tty) = at_terminal(
        "notes",
        || local(&daemon, note_reader()),
        |tty, keys| {
            tty.wait_for("ouro[notes]>");
            keys.press("what's in my notes?\r");
            tty.wait_for("tokens: ");
            keys.press("/quit\r");
            tty.wait_for("goodbye.");
        },
    );

    let screen = tty.screen();
    let at = screen
        .iter()
        .position(|r| r == "ouro[notes]> what's in my notes?")
        .unwrap_or_else(|| panic!("the message stays on screen:\n{}", screen.join("\n")));
    assert_eq!(screen[at + 1], "Let me look.", "{}", screen.join("\n"));
    assert!(
        screen[at + 2].starts_with("✓ read_file notes.md (") && screen[at + 2].ends_with(')'),
        "the tool line was redrawn with how it ended:\n{}",
        screen.join("\n")
    );
    assert_eq!(screen[at + 3], "Found it.");
    assert!(
        screen[at + 4].starts_with("tokens: 2.7k in (1.5k cached) · 30 out · 2 steps · "),
        "{}",
        screen.join("\n")
    );
    assert_eq!(screen[at + 5], "", "a blank line sets the turn apart");
    assert_eq!(screen[at + 6], "ouro[notes]> /quit");
    assert_eq!(screen[at + 7], "goodbye.");
    assert!(
        !screen
            .iter()
            .any(|r| r.contains('▸') || r.contains("thinking")),
        "no stale progress is left behind:\n{}",
        screen.join("\n")
    );
    assert!(
        screen[0].starts_with("ouro-v2 chat: agent=repl session=notes"),
        "{}",
        screen.join("\n")
    );
    let raw = tty.raw();
    assert!(raw.starts_with("\x1b[?2004h"), "bracketed paste on");
    assert!(raw.ends_with("\x1b[?2004l"), "and off again");

    let turn = turn_entries(&summary)[0];
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["tools"], json!(["read_file"]));
    assert_eq!(turn["steps"], 2);
    assert_eq!(turn["usage"]["cache_read_tokens"], 1_500);
    assert_eq!(summary.turns, 1);
    assert!(
        summary
            .lines
            .iter()
            .any(|l| l.starts_with("✓ read_file notes.md")),
        "the summary keeps the finished tool line: {:?}",
        summary.lines
    );
}

#[test]
fn ctrl_c_stops_a_running_turn_and_the_chat_carries_on() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (started_tx, started) = mpsc::channel();
    let model = Arc::new(Stalls {
        calls: AtomicUsize::new(0),
        started: Mutex::new(started_tx),
    });
    let (summary, tty) = at_terminal(
        "stop",
        || local(&daemon, model),
        |tty, keys| {
            keys.press("plan the whole quarter\r");
            started.recv_timeout(PATIENCE).unwrap();
            tty.wait_for("Thinking it over");
            let pressed = Instant::now();
            keys.press("\x03");
            tty.wait_for("⏹ stopped: the turn ended where it was");
            assert!(pressed.elapsed() < Duration::from_secs(20));
            keys.press("again\r");
            tty.wait_for("synthetic reply: again");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let stopped = screen
        .iter()
        .position(|r| r.starts_with("⏹ stopped:"))
        .unwrap();
    assert_eq!(screen[stopped - 1], "Thinking it over");
    assert_eq!(
        screen[stopped],
        "⏹ stopped: the turn ended where it was; send a message to carry on"
    );
    let turns = turn_entries(&summary);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["status"], "cancelled");
    assert_eq!(turns[0]["ok"], false);
    assert_eq!(turns[1]["status"], "completed");
    assert_eq!(summary.turns, 2);
}

#[test]
fn a_message_typed_during_a_turn_steers_it_and_a_command_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _) = daemon_with_tools(&root);
    let (started_tx, started) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let model = Arc::new(Steerable {
        calls: AtomicUsize::new(0),
        started: Mutex::new(started_tx),
        release: Mutex::new(release_rx),
    });
    let (summary, tty) = at_terminal(
        "chores",
        || local(&daemon, model),
        |tty, keys| {
            keys.press("do the chores\r");
            started.recv_timeout(PATIENCE).unwrap();
            keys.press("/status\r");
            tty.wait_for("↳ queued /status: it runs when this turn ends");
            keys.press("also check the fridge");
            tty.wait_for("› also check the fridge");
            keys.press("\r");
            tty.wait_for("↳ steering: also check the fridge");
            release.send(()).unwrap();
            tty.wait_for("  senses: ");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let reply = screen
        .iter()
        .position(|r| r == "Done, and I checked the fridge too.")
        .unwrap_or_else(|| panic!("the guidance reached the turn:\n{}", screen.join("\n")));
    let status = screen
        .iter()
        .position(|r| r == "ouro[chores]> /status")
        .unwrap_or_else(|| panic!("the queued command ran:\n{}", screen.join("\n")));
    assert!(reply < status, "the command waited for the turn");
    assert!(row_starting(&screen, "✓ read_file chores.md").ends_with(')'));
    let turn = turn_entries(&summary)[0];
    assert_eq!(turn["steered"], json!(["also check the fridge"]));
    assert_eq!(summary.turns, 1, "steering is not a turn of its own");
}

#[test]
fn approvals_are_listed_and_decided_by_the_start_of_their_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, wired) = daemon_with_tools(&root);
    let waiting = || {
        let list = daemon.approvals_snapshot().unwrap();
        list["approvals"][0]["checkpoint_id"]
            .as_str()
            .map(str::to_string)
    };
    let wire = |id: &str, amount: u64| {
        vec![
            ModelEvent::TextDelta(format!("Sending ${amount}.")),
            ModelEvent::Block(ContentBlock::tool_use(
                id,
                "wire_money",
                json!({"amount": amount}),
            )),
            usage(50, 5, 0),
            ModelEvent::Stop(StopReason::ToolUse),
        ]
    };
    let model = Scripted::new(vec![
        wire("w1", 5),
        vec![
            ModelEvent::TextDelta("Sent.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
        wire("w2", 7),
    ]);
    let (summary, tty) = at_terminal(
        "pay",
        || local(&daemon, model),
        |tty, keys| {
            keys.press("send Sam $5\r");
            tty.wait_for("approval needed: ");
            let id = waiting().unwrap();
            keys.press("/approvals\r");
            tty.wait_for("pending approvals (1):");
            keys.press(&format!("/approve {}\r", &id[..8]));
            tty.wait_for("the turn went on");
            keys.press("and $7 to Ana\r");
            let since = Instant::now();
            let second = loop {
                if let Some(next) = waiting().filter(|n| *n != id) {
                    break next;
                }
                assert!(since.elapsed() < PATIENCE);
                std::thread::sleep(Duration::from_millis(2));
            };
            tty.wait_for(&format!("`/deny {second}` declines it"));
            keys.press(&format!("/deny {second}\r"));
            tty.wait_for("the turn ended without running it");
            keys.press("/approve\r/deny nope\r\x04");
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    assert_eq!(
        row_starting(&screen, "⏸ wire_money"),
        "⏸ wire_money {\"amount\":5} waits for your approval"
    );
    let notice = row_starting(
        &screen,
        "approval needed: `wire_money {\"amount\":5}`; `/approve ",
    );
    assert!(notice.ends_with("` declines it"), "{notice}");
    assert!(row_starting(&screen, "  - ").contains("tool=wire_money"));
    let approved = screen
        .iter()
        .position(|r| r.starts_with("approved `wire_money` (checkpoint "))
        .unwrap();
    assert!(screen[approved].ends_with("); the turn went on"));
    assert_eq!(screen[approved + 1], "Sent.", "the turn's reply follows");
    assert!(
        row_starting(&screen, "declined `wire_money` (checkpoint ")
            .ends_with("); the turn ended without running it")
    );
    row_starting(
        &screen,
        "usage: /approve <approval-id>; `/approvals` lists the ones waiting",
    );
    row_starting(
        &screen,
        "no approval `nope` is waiting; `/approvals` lists the ones that are",
    );
    assert_eq!(
        wired.load(Ordering::SeqCst),
        1,
        "only the approved call ran"
    );
    let decided: Vec<&Value> = summary
        .transcript
        .iter()
        .filter(|t| t["command"] == "/approve" || t["command"] == "/deny")
        .collect();
    assert_eq!(decided[0]["ok"], true);
    assert_eq!(decided[0]["tool"], "wire_money");
    assert_eq!(decided[1]["ok"], true);
    assert_eq!(decided[2]["ok"], false);
    assert_eq!(decided[3]["ok"], false);
}

#[test]
fn the_prompt_edits_recalls_completes_and_leaves_on_a_second_ctrl_c() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (summary, tty) = at_terminal(
        "keys",
        || local(&daemon, Arc::new(SyntheticModel)),
        |tty, keys| {
            // Typed ahead: the second message waits for the first to finish.
            keys.press("first\rsecond\r");
            tty.wait_for_rows("tokens: ", 2);
            keys.press("/sta\t");
            tty.wait_for("ouro[keys]> /status");
            keys.press("\r");
            tty.wait_for("  senses: ");
            keys.press("/re\t");
            tty.wait_for("/resume  /reflect");
            // Ctrl-U drops "/re"; Up twice skips back past "/status" to "second".
            keys.press("\x15\x1b[A\x1b[A again\r");
            tty.wait_for_rows("tokens: ", 3);
            keys.press("draft\x03");
            keys.press("\x03");
            tty.wait_for("(press Ctrl-C again or Ctrl-D to leave)");
            keys.press("\x03");
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let replies: Vec<&String> = screen
        .iter()
        .filter(|r| r.starts_with("synthetic reply: "))
        .collect();
    assert_eq!(
        replies,
        [
            "synthetic reply: first",
            "synthetic reply: second",
            "synthetic reply: second again"
        ]
    );
    assert!(
        !screen.iter().any(|r| r.contains("draft")),
        "Ctrl-C cleared the draft:\n{}",
        screen.join("\n")
    );
    assert_eq!(
        screen
            .iter()
            .filter(|r| r.contains("(press Ctrl-C again"))
            .count(),
        1,
        "clearing a draft does not arm leaving"
    );
    assert_eq!(summary.turns, 3);
    assert_eq!(summary.commands, 1);
}

/// Holds its first call until released; later calls answer like the synthetic model.
struct Gated {
    calls: AtomicUsize,
    started: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl ModelExecutor for Gated {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = self.started.lock().unwrap().send(());
            let _ = self.release.lock().unwrap().recv_timeout(PATIENCE);
        }
        SyntheticModel.complete(request, cancel)
    }
}

#[test]
fn ctrl_d_during_a_turn_leaves_once_the_turn_ends() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (started_tx, started) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let model = Arc::new(Gated {
        calls: AtomicUsize::new(0),
        started: Mutex::new(started_tx),
        release: Mutex::new(release_rx),
    });
    let (summary, tty) = at_terminal(
        "late",
        || local(&daemon, model),
        |tty, keys| {
            keys.press("sum it up\r");
            started.recv_timeout(PATIENCE).unwrap();
            keys.press("\x04\x04");
            tty.wait_for("(leaving when this turn ends; Ctrl-C stops it now)");
            release.send(()).unwrap();
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let reply = screen
        .iter()
        .position(|r| r == "synthetic reply: sum it up")
        .unwrap_or_else(|| panic!("the turn finished first:\n{}", screen.join("\n")));
    assert!(screen[reply + 1].starts_with("tokens: "));
    assert_eq!(last_row(&screen), "goodbye.");
    assert_eq!(
        screen.iter().filter(|r| r.starts_with("(leaving")).count(),
        1,
        "a second Ctrl-D adds nothing:\n{}",
        screen.join("\n")
    );
    assert_eq!(summary.turns, 1);
    assert_eq!(turn_entries(&summary)[0]["status"], "completed");

    // Beside a daemon, Ctrl-C would stop waiting for the turn, not stop it.
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/conversations/late/messages") => {
                let _ = gate.lock().unwrap().recv_timeout(PATIENCE);
                (200, turn_report("all summed up"))
            }
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let (_, tty) = at_terminal(
        "late",
        || live(&daemon, &mock),
        |tty, keys| {
            keys.press("sum it up\r");
            mock.wait_for_post("/v1/conversations/late/messages", 1);
            keys.press("\x04");
            tty.wait_for("(leaving when this turn ends; Ctrl-C stops waiting for it now)");
            release.send(()).unwrap();
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let reply = screen.iter().position(|r| r == "all summed up").unwrap();
    assert!(reply < screen.len() - 1);
    assert_eq!(last_row(&screen), "goodbye.");
}

#[test]
fn the_help_at_a_terminal_names_the_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (_, tty) = at_terminal(
        "help",
        || local(&daemon, Arc::new(SyntheticModel)),
        |tty, keys| {
            keys.press("/help\r/cancel\r");
            tty.wait_for("nothing to cancel");
        },
    );
    let screen = tty.screen();
    assert!(
        row_starting(
            &screen,
            "Keys: Enter sends; Alt-Enter or Ctrl-J adds a line"
        )
        .ends_with("A message typed while a turn runs steers it.")
    );
    row_starting(
        &screen,
        "  While a turn runs, Ctrl-C stops it and keeps this chat open; a message typed then steers it.",
    );
}

// ---- On a pipe -----------------------------------------------------------------------------------

#[test]
fn piped_output_is_only_replies_and_command_output() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let (daemon, _) = daemon_with_tools(&root);
    let backend = local(&daemon, note_reader());
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("pipe")
    };
    let mut script = Cursor::new(b"what's in my notes?\n\n/approvals\n".to_vec());
    let summary = run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "Found it.\napprovals: none pending\n");
    assert_eq!(summary.turns, 1);
    assert_eq!(summary.commands, 1);
}

#[test]
fn a_terminal_without_raw_mode_reads_lines_and_prompts_plainly() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let backend = local(&daemon, Arc::new(SyntheticModel));
    let mut out: Vec<u8> = Vec::new();
    let mut script = Cursor::new(b"hello\n/cancel\n".to_vec());
    run_chat_with(
        &backend,
        terminal_opts("plain"),
        Keyboard::Lines(&mut script),
        Some(&mut out),
    );
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains('\x1b'), "no escapes: {text:?}");
    assert!(
        text.starts_with("ouro-v2 chat: agent=repl session=plain"),
        "{text}"
    );
    assert!(
        text.contains("ouro[plain]> synthetic reply: hello\nouro[plain]> "),
        "{text}"
    );
    assert!(
        text.contains("  Each message runs to completion before the next line is read."),
        "{text}"
    );
    assert!(!text.contains("goodbye."), "the input just ended: {text}");
}

// ---- Beside a live daemon ------------------------------------------------------------------------

#[test]
fn status_beside_a_daemon_shows_cache_use_and_the_work_running() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let store = ArcStore::open(&bundle_db_path(&root)).unwrap();
    store
        .put_record(SUBAGENT_ARC_KIND, "child-1", &json!({"state": "running"}))
        .unwrap();
    store
        .put_record(SUBAGENT_ARC_KIND, "child-2", &json!({"state": "finished"}))
        .unwrap();
    drop(store);
    let daemon = Daemon::open(&root).unwrap();
    let started = now_ms() - 5_000;
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/v1/status") => (
                200,
                json!({"status": "ready", "paused": true, "pending_approvals": 2, "running_jobs": 1,
                "active_turns": [{"transport": "teams", "session_id": "conv-1",
                    "started_ms": started}],
                "senses": {"senses": [{"name": "cli", "status": "configured"}]}}),
            ),
            ("GET", "/v1/conversations/desk") => (
                200,
                json!({"message_count": 2, "messages": [{"role": "user", "text": "hello"},
                {"role": "assistant", "text": "hi from the daemon"}]}),
            ),
            ("POST", "/v1/conversations/desk/messages") => (200, turn_report("hi from the daemon")),
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let backend = live(&daemon, &mock);
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("desk")
    };
    let mut script = Cursor::new(b"hello\n/status\n".to_vec());
    let summary = run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "hi from the daemon");
    assert_eq!(
        lines[1],
        "status: agent=repl state=ready mode=daemon session=desk lane=outward trust=family"
    );
    assert!(lines.contains(
        &"  cache: last turn 1.1k of 1.4k input tokens from cache (78%); this chat 1.1k of 1.4k input tokens from cache (78%)"
    ), "{text}");
    assert!(lines.contains(
        &"  work: 2 approval(s) waiting; 1 job(s) running; 1 turn(s) running; 1 sub-agent(s) running; paused"
    ), "{text}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  running: teams `conv-1` for ")),
        "{text}"
    );
    assert!(lines.contains(&"  senses: cli configured"), "{text}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("  context: ~")
                && l.contains("the last turn sent 300 input tokens")),
        "{text}"
    );

    let sent = mock.posts_to("/v1/conversations/desk/messages");
    assert_eq!(
        sent[0].body,
        json!({"message": "hello", "lane": "outward", "trust": "family"})
    );
    let status = summary
        .transcript
        .iter()
        .find(|t| t["command"] == "/status")
        .unwrap();
    assert_eq!(status["work"]["sub_agents"], 1);
    assert_eq!(status["cache"]["chat"]["cache_read_tokens"], 1_100);
}

#[test]
fn compact_beside_a_daemon_asks_the_daemon_and_never_touches_the_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    for i in 0..4 {
        let message = format!("turn {i}: {}", "the launch checklist ".repeat(40));
        daemon
            .run_turn(&TurnRequest::new("long chat", &message), &SyntheticModel)
            .unwrap();
    }
    let history = std::fs::read_dir(root.join("state/sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with(".history.json"))
        .expect("the session's history file");
    let before = std::fs::read_to_string(&history).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/sessions/long%20chat/compact") => {
                match counted.fetch_add(1, Ordering::SeqCst) {
                    0 => (
                        200,
                        json!({"session": "long chat", "compacted": true, "mode": "model", "why": null,
                        "model": "synthetic-1", "before_messages": 8, "after_messages": 3,
                        "before_tokens": 2_100, "after_tokens": 420,
                        "work_frame": "goal: launch on Friday"}),
                    ),
                    1 => (
                        200,
                        json!({"compacted": true, "mode": "mechanical", "why": "no credential",
                        "before_messages": 3, "after_messages": 2, "before_tokens": 420,
                        "after_tokens": 300, "work_frame": null}),
                    ),
                    // agent.json changed after the chat started: the daemon's word wins.
                    2 => (
                        200,
                        json!({"compacted": true, "mode": "partial", "why": "one pass failed",
                        "model": "synthetic-2", "before_messages": 2, "after_messages": 2,
                        "before_tokens": 300, "after_tokens": 280, "work_frame": null}),
                    ),
                    3 => not_found(seen),
                    _ => (
                        409,
                        json!({"ok": false, "error": {"code": "lane_incomplete",
                        "message": "lane `outward` has no model"}}),
                    ),
                }
            }
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let backend = live(&daemon, &mock);
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("long chat")
    };
    let mut script = Cursor::new(b"/compact\n/compact\n/compact\n/compact\n/compact\n".to_vec());
    let summary = run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let addr = &mock.addr;
    assert_eq!(
        lines,
        [
            "compacted session `long chat` in the daemon: 8 -> 3 message(s), ~2.1k -> ~420 tokens; summarized by synthetic/synthetic-1; the active work frame carried over".to_string(),
            "compacted session `long chat` in the daemon: 3 -> 2 message(s), ~420 -> ~300 tokens; mechanical summary, no model wrote it: no credential".to_string(),
            "compacted session `long chat` in the daemon: 2 -> 2 message(s), ~300 -> ~280 tokens; summarized by synthetic-2, but part of the summary is mechanical (one pass failed)".to_string(),
            format!("compact: the daemon has no compaction endpoint yet (daemon at {addr}), so nothing changed; it still compacts session `long chat` itself before a turn passes 144k tokens"),
            "compact error: HTTP 409: lane `outward` has no model".to_string(),
        ]
    );
    let asked = mock.posts_to("/v1/sessions/long%20chat/compact");
    assert_eq!(asked.len(), 5);
    assert_eq!(asked[0].body, json!({"lane": "outward", "trust": "family"}));
    assert_eq!(
        std::fs::read_to_string(&history).unwrap(),
        before,
        "the chat left the daemon's session to the daemon"
    );
    let modes: Vec<&Value> = summary.transcript.iter().map(|t| &t["mode"]).collect();
    assert_eq!(
        modes,
        [
            &json!("model"),
            &json!("mechanical"),
            &json!("partial"),
            &Value::Null,
            &Value::Null
        ]
    );
    assert_eq!(summary.transcript[2]["summary"]["model"], "synthetic-2");
    assert_eq!(summary.transcript[3]["ok"], false);
    assert_eq!(summary.transcript[4]["ok"], false);
}

#[test]
fn reflect_reports_what_it_kept_offline_and_beside_a_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let backend = local(&daemon, Arc::new(SyntheticModel));
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("plans")
    };
    let mut script = Cursor::new(
        b"I'll send you the budget numbers by Friday, and remind me to call Jordan tomorrow.\n/reflect\n/reflect\n"
            .to_vec(),
    );
    let summary = run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[1].starts_with("reflected on session `plans`: "),
        "{text}"
    );
    let reports = lines
        .iter()
        .filter(|l| l.starts_with("reflected on session `plans`: "))
        .count();
    assert_eq!(reports, 2, "{text}");
    let first = &summary.transcript[1];
    assert_eq!(first["command"], "/reflect");
    assert_eq!(first["ok"], true);
    let promises = first["data"]["promises"].as_array().unwrap();
    for (p, line) in promises.iter().take(5).zip(lines.iter().skip(2)) {
        let quote: String = p["quotedSnippet"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(20)
            .collect();
        assert!(line.starts_with("  promise: “"), "{text}");
        assert!(line.contains(quote.trim()), "{line}");
    }
    let again = &summary.transcript[2];
    assert_eq!(again["ok"], true);
    assert_eq!(
        again["data"]["episodes_saved"],
        json!([]),
        "reflecting again saves nothing twice: {text}"
    );

    let mock = Mock::start(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/v1/sessions/plans/reflect") => (
            200,
            json!({"session": "plans", "episodes_saved": ["ep-9"], "skipped": [],
                "promises": [{"quotedSnippet": "I'll send the deck", "kind": "agent_commitment",
                    "status": "open", "sessionId": "plans", "turnIndex": 3}],
                "obligations_opened": ["ob-1"], "obligations_fulfilled": [],
                "psyche": {"proposals": []}}),
        ),
        ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
        _ => not_found(seen),
    });
    let backend = live(&daemon, &mock);
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("plans")
    };
    let mut script = Cursor::new(b"/reflect\n/new other\n/reflect\n".to_vec());
    run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let addr = &mock.addr;
    assert_eq!(
        lines,
        [
            "reflected on session `plans`: 1 episode(s) saved, 1 promise(s) found, 1 obligation(s) opened, 0 kept, 0 psyche line(s) proposed".to_string(),
            "  promise: “I'll send the deck” (agent commitment, open) [plans#3]".to_string(),
            "  episode saved: ep-9".to_string(),
            "started new session `other`".to_string(),
            format!("reflect: the daemon has no reflection endpoint yet (daemon at {addr}), so nothing was reflected"),
        ]
    );
}

#[test]
fn doctor_fits_the_bundle_check_on_a_few_lines() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let backend = local(&daemon, Arc::new(SyntheticModel));
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("doc")
    };
    let mut script = Cursor::new(b"/doctor\n".to_vec());
    let summary = run_chat(&backend, opts, &mut script, Some(&mut out));
    let text = String::from_utf8(out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("doctor: "), "{text}");
    assert!(lines.len() <= 8, "a scorecard, not a dump: {text}");
    let entry = &summary.transcript[0];
    assert_eq!(entry["command"], "/doctor");
    assert_eq!(entry["ok"], true);
    let checks = entry["data"]["checks"].as_array().unwrap();
    let failing = checks.iter().filter(|c| c["ok"] != json!(true)).count();
    assert_eq!(entry["healthy"], json!(failing == 0));
    if failing == 0 {
        assert!(lines[0].starts_with(&format!("doctor: all {} checks pass", checks.len())));
    } else {
        assert!(lines[0].starts_with(&format!(
            "doctor: {failing} of {} checks fail",
            checks.len()
        )));
    }
}

#[test]
fn ctrl_c_stops_waiting_for_a_daemon_turn_and_its_reply_still_lands() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/conversations/away/messages") => {
                let _ = gate.lock().unwrap().recv_timeout(PATIENCE);
                (200, turn_report("the long answer"))
            }
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let (summary, tty) = at_terminal(
        "away",
        || live(&daemon, &mock),
        |tty, keys| {
            keys.press("write the report\r");
            mock.wait_for_post("/v1/conversations/away/messages", 1);
            tty.wait_for("waiting for the daemon");
            tty.wait_for("Ctrl-C stops waiting; type to steer");
            keys.press("\x03");
            tty.wait_for("⏹ stopped waiting; the daemon still finishes this turn");
            tty.wait_for("ouro[away]>");
            release.send(()).unwrap();
            tty.wait_for("the long answer");
            keys.press("/quit\r");
            tty.wait_for("goodbye.");
        },
    );
    let screen = tty.screen();
    let late = screen
        .iter()
        .position(|r| r == "↳ the reply to “write the report” came in:")
        .unwrap_or_else(|| panic!("{}", screen.join("\n")));
    assert_eq!(screen[late + 1], "the long answer");
    assert!(
        !screen
            .iter()
            .any(|r| r.contains("stopped waiting for still run")),
        "the reply came in, so nothing is left running: {}",
        screen.join("\n")
    );
    let turns = turn_entries(&summary);
    assert_eq!(turns[0]["status"], "detached");
    assert_eq!(turns[1]["late"], true);
    assert_eq!(turns[1]["assistant"], "the long answer");
}

#[test]
fn guidance_for_a_daemon_turn_steers_it_or_goes_next() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let steers = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&steers);
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/conversations/live/messages") => {
                if seen.body["message"] == "draft the plan" {
                    let _ = gate.lock().unwrap().recv_timeout(PATIENCE);
                }
                let text = format!("on it: {}", seen.body["message"].as_str().unwrap_or(""));
                (200, turn_report(&text))
            }
            ("POST", "/v1/turns/live/steer") => match counted.fetch_add(1, Ordering::SeqCst) {
                0 => (202, json!({"ok": true, "session": "live"})),
                _ => (
                    409,
                    json!({"ok": false, "error": {"code": "not_steerable",
                    "message": "no turn is running in session `live`"}}),
                ),
            },
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let (summary, tty) = at_terminal(
        "live",
        || live(&daemon, &mock),
        |tty, keys| {
            keys.press("draft the plan\r");
            mock.wait_for_post("/v1/conversations/live/messages", 1);
            keys.press("keep it short\r");
            tty.wait_for("↳ steering: keep it short");
            keys.press("and add dates\r");
            tty.wait_for(
                "↳ queued: and add dates (the turn cannot take guidance now, so it goes next)",
            );
            release.send(()).unwrap();
            tty.wait_for("on it: and add dates");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    let steered = mock.posts_to("/v1/turns/live/steer");
    assert_eq!(steered[0].body, json!({"text": "keep it short"}));
    assert_eq!(steered.len(), 2);
    let screen = tty.screen();
    row_starting(&screen, "on it: draft the plan");
    assert!(
        row_starting(&screen, "tokens: 1.4k in (1.1k cached) · 20 out · ").len() > 30,
        "a daemon turn gets the line under it too"
    );
    let turns = turn_entries(&summary);
    assert_eq!(turns[0]["steered"], json!(["keep it short"]));
    assert_eq!(turns[1]["user"], "and add dates");
    assert_eq!(
        summary.turns, 2,
        "the queued message ran as a turn of its own"
    );
}

#[test]
fn leaving_with_a_turn_still_out_says_where_its_reply_goes() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let gate = Mutex::new(gate);
    let mock = Mock::start(
        move |seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/v1/conversations/bye/messages") => {
                let _ = gate.lock().unwrap().recv_timeout(PATIENCE);
                (200, turn_report("too late"))
            }
            ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
            _ => not_found(seen),
        },
    );
    let (_, tty) = at_terminal(
        "bye",
        || live(&daemon, &mock),
        |tty, keys| {
            keys.press("think hard\r");
            mock.wait_for_post("/v1/conversations/bye/messages", 1);
            keys.press("\x03");
            tty.wait_for("⏹ stopped waiting");
            keys.press("\x04");
            tty.wait_for("goodbye.");
        },
    );
    release.send(()).unwrap();
    let screen = tty.screen();
    row_starting(
        &screen,
        "note: 1 turn(s) this chat stopped waiting for still run in the daemon; their replies are saved to their sessions",
    );
}

#[test]
fn a_session_id_with_spaces_reaches_the_daemon_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let daemon = Daemon::open(&root).unwrap();
    let mock = Mock::start(|seen| match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/v1/sessions/a%2Fb%20c/reflect") => (
            200,
            json!({"session": "a/b c", "episodes_saved": [], "promises": [], "skipped": [],
                "obligations_opened": [], "obligations_fulfilled": [], "psyche": {"proposals": []}}),
        ),
        ("GET", "/v1/approvals") => (200, json!({"approvals": []})),
        _ => not_found(seen),
    });
    let backend = live(&daemon, &mock);
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("a/b c")
    };
    let mut script = Cursor::new(b"/reflect\n".to_vec());
    run_chat(&backend, opts, &mut script, Some(&mut out));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "reflected on session `a/b c`: nothing new to keep\n"
    );
    assert_eq!(mock.posts_to("/v1/sessions/a%2Fb%20c/reflect").len(), 1);
}

// ---- Beside a real daemon ------------------------------------------------------------------------

#[test]
fn beside_a_real_daemon_turns_compaction_and_reflection_go_through_its_control_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = bundle(dir.path());
    let served = Arc::new(Daemon::open(&root).unwrap());
    let mut server = ControlServer::start(
        Arc::clone(&served),
        Arc::new(SyntheticModel),
        None,
        ControlConfig {
            write_descriptor: false,
            ..ControlConfig::default()
        },
    )
    .unwrap();
    // The chat opens the bundle itself, as `ouro-v2 chat` does beside a running daemon.
    let reader = Daemon::open(&root).unwrap();
    let backend = ChatBackend::Live {
        daemon: &reader,
        client: server.client(),
        addr: server.local_addr().to_string(),
        summarizer: Summarizer::new(|| Err("the chat needs no model beside a daemon".into())),
    };
    let mut script = String::new();
    for i in 0..4 {
        let words = "the launch checklist ".repeat(40);
        script.push_str(&format!("turn {i}: {words}\n"));
    }
    script.push_str("/compact\n/reflect\n/status\n");
    let mut out: Vec<u8> = Vec::new();
    let opts = ChatOptions {
        interactive: false,
        ..terminal_opts("launch")
    };
    let summary = run_chat(
        &backend,
        opts,
        &mut Cursor::new(script.into_bytes()),
        Some(&mut out),
    );
    let text = String::from_utf8(out).unwrap();

    let replies = text
        .lines()
        .filter(|l| l.starts_with("synthetic reply: turn "))
        .count();
    assert_eq!(replies, 4, "{text}");
    let compact = summary
        .transcript
        .iter()
        .find(|t| t["command"] == "/compact")
        .unwrap();
    assert_eq!(compact["ok"], true, "{compact}");
    assert_eq!(compact["mode"], "model", "{compact}");
    assert_eq!(compact["data"]["before_messages"], 8, "{compact}");
    let line = text
        .lines()
        .find(|l| l.starts_with("compacted session `launch` in the daemon: 8 -> "))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.contains("summarized by synthetic/synthetic-1"),
        "{line}"
    );
    let kept = served.read_conversation("launch").unwrap();
    assert!(
        kept["message_count"].as_u64().unwrap() < 8,
        "the daemon's own copy of the conversation is the compacted one: {kept}"
    );
    let reflect = summary
        .transcript
        .iter()
        .find(|t| t["command"] == "/reflect")
        .unwrap();
    assert_eq!(reflect["ok"], true, "{reflect}");
    assert!(
        text.lines()
            .any(|l| l.starts_with("reflected on session `launch`: ")),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.starts_with(
            "status: agent=repl state=ready mode=daemon session=launch lane=outward trust=family"
        )),
        "{text}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("  cache: last turn ")),
        "{text}"
    );
    server.shutdown();
}
