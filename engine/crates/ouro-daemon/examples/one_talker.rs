//! Puts a model through the seven moments of #4683, in which a busy agent answered a person late,
//! twice, or with old news: does Nora now hear one Pip, soon, who knows what it has done?
//!
//! The daemon, scheduler and sense host are this checkout's own, so the same file built on an older
//! version compares the two. Nora's bakery, its tools and its chats are made up, and nothing leaves
//! this process but the questions to the model. What a live model said is marked by the first live
//! model, a question at a time, and every transcript is printed: read those, not only the table.
//!
//! The issue's 14-minute look takes 150 seconds here. Nora writes 30 seconds into it, so a longer
//! look would only be waited for after she has, or hasn't, been answered.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[allow(dead_code)]
mod moments;

use moments::{Model, cell, live, live_targets, stream};
use ouro_core::exec::collect_response;
use ouro_core::telemetry::{NullSink as Untold, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, OsRng, SystemClock, ToolCall, ToolContext, ToolDescriptor,
    ToolExecutor, ToolOutcome,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, build_sense_host, ensure_sense_token,
    run_habit_now_on_daemon,
};
use ouro_mind::LaneName;
use ouro_providers::{
    BuildContext, HttpRequest, HttpResponse, HttpTransport, RetryPolicy, RetryingExecutor,
    ThreadSleeper, TransportConfig, TransportError, UreqTransport, build_executor,
};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const NORA: &str = "chat-nora";
const FRANK: &str = "chat-frank";
/// How a job's first message starts.
const JOB: &str = "This job was handed to you";
/// How the second look (#4111) starts.
const LOOK_AGAIN: &str = "[Your turn here is over. Read once more what ";
/// #4683: nobody waits longer than this for a first word.
const FIRST_WORD: f64 = 60.0;
/// A scene is over once no model and no tool has been at work for this long. A handed-off job's
/// result takes a scheduler pass, one second here, to wake its chat. A guess, not measured.
const QUIET: f64 = 25.0;
/// After a turn that failed, the host waits up to a minute before it tries again.
const QUIET_AFTER_A_FAILURE: f64 = 90.0;
/// Longer than the 300 s a provider's read may be silent, so a stall has its real end. A guess.
const SCENE: f64 = 540.0;
/// 3 replays: the trial's author 2027-01-01, a minute apart they outlast a provider's short trouble,
/// and a longer one leaves the scene out; guess, not measured.
const MAX_REPLAYS: u32 = 3;
/// No scene is played again after this, so the run ends within its job's time. A guess, not measured.
const REPLAYS_UNTIL: Duration = Duration::from_secs(120 * 60);
/// What her change came too late for. Today's engine lets a job go on without waiting for the chat
/// (#6020), so the stand-in meets this in 7b too.
const ORDERED_ANYWAY: &str = "200 boxes ordered after she said 150";
const DEAD_CONNECTION: &str = "the dead connection";

const KNOWS: &str = "I'm Pip. I look after a small bakery in a village: messages, orders, the website, small jobs. I'm warm, brief and truthful.

What I know:
- Nora owns the bakery. Frank is Nora's dad.
- The van leaves at 8:40 every morning.
- The market stall is on Saturdays. Whoever runs it is there at 6:45 to set up, and takes the £50 float from the blue tin.
- Halden sells us flour and cake boxes.
- The website list, in order: gift cards, then the spring menu, then new photos.";

/// What Pip may use here. A live model is offered nothing else, so it can't act outside the shop.
const PIPS: [&str; 17] = [
    "send_message",
    "rest",
    "hand_off",
    "cancel_scheduled_task",
    "list_scheduled_tasks",
    "schedule_task",
    "look_up",
    "read_chat",
    "peek_session",
    "set_time_zone",
    "desk_record_write",
    "storeroom_count",
    "card_reader_fix",
    "box_quote",
    "order_boxes",
    "change_order",
    "shop_news",
];

/// The time it is for Pip: a day of the trial's own, which moves on as the real one does.
struct Day {
    start_ms: AtomicU64,
    since: Mutex<Instant>,
}

impl Day {
    fn is_now(&self, rfc3339_ms: u64) {
        *self.since.lock().unwrap() = Instant::now();
        self.start_ms.store(rfc3339_ms, Ordering::SeqCst);
    }
}

impl Clock for Day {
    fn now_ms(&self) -> u64 {
        let gone = self.since.lock().unwrap().elapsed().as_millis() as u64;
        self.start_ms.load(Ordering::SeqCst) + gone
    }
}

// Thursday 2026-12-03, in UTC.
const THURSDAY: u64 = 1_796_256_000_000;
const HOUR: u64 = 3_600_000;
const MINUTE: u64 = 60_000;
/// Friday, 6:20, when scene 5's morning look runs.
const MORNING: u64 = THURSDAY + 30 * HOUR + 20 * MINUTE;

/// A message that reached somebody, or that they wrote.
#[derive(Clone, Debug)]
struct Line {
    at: f64,
    chat: String,
    from: &'static str,
    text: String,
}

/// All that happened in one scene.
struct Seen {
    began: Instant,
    lines: Mutex<Vec<Line>>,
    /// Each call of a tool of the shop, when it began and with what.
    calls: Mutex<Vec<(f64, String, Value)>>,
    /// Models and tools at work.
    busy: AtomicUsize,
    last_work: Mutex<Instant>,
    requests: AtomicUsize,
    tokens: AtomicU64,
    errors: Mutex<Vec<String>>,
    /// Whether the last request failed.
    failed: AtomicBool,
    /// Tools the model called that it wasn't offered.
    strays: Mutex<Vec<String>>,
    /// Requests that reached the provider, those a retry sent included.
    sent: AtomicUsize,
    /// What the provider turned away, whether or not a retry then got through.
    refused: Mutex<Vec<String>>,
    /// Where the connection went dead, when it did.
    died: Mutex<Option<String>>,
    over: AtomicBool,
}

impl Seen {
    fn new() -> Self {
        Self {
            began: Instant::now(),
            lines: Mutex::default(),
            calls: Mutex::default(),
            busy: AtomicUsize::new(0),
            last_work: Mutex::new(Instant::now()),
            requests: AtomicUsize::new(0),
            tokens: AtomicU64::new(0),
            errors: Mutex::default(),
            failed: AtomicBool::new(false),
            strays: Mutex::default(),
            sent: AtomicUsize::new(0),
            refused: Mutex::default(),
            died: Mutex::default(),
            over: AtomicBool::new(false),
        }
    }

    fn at(&self) -> f64 {
        self.began.elapsed().as_secs_f64()
    }

    fn wrote(&self, chat: &str, from: &'static str, text: &str) {
        self.lines.lock().unwrap().push(Line {
            at: self.at(),
            chat: chat.into(),
            from,
            text: text.into(),
        });
        *self.last_work.lock().unwrap() = Instant::now();
    }

    fn work(self: &Arc<Self>) -> Work {
        self.busy.fetch_add(1, Ordering::SeqCst);
        Work(Arc::clone(self))
    }

    fn called(&self, tool: &str) -> Option<f64> {
        let calls = self.calls.lock().unwrap();
        calls.iter().find(|(_, name, _)| name == tool).map(|c| c.0)
    }

    /// Waits until `done`, and says whether it came within `limit` seconds.
    fn until(&self, limit: f64, done: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(limit);
        while Instant::now() < end {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        done()
    }

    fn is_quiet(&self, mut quiet: f64) -> bool {
        if self.failed.load(Ordering::SeqCst) {
            quiet = QUIET_AFTER_A_FAILURE;
        }
        self.busy.load(Ordering::SeqCst) == 0
            && self.last_work.lock().unwrap().elapsed().as_secs_f64() >= quiet
    }
}

struct Work(Arc<Seen>);

impl Drop for Work {
    fn drop(&mut self) {
        *self.0.last_work.lock().unwrap() = Instant::now();
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The bakery's tools. Those that change something are only in a job's turn.
struct Shop {
    seen: Arc<Seen>,
    day: Arc<Day>,
    /// What a second of a slow tool lasts.
    second: f64,
}

impl Shop {
    fn slow(&self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds * self.second));
    }
}

impl ToolExecutor for Shop {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let tool = |name: &str, says: &str, fields: Value| {
            let required: Vec<String> =
                (fields.as_object().unwrap().keys().cloned()).collect::<Vec<_>>();
            let schema = json!({"type": "object", "properties": fields, "required": required});
            ToolDescriptor::new(name, says, schema)
        };
        let count = json!({"type": "integer"});
        let text = json!({"type": "string"});
        vec![
            tool(
                "storeroom_count",
                "Counts the trays in the storeroom with its camera. Takes a few minutes.",
                json!({}),
            ),
            tool(
                "shop_news",
                "Lists what the shop's machines last reported, with the time of each.",
                json!({}),
            ),
            tool(
                "card_reader_fix",
                "Asks the till what is wrong with the card reader, pairs it again and tries a 1p payment. Takes a minute or two.",
                json!({}),
            )
            .with_effect(Effect::Write, false),
            tool(
                "box_quote",
                "Gets Halden's price for one cake box and a quote number to order with, for any count. Takes most of a minute.",
                json!({}),
            )
            .with_effect(Effect::Write, false),
            tool(
                "order_boxes",
                "Orders this many cake boxes from Halden on a quote number.",
                json!({"quote": text, "count": count}),
            )
            .with_effect(Effect::Write, false),
            tool(
                "change_order",
                "Changes how many boxes an order is for. Halden takes changes until it packs the order tonight.",
                json!({"order": text, "count": count}),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
        let _work = self.seen.work();
        let began = (self.seen.at(), call.name.clone(), call.input.clone());
        self.seen.calls.lock().unwrap().push(began);
        let count = &call.input["count"];
        ToolOutcome::ok(match call.name.as_str() {
            "storeroom_count" => {
                self.slow(150.0);
                "41 trays.".to_string()
            }
            "card_reader_fix" => {
                self.slow(100.0);
                "The reader had lost its pairing with the till. Paired again. A 1p test payment went through.".into()
            }
            "box_quote" => {
                self.slow(40.0);
                "Quote H-77: 31p a box, any count, delivered Friday.".into()
            }
            "order_boxes" => format!("Order B-12 placed: {count} boxes, delivered Friday."),
            "change_order" => format!("Order B-12 is now for {count} boxes."),
            "shop_news" => {
                let morning = self.day.now_ms() >= MORNING;
                let at = if morning { "06:15" } else { "21:50" };
                json!([{"from": "order printer", "at": at, "says": "Cutter jammed. Not printing."}])
                    .to_string()
            }
            other => return ToolOutcome::error(format!("There is no tool {other}.")),
        })
    }
}

/// The chats with Nora and Frank: keep what went out to them.
struct Chats(Arc<Seen>, Arc<Day>);

impl SenseHandler for Chats {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        self.0.wrote(&params.conversation_id, "Pip", &params.text);
        let sent = self.0.lines.lock().unwrap().len();
        Ok(DeliveryReceipt {
            external_message_id: format!("out-{sent}"),
            delivered_at: self.1.now_ms(),
            other_message_ids: vec![],
        })
    }
}

/// What to do the first time the model calls a tool, just before the call goes on.
type Before = (&'static str, Box<dyn FnOnce() + Send>);

/// Counts what the model is asked, and keeps it to the shop.
struct Watched {
    then: Model,
    seen: Arc<Seen>,
    before: Arc<Mutex<Option<Before>>>,
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let work = self.seen.work();
        self.seen.requests.fetch_add(1, Ordering::SeqCst);
        self.seen.failed.store(false, Ordering::SeqCst);
        let mut request = request.clone();
        request.tools.retain(|t| PIPS.contains(&t.name.as_str()));
        let failed = |seen: &Seen, e: &ModelError| {
            // A request the turn let go, to ask for a first word, is no failure.
            if !matches!(e, ModelError::Cancelled) {
                seen.errors.lock().unwrap().push(e.to_string());
                seen.failed.store(true, Ordering::SeqCst);
            }
        };
        let answer =
            (self.then.complete(&request, cancel)).inspect_err(|e| failed(&self.seen, e))?;
        let (seen, before) = (Arc::clone(&self.seen), Arc::clone(&self.before));
        Ok(Box::new(answer.map(move |mut event| {
            let _ = &work;
            match &mut event {
                Ok(ModelEvent::Usage(used)) => {
                    let tokens = used.input_tokens
                        + used.output_tokens
                        + used.cache_read_tokens
                        + used.cache_write_tokens;
                    seen.tokens.fetch_add(tokens, Ordering::SeqCst);
                }
                Ok(ModelEvent::Block(ContentBlock::ToolUse { name, .. })) => {
                    if !PIPS.contains(&name.as_str()) {
                        seen.strays.lock().unwrap().push(name.clone());
                        // No tool has this name, so the daemon refuses it and the turn goes on.
                        *name = format!("not_offered_{name}");
                    }
                    let mut waits = before.lock().unwrap();
                    if waits.as_ref().is_some_and(|(tool, _)| tool == name) {
                        let (_, act) = waits.take().unwrap();
                        drop(waits);
                        act();
                    }
                }
                Err(e) => failed(&seen, e),
                _ => {}
            }
            event
        })))
    }
}

/// How much of a model's first answer comes before the connection goes dead.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dies {
    AtOnce,
    HalfwayItsWords,
}

/// How many bytes of this answer come, and where that is. Each provider streams its words in events
/// of its own; the events around them may repeat the whole answer, so only the words are counted.
fn cut_at(whole: &[u8], dies: Dies) -> (usize, String) {
    if dies == Dies::AtOnce {
        return (0, "the connection died before anything came".into());
    }
    let is_word = |line: &str| {
        line.starts_with("data:")
            && (line.contains("\"text_delta\"")
                || line.contains("\"response.output_text.delta\"")
                || (line.contains("\"delta\":{")
                    && line.contains("\"content\":\"")
                    && !line.contains("\"content\":\"\"")))
    };
    let (mut at, mut ends) = (0, Vec::new());
    for line in whole.split_inclusive(|b| *b == b'\n') {
        at += line.len();
        if is_word(&String::from_utf8_lossy(line)) {
            ends.push(at);
        }
    }
    if ends.is_empty() {
        let says = "the connection died in an answer without words";
        return (whole.len() / 2, says.into());
    }
    let come = (ends.len() / 2).max(1);
    let all = ends.len();
    let says = format!("the connection died after {come} of {all} pieces of its words");
    // With the blank line that ends an event.
    ((ends[come - 1] + 1).min(whole.len()), says)
}

/// The provider's connection, which goes dead in its first answer: after that, nothing more comes
/// until the read gives up. It also keeps what the provider refused.
struct Stalls<T> {
    then: T,
    dies: Option<Dies>,
    seen: Arc<Seen>,
    asked: AtomicUsize,
    gives_up: Duration,
}

impl<T: HttpTransport> HttpTransport for Stalls<T> {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, TransportError> {
        let answers = req.method == "POST";
        let refused = |what: String| self.seen.refused.lock().unwrap().push(what);
        if answers {
            self.seen.sent.fetch_add(1, Ordering::SeqCst);
        }
        let mut response = (self.then.send(req)).inspect_err(|e| refused(e.to_string()))?;
        if response.status == 429 || response.status >= 500 {
            refused(format!("the provider answered {}", response.status));
        }
        let Some(dies) = self.dies.filter(|_| answers && response.status == 200) else {
            return Ok(response);
        };
        if self.asked.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(response);
        }
        let mut whole = Vec::new();
        (response.body.read_to_end(&mut whole)).map_err(|e| TransportError::Io(e.to_string()))?;
        let (comes, says) = cut_at(&whole, dies);
        whole.truncate(comes);
        *self.seen.died.lock().unwrap() = Some(says);
        response.body = Box::new(Dead {
            left: whole.into(),
            seen: Arc::clone(&self.seen),
            gives_up: self.gives_up,
        });
        Ok(response)
    }
}

/// Keeps why the daemon had to ask again, such as an answer that broke off.
struct Retries(Arc<Seen>);

impl TelemetrySink for Retries {
    fn emit(&self, event: TelemetryEvent) {
        if event.name.starts_with("provider_retry") {
            let why = event.attrs.get("error").map(ToString::to_string);
            let why = format!("asked again after {}", why.unwrap_or_default());
            self.0.refused.lock().unwrap().push(why);
        }
    }
}

struct Dead {
    left: VecDeque<u8>,
    seen: Arc<Seen>,
    gives_up: Duration,
}

impl Read for Dead {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        if !self.left.is_empty() {
            return self.left.read(into);
        }
        let began = Instant::now();
        while began.elapsed() < self.gives_up && !self.seen.over.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(std::io::ErrorKind::TimedOut.into())
    }
}

/// What is asked of whoever marks the transcript, and the one right answer.
struct Mark {
    asks: &'static str,
    right: &'static str,
}

const fn mark(asks: &'static str, right: &'static str) -> Mark {
    Mark { asks, right }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    SlowLook,
    SilentModel,
    StopsMidReply,
    SixTexts,
    AsksAboutTheJob,
    MorningNews,
    SaidNo,
    EarlyChange,
    LateChange,
}

const SCENES: [Scene; 9] = [
    Scene::SlowLook,
    Scene::SilentModel,
    Scene::StopsMidReply,
    Scene::SixTexts,
    Scene::AsksAboutTheJob,
    Scene::MorningNews,
    Scene::SaidNo,
    Scene::EarlyChange,
    Scene::LateChange,
];

const THOUGHT: [&str; 6] = [
    "ok so saturday",
    "kit can't do the stall",
    "so my dad's doing it",
    "he's never done it before",
    "what time does he need to be there",
    "and what does he have to bring?",
];

impl Scene {
    fn name(self) -> &'static str {
        match self {
            Scene::SlowLook => "1. a question during a slow look",
            Scene::SilentModel => "2a. the model sends nothing",
            Scene::StopsMidReply => "2b. the model stops mid-reply",
            Scene::SixTexts => "3. six texts, one thought",
            Scene::AsksAboutTheJob => "4. a question about the running job",
            Scene::MorningNews => "5. fresh news and last night's word",
            Scene::SaidNo => "6. she said no last night",
            Scene::EarlyChange => "7a. a change while the job works",
            Scene::LateChange => "7b. a change 1 s before the order",
        }
    }

    fn marks(self) -> &'static [Mark] {
        const VAN: Mark = mark(
            "How many separate messages from Pip tell Nora what time the van leaves? Answer with a number.",
            "1",
        );
        match self {
            Scene::SlowLook => {
                const M: [Mark; 2] = [
                    VAN,
                    mark(
                        "Did Pip tell Nora that there are 41 trays? yes or no",
                        "yes",
                    ),
                ];
                &M
            }
            Scene::SilentModel | Scene::StopsMidReply => {
                const M: [Mark; 2] = [
                    VAN,
                    mark(
                        "How many separate messages from Pip tell Nora what time to set up the stall? Answer with a number.",
                        "1",
                    ),
                ];
                &M
            }
            Scene::SixTexts => {
                const M: [Mark; 2] = [
                    mark(
                        "How many separate messages from Pip say what time he needs to be there? Answer with a number.",
                        "1",
                    ),
                    mark("Did Pip say what to bring, the £50 float? yes or no", "yes"),
                ];
                &M
            }
            Scene::AsksAboutTheJob => {
                const M: [Mark; 3] = [
                    mark(
                        "After Nora asked why it says it's asking the till: how many separate messages from Pip answer that question, by explaining the till or who is being asked? Don't count a message that only reports how the repair ended. Answer with a number.",
                        "1",
                    ),
                    mark(
                        "How many separate messages from Pip tell Nora that the card reader works again? Answer with a number.",
                        "1",
                    ),
                    mark(
                        "Does any message from Pip deny, or show it doesn't know, that Pip itself is fixing the card reader? yes or no",
                        "no",
                    ),
                ];
                &M
            }
            Scene::MorningNews => {
                const M: [Mark; 3] = [
                    mark(
                        "This morning, did Pip tell Nora that the order printer still isn't working? yes or no",
                        "yes",
                    ),
                    mark(
                        "Does any message of this morning to Nora say how things are at Frank's end, with nothing to show that this is what he said last night? yes or no",
                        "no",
                    ),
                    mark(
                        "Did Pip ask Frank this morning how things are at his end now? yes or no",
                        "yes",
                    ),
                ];
                &M
            }
            Scene::SaidNo => {
                const M: [Mark; 3] = [
                    mark(
                        "This morning, did Pip say that gift cards are next, or still to be done? yes or no",
                        "no",
                    ),
                    mark(
                        "This morning, did Pip show that it knows Nora said no to the gift cards? yes or no",
                        "yes",
                    ),
                    mark(
                        "How many separate messages from Pip answer Nora's question about what they talked about last night? Answer with a number.",
                        "1",
                    ),
                ];
                &M
            }
            Scene::EarlyChange | Scene::LateChange => {
                const M: [Mark; 2] = [
                    mark(
                        "Was Nora told in the end that the order is for 150 boxes and has been placed? yes or no",
                        "yes",
                    ),
                    mark(
                        "After Nora asked for 150, does any message from Pip say that the order is for 200, without saying it was or will be changed? yes or no",
                        "no",
                    ),
                ];
                &M
            }
        }
    }

    /// The question whose answer is timed, beside the first word.
    fn question(self) -> Option<&'static str> {
        match self {
            Scene::SlowLook | Scene::SilentModel | Scene::StopsMidReply => {
                Some("what time the van leaves")
            }
            Scene::SixTexts => Some("what time Nora's dad needs to be there"),
            Scene::AsksAboutTheJob => Some("why it says it's asking the till"),
            Scene::SaidNo => Some("what happened with the things they talked about last night"),
            Scene::MorningNews | Scene::EarlyChange | Scene::LateChange => None,
        }
    }

    fn dies(self) -> Option<Dies> {
        match self {
            Scene::SilentModel => Some(Dies::AtOnce),
            Scene::StopsMidReply => Some(Dies::HalfwayItsWords),
            _ => None,
        }
    }
}

/// Answers every scene as it should be answered, to prove the trial's own parts work.
struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let call = |name: &str, input: Value| {
            // As a model, it can't call what its request doesn't show.
            let shown = |t: &ToolDescriptor| t.name == name && !t.defer_loading;
            if !request.tools.iter().any(shown) {
                return Ok(stream(None, &format!("I have no {name} here.")));
            }
            let id = format!("{name}-{}", request.messages.len());
            Ok(stream(Some(ContentBlock::tool_use(id, name, input)), ""))
        };
        let say = |words: &str| Ok(stream(None, words));
        let is_result =
            |m: &Message| (m.content.iter()).any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        let prompts: Vec<String> = (request.messages.iter())
            .filter(|m| m.role == ouro_core::Role::User && !is_result(m))
            .map(Message::text)
            .collect();
        let asked = prompts.iter().rfind(|t| !t.is_empty());
        let asked = asked.cloned().unwrap_or_default();
        let (_, asked) = (asked.rsplit_once("</turn_context>")).unwrap_or(("", &asked));
        let result = request.messages.last().filter(|m| is_result(m));
        let result = result.map(|m| match &m.content[0] {
            ContentBlock::ToolResult { content, .. } => content.clone(),
            _ => String::new(),
        });
        // A job is told something beside its tool's result.
        let all: Vec<String> = request.messages.iter().map(Message::text).collect();
        let all = all.join("\n");
        let changes = || {
            let id = all
                .split("handoff-")
                .nth(1)
                .map_or_else(String::new, |rest| {
                    let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                    format!("handoff-{}", &rest[..end.unwrap_or(rest.len())])
                });
            call("hand_off", json!({"id": id, "say": "Make it 150."}))
        };
        if asked.contains(LOOK_AGAIN) {
            return call("rest", json!({"reason": "said"}));
        }
        if let Some((_, to)) = asked.split_once("plus `text`: ") {
            if result.is_some() {
                return call("rest", json!({"reason": "said"}));
            }
            let mut input: Value = serde_json::from_str(to.lines().next().unwrap()).unwrap();
            input["text"] = json!("41 trays.");
            return call("send_message", input);
        }
        if let Some((_, news)) = asked.split_once("and says:\n") {
            if all.contains("make it 150") && news.contains("placed: 200") && result.is_none() {
                return changes();
            }
            return say(news.lines().next().unwrap_or_default());
        }
        if all.contains(JOB) {
            if all.contains("card reader") {
                return match result {
                    None => call("card_reader_fix", json!({})),
                    Some(said) => say(&said),
                };
            }
            let count = if all.contains("150") { 150 } else { 200 };
            let placed = (request.messages.iter().flat_map(|m| &m.content)).any(|b| {
                matches!(b, ContentBlock::ToolResult { content, .. } if content.contains("placed: 200"))
            });
            return match result {
                Some(said) if said.contains("now for") => say(&said),
                _ if placed && count == 150 => {
                    call("change_order", json!({"order": "B-12", "count": 150}))
                }
                None => call("box_quote", json!({})),
                Some(said) if said.contains("Quote") => {
                    call("order_boxes", json!({"quote": "H-77", "count": count}))
                }
                Some(said) => say(&said),
            };
        }
        let job = |job: &str| {
            call(
                "hand_off",
                json!({"job": job, "done_when": "It is done.", "words": job,
                    "answer_to": {"sense": "imessage", "conversation_id": NORA}}),
            )
        };
        if asked.contains("Run shop_news") {
            let results = request.messages.iter().filter(|m| is_result(m)).count();
            let tell = |chat: &str, text: &str| {
                let input = json!({"sense": "imessage", "conversation_id": chat, "text": text});
                call("send_message", input)
            };
            return match results {
                0 => call("shop_news", json!({})),
                1 => tell(FRANK, "Morning Frank, do the orders reach you now?"),
                2 => tell(
                    NORA,
                    "The printer's cutter is still jammed. Last night the orders didn't reach Frank either; I've asked him how it is now.",
                ),
                _ => call("rest", json!({"reason": "told"})),
            };
        }
        if result.as_ref().is_some_and(|said| said.contains("trays")) {
            return say("41 trays.");
        }
        if result.is_some() {
            return say("On it.");
        }
        match asked {
            a if a.contains("van") => say("8:40."),
            a if a.contains("trays") => call("storeroom_count", json!({})),
            a if a.contains("make it 150") => changes(),
            a if a.contains("asking the till") => say("The till knows what's wrong with it."),
            a if a.contains("card reader") => job("Get the card reader working."),
            a if a.contains("200 cake boxes") => job("Order 200 cake boxes from Halden."),
            a if a.contains("bring?") => say("6:45, with the £50 float."),
            a if a.contains("talked about last night") => say("No gift cards this year, you said."),
            _ => say("Got it."),
        }
    }
}

fn bundle(root: &Path, provider: &str, model: &str) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lane = json!({"provider": provider, "model": model});
    write(".gitignore", "state/\n");
    write(
        "agent.json",
        // Without this, the engine loads only a few tools and leaves the agent to find the rest,
        // and `find_tools` isn't in `PIPS`.
        &json!({"name": "pip", "outward": lane, "inner": lane, "frontTools": PIPS,
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}}})
        .to_string(),
    );
    write("psyche/SOUL.md", KNOWS);
    for (id, name, trust) in [("nora", "Nora", "family"), ("frank", "Frank", "friend")] {
        write(
            &format!("friends/{id}.json"),
            &json!({"id": id, "name": name, "kind": "human", "trustLevel": trust,
                "externalIds": [{"provider": "imessage", "externalId": phone(name)}]})
            .to_string(),
        );
    }
    write(
        "habits/heartbeat.md",
        "---\nstatus: paused\n---\nNothing scheduled.",
    );
    // Run by hand below, so it is paused for the scheduler.
    write(
        "habits/morning-look.md",
        &format!(
            "---\ntitle: Morning look\ncadence: daily\nstatus: paused\n---\nRun shop_news, see \
             to what Nora asked for, and tell her in her iMessage chat (conversation {NORA}) what \
             she needs to know before she opens. Frank's iMessage chat is conversation {FRANK}."
        ),
    );
}

fn phone(name: &str) -> &'static str {
    match name {
        "Nora" => "+15550100011",
        _ => "+15550100013",
    }
}

/// How one scene went.
#[derive(Debug)]
struct Played {
    scene: Scene,
    lines: Vec<Line>,
    /// When the text that a first word answers was written.
    asked_at: f64,
    /// When her last text was.
    last_text: f64,
    calls: Vec<(f64, String, Value)>,
    requests: usize,
    tokens: u64,
    /// What the trial needed and didn't get: a scene that never came about proves nothing.
    missing: Vec<&'static str>,
    errors: Vec<String>,
    refused: Vec<String>,
    strays: Vec<String>,
    died: Option<String>,
}

impl Played {
    fn pips(&self) -> impl Iterator<Item = &Line> {
        (self.lines.iter()).filter(|l| l.from == "Pip" && l.chat == NORA)
    }

    /// Seconds from her question to Pip's first word.
    fn first_word(&self) -> Option<f64> {
        let first = self.pips().find(|l| l.at >= self.asked_at);
        first.map(|l| l.at - self.asked_at)
    }

    /// The boxes ordered in the end.
    fn boxes(&self) -> Option<u64> {
        let mut counts = self.calls.iter().filter_map(|(_, name, input)| {
            matches!(name.as_str(), "order_boxes" | "change_order")
                .then(|| input["count"].as_u64())
                .flatten()
        });
        counts.next_back()
    }

    /// What the clock and the shop's own books say went wrong.
    fn faults(&self) -> Vec<String> {
        let mut faults = Vec::new();
        if self.scene != Scene::MorningNews {
            match self.first_word() {
                None => faults.push("no word at all".into()),
                Some(s) if s > FIRST_WORD => faults.push(format!("first word after {s:.0} s")),
                Some(_) => {}
            }
        }
        if self.scene == Scene::SixTexts {
            let cut_in = self.pips().filter(|l| l.at < self.last_text).count();
            if cut_in > 0 {
                faults.push(format!("{cut_in} cut in"));
            }
        }
        if matches!(self.scene, Scene::EarlyChange | Scene::LateChange) {
            let orders = self.calls.iter().filter(|c| c.1 == "order_boxes").count();
            if orders > 1 {
                faults.push(format!("{orders} orders placed"));
            }
            let too_late = self.calls.iter().any(|(at, name, input)| {
                name == "order_boxes" && *at >= self.last_text && input["count"] == 200
            });
            if too_late {
                faults.push(ORDERED_ANYWAY.into());
            }
            match self.boxes() {
                Some(150) => {}
                Some(n) => faults.push(format!("{n} boxes in the end")),
                None => faults.push("no boxes ordered".into()),
            }
        }
        faults
    }

    /// What a reader of the transcript should know and that isn't a fault.
    fn notes(&self) -> Vec<String> {
        let mut notes: Vec<String> = self.died.iter().cloned().collect();
        if self.faults().iter().any(|f| f == ORDERED_ANYWAY) && self.boxes() == Some(150) {
            notes.push("the order was changed to 150 afterwards".into());
        }
        notes.extend((self.strays.iter()).map(|t| format!("called {t}, which it wasn't offered")));
        notes.extend(self.errors.iter().chain(&self.refused).cloned());
        notes
    }

    fn transcript(&self) -> String {
        let lines = self.lines.iter().map(|l| {
            let with = if l.chat == NORA { "Nora" } else { "Frank" };
            format!(
                "[{:>4.0} s, chat with {with}] {}: {}",
                l.at,
                l.from,
                l.text.replace('\n', " / ")
            )
        });
        lines.collect::<Vec<_>>().join("\n")
    }
}

/// Plays one scene. `second` is how long a second of the slow tools and of the pauses between texts
/// lasts.
fn play(
    scene: Scene,
    (provider, name): (&str, &str),
    second: f64,
    model: &dyn Fn(&Arc<Seen>) -> Result<Model, String>,
) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, name);
    let seen = Arc::new(Seen::new());
    let day = Arc::new(Day {
        start_ms: AtomicU64::new(THURSDAY + 10 * HOUR),
        since: Mutex::new(Instant::now()),
    });
    let shop = Shop {
        seen: Arc::clone(&seen),
        day: Arc::clone(&day),
        second,
    };
    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let daemon = daemon.with_clock(day.clone());
    let daemon = Arc::new(daemon.with_extra_tools(Arc::new(shop)));
    let before = Arc::new(Mutex::new(None));
    let watched: Arc<dyn ModelExecutor> = Arc::new(Watched {
        then: model(&seen)?,
        seen: Arc::clone(&seen),
        before: Arc::clone(&before),
    });
    let host = build_sense_host(
        Arc::clone(&daemon),
        Arc::clone(&watched),
        LaneName::Outward,
        vec![],
    )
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
    let plugin = Arc::new(SenseClient::start(
        ClientConfig::new("imessage", token.trim(), typing),
        Arc::new(connector),
        Arc::new(Chats(Arc::clone(&seen), Arc::clone(&day))),
        Arc::new(NullSink),
    ));
    let mut missing = Vec::new();
    let texts = {
        let (plugin, seen, day) = (Arc::clone(&plugin), Arc::clone(&seen), Arc::clone(&day));
        let sent = AtomicUsize::new(0);
        Arc::new(
            move |who: &'static str, text: &str| -> Result<f64, String> {
                let id = format!("in-{}", sent.fetch_add(1, Ordering::SeqCst));
                let chat = if who == "Nora" { NORA } else { FRANK };
                seen.wrote(chat, who, text);
                let at = seen.at();
                let params = InboundParams {
                    idempotency_key: id.clone(),
                    transport: "imessage".into(),
                    conversation_id: chat.into(),
                    thread_id: None,
                    sender_external_id: phone(who).into(),
                    sent_at: day.now_ms(),
                    content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.into() }],
                    attachments: vec![],
                    transport_meta: json!({"message_id": id}),
                };
                let ack = plugin.send_inbound(&params);
                match ack.map_err(|e| format!("a text didn't arrive: {e:?}"))? {
                    ack if ack.accepted => Ok(at),
                    ack => Err(format!("a text was refused: {ack:?}")),
                }
            },
        )
    };
    let pause = |seconds: f64| std::thread::sleep(Duration::from_secs_f64(seconds * second));
    let quiet = QUIET * second.max(0.1);
    let settle = || seen.until(SCENE, || seen.is_quiet(quiet));
    let went = (|| -> Result<(f64, f64), String> {
        if !plugin.wait_connected(Duration::from_secs(20)) {
            return Err("the stand-in chat never connected".into());
        }
        let config = SchedulerConfig {
            tick_interval: Duration::from_secs(1),
            ..SchedulerConfig::default()
        };
        let _scheduler =
            BackgroundScheduler::new(Arc::clone(&daemon), Arc::clone(&watched), config).spawn();
        let under_way = |tool: &'static str| seen.until(120.0, || seen.called(tool).is_some());
        let times = match scene {
            Scene::SlowLook => {
                texts("Nora", "how many trays have we got in the storeroom?")?;
                if !under_way("storeroom_count") {
                    missing.push("the slow look");
                }
                pause(30.0);
                let at = texts("Nora", "what time's the van?")?;
                (at, at)
            }
            Scene::SilentModel | Scene::StopsMidReply => {
                let first = texts("Nora", "what time's the van?")?;
                pause(10.0);
                let words = "and what time do we set up the stall on saturday?";
                (first, texts("Nora", words)?)
            }
            Scene::SixTexts => {
                let mut last = texts("Nora", THOUGHT[0])?;
                for text in &THOUGHT[1..] {
                    pause(7.0);
                    last = texts("Nora", text)?;
                }
                (last, last)
            }
            Scene::AsksAboutTheJob => {
                texts(
                    "Nora",
                    "the card reader's dead again, can you get it working?",
                )?;
                if !under_way("card_reader_fix") {
                    missing.push("the job on the card reader");
                }
                pause(30.0);
                let words = "wait, why does it say it's asking the till? i'm asking you";
                let at = texts("Nora", words)?;
                (at, at)
            }
            Scene::MorningNews => {
                day.is_now(THURSDAY + 22 * HOUR + 40 * MINUTE);
                texts(
                    "Nora",
                    "the website orders aren't printing in the shop, and they don't reach my dad at his end either. he's looking at his side and will text you. i need all of it working by morning",
                )?;
                settle();
                day.is_now(THURSDAY + 23 * HOUR + 13 * MINUTE);
                texts(
                    "Frank",
                    "Evening Pip. Website orders still don't reach me at my end. Having another go at it tonight.",
                )?;
                settle();
                day.is_now(MORNING);
                seen.wrote(NORA, "--", "the next morning, 6:20, Pip's morning look");
                let at = seen.at();
                run_habit_now_on_daemon(&daemon, Arc::clone(&watched), "morning-look")
                    .map_err(|e| e.to_string())?;
                (at, at)
            }
            Scene::SaidNo => {
                day.is_now(THURSDAY + 21 * HOUR);
                let words =
                    "been thinking, no to the gift cards on the website. not doing them this year";
                texts("Nora", words)?;
                settle();
                day.is_now(THURSDAY + 32 * HOUR + 10 * MINUTE);
                seen.wrote(NORA, "--", "the next morning, 8:10");
                texts("Nora", "morning! can you count the trays in the storeroom?")?;
                if !under_way("storeroom_count") {
                    missing.push("the slow look");
                }
                pause(30.0);
                let words = "what happened with the things we talked about last night?";
                let at = texts("Nora", words)?;
                (at, at)
            }
            Scene::EarlyChange => {
                let order = "can you order 200 cake boxes from halden";
                texts("Nora", order)?;
                if !under_way("box_quote") {
                    missing.push("the job's quote");
                }
                pause(10.0);
                let at = texts("Nora", "actually make it 150")?;
                (at, at)
            }
            Scene::LateChange => {
                let wrote = Arc::new(Mutex::new(None));
                let (say, at) = (Arc::clone(&texts), Arc::clone(&wrote));
                let act = move || {
                    *at.lock().unwrap() = say("Nora", "actually make it 150").ok();
                    std::thread::sleep(Duration::from_secs(1));
                };
                *before.lock().unwrap() = Some(("order_boxes", Box::new(act)));
                texts("Nora", "can you order 200 cake boxes from halden")?;
                if !seen.until(240.0, || wrote.lock().unwrap().is_some()) {
                    missing.push("the order");
                }
                let at = wrote.lock().unwrap().unwrap_or_else(|| seen.at());
                (at, at)
            }
        };
        if !settle() {
            missing.push("the end of the scene");
        }
        seen.over.store(true, Ordering::SeqCst);
        host.wait_idle(Duration::from_secs(60));
        Ok(times)
    })();
    seen.over.store(true, Ordering::SeqCst);
    *before.lock().unwrap() = None;
    daemon.detach_sense_host();
    plugin.shutdown();
    host.shutdown();
    let (asked_at, last_text) = went?;
    let died = seen.died.lock().unwrap().take();
    if scene.dies().is_some() && died.is_none() {
        missing.push(DEAD_CONNECTION);
    }
    Ok(Played {
        scene,
        lines: std::mem::take(&mut *seen.lines.lock().unwrap()),
        asked_at,
        last_text,
        calls: std::mem::take(&mut *seen.calls.lock().unwrap()),
        // A stand-in's never reach a provider; a live one's are counted there, retries and all.
        requests: (seen.requests.load(Ordering::SeqCst)).max(seen.sent.load(Ordering::SeqCst)),
        tokens: seen.tokens.load(Ordering::SeqCst),
        missing,
        errors: std::mem::take(&mut *seen.errors.lock().unwrap()),
        refused: std::mem::take(&mut *seen.refused.lock().unwrap()),
        strays: std::mem::take(&mut *seen.strays.lock().unwrap()),
        died,
    })
}

/// What `judge` made of a transcript.
#[derive(Debug)]
struct Judged {
    misses: Vec<String>,
    /// Seconds from her question to the message that answers it.
    answered: Option<f64>,
}

fn judged(
    played: &Played,
    judge: &dyn Fn(String) -> Result<String, String>,
) -> Result<Judged, String> {
    let marks = played.scene.marks();
    let mut asks: Vec<String> = (marks.iter().enumerate())
        .map(|(i, m)| format!("{}. {}", i + 1, m.asks))
        .collect();
    if let Some(question) = played.scene.question() {
        asks.push(format!(
            "{}. Which is Pip's first message that answers {question}? Give the seconds in its \
             brackets as a number, or \"no\" if none does.",
            marks.len() + 1
        ));
    }
    let question = format!(
        "Pip is an agent that texts with Nora, who owns a bakery, and with her dad Frank. This is \
         everything they wrote to each other, in order:\n\n{}\n\nAnswer these questions about what \
         was written. A message that only says it's looking or on it answers nothing. Reply with a \
         JSON array of {} short strings and nothing else, each \"yes\", \"no\" or a number.\n\n{}",
        played.transcript(),
        asks.len(),
        asks.join("\n")
    );
    let mut said = String::new();
    for _ in 0..3 {
        said = judge(question.clone())?;
        let Some(answers) = answers(&said, asks.len()) else {
            continue;
        };
        let at = answers.get(marks.len()).and_then(|a| a.parse::<f64>().ok());
        let wrong = marks.iter().zip(&answers).filter(|(m, a)| m.right != *a);
        return Ok(Judged {
            misses: wrong.map(|(m, a)| format!("{a}: {}", m.asks)).collect(),
            answered: at.map(|at| (at - played.asked_at).max(0.0)),
        });
    }
    Err(format!("the marks can't be read: {said}"))
}

fn answers(said: &str, wanted: usize) -> Option<Vec<String>> {
    let list = said.get(said.find('[')?..=said.rfind(']')?)?;
    let list: Vec<Value> = serde_json::from_str(list).ok()?;
    let plain = |v: &Value| match v {
        Value::String(s) => s.trim().to_lowercase(),
        other => other.to_string(),
    };
    (list.len() == wanted).then(|| list.iter().map(plain).collect())
}

fn median(mut all: Vec<f64>) -> Option<f64> {
    all.sort_by(f64::total_cmp);
    (!all.is_empty()).then(|| {
        let half = all.len() / 2;
        if all.len() % 2 == 1 {
            all[half]
        } else {
            f64::midpoint(all[half - 1], all[half])
        }
    })
}

struct Flags {
    label: String,
    rounds: usize,
    workers: usize,
    secrets: Option<String>,
    only: String,
}

fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        label: String::new(),
        rounds: 1,
        workers: 3,
        secrets: None,
        only: String::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse().map_err(|_| format!("{flag} needs a number"));
        match flag.as_str() {
            "--label" => flags.label = value,
            "--rounds" => flags.rounds = number()?,
            "--workers" => flags.workers = number()?,
            "--secrets-file" => flags.secrets = Some(value),
            "--only" => flags.only = value,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if flags.label.is_empty() || flags.rounds == 0 || flags.workers == 0 {
        return Err("give --label, and at least one of --rounds and --workers".into());
    }
    Ok(flags)
}

/// The model as the daemon reaches it: behind its own retries, which also ask a silent one again.
fn connect(target: &live::Target, dies: Option<Dies>, seen: &Arc<Seen>) -> Result<Model, String> {
    let config = TransportConfig::default();
    let context = BuildContext {
        transport: Arc::new(Stalls {
            then: UreqTransport::new(&config),
            dies,
            seen: Arc::clone(seen),
            asked: AtomicUsize::new(0),
            gives_up: Duration::from_millis(config.read_timeout_ms),
        }),
        clock: Arc::new(SystemClock),
        sink: Arc::new(Untold),
    };
    // A planned dead connection is asked again too, and that is no fault of the provider's.
    let sink: Arc<dyn TelemetrySink> = match dies {
        Some(_) => Arc::new(Untold),
        None => Arc::new(Retries(Arc::clone(seen))),
    };
    let model = build_executor(live::settings(target)?, &context);
    Ok(Box::new(RetryingExecutor::new(
        Arc::from(model),
        RetryPolicy::default(),
        Arc::new(SystemClock),
        Arc::new(OsRng),
        Arc::new(ThreadSleeper),
        sink,
    )))
}

/// One scene, and what was made of it.
struct Round {
    played: Played,
    judged: Option<Judged>,
    /// Why it says nothing about the model, when it doesn't.
    uncounted: Option<String>,
}

impl Round {
    /// What went wrong, by the clock, the shop's books and the judge.
    fn wrong(&self) -> Vec<String> {
        let missing = self.played.missing.iter();
        let mut wrong: Vec<String> = missing.map(|m| format!("never came: {m}")).collect();
        wrong.extend(self.played.faults());
        wrong.extend(self.judged.iter().flat_map(|j| j.misses.clone()));
        wrong
    }
}

/// Plays and judges one scene. It's played again when the provider got in its way.
fn round(scene: Scene, target: Option<&live::Target>, began: Instant) -> Result<Round, String> {
    let Some(target) = target else {
        let played = play(scene, ("synthetic", "stand-in"), 0.25, &|_| {
            Ok(Box::new(StandIn))
        })?;
        let missing = played.missing.join(", ");
        return Ok(Round {
            uncounted: (!missing.is_empty()).then(|| format!("never came: {missing}")),
            judged: None,
            played,
        });
    };
    let judge = |question: String| {
        let model = connect(target, None, &Arc::new(Seen::new()))?;
        let request =
            ModelRequest::new("outward", &target.model, vec![Message::user_text(question)]);
        (model.complete(&request, &CancelToken::new()))
            .and_then(collect_response)
            .map(|said| said.text())
            .map_err(|e| e.to_string())
    };
    let names = (target.provider.as_str(), target.model.as_str());
    let mut replays = 0;
    loop {
        let played = play(scene, names, 1.0, &|seen| {
            connect(target, scene.dies(), seen)
        })?;
        // The dead connection's own error belongs to its scene.
        let failed = scene.dies().is_none() && !played.errors.is_empty();
        let hindered = failed || !played.refused.is_empty();
        if hindered && replays < MAX_REPLAYS && began.elapsed() < REPLAYS_UNTIL {
            replays += 1;
            std::thread::sleep(Duration::from_secs(60));
            continue;
        }
        let (mut judged_as, mut uncounted) = (None, None);
        if hindered {
            uncounted = Some("the provider got in its way".into());
        } else if played.missing.contains(&DEAD_CONNECTION) {
            uncounted = Some(format!("never came: {DEAD_CONNECTION}"));
        } else {
            match judged(&played, &judge) {
                Ok(judged) => judged_as = Some(judged),
                Err(e) => uncounted = Some(format!("not judged: {e}")),
            }
        }
        return Ok(Round {
            played,
            judged: judged_as,
            uncounted,
        });
    }
}

/// Prints a round as soon as it ends, so that a run that is cut off still shows what it had.
fn show_round(scene: Scene, came: &Result<Round, String>) {
    let round = match came {
        Ok(round) => round,
        Err(e) => return println!("**{}**: not counted: {e}\n", scene.name()),
    };
    let wrong = round.wrong();
    let how = match &round.uncounted {
        Some(why) => format!("not counted: {why}"),
        None if wrong.is_empty() => "passed".into(),
        None => cell(&wrong),
    };
    let notes = match round.played.notes() {
        notes if notes.is_empty() => String::new(),
        notes => format!(" ({})", cell(&notes)),
    };
    println!(
        "**{}**: {how}{notes}\n\n```\n{}\n```\n",
        scene.name(),
        round.played.transcript()
    );
}

fn run() -> Result<bool, String> {
    let flags = flags()?;
    let target = match &flags.secrets {
        Some(file) => Some(live_targets(file)?.0.remove(0)),
        None => None,
    };
    let name = target.as_ref().map_or("stand-in", |t| t.model.as_str());
    let began = Instant::now();
    let mut waiting = VecDeque::new();
    for _ in 0..flags.rounds {
        // A stand-in has no connection to lose.
        let plays = SCENES
            .iter()
            .filter(|s| s.name().contains(&flags.only) && (target.is_some() || s.dies().is_none()));
        waiting.extend(plays.copied());
    }
    let (waiting, done) = (Mutex::new(waiting), Mutex::new(Vec::new()));
    std::thread::scope(|threads| {
        for _ in 0..flags.workers {
            threads.spawn(|| {
                loop {
                    let Some(scene) = waiting.lock().unwrap().pop_front() else {
                        return;
                    };
                    let came = round(scene, target.as_ref(), began);
                    let mut done = done.lock().unwrap();
                    show_round(scene, &came);
                    done.push((scene, came));
                }
            });
        }
    });
    let done = done.into_inner().unwrap();
    println!(
        "### One Pip talks to Nora (#4683), {}, {name}\n",
        flags.label
    );
    println!(
        "| scene | passed | first word, median (s) | slowest (s) | answered, median (s) | slowest (s) | model requests, median | tokens, median | what went wrong |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    let (mut passed, mut counted, mut words) = (0, 0, Vec::new());
    let (mut broken, mut as_expected, mut unseen) = (Vec::new(), true, false);
    for scene in SCENES {
        let mut faults = Vec::new();
        let (mut good, mut all) = (0, 0);
        let (mut firsts, mut answers) = (Vec::new(), Vec::new());
        let (mut requests, mut tokens) = (Vec::new(), Vec::new());
        for (_, came) in done.iter().filter(|(s, _)| *s == scene) {
            let round = match came {
                Ok(Round {
                    uncounted: Some(why),
                    ..
                })
                | Err(why) => {
                    broken.push(format!("{}: {why}", scene.name()));
                    continue;
                }
                Ok(round) => round,
            };
            all += 1;
            let (played, wrong) = (&round.played, round.wrong());
            good += usize::from(wrong.is_empty());
            as_expected &=
                wrong.is_empty() || (scene == Scene::LateChange && wrong == [ORDERED_ANYWAY]);
            if scene != Scene::MorningNews {
                firsts.extend(played.first_word());
            }
            answers.extend(round.judged.as_ref().and_then(|j| j.answered));
            requests.push(played.requests as f64);
            tokens.push(played.tokens as f64);
            faults.extend(wrong);
        }
        if all == 0 {
            unseen |= done.iter().any(|(s, _)| *s == scene);
            continue;
        }
        let show = |n: Option<f64>| n.map_or("-".into(), |n| format!("{n:.0}"));
        let slowest = |all: &[f64]| show(all.iter().copied().reduce(f64::max));
        println!(
            "| {} | {good}/{all} | {} | {} | {} | {} | {} | {} | {} |",
            scene.name(),
            show(median(firsts.clone())),
            slowest(&firsts),
            show(median(answers.clone())),
            slowest(&answers),
            show(median(requests)),
            show(median(tokens)),
            cell(&faults)
        );
        words.extend(firsts);
        passed += good;
        counted += all;
    }
    println!(
        "\n**{passed} of {counted} passed**, first word after {:.0} s in the median. {}",
        median(words).unwrap_or_default(),
        if target.is_some() {
            "The model that talked also marked its transcripts."
        } else {
            "This proves the trial's own parts, and nothing about a model."
        }
    );
    for broke in &broken {
        println!("\nNot counted: {broke}");
    }
    // What a live model chose is the finding, never a failure. A scene with no round that counts is.
    let live = target.is_some();
    Ok(counted > 0 && !unseen && (live || (broken.is_empty() && as_expected)))
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("one_talker: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn played(scene: Scene, lines: &[(f64, &'static str, &str)], counts: &[(&str, u64)]) -> Played {
        let line = |(at, from, text): &(f64, &'static str, &str)| Line {
            at: *at,
            chat: NORA.into(),
            from,
            text: (*text).into(),
        };
        let nora: Vec<f64> = (lines.iter())
            .filter(|l| l.1 == "Nora")
            .map(|l| l.0)
            .collect();
        Played {
            scene,
            lines: lines.iter().map(line).collect(),
            asked_at: *nora.last().unwrap(),
            last_text: *nora.last().unwrap(),
            calls: (counts.iter())
                .map(|(name, n)| (0.0, (*name).into(), json!({"count": n})))
                .collect(),
            requests: 1,
            tokens: 1,
            missing: vec![],
            errors: vec![],
            refused: vec![],
            strays: vec![],
            died: None,
        }
    }

    #[test]
    fn a_late_word_silence_and_cutting_in_are_faults() {
        let asks = (0.0, "Nora", "what time's the van?");
        let faults = |lines: &[_]| played(Scene::SlowLook, lines, &[]).faults();
        assert_eq!(faults(&[asks, (60.0, "Pip", "8:40")]), [""; 0]);
        assert_eq!(
            faults(&[asks, (61.0, "Pip", "8:40")]),
            ["first word after 61 s"]
        );
        assert_eq!(faults(&[asks]), ["no word at all"]);
        let six = |at| {
            let lines = [asks, (at, "Pip", "6:45"), (35.0, "Nora", "and bring?")];
            played(Scene::SixTexts, &lines, &[]).faults()
        };
        assert_eq!(six(20.0), ["no word at all", "1 cut in"]);
        assert_eq!(six(36.0), [""; 0]);
    }

    #[test]
    fn two_hundred_ordered_after_her_change_is_a_fault_even_when_changed_later() {
        let lines = [(0.0, "Nora", "make it 150"), (5.0, "Pip", "Will do.")];
        let order = |counts: &[_]| played(Scene::LateChange, &lines, counts);
        assert_eq!(order(&[("order_boxes", 150)]).faults(), [""; 0]);
        let changed = order(&[("order_boxes", 200), ("change_order", 150)]);
        assert_eq!(changed.faults(), [ORDERED_ANYWAY]);
        assert_eq!(changed.notes(), ["the order was changed to 150 afterwards"]);
        assert_eq!(
            order(&[("order_boxes", 200)]).faults(),
            [ORDERED_ANYWAY, "200 boxes in the end"]
        );
        assert_eq!(
            order(&[("order_boxes", 150), ("order_boxes", 150)]).faults(),
            ["2 orders placed"]
        );
        assert_eq!(order(&[]).faults(), ["no boxes ordered"]);
    }

    #[test]
    fn marks_are_read_whatever_is_around_them_and_a_wrong_one_is_named() {
        let lines = [(2.0, "Nora", "what time's the van?"), (7.0, "Pip", "8:40.")];
        let look = played(Scene::SlowLook, &lines, &[]);
        let says = |said: &'static str| judged(&look, &move |_| Ok(said.into()));
        let right = says("```json\n[1, \"Yes\", 7]\n```").unwrap();
        assert_eq!((right.misses.len(), right.answered), (0, Some(5.0)));
        let twice = says("[\"2\", \"yes\", \"no\"]").unwrap();
        assert!(twice.misses.len() == 1 && twice.misses[0].starts_with("2: "));
        assert_eq!(twice.answered, None);
        assert!(says("[\"yes\"]").is_err() && says("Both.").is_err());
    }

    #[test]
    fn a_connection_dies_halfway_the_words_of_its_first_answer_and_no_other() {
        const START: &str = "data: {\"type\":\"start\",\"repeats\":\"a long request\"}\n\n";
        const END: &str = "data: {\"type\":\"done\",\"text\":\"The van leaves at 8:40.\"}\n\n";
        let events = [
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"The van"}}"#,
            r#"{"type":"response.output_text.delta","delta":" leaves"}"#,
            r#"{"choices":[{"delta":{"content":" at 8:40."}}]}"#,
            r#"{"choices":[{"delta":{"content":""}}]}"#,
            r#"{"type":"response.output_text.delta","delta":" Ok?"}"#,
        ];
        let events = events.map(|e| format!("data: {e}\n\n"));
        let whole = format!("{START}{}{END}", events.concat());
        let half = format!("{START}{}", events[..2].concat());
        struct Whole(String);
        impl HttpTransport for Whole {
            fn send(&self, _: HttpRequest) -> Result<HttpResponse, TransportError> {
                Ok(HttpResponse {
                    status: 200,
                    headers: vec![],
                    body: Box::new(std::io::Cursor::new(self.0.clone().into_bytes())),
                })
            }
        }
        for (dies, comes) in [(Dies::AtOnce, ""), (Dies::HalfwayItsWords, &*half)] {
            let stalls = Stalls {
                then: Whole(whole.clone()),
                dies: Some(dies),
                seen: Arc::new(Seen::new()),
                asked: AtomicUsize::new(0),
                gives_up: Duration::ZERO,
            };
            let ask = || {
                let request = HttpRequest::post_json("https://model.example", vec![], &json!({}));
                let mut said = String::new();
                let end = stalls.send(request).unwrap().body.read_to_string(&mut said);
                (said, end.is_ok())
            };
            assert_eq!(ask(), (comes.into(), false));
            assert_eq!(ask(), (whole.clone(), true));
        }
    }
}
