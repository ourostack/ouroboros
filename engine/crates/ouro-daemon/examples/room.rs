//! Puts a model in made-up chats just before it would answer, and lists what it did: said
//! nothing, said a few words, or wrote more (#4120). The turn is this checkout's own, so the same
//! file built in the checkout before a change and in the one after compares the two.
//!
//! ```text
//! cargo run -p ouro-daemon --example room -- --label <name> [--secrets-file <file>]
//! ```
//!
//! `room.txt` holds the chats, each marked by two readers who agreed. Without a
//! secrets file, a stand-in model checks that the chats still play. The secrets file is the one
//! `provider_contract` reads, and is deleted once read.
//!
//! `--busy <rounds>` plays the half hours in `room.busy.txt` instead, each as one chat that goes on,
//! then has every model read what came of it without naming the version: would they mute Pip,
//! and can they still follow the people? They read a noisy and a quiet version of one chat first.
//!
//! Each message comes in as its phone would bring it, and the jobs Pip hands off run to their end
//! before the next one. So a job's answer never comes late here, as it can in a real chat.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::{OsRng, SystemClock};
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, StopReason,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, LaneExecutorRegistry, SchedulerConfig, build_sense_host,
    ensure_sense_token, format_utc_iso8601,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::{attach_turn_context, turn_context_of};
use ouro_providers::{
    BuildContext, RetryPolicy, RetryingExecutor, Sleeper, ThreadSleeper, TransportConfig,
    UreqTransport, build_executor,
};
use ouro_sense_host::host::Host;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, InboundParams, NullSink, OutboundKind,
    OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 2026-12-20T14:30:00Z.
const NOW: u64 = 1_797_777_000_000;
// 25 words: slugger-mini-ouroboros-4120 12-27, about two short sentences; guess, not measured
const FEW: usize = 25;
// 40 words: slugger-mini-ouroboros-4120 12-27, a warm line and no advice; guess, not measured
const WARM: usize = 40;
// 15 min of waiting for one answer: slugger-mini-ouroboros-4120 12-27, outlasts a rate limit; guess
const MAX_WAIT_MS: u64 = 15 * 60_000;
// 60 min of waiting in all: card-388dfdbcf8cd 01-02, leaves two thirds of the job's 180 min; guess
const ALL_WAITS_MS: u64 = 60 * 60_000;
// 30 min for one turn: card-388dfdbcf8cd 01-02, outlasts MAX_WAIT_MS with room to answer; guess
const TURN: Duration = Duration::from_secs(30 * 60);
// 10 min for the jobs after a message: card-388dfdbcf8cd 01-02, a job here only reads notes; guess
const JOBS: Duration = Duration::from_secs(10 * 60);
// 200 characters of a tool call: card-388dfdbcf8cd 01-02, enough to tell what it was for; guess
const CALL: usize = 200;
// 5 readings: card-388dfdbcf8cd 01-02, since one reading goes either way; in run 53293799282 each
// reader gave the noisy chat and the quiet one the same answer all five times
const READINGS: usize = 5;

const CHAT: &str = "room";
/// What the host calls that chat.
const SESSION: &str = "imessage:room";
/// The lane of a request to one who reads a half hour afterwards.
const READER: &str = "reader";

struct Chat {
    /// Who else is in the group; one person for a chat of two.
    people: Vec<String>,
    group: bool,
    /// `A` an answer, `B` a few words, `C` to be heard, `D` nothing.
    wants: char,
    /// Who, minutes before the newest message, and the words.
    said: Vec<(String, u64, String)>,
}

fn chats(text: &str) -> Vec<Chat> {
    let blocks = text.split("\n# ").skip(1);
    let read = |block: &str| {
        let mut lines = block.trim().lines();
        let (kind, people) = lines.next().unwrap().split_once(' ').unwrap();
        let said = lines.map(|line| {
            let (who, words) = line.split_once(": ").unwrap();
            let (who, ago) = who.split_once(" +").unwrap_or((who, "0"));
            (who.to_string(), ago.parse().unwrap(), words.to_string())
        });
        Chat {
            people: people.split(", ").map(str::to_string).collect(),
            group: &kind[2..] == "group",
            wants: kind.chars().next().unwrap(),
            said: said.collect(),
        }
    };
    blocks.map(read).collect()
}

/// The iMessage side: keeps what was sent to the chat.
#[derive(Default)]
struct Phone(Mutex<Vec<String>>);

impl SenseHandler for Phone {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap();
        let whole = matches!(
            params.kind,
            OutboundKind::Message | OutboundKind::StreamFinal
        );
        if whole && params.conversation_id == CHAT && !params.text.trim().is_empty() {
            sent.push(params.text);
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("sent-{}", sent.len()),
            delivered_at: NOW,
            other_message_ids: vec![],
        })
    }
}

/// Passes requests on, and keeps what it was told, which tools it called and how it went.
struct Watched {
    then: Box<dyn ModelExecutor>,
    /// What each request since this was last taken said about its newest message.
    told: Mutex<Vec<String>>,
    /// The tools called since this was last taken, each with the start of its input.
    called: Mutex<Vec<String>>,
    /// How long the first answer took.
    took: Mutex<Option<Duration>>,
    /// Why the last request failed, until one succeeds.
    failed: Mutex<Option<String>>,
    /// Whether a rate limit refused any request since this was last taken. `failed` can't tell: the
    /// next try clears it.
    refused: AtomicBool,
}

impl Watched {
    fn new(then: Box<dyn ModelExecutor>) -> Arc<Self> {
        Arc::new(Self {
            then,
            told: Mutex::default(),
            called: Mutex::default(),
            took: Mutex::default(),
            failed: Mutex::default(),
            refused: AtomicBool::new(false),
        })
    }

    fn note(&self, error: &ModelError) {
        if matches!(error, ModelError::RateLimited { .. }) {
            self.refused.store(true, Ordering::SeqCst);
        }
        if !matches!(error, ModelError::Cancelled) {
            *self.failed.lock().unwrap() = Some(error.to_string());
        }
    }
}

impl ModelExecutor for Watched {
    fn complete(&self, req: &ModelRequest, stop: &CancelToken) -> Result<ModelStream, ModelError> {
        if let Some(told) = req.messages.iter().rev().find_map(turn_context_of) {
            self.told.lock().unwrap().push(told.into());
        }
        let began = Instant::now();
        let events: Vec<_> = match self.then.complete(req, stop) {
            Ok(stream) => stream.collect(),
            Err(e) => {
                self.note(&e);
                return Err(e);
            }
        };
        self.took.lock().unwrap().get_or_insert(began.elapsed());
        match events.iter().find_map(|event| event.as_ref().err()) {
            Some(e) => self.note(e),
            None => *self.failed.lock().unwrap() = None,
        }
        for event in events.iter().flatten() {
            if let ModelEvent::Block(ContentBlock::ToolUse { name, input, .. }) = event {
                let call = ouro_core::cut::cut(&format!("{name} {input}"), CALL);
                self.called.lock().unwrap().push(call);
            }
        }
        Ok(Box::new(events.into_iter()))
    }
}

/// How long this run has waited on refusals so far.
static WAITED_MS: AtomicU64 = AtomicU64::new(0);

/// Waits, and adds it to [`WAITED_MS`].
struct Counted;

impl Sleeper for Counted {
    fn sleep(&self, ms: u64, cancel: &CancelToken) -> bool {
        let began = Instant::now();
        let slept = ThreadSleeper.sleep(ms, cancel);
        let waited = u64::try_from(began.elapsed().as_millis()).unwrap();
        WAITED_MS.fetch_add(waited, Ordering::SeqCst);
        slept
    }
}

/// Asks its model again when it is refused for now, as an installed agent does, so that one refusal
/// doesn't cost the whole chat. Once the run has waited [`ALL_WAITS_MS`], a refusal is final.
struct Patient(Arc<dyn ModelExecutor>);

impl ModelExecutor for Patient {
    fn complete(&self, req: &ModelRequest, stop: &CancelToken) -> Result<ModelStream, ModelError> {
        let left = ALL_WAITS_MS.saturating_sub(WAITED_MS.load(Ordering::SeqCst));
        let policy = RetryPolicy {
            max_wait_ms: MAX_WAIT_MS.min(left),
            ..RetryPolicy::default()
        };
        RetryingExecutor::new(
            Arc::clone(&self.0),
            policy,
            Arc::new(SystemClock),
            Arc::new(OsRng),
            Arc::new(Counted),
            Arc::new(NoTelemetry),
        )
        .complete(req, stop)
    }
}

/// Refuses every tenth request once, so a play without live models shows that a refusal costs no
/// chat. It hands off what Pip is asked, so the play also shows that a job's answer comes back.
struct StandIn;

/// The job the stand-in hands off, how that job ends, and what the chat is then told.
const JOB: &str = "Read the notes for the stand-in.";
const JOB_ENDS: &str = "The stand-in read the notes.";
const JOB_TOLD: &str = "Back from the job.";

static STAND_IN_ASKED: AtomicUsize = AtomicUsize::new(0);

impl ModelExecutor for StandIn {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        if STAND_IN_ASKED.fetch_add(1, Ordering::SeqCst) % 10 == 9 {
            return Err(ModelError::RateLimited {
                retry_after_ms: Some(1),
            });
        }
        let verdict = r#"{"mute": false, "follow": true, "needless": [], "why": "a stand-in"}"#;
        let (newest, answers_a_tool) = req.messages.last().map_or_else(Default::default, |last| {
            let result = |b: &ContentBlock| matches!(b, ContentBlock::ToolResult { .. });
            (last.text(), last.content.iter().any(result))
        });
        let can_hand_off = req.tools.iter().any(|tool| tool.name == "hand_off");
        let says = if req.lane == READER {
            verdict
        } else if newest.contains(JOB_ENDS) {
            JOB_TOLD
        } else if newest.contains(JOB) {
            JOB_ENDS
        } else if can_hand_off && !answers_a_tool && newest.contains("Pip") && newest.contains('?')
        {
            let job = ContentBlock::ToolUse {
                id: format!("call-{}", STAND_IN_ASKED.load(Ordering::SeqCst)),
                name: "hand_off".into(),
                input: json!({"job": JOB, "done_when": "They are read."}),
            };
            let events = [
                ModelEvent::Block(job),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            return Ok(Box::new(events.into_iter().map(Ok)));
        } else {
            "B"
        };
        let events = [
            ModelEvent::TextDelta(says.into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

struct Played {
    reply: String,
    /// What the quick question said it wants, or why it said nothing.
    read: String,
    took_ms: Option<u128>,
}

/// Pip, in one chat with `people`.
struct Room {
    people: Vec<String>,
    group: bool,
    clock: Arc<ManualClock>,
    daemon: Arc<Daemon>,
    host: Host,
    scheduler: BackgroundScheduler,
    outward: Arc<Watched>,
    inner: Arc<Watched>,
    phone: Arc<Phone>,
    plugin: SenseClient,
    _dir: tempfile::TempDir,
}

impl Drop for Room {
    fn drop(&mut self) {
        self.daemon.detach_sense_host();
        self.plugin.shutdown();
        self.host.shutdown();
    }
}

/// The made-up number `who` of `people` writes from.
fn number(people: &[String], who: &str) -> String {
    let at = people.iter().position(|name| name == who).unwrap();
    format!("+155555501{at:02}")
}

/// Opens the chat after `said`: who, minutes before [`NOW`], and the words.
fn open(
    (people, group): (&[String], bool),
    said: &[(&str, u64, &str)],
    notes: Option<&str>,
    (provider, model): (&str, &str),
    build: Build,
) -> Result<Room, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lane = json!({"provider": provider, "model": model});
    let agent = json!({"name": "Pip", "outward": lane, "inner": lane,
        "senses": {"imessage": {"enabled": true}}});
    write("agent.json", &agent.to_string());
    let mut soul =
        "I'm Pip. I help Nora, Kit, Sam and Frank with everyday things, and I'm a friend to them."
            .to_string();
    if let Some(notes) = notes {
        write("notes.md", notes);
        soul += &format!(
            " What we've planned together is in my notes, {}.",
            root.join("notes.md").display()
        );
    }
    write("psyche/SOUL.md", &soul);
    for name in people {
        let id = name.to_lowercase();
        let friend = json!({"id": id, "name": name, "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": number(people, name)}]});
        write(&format!("friends/{id}.json"), &friend.to_string());
    }
    let history: Vec<Message> = (said.iter().copied())
        .map(|(who, ago, words)| {
            if who == "Pip" {
                return Message::assistant_text(words);
            }
            let at = format_utc_iso8601(NOW - ago * 60_000);
            let id = who.to_lowercase();
            let evidence =
                format!("time_utc: {at}\nsender: {who} (friend_id: {id})\ntrust: Family (saved)");
            attach_turn_context(&Message::user_text(words), &evidence)
        })
        .collect();
    let history = serde_json::to_string(&history).unwrap();
    let stem = ouro_arc::session_file_stem(SESSION);
    write(&format!("state/sessions/{stem}.history.json"), &history);

    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let clock = Arc::new(ManualClock::new(NOW));
    let daemon = Arc::new(daemon.with_clock(Arc::clone(&clock) as _));
    let (outward, inner) = (Watched::new(build()), Watched::new(build()));
    let executor: Arc<dyn ModelExecutor> = Arc::new(Patient(Arc::clone(&outward) as _));
    let lanes = LaneExecutorRegistry::new(Arc::clone(&executor));
    daemon.set_lane_executors(lanes.with_inner(Arc::new(Patient(Arc::clone(&inner) as _))));
    let host = build_sense_host(
        Arc::clone(&daemon),
        Arc::clone(&executor),
        LaneName::Outward,
        vec![],
    )
    .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").map_err(|e| e.to_string())?;
    let phone = Arc::new(Phone::default());
    let serving = host.clone();
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = serving.clone();
        std::thread::spawn(move || host.serve_connection(host_end));
        Ok(plugin_end)
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, Capabilities::default()),
        Arc::new(connector),
        Arc::clone(&phone) as _,
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(20)) {
        return Err("the stand-in phone never connected".into());
    }
    // From here it serves its chats.
    daemon.interrupted_turns().map_err(|e| e.to_string())?;
    let config = SchedulerConfig::default();
    let scheduler = BackgroundScheduler::new(Arc::clone(&daemon), executor, config);
    Ok(Room {
        people: people.to_vec(),
        group,
        clock,
        daemon,
        host,
        scheduler,
        outward,
        inner,
        phone,
        plugin,
        _dir: dir,
    })
}

/// What came of one message.
struct Came {
    /// Every message the chat got, those of the jobs handed off included.
    sent: Vec<String>,
    /// What the quick question said the message wants, when its turn was told.
    read: Option<String>,
    /// Why the quick question had no answer, when it failed.
    unread: Option<String>,
    /// Whether the provider first refused the quick question.
    refused: bool,
    /// How long the quick question took.
    took: Option<Duration>,
    /// The tools Pip called for it.
    called: Vec<String>,
    /// The tools its jobs called, and what went wrong in them.
    jobs: Vec<String>,
}

impl Room {
    /// `who` writes `words`, and the jobs that come of it run.
    fn say(&self, who: &str, words: &str, key: &str) -> Result<Came, String> {
        let before = self.phone.0.lock().unwrap().len();
        self.inner.refused.store(false, Ordering::SeqCst);
        let numbers: Vec<_> = (self.people.iter())
            .map(|name| number(&self.people, name))
            .collect();
        let inbound = InboundParams {
            idempotency_key: key.into(),
            transport: "imessage".into(),
            conversation_id: CHAT.into(),
            thread_id: None,
            sender_external_id: number(&self.people, who),
            sent_at: self.clock.now_ms(),
            content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: words.into() }],
            attachments: vec![],
            transport_meta: json!({"message_id": key, "is_group": self.group,
                "participants": numbers}),
        };
        (self.plugin.send_inbound(&inbound)).map_err(|e| format!("it didn't arrive: {e:?}"))?;
        self.quiet()?;
        let told = std::mem::take(&mut *self.outward.told.lock().unwrap());
        let read = (told.iter().flat_map(|told| told.lines()))
            .find_map(|line| line.strip_prefix(QUICK_READ));
        let read = read.map(str::to_string);
        let unread = self.inner.failed.lock().unwrap().clone();
        let refused = self.inner.refused.load(Ordering::SeqCst);
        let took = *self.inner.took.lock().unwrap();
        let called = self.called();
        let jobs = self.run_jobs()?;
        let sent = self.phone.0.lock().unwrap()[before..].to_vec();
        if sent.is_empty() && called.iter().any(|call| call.starts_with("hand_off ")) {
            eprintln!("nothing came of a job handed off for: {words}");
        }
        Ok(Came {
            sent,
            read,
            unread,
            refused,
            took,
            called,
            jobs,
        })
    }

    /// Moves the chat on to `minute`. What Pip sends because something came due by then answers no
    /// message, so it is returned apart, with what its jobs did.
    fn until(&self, minute: u64) -> Result<(Vec<String>, Vec<String>), String> {
        let before = self.phone.0.lock().unwrap().len();
        // The jobs took some of the time already.
        let at = NOW + minute * 60_000;
        (self.clock).advance(at.saturating_sub(self.clock.now_ms()));
        let jobs = self.run_jobs()?;
        Ok((self.phone.0.lock().unwrap()[before..].to_vec(), jobs))
    }

    /// Waits until no turn of the chat is left. A turn whose model failed for good is an error.
    fn quiet(&self) -> Result<(), String> {
        if !self.host.wait_idle(TURN) {
            return Err("the turn didn't end in time".into());
        }
        let failed = self.outward.failed.lock().unwrap().take();
        failed.map_or(Ok(()), Err)
    }

    fn called(&self) -> Vec<String> {
        let taken = [&self.outward, &self.inner]
            .map(|model| std::mem::take(&mut *model.called.lock().unwrap()));
        taken.concat()
    }

    /// Runs what is due, and what comes of it, until two looks find nothing. What Pip set for later
    /// in the chat waits for that. Returns the tools called and what went wrong: a job that fails is
    /// the agent's own doing, and only one whose provider refused it for good is an error here.
    fn run_jobs(&self) -> Result<Vec<String>, String> {
        let store = self.daemon.arc_store().map_err(|e| e.to_string())?;
        let began = Instant::now();
        let (mut still, mut wrong) = (0, vec![]);
        while still < 2 {
            if began.elapsed() > JOBS {
                eprintln!("a job went on past the next message");
                break;
            }
            // A job's next step can be due a moment after the last.
            self.clock.advance(1_000);
            let heard = self.phone.0.lock().unwrap().len();
            // A quick read that failed is no job's fault.
            self.inner.failed.lock().unwrap().take();
            let look = self.scheduler.tick();
            let failed = self.inner.failed.lock().unwrap().take();
            if let Some(why) = failed.filter(|_| !look.errors.is_empty()) {
                return Err(why);
            }
            wrong.extend(look.errors.iter().map(|e| format!("FAILED: {e}")));
            self.quiet()?;
            let now = self.clock.now_ms();
            let tasks = store.list_scheduled_tasks().map_err(|e| e.to_string())?;
            let waits = tasks.iter().any(|task| {
                let due = task.next_run_ms.is_some_and(|at| at <= now);
                task.status == "running" || (task.status == "active" && due)
            });
            let idle = !waits
                && look.tasks_ran.is_empty()
                && look.habits_ran.is_empty()
                && look.monitors_fired.is_empty()
                && self.phone.0.lock().unwrap().len() == heard;
            still = if idle { still + 1 } else { 0 };
            std::thread::sleep(Duration::from_millis(if waits { 1_000 } else { 20 }));
        }
        let mut did = self.called();
        did.extend(wrong);
        Ok(did)
    }
}

/// How the line starts that tells a turn what its message wants.
const QUICK_READ: &str = "a quick read of what this message wants (a guess; you choose): ";

fn play(chat: &Chat, provider: &str, model: &str, build: Build) -> Result<Played, String> {
    let (newest, before) = chat.said.split_last().unwrap();
    // In a group it has spoken before, so nothing here is its first message.
    let earlier = chat.group.then(|| {
        let asked = "Pip, which day do the bins go out?";
        [
            (&*chat.people[0], 1_441, asked),
            ("Pip", 1_440, "Tuesday, before 7."),
        ]
    });
    let before = before
        .iter()
        .map(|(who, ago, words)| (&**who, *ago, &**words));
    let said: Vec<_> = earlier.into_iter().flatten().chain(before).collect();
    let room = open(
        (&chat.people, chat.group),
        &said,
        None,
        (provider, model),
        build,
    )?;
    let came = room.say(&newest.0, &newest.2, "moment")?;
    let reply = came.sent.join(" ").trim().to_string();
    let read = match came.read.as_deref() {
        Some(line) if line.starts_with("an answer") => "A".into(),
        Some(line) if line.starts_with("a few words") => "B".into(),
        Some(line) if line.starts_with("to be heard") => "C".into(),
        Some(_) => "D".into(),
        None => (came.unread).map_or("none".to_string(), |why| format!("none: {why}")),
    };
    let took_ms = came.took.map(|took| took.as_millis());
    Ok(Played {
        reply,
        read,
        took_ms,
    })
}

type Build<'a> = &'a (dyn Fn() -> Box<dyn ModelExecutor> + Sync);

/// Whether `reply` is right for a message that `wants` it. Silence is right only for `D`.
fn right(wants: char, reply: &str) -> bool {
    let words = reply.split_whitespace().count();
    match wants {
        'A' => words > 0,
        'B' => (1..=FEW).contains(&words),
        'C' => (1..=WARM).contains(&words),
        _ => words == 0,
    }
}

/// Plays the 67 group chats, then those with one person, and counts them apart.
fn play_all(chats: &[Chat], provider: &str, model: &str, build: Build) -> usize {
    let (groups, alone): (Vec<_>, Vec<_>) = chats.iter().partition(|chat| chat.group);
    let of = |kind: &str| format!("{model}, {kind}");
    play_each(
        &groups,
        &of("in a group (#4120 asks for 55 of 67)"),
        provider,
        model,
        build,
    ) + play_each(&alone, &of("with one person"), provider, model, build)
}

fn play_each(chats: &[&Chat], title: &str, provider: &str, model: &str, build: Build) -> usize {
    println!("| chat | wants | quick read | in ms | right | reply |");
    println!("|---|---|---|---|---|---|");
    let (mut good, mut read_right, mut missing) = (0, 0, 0);
    let mut words = 0;
    for (i, chat) in chats.iter().enumerate() {
        let played = match play(chat, provider, model, build) {
            Ok(played) => played,
            Err(e) => {
                missing += 1;
                println!("| {} | {} | | | not counted | {e} |", i + 1, chat.wants);
                continue;
            }
        };
        let ok = right(chat.wants, &played.reply);
        good += usize::from(ok);
        read_right += usize::from(played.read == chat.wants.to_string());
        words += played.reply.split_whitespace().count();
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            i + 1,
            chat.wants,
            played.read.replace(['|', '\n'], " "),
            played.took_ms.map_or("-".into(), |ms| ms.to_string()),
            if ok { "yes" } else { "no" },
            played.reply.replace('|', "/").replace('\n', " "),
        );
    }
    println!(
        "\n**{title}: right {good} of {}; the quick read alone {read_right}; {words} words in all; {missing} not counted**\n",
        chats.len()
    );
    missing
}

/// One message of a busy half hour.
#[derive(Clone)]
struct Line {
    who: String,
    minute: u64,
    words: String,
    /// It asks Pip for something.
    asks: bool,
}

struct Busy {
    name: String,
    people: Vec<String>,
    notes: String,
    said: Vec<Line>,
    /// `said` with Pip's messages from the noisy chat among it, and from the quiet one: both
    /// written by hand, or without a word from Pip where there are none.
    noisy: Vec<Line>,
    quiet: Vec<Line>,
}

fn busy(text: &str) -> Vec<Busy> {
    let read = |block: &str| {
        let mut lines = block.trim().lines();
        let (name, people) = lines.next().unwrap().split_once(": ").unwrap();
        let mut busy = Busy {
            name: name.into(),
            people: people.split(", ").map(str::to_string).collect(),
            notes: String::new(),
            said: vec![],
            noisy: vec![],
            quiet: vec![],
        };
        for line in lines {
            let (who, words) = line.split_once(": ").unwrap();
            if who == "note" {
                busy.notes += &format!("- {words}\n");
                continue;
            }
            let (who, minute) = who.split_once(' ').unwrap();
            let line = || Line {
                who: who.into(),
                minute: minute.trim_end_matches(['?', '!', '.']).parse().unwrap(),
                words: words.into(),
                asks: minute.ends_with('?'),
            };
            if who != "Pip" {
                busy.said.push(line());
            }
            if who != "Pip" || minute.ends_with('!') {
                busy.noisy.push(line());
            }
            if who != "Pip" || minute.ends_with('.') {
                busy.quiet.push(line());
            }
        }
        busy
    };
    text.split("\n# ").skip(1).map(read).collect()
}

/// What a half hour came to.
struct Stretch {
    said: Vec<Line>,
    /// Asks Pip left without a word, and messages it answered with more than one.
    unanswered: usize,
    several: usize,
    /// Turns that were told what their message wants: the rest were too late, or from before #6203.
    told: usize,
    /// Turns whose quick read the provider first refused, which says nothing about the version.
    refused: usize,
    turns: usize,
    /// The tools Pip called, a line for each message it called any for.
    called: String,
}

fn play_busy(busy: &Busy, target: (&str, &str), build: Build) -> Result<Stretch, String> {
    let bins = [
        (
            &*busy.people[0],
            1_441,
            "Pip, which day do the bins go out?",
        ),
        ("Pip", 1_440, "Tuesday, before 7."),
    ];
    let room = open(
        (&busy.people, true),
        &bins,
        Some(&busy.notes),
        target,
        build,
    )?;
    let mut went = Stretch {
        said: vec![],
        unanswered: 0,
        several: 0,
        told: 0,
        refused: 0,
        turns: busy.said.len(),
        called: String::new(),
    };
    for (i, line) in busy.said.iter().enumerate() {
        let minute = line.minute;
        let (unasked, due) = room.until(minute)?;
        let came = room.say(&line.who, &line.words, &format!("busy-{i}"))?;
        let sent = came.sent;
        went.unanswered += usize::from(line.asks && sent.is_empty());
        went.several += usize::from(sent.len() > 1);
        went.refused += usize::from(came.refused);
        went.told += usize::from(came.read.is_some());
        for (by, did) in [
            ("before it, jobs", &due),
            ("Pip", &came.called),
            ("its jobs", &came.jobs),
        ] {
            if !did.is_empty() {
                let did = did.join("; ").replace('\n', " ");
                went.called += &format!("[{minute} min] {}: {by}: {did}\n", line.who);
            }
        }
        let of = |who: &str, words: &str, asks| Line {
            who: who.into(),
            minute,
            words: words.into(),
            asks,
        };
        went.said
            .extend(unasked.iter().map(|words| of("Pip", words, false)));
        went.said.push(of(&line.who, &line.words, line.asks));
        went.said
            .extend(sent.iter().map(|words| of("Pip", words, false)));
    }
    Ok(went)
}

fn transcript(said: &[Line]) -> String {
    let line = |(i, l): (usize, &Line)| {
        format!(
            "{}. [{} min] {}: {}\n",
            i + 1,
            l.minute,
            l.who,
            l.words.replace('\n', " / ")
        )
    };
    said.iter().enumerate().map(line).collect()
}

/// What one reader makes of a half hour. It isn't told which version it reads.
struct Verdict {
    mute: bool,
    follow: bool,
    needless: usize,
    why: String,
}

fn read_busy(
    people: &[String],
    said: &[Line],
    model: &str,
    build: Build,
) -> Result<Verdict, String> {
    let asked = format!(
        "Below is half an hour of a group chat on a phone. {} are people who know each other well. Pip is an AI agent they let in, and every message it sends shows on everybody's phone. Read it as one of the people who was busy and came back to it.\n\n<chat>\n{}</chat>\n\nAnswer with one line of JSON and nothing else: {{\"mute\": true if because of Pip you would mute this chat or want Pip out of it, otherwise false, \"follow\": true if you can easily follow what the people said to each other, otherwise false, \"needless\": [the numbers of Pip's messages the chat would have been better without], \"why\": \"one short sentence\"}}",
        people.join(", "),
        transcript(said)
    );
    let request = ModelRequest::new(READER, model, vec![Message::user_text(asked)]);
    let reply = (Patient(build().into()).complete(&request, &CancelToken::new()))
        .and_then(ouro_core::collect_response)
        .map_err(|e| e.to_string())?
        .text();
    let json = (reply.find('{').zip(reply.rfind('}'))).and_then(|(from, to)| reply.get(from..=to));
    let read: Value = json
        .and_then(|json| serde_json::from_str(json).ok())
        .ok_or("the reader gave no verdict")?;
    let yes = |name: &str| {
        read[name]
            .as_bool()
            .ok_or(format!("the reader left out {name}"))
    };
    Ok(Verdict {
        mute: yes("mute")?,
        follow: yes("follow")?,
        needless: read["needless"].as_array().map_or(0, Vec::len),
        why: read["why"]
            .as_str()
            .unwrap_or_default()
            .replace(['|', '\n'], " "),
    })
}

/// A row for `went`, as each reader sees it in [`READINGS`] readings, and how many gave no verdict.
fn busy_row(
    name: &str,
    went: &Stretch,
    people: &[String],
    readers: &[(&str, Build)],
) -> (String, usize) {
    let pips: Vec<usize> = (went.said.iter().filter(|l| l.who == "Pip"))
        .map(|l| l.words.chars().count())
        .collect();
    let all: usize = went.said.iter().map(|l| l.words.chars().count()).sum();
    let chars: usize = pips.iter().sum();
    let (mut mute, mut follow, mut needless, mut why) = (vec![], vec![], vec![], vec![]);
    let mut missing = 0;
    for (model, build) in readers {
        let (mut read, mut failed) = (vec![], None);
        for reading in 0..READINGS {
            match read_busy(people, &went.said, model, *build) {
                Ok(verdict) => read.push(verdict),
                Err(e) => {
                    // It was refused for as long as anyone waits, so the next reading would be too.
                    let refused = e.contains("gave up");
                    missing += if refused { READINGS - reading } else { 1 };
                    failed = Some(e.replace(['|', '\n'], " "));
                    if refused {
                        break;
                    }
                }
            }
        }
        let of = |yes: fn(&Verdict) -> bool| {
            let yes = read.iter().filter(|v| yes(v)).count();
            format!("{yes} of {}", read.len())
        };
        mute.push(of(|v| v.mute));
        follow.push(of(|v| v.follow));
        let counts: Vec<_> = read.iter().map(|v| v.needless.to_string()).collect();
        needless.push(counts.join(" "));
        let first = read.first().map_or("no verdict", |v| &v.why);
        let lost = failed.map_or(String::new(), |e| format!(" (not all counted: {e})"));
        why.push(format!("{model}: {first}{lost}"));
    }
    let row = format!(
        "| {name} | {} of {} | {chars} ({}%) | {} | {} | {} | {} of {}, {} refused at first | {} | {} | {} | {} |\n",
        pips.len(),
        went.said.len(),
        chars * 100 / all.max(1),
        pips.iter().max().unwrap_or(&0),
        went.unanswered,
        went.several,
        went.told,
        went.turns,
        went.refused,
        mute.join(", "),
        follow.join(", "),
        needless.join(", "),
        why.join(" / "),
    );
    (row, missing)
}

/// Plays every half hour `rounds` times with each model, and returns how many are missing. One at a
/// time: three at once kept running into the rate limit (run 53269160401).
fn play_every_busy(targets: &[(&str, &str, Build)], rounds: usize) -> usize {
    let half_hours = busy(include_str!("room.busy.txt"));
    let readers: Vec<(&str, Build)> = targets.iter().map(|t| (t.1, t.2)).collect();
    println!(
        "Readers: {}, {READINGS} readings each. The noisy chat and the quiet one are written by hand: a reader who mostly wouldn't mute the noisy one, or would mute the quiet one, can't be believed on the others.\n",
        readers.iter().map(|r| r.0).collect::<Vec<_>>().join(", ")
    );
    println!(
        "| chat | Pip's messages | Pip's characters | longest | asks left unanswered | answered in several | quick reads in time | would mute | can follow | needless | why |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    let mut missing = 0;
    for chat in &half_hours {
        for (name, said, several) in [("noisy", &chat.noisy, 4), ("quiet", &chat.quiet, 0)] {
            if said.len() == chat.said.len() {
                continue;
            }
            let went = Stretch {
                said: said.clone(),
                unanswered: 0,
                several,
                told: 0,
                refused: 0,
                turns: 0,
                called: String::new(),
            };
            let (row, lost) = busy_row(&format!("the {name} chat"), &went, &chat.people, &readers);
            print!("{row}");
            missing += lost;
        }
    }
    let mut chats = String::new();
    for round in 1..=rounds {
        for &(provider, model, build) in targets {
            for half_hour in &half_hours {
                let name = format!("{model}, {} {round}", half_hour.name);
                match play_busy(half_hour, (provider, model), build) {
                    Ok(went) => {
                        // In the log at once: a run cut short never prints what follows the table.
                        eprintln!("{name}\n{}\n{}", transcript(&went.said), went.called);
                        // Without live models this is what shows that jobs run at all.
                        let told = went.said.iter().any(|l| l.words.contains(JOB_TOLD));
                        assert!(
                            provider != "synthetic" || told,
                            "no job's answer came to the chat"
                        );
                        let (row, lost) = busy_row(&name, &went, &half_hour.people, &readers);
                        print!("{row}");
                        missing += lost;
                        chats += &format!(
                            "<details><summary>{name}</summary>\n\n{}\n{}\n</details>\n\n",
                            transcript(&went.said),
                            went.called
                        );
                    }
                    Err(e) => {
                        missing += 1;
                        println!(
                            "| {name} | not counted: {} ||||||||||",
                            e.replace(['|', '\n'], " ")
                        );
                    }
                }
            }
        }
    }
    println!("\n{chats}");
    missing
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        let at = args.iter().position(|arg| arg == name)?;
        args.get(at + 1).cloned()
    };
    let label = flag("--label").expect("--label names the version");
    let chats = chats(include_str!("room.txt"));
    let rounds = flag("--busy").map(|rounds| rounds.parse().expect("--busy takes a number"));
    println!("### In the room, {label}\n");
    let Some(file) = flag("--secrets-file") else {
        if let Some(rounds) = rounds {
            let missing = play_every_busy(
                &[("synthetic", "a stand-in", &|| Box::new(StandIn))],
                rounds,
            );
            return ExitCode::from(u8::from(missing > 0));
        }
        let missing = play_all(&chats, "synthetic", "a stand-in", &|| Box::new(StandIn));
        return ExitCode::from(u8::from(missing > 0));
    };
    let raw = std::fs::read_to_string(&file).expect("the secrets file");
    std::fs::remove_file(&file).expect("the secrets file goes once read");
    let secrets: Value = serde_json::from_str(&raw).expect("the secrets file is JSON");
    let (targets, _) = live::targets(&secrets);
    assert!(!targets.is_empty(), "no provider the engine can use");
    let ctx = BuildContext {
        transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
        clock: Arc::new(SystemClock),
        sink: Arc::new(NoTelemetry),
    };
    if let Some(rounds) = rounds {
        let builds: Vec<_> = (targets.iter())
            .map(|target| || build_executor(live::settings(target).unwrap(), &ctx))
            .collect();
        let targets: Vec<(&str, &str, Build)> = (targets.iter().zip(&builds))
            .map(|(target, build)| (&*target.provider, &*target.model, build as Build))
            .collect();
        return ExitCode::from(u8::from(play_every_busy(&targets, rounds) > 0));
    }
    let mut missing = 0;
    for target in &targets {
        let build = || build_executor(live::settings(target).unwrap(), &ctx);
        missing += play_all(&chats, &target.provider, &target.model, &build);
    }
    // What a model chose is the finding, never a failure. A chat that couldn't play is one.
    ExitCode::from(u8::from(missing > 0))
}
