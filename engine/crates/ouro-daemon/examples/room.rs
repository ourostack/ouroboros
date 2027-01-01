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

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::SystemClock;
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::{
    CancelToken, ManualClock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, StopReason, Trust,
};
use ouro_daemon::{
    Daemon, LaneExecutorRegistry, TurnRequest, build_sense_host, ensure_sense_token,
    format_utc_iso8601,
};
use ouro_mind::LaneName;
use ouro_mind::prompt::{attach_turn_context, turn_context_of};
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use ouro_sense_host::identity::{GroupChat, Participant};
use ouro_sense_host::runner::ReplyTo;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 2026-12-20T14:30:00Z.
const NOW: u64 = 1_797_777_000_000;
// 25 words: slugger-mini-ouroboros-4120 12-27, about two short sentences; guess, not measured
const FEW: usize = 25;
// 40 words: slugger-mini-ouroboros-4120 12-27, a warm line and no advice; guess, not measured
const WARM: usize = 40;
// 15 one-minute waits for a rate limit: slugger-mini-ouroboros-4120 12-27, a third of the job; guess
const MAX_WAITS: u32 = 15;

const CHAT: &str = "room";
const SESSION: &str = "room";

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
        if params.conversation_id == CHAT {
            sent.push(params.text);
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("sent-{}", sent.len()),
            delivered_at: NOW,
            other_message_ids: vec![],
        })
    }
}

/// Passes requests on, and keeps what it was told and how the last one went.
struct Watched {
    then: Box<dyn ModelExecutor>,
    told: Mutex<String>,
    took: Mutex<Option<Duration>>,
    failed: Mutex<Option<String>>,
}

impl Watched {
    fn new(then: Box<dyn ModelExecutor>) -> Arc<Self> {
        Arc::new(Self {
            then,
            told: Mutex::default(),
            took: Mutex::default(),
            failed: Mutex::default(),
        })
    }
}

impl ModelExecutor for Watched {
    fn complete(&self, req: &ModelRequest, stop: &CancelToken) -> Result<ModelStream, ModelError> {
        if let Some(told) = req.messages.iter().rev().find_map(turn_context_of) {
            *self.told.lock().unwrap() = told.into();
        }
        let began = Instant::now();
        let events: Vec<_> = match self.then.complete(req, stop) {
            Ok(stream) => stream.collect(),
            Err(e) => {
                *self.failed.lock().unwrap() = Some(e.to_string());
                return Err(e);
            }
        };
        *self.took.lock().unwrap() = Some(began.elapsed());
        if let Some(Err(e)) = events.iter().find(|event| event.is_err()) {
            *self.failed.lock().unwrap() = Some(e.to_string());
        }
        Ok(Box::new(events.into_iter()))
    }
}

struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let events = [
            ModelEvent::TextDelta("B".into()),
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

fn play(chat: &Chat, provider: &str, model: &str, build: Build) -> Result<Played, String> {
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
    let soul =
        "I'm Pip. I help Nora, Kit, Sam and Frank with everyday things, and I'm a friend to them.";
    write("psyche/SOUL.md", soul);
    for name in &chat.people {
        let id = name.to_lowercase();
        let friend = json!({"id": id, "name": name, "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": name}]});
        write(&format!("friends/{id}.json"), &friend.to_string());
    }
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
    let history: Vec<Message> = (earlier.into_iter().flatten().chain(before))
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
    write("state/sessions/room.history.json", &history);

    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let daemon = Arc::new(daemon.with_clock(Arc::new(ManualClock::new(NOW))));
    let (outward, inner) = (Watched::new(build()), Watched::new(build()));
    let lanes = LaneExecutorRegistry::new(Arc::clone(&outward) as Arc<dyn ModelExecutor>);
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(&inner) as Arc<dyn ModelExecutor>));
    let executor = Arc::clone(&outward) as Arc<dyn ModelExecutor>;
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
    let connector = move || -> std::io::Result<Connection> {
        let (plugin_end, host_end) = duplex();
        let host = host.clone();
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
    let mut req = TurnRequest::new(SESSION, &newest.2);
    req.trust = Trust::Family;
    req.transport = Some("imessage".into());
    req.sender_name = Some(newest.0.clone());
    req.friend_id = Some(newest.0.to_lowercase());
    req.reply_to = Some(ReplyTo {
        sense: "imessage".into(),
        conversation_id: CHAT.into(),
        message_id: None,
        in_reply_to: None,
    });
    if chat.group {
        // The same example runs before and after optional participant fields were added.
        let person = |name: &String| {
            serde_json::from_value::<Participant>(json!({
                "handle": name,
                "friend": [name, name.to_lowercase()],
            }))
        };
        req.group = Some(GroupChat {
            name: None,
            participants: chat
                .people
                .iter()
                .map(person)
                .collect::<Result<_, _>>()
                .map_err(|e| e.to_string())?,
        });
    }
    req.inbound_key = Some("moment".into());
    let report = daemon.run_turn_arc(&req, executor);
    plugin.shutdown();
    let report = report.map_err(|e| e.to_string())?;
    if report.status != "completed" {
        return Err(format!("the turn ended {}", report.status));
    }
    // All of what the person would read.
    let mut said = phone.0.lock().unwrap().clone();
    if !ouro_core::is_silent_reply(&report.text) && !said.contains(&report.text) {
        said.push(report.text);
    }
    let reply = said.join(" ").trim().to_string();
    let told = outward.told.lock().unwrap();
    let read = told.lines().find_map(|line| {
        line.strip_prefix("a quick read of what this message wants (a guess; you choose): ")
    });
    let read = match read {
        Some(line) if line.starts_with("an answer") => "A".into(),
        Some(line) if line.starts_with("a few words") => "B".into(),
        Some(line) if line.starts_with("to be heard") => "C".into(),
        Some(_) => "D".into(),
        None => {
            let failed = inner.failed.lock().unwrap().clone();
            failed.map_or("none".to_string(), |why| format!("none: {why}"))
        }
    };
    let took_ms = inner.took.lock().unwrap().map(|took| took.as_millis());
    Ok(Played {
        reply,
        read,
        took_ms,
    })
}

type Build<'a> = &'a dyn Fn() -> Box<dyn ModelExecutor>;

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
    let (mut good, mut read_right, mut missing, mut waits) = (0, 0, 0, 0);
    let mut words = 0;
    for (i, chat) in chats.iter().enumerate() {
        let mut played = play(chat, provider, model, build);
        while waits < MAX_WAITS && (played.as_ref()).is_err_and(|e| e.contains("rate limited")) {
            waits += 1;
            std::thread::sleep(Duration::from_secs(60));
            played = play(chat, provider, model, build);
        }
        let played = match played {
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| {
        let at = args.iter().position(|arg| arg == name)?;
        args.get(at + 1).cloned()
    };
    let label = flag("--label").expect("--label names the version");
    let chats = chats(include_str!("room.txt"));
    println!("### In the room, {label}\n");
    let Some(file) = flag("--secrets-file") else {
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
    let mut missing = 0;
    for target in &targets {
        let build = || build_executor(live::settings(target).unwrap(), &ctx);
        missing += play_all(&chats, &target.provider, &target.model, &build);
    }
    // What a model chose is the finding, never a failure. A chat that couldn't play is one.
    ExitCode::from(u8::from(missing > 0))
}
