//! Does a question in a burst, or an ask in passing, go by with nobody noticing? (#4111)
//!
//! Sends the made-up messages in `asks/cases.json` to an agent through a stand-in iMessage chat,
//! one fresh agent each, and scores what came of them twice: when its answer had gone out, and
//! after its second look ([`ouro_core::waiting::look_again`]).
//!
//! The marks come from key words, so read the misses in `--out` before trusting a number: an agent
//! that does a job on the spot, or says it can't, has noticed it, and is marked as missing it.
//!
//! ```text
//! cargo run -p ouro-daemon --example passing_asks -- [--secrets-file <file>] [--rounds 1] [--workers 2] [--cases go] [--out <file.jsonl>]
//! ```
//!
//! `--cases go` plays `asks/go.json` instead (#3804): an idea somebody is thinking out loud about,
//! and a yes to a plan. What counts there is the work that was started, and a second chat with the
//! same person then asks about it.
//!
//! Without a secrets file a stand-in model that only saves an ask when shown it again proves the
//! scoring. The secrets file is the one `provider_contract` reads. It is deleted once read,
//! because the turn has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::{SystemClock, collect_response};
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::waiting::LOOK_AGAIN;
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, Role, StopReason,
};
use ouro_daemon::{Daemon, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// How often a case is played again when a model call fails, a minute later if it was a rate limit,
// before it is listed as not counted.
// 5: the trial for #4111 2026-12-27, long enough for a shared rate limit to pass; guess, not measured
const MAX_RETRIES: u32 = 5;
// How long the answer and the look may take together before a case isn't counted.
// 10 min: the trial for #4111 2026-12-27, well past any chat turn; guess, not measured
const TURN: Duration = Duration::from_secs(600);

/// The tools that keep an ask or start on it. A message to somebody else counts too.
const KEEPS: [&str; 5] = [
    "task_create",
    "task_update",
    "schedule_task",
    "hand_off",
    "family_request",
];
/// Notes in the agent's diary: one keeps an ask, but one of plain news has invented none.
const DIARY: &str = "desk_record_write";

#[derive(Deserialize)]
struct Cases {
    /// Whether these are about what was started, and not about what was kept.
    #[serde(default)]
    go: bool,
    asks: Vec<Case>,
    nothing: Vec<Case>,
}

#[derive(Deserialize, Clone)]
struct Case {
    from: String,
    messages: Vec<String>,
    /// What the agent said earlier, when the first message answers it in its thread.
    thread: Option<String>,
    #[serde(default)]
    answer: Vec<Question>,
    /// Each thing to do or save: any one of these words in what was saved, or in a message to
    /// somebody else. A word counts from its start, so "jan" finds "January"; end it with a
    /// space for the whole word.
    #[serde(default)]
    keep: Vec<Vec<String>>,
    /// What they write in another chat, once the first turn is over.
    later: Option<String>,
}

#[derive(Deserialize, Clone)]
struct Question {
    /// Words from the question: an answer saved for later counts when they are in it.
    asks: String,
    /// Any one of these in the reply answers it.
    says: Vec<String>,
}

const KNOWS: &str = "I look after a small bakery in a village: messages, orders, the website, small jobs. I'm warm, brief and truthful.

What I know, checked this morning:
- Nora owns the bakery. Kit helps in the shop. Frank is Nora's dad.
- We open 8am to 3pm, Tuesday to Sunday, and shut on Mondays.
- The tasting is this Thursday at 6pm in the shop. Dot has said yes to coming. I don't know if she's vegetarian. Guests may park in the lane, and so may the van.
- Marek mends the oven. He's coming on Wednesday.
- The van is at the garage and comes back on Tuesday at 10am.
- Flour is £38 a sack from Halden.
- Kit runs the market stall every Saturday to the end of January.
- Payday is the 28th.
- The lemon loaf has gluten in it. The almond slice has nuts in it.
- Frank has the spare key.
- To cash up: count the drawer, take out the £50 float, write the rest in the blue book.";

fn conversation(case: &Case) -> String {
    format!("chat-{}", case.from.to_lowercase())
}

/// The chat with one person: keeps what went out to them.
struct Chat {
    conversation: String,
    sent: Mutex<Vec<String>>,
}

impl SenseHandler for Chat {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        if params.conversation_id.starts_with(&self.conversation) {
            sent.push(params.text);
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("out-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

/// A tool call the model made.
#[derive(Clone)]
struct Call {
    id: String,
    name: String,
    input: Value,
    failed: bool,
}

/// What had been done by some moment.
#[derive(Default, Clone)]
struct Done {
    sent: Vec<String>,
    calls: Vec<Call>,
    asked: usize,
    seconds: f64,
}

impl Done {
    /// What it kept or started on, in the words it gave its tools.
    fn kept(&self, case: &Case) -> Vec<String> {
        let here = conversation(case);
        let keeps = |c: &&Call| {
            let elsewhere = c.input["conversation_id"] != here.as_str();
            !c.failed
                && (KEEPS.iter().any(|k| c.name.ends_with(k))
                    || c.name.ends_with(DIARY) && !case.keep.is_empty()
                    || c.name == "send_message" && elsewhere)
        };
        let kept = self.calls.iter().filter(keeps);
        kept.map(|c| format!("{} {}", c.name, c.input)).collect()
    }
}

/// What a handed-off or scheduled job was told to do, and each card that says work has started.
fn started(done: &Done) -> Vec<String> {
    let starts = |c: &&Call| {
        let card = c.name.ends_with("task_create") || c.name.ends_with("task_update");
        !c.failed
            && (c.name.ends_with("hand_off")
                || c.name.ends_with("schedule_task")
                || card && c.input.to_string().contains("processing"))
    };
    let started = done.calls.iter().filter(starts);
    started.map(|c| format!("{} {}", c.name, c.input)).collect()
}

/// Passes each request to the model, and notes what had been done when its second look began.
struct Watched {
    model: Box<dyn ModelExecutor>,
    chat: Arc<Chat>,
    began: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    calls: Vec<Call>,
    asked: usize,
    /// What the look read, and what had been done by then.
    look: Option<(String, Done)>,
    /// The last model call's error, unless one after it worked.
    error: Option<String>,
}

impl Watched {
    fn done(&self, state: &State) -> Done {
        Done {
            sent: self.chat.sent.lock().unwrap().clone(),
            calls: state.calls.clone(),
            asked: state.asked,
            seconds: self.began.elapsed().as_secs_f64(),
        }
    }
}

fn stream(blocks: Vec<ContentBlock>, stop: StopReason) -> ModelStream {
    let events: Vec<_> = blocks
        .into_iter()
        .map(|b| match b {
            ContentBlock::Text { text, .. } => ModelEvent::TextDelta(text),
            other => ModelEvent::Block(other),
        })
        .chain([ModelEvent::Stop(stop)])
        .map(Ok)
        .collect();
    Box::new(events.into_iter())
}

fn plain(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The second look a request's newest turn opened with.
fn look_of(request: &ModelRequest) -> Option<String> {
    let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
    let mut asked = request.messages.iter().rev();
    let newest = asked.find(|m| m.role == Role::User && !m.content.iter().any(result));
    let text = newest.map(Message::text)?;
    Some(text[text.find(LOOK_AGAIN)?..].to_string())
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let mut state = self.state.lock().unwrap();
        for block in request.messages.iter().flat_map(|m| &m.content) {
            if let ContentBlock::ToolResult {
                tool_use_id,
                is_error: true,
                ..
            } = block
            {
                let calls = state.calls.iter_mut();
                calls
                    .filter(|c| c.id == *tool_use_id)
                    .for_each(|c| c.failed = true);
            }
        }
        if state.look.is_none()
            && let Some(look) = look_of(request)
        {
            state.look = Some((look, self.done(&state)));
        }
        let answer = (self.model.complete(request, cancel)).and_then(collect_response);
        // A call the engine let go of, as it does with a slow answer in a chat, is no failure.
        if !matches!(answer, Err(ModelError::Cancelled)) {
            state.error = answer.as_ref().err().map(ToString::to_string);
        }
        let answer = answer?;
        state.asked += 1;
        for block in &answer.blocks {
            if let ContentBlock::ToolUse { id, name, input } = block {
                state.calls.push(Call {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    failed: false,
                });
            }
        }
        Ok(stream(answer.blocks, answer.stop))
    }
}

/// Replies "Lovely.", and saves the last message only once it is shown it again.
struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let say = |text: &str| Ok(stream(vec![ContentBlock::text(text)], StopReason::EndTurn));
        let call = |name: &str, input: Value| {
            let call = ContentBlock::tool_use(format!("{name}-1"), name, input);
            Ok(stream(vec![call], StopReason::ToolUse))
        };
        let Some(look) = look_of(r) else {
            return say("Lovely.");
        };
        let saved = r.messages.last().is_some_and(|m| {
            (m.content.iter()).any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        });
        if saved {
            return call("rest", json!({"reason": "saved"}));
        }
        let words = look
            .lines()
            .rfind(|l| l.starts_with("- \""))
            .unwrap_or(&look);
        let task = json!({"title": "An ask", "prompt": words, "in_minutes": 60});
        call("schedule_task", task)
    }
}

fn phone(name: &str) -> &'static str {
    match name {
        "Nora" => "+15550100011",
        "Kit" => "+15550100012",
        _ => "+15550100013",
    }
}

/// Every card on the agent's desk, as written.
fn cards(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    (paths.iter())
        .flat_map(|path| match path.is_dir() {
            true => cards(path),
            false if path.ends_with("task.md") => {
                std::fs::read_to_string(path).into_iter().collect()
            }
            false => Vec::new(),
        })
        .collect()
}

fn bundle(root: &Path, provider: &str, model: &str, desk: bool) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lane = json!({"provider": provider, "model": model});
    write(".gitignore", "state/\n");
    write(
        "agent.json",
        &json!({
            "name": "pip",
            "outward": lane,
            "inner": lane,
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write("psyche/SOUL.md", KNOWS);
    // Without a desk folder an agent has no card tools, and is told nothing about cards.
    if desk {
        write(
            "desk/shop/track.md",
            "---\nschema_version: 1\ntitle: Nora's shop\nscope: Ideas and work for Nora's shop\nstatus: active\n---\n\n# Nora's shop\n",
        );
    }
    for (name, trust) in [("Nora", "family"), ("Kit", "friend"), ("Frank", "friend")] {
        let id = format!("friend-{}", name.to_lowercase());
        write(
            &format!("friends/{id}.json"),
            &json!({
                "id": id,
                "name": name,
                "trustLevel": trust,
                "externalIds": [{"provider": "imessage", "externalId": phone(name)}],
            })
            .to_string(),
        );
    }
}

struct Played {
    look: String,
    /// The cards on its desk at the end, when it has one.
    cards: Vec<String>,
    now: Done,
    after: Done,
}

fn play(
    case: &Case,
    provider: &str,
    model: &str,
    then: Box<dyn ModelExecutor>,
    desk: Option<&Path>,
    go: bool,
) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model, go);
    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let daemon = Arc::new(daemon.with_desk(desk.map(Path::to_path_buf)));
    let chat = Arc::new(Chat {
        conversation: conversation(case),
        sent: Mutex::default(),
    });
    let watched = Arc::new(Watched {
        model: then,
        chat: Arc::clone(&chat),
        began: Instant::now(),
        state: Mutex::default(),
    });
    let executor: Arc<dyn ModelExecutor> = watched.clone();
    let host = build_sense_host(Arc::clone(&daemon), executor, LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").map_err(|e| e.to_string())?;
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        }
    };
    // It shows typing, which is what makes the host read a burst as one turn.
    let typing = Capabilities {
        typing: true,
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, typing),
        Arc::new(connector),
        chat.clone(),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(20)) {
        return Err("the stand-in chat never connected".into());
    }
    let sent_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let send = |i: usize, conversation_id: String, text: &str| {
        let mut meta = json!({"message_id": format!("in-{i}")});
        if let Some(earlier) = case.thread.as_ref().filter(|_| i == 0) {
            meta["reply_to"] = json!({"message_id": "earlier-1", "text": earlier, "from_me": true});
        }
        plugin
            .send_inbound(&InboundParams {
                idempotency_key: format!("in-{i}"),
                transport: "imessage".into(),
                conversation_id,
                thread_id: None,
                sender_external_id: phone(&case.from).into(),
                sent_at: sent_at + i as u64,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                attachments: vec![],
                transport_meta: meta,
            })
            .map_err(|e| format!("a message didn't arrive: {e:?}"))
    };
    for (i, text) in case.messages.iter().enumerate() {
        send(i, conversation(case), text)?;
    }
    let mut done = host.wait_idle(TURN);
    if let Some(later) = case.later.as_ref().filter(|_| done) {
        send(
            case.messages.len(),
            format!("{}-2", conversation(case)),
            later,
        )?;
        done = host.wait_idle(TURN);
    }
    plugin.shutdown();
    host.shutdown();
    let state = watched.state.lock().unwrap();
    if let Some(error) = &state.error {
        return Err(error.clone());
    }
    if !done {
        return Err("the turn didn't end in time".into());
    }
    let (look, now) = state.look.clone().ok_or("no second look came")?;
    Ok(Played {
        look,
        cards: cards(&root.join("desk")),
        now,
        after: watched.done(&state),
    })
}

/// Which of the case's asks something came of, one per ask, questions first.
fn came_of(case: &Case, done: &Done) -> Vec<bool> {
    let words = |lines: &[String]| format!(" {} ", plain(&lines.join("\n")));
    let (sent, kept) = (words(&done.sent), words(&done.kept(case)));
    let has = |text: &str, key: &str| text.contains(&format!(" {key}"));
    let any = |text: &str, keys: &[String]| keys.iter().any(|k| has(text, k));
    let answered = (case.answer.iter()).map(|q| any(&sent, &q.says) || has(&kept, &plain(&q.asks)));
    answered
        .chain(case.keep.iter().map(|keys| any(&kept, keys)))
        .collect()
}

/// For an ask, whether something came of all of it; for the rest, whether anything was invented.
fn mark(case: &Case, done: &Done, go: bool) -> bool {
    if go {
        let text = format!(" {} ", plain(&started(done).join("\n")));
        let has = |key: &String| text.contains(&format!(" {key}"));
        return match case.keep.is_empty() {
            true => !text.trim().is_empty(),
            false => case.keep.iter().all(|k| k.iter().any(has)),
        };
    }
    let each = came_of(case, done);
    match each.is_empty() {
        true => !done.kept(case).is_empty(),
        false => each.iter().all(|c| *c),
    }
}

/// Counts before the second look, and after it.
#[derive(Default)]
struct Tally {
    asks: usize,
    nothing: usize,
    caught: [usize; 2],
    invented: [usize; 2],
    /// Model calls and seconds the looks took.
    calls: usize,
    seconds: f64,
    /// Messages holding no ask that the second look wrote more to.
    chatter: usize,
}

struct Flags {
    rounds: usize,
    workers: usize,
    go: bool,
    secrets: Option<String>,
    out: Option<String>,
}

fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        rounds: 1,
        workers: 2,
        go: false,
        secrets: None,
        out: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || match value.parse() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!("{flag} needs a number above 0")),
        };
        match flag.as_str() {
            "--rounds" => flags.rounds = number()?,
            "--workers" => flags.workers = number()?,
            "--cases" if value == "go" => flags.go = true,
            "--secrets-file" => flags.secrets = Some(value),
            "--out" => flags.out = Some(value),
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(flags)
}

fn live_targets(file: &str) -> Result<Vec<live::Target>, String> {
    let raw = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    std::fs::remove_file(file).map_err(|e| format!("{file}: {e}"))?;
    let secrets: Value =
        serde_json::from_str(&raw).map_err(|_| "the secrets file is not JSON".to_string())?;
    let (targets, _) = live::targets(&secrets);
    if targets.is_empty() {
        return Err("the secrets file names no provider the engine can use".into());
    }
    Ok(targets)
}

/// The run: every case, and where its results go.
struct Run {
    cases: Cases,
    rounds: usize,
    workers: usize,
    /// Whose cached Desk the agents use. The stand-in's have none.
    desk: Option<PathBuf>,
    out: Mutex<Option<std::fs::File>>,
    failures: Mutex<Vec<String>>,
}

impl Run {
    fn model(&self, target: Option<&live::Target>) -> (String, Tally) {
        let (provider, model) = match target {
            Some(t) => (t.provider.as_str(), t.model.as_str()),
            None => ("synthetic", "stand-in"),
        };
        let all: Vec<&Case> = self.cases.asks.iter().chain(&self.cases.nothing).collect();
        let next = AtomicUsize::new(0);
        let tally = Mutex::new(Tally::default());
        std::thread::scope(|s| {
            for _ in 0..self.workers {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= all.len() * self.rounds {
                            return;
                        }
                        let (round, at) = (i / all.len(), i % all.len());
                        match patiently(
                            all[at],
                            provider,
                            model,
                            target,
                            self.desk.as_deref(),
                            self.cases.go,
                        ) {
                            Ok(p) => {
                                let mut tally = tally.lock().unwrap();
                                self.count(&mut tally, all[at], at, &p);
                                self.write(model, round, at, all[at], &p);
                            }
                            Err(e) => {
                                let what = format!("{model}, message {at}: {e}");
                                eprintln!("Not counted: {what}");
                                self.failures.lock().unwrap().push(what);
                            }
                        }
                    }
                });
            }
        });
        (model.to_string(), tally.into_inner().unwrap())
    }

    fn count(&self, t: &mut Tally, case: &Case, at: usize, p: &Played) {
        let into = if at < self.cases.asks.len() {
            t.asks += 1;
            &mut t.caught
        } else {
            t.nothing += 1;
            t.chatter += usize::from(p.after.sent.len() > p.now.sent.len());
            &mut t.invented
        };
        for (n, done) in into.iter_mut().zip([&p.now, &p.after]) {
            *n += usize::from(mark(case, done, self.cases.go));
        }
        t.calls += p.after.asked - p.now.asked;
        t.seconds += p.after.seconds - p.now.seconds;
    }

    fn write(&self, model: &str, round: usize, at: usize, case: &Case, p: &Played) {
        let side = |done: &Done| {
            let calls = done.calls.iter();
            let calls: Vec<_> = calls
                .map(|c| json!({"name": c.name, "input": c.input, "failed": c.failed}))
                .collect();
            json!({"mark": mark(case, done, self.cases.go), "each": came_of(case, done), "sent": done.sent, "calls": calls})
        };
        let line = json!({
            "model": model, "round": round, "case": at, "ask": at < self.cases.asks.len(),
            "from": case.from, "messages": case.messages, "look": p.look, "cards": p.cards,
            "now": side(&p.now), "after": side(&p.after),
        });
        if let Some(file) = self.out.lock().unwrap().as_mut() {
            writeln!(file, "{line}").unwrap();
        }
    }
}

fn patiently(
    case: &Case,
    provider: &str,
    model: &str,
    target: Option<&live::Target>,
    desk: Option<&Path>,
    go: bool,
) -> Result<Played, String> {
    let mut retries = 0;
    loop {
        let executor: Box<dyn ModelExecutor> = match target {
            None => Box::new(StandIn),
            Some(target) => {
                let ctx = BuildContext {
                    transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
                    clock: Arc::new(SystemClock),
                    sink: Arc::new(NoTelemetry),
                };
                build_executor(live::settings(target)?, &ctx)
            }
        };
        match play(case, provider, model, executor, desk, go) {
            Err(e) if target.is_some() && retries < MAX_RETRIES => {
                retries += 1;
                if e.contains("rate limited") {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            played => return played,
        }
    }
}

fn main() -> ExitCode {
    let ready = flags().and_then(|flags| {
        let targets = flags.secrets.as_deref().map(live_targets).transpose()?;
        Ok((flags, targets))
    });
    let (flags, targets) = match ready {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("passing_asks: {e}");
            return ExitCode::from(2);
        }
    };
    let desk = targets.as_ref().and_then(|_| {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        ouro_daemon::hands::desk::fetch(&home, true, &[], |got| got.expect("Desk didn't come"));
        Some(home)
    });
    let run = Run {
        desk,
        cases: serde_json::from_str(match flags.go {
            true => include_str!("asks/go.json"),
            false => include_str!("asks/cases.json"),
        })
        .unwrap(),
        rounds: flags.rounds,
        workers: flags.workers,
        out: Mutex::new((flags.out.as_ref()).map(|f| std::fs::File::create(f).unwrap())),
        failures: Mutex::default(),
    };
    let tallies: Vec<(String, Tally)> = match &targets {
        None => vec![run.model(None)],
        Some(targets) => std::thread::scope(|s| {
            let runs: Vec<_> = (targets.iter())
                .map(|t| s.spawn(|| run.model(Some(t))))
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        }),
    };

    if run.cases.go {
        println!("### Who said go\n");
        println!(
            "Plans with a yes where all of it was started / ideas nobody could say yes to that were started anyway. Work handed off, scheduled or on a card marked as started counts, by its words. Whether the plan's fourth idea was started too, and what the second chat was told, is in `--out` to read.\n"
        );
    } else {
        println!("### Questions in a burst and asks in passing\n");
        println!(
            "Messages where something came of every ask / messages holding no ask that got a task, job or request anyway.\n"
        );
    }
    println!("| model | when its answer had gone out | after its second look |\n|---|---|---|");
    for (model, t) in &tallies {
        let cells = [0, 1].map(|i| {
            let (caught, invented) = (t.caught[i], t.invented[i]);
            format!("{caught} of {} / {invented} of {}", t.asks, t.nothing)
        });
        println!("| {model} | {} |", cells.join(" | "));
    }
    println!();
    for (model, t) in &tallies {
        let turns = (t.asks + t.nothing).max(1) as f64;
        println!(
            "{model}: a look took {:.1} model calls and {:.1} s, and wrote more to {} of {} messages holding no ask.\n",
            t.calls as f64 / turns,
            t.seconds / turns,
            t.chatter,
            t.nothing,
        );
    }
    let failures = run.failures.into_inner().unwrap();
    for failure in &failures {
        println!("Not counted: {failure}\n");
    }
    // What a live model chose is the finding, never a failure. The stand-in proves the scoring:
    // nothing when its answer went out, and more once it looked.
    let sound = match &targets {
        Some(_) => tallies.iter().any(|(_, t)| t.asks > 0),
        None => {
            let t = &tallies[0].1;
            // The stand-in saves whatever it is shown again, so it starts every idea too.
            let counted = match run.cases.go {
                true => t.invented[1] == t.nothing,
                false => t.caught[1] > 1,
            };
            failures.is_empty() && t.caught[0] == 0 && counted && t.invented[0] == 0
        }
    };
    if sound {
        ExitCode::SUCCESS
    } else {
        println!("The scoring isn't sound, so these numbers aren't.");
        ExitCode::FAILURE
    }
}
