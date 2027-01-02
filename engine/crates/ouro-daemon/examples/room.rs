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
//! then has two models read what came of it without naming the version: would they mute Pip,
//! and can they still follow the people? They read a noisy version of the same chat first.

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
use std::cell::Cell;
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
                // A call the engine let go of, as it does with a slow answer in a chat, is no failure.
                if !matches!(e, ModelError::Cancelled) {
                    *self.failed.lock().unwrap() = Some(e.to_string());
                }
                return Err(e);
            }
        };
        *self.took.lock().unwrap() = Some(began.elapsed());
        let mut failed = events.iter().filter_map(|event| event.as_ref().err());
        if let Some(e) = failed.find(|e| !matches!(e, ModelError::Cancelled)) {
            *self.failed.lock().unwrap() = Some(e.to_string());
        }
        Ok(Box::new(events.into_iter()))
    }
}

struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let reading = req.lane == READER;
        let verdict = r#"{"mute": false, "follow": true, "needless": [], "why": "a stand-in"}"#;
        let events = [
            ModelEvent::TextDelta(if reading { verdict } else { "B" }.into()),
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
    outward: Arc<Watched>,
    inner: Arc<Watched>,
    phone: Arc<Phone>,
    plugin: SenseClient,
    _dir: tempfile::TempDir,
}

impl Drop for Room {
    fn drop(&mut self) {
        self.plugin.shutdown();
    }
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
            "externalIds": [{"provider": "imessage", "externalId": name}]});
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
    write("state/sessions/room.history.json", &history);

    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let clock = Arc::new(ManualClock::new(NOW));
    let daemon = Arc::new(daemon.with_clock(Arc::clone(&clock) as _));
    let (outward, inner) = (Watched::new(build()), Watched::new(build()));
    let lanes = LaneExecutorRegistry::new(Arc::clone(&outward) as Arc<dyn ModelExecutor>);
    daemon.set_lane_executors(lanes.with_inner(Arc::clone(&inner) as Arc<dyn ModelExecutor>));
    let executor = Arc::clone(&outward) as Arc<dyn ModelExecutor>;
    let host = build_sense_host(Arc::clone(&daemon), executor, LaneName::Outward, vec![])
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
    Ok(Room {
        people: people.to_vec(),
        group,
        clock,
        daemon,
        outward,
        inner,
        phone,
        plugin,
        _dir: dir,
    })
}

impl Room {
    /// `who` writes `words`. Every message Pip sends before its turn ends.
    fn say(&self, who: &str, words: &str, key: &str) -> Result<Vec<String>, String> {
        let before = self.phone.0.lock().unwrap().len();
        let mut req = TurnRequest::new(SESSION, words);
        req.trust = Trust::Family;
        req.transport = Some("imessage".into());
        req.sender_name = Some(who.to_string());
        req.friend_id = Some(who.to_lowercase());
        req.reply_to = Some(ReplyTo {
            sense: "imessage".into(),
            conversation_id: CHAT.into(),
            message_id: None,
            in_reply_to: None,
        });
        if self.group {
            // The same example runs before and after optional participant fields were added.
            let person = |name: &String| {
                serde_json::from_value::<Participant>(json!({
                    "handle": name,
                    "friend": [name, name.to_lowercase()],
                }))
            };
            req.group = Some(GroupChat {
                name: None,
                participants: self
                    .people
                    .iter()
                    .map(person)
                    .collect::<Result<_, _>>()
                    .map_err(|e| e.to_string())?,
            });
        }
        req.inbound_key = Some(key.into());
        let executor = Arc::clone(&self.outward) as Arc<dyn ModelExecutor>;
        let report = self.daemon.run_turn_arc(&req, executor);
        let report = report.map_err(|e| e.to_string())?;
        if report.status != "completed" {
            return Err(format!("the turn ended {}", report.status));
        }
        // All of what the person would read. The final text stays unsent after a `send_message` here.
        let mut said = self.phone.0.lock().unwrap()[before..].to_vec();
        let sent = (report.delivered.iter()).any(|d| d.is_to("imessage", CHAT));
        if !sent && !ouro_core::is_silent_reply(&report.text) {
            said.push(report.text);
        }
        said.retain(|text| !text.trim().is_empty());
        Ok(said)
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
    let said = room.say(&newest.0, &newest.2, "moment")?;
    let reply = said.join(" ").trim().to_string();
    let told = room.outward.told.lock().unwrap();
    let read = (told.lines()).find_map(|line| line.strip_prefix(QUICK_READ));
    let read = match read {
        Some(line) if line.starts_with("an answer") => "A".into(),
        Some(line) if line.starts_with("a few words") => "B".into(),
        Some(line) if line.starts_with("to be heard") => "C".into(),
        Some(_) => "D".into(),
        None => {
            let failed = room.inner.failed.lock().unwrap().clone();
            failed.map_or("none".to_string(), |why| format!("none: {why}"))
        }
    };
    let took_ms = room.inner.took.lock().unwrap().map(|took| took.as_millis());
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

/// One message of a busy half hour.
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
    /// `said` with the noisy Pip's messages among it, or the same number when it has none.
    noisy: Vec<Line>,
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
                minute: minute.trim_end_matches(['?', '!']).parse().unwrap(),
                words: words.into(),
                asks: minute.ends_with('?'),
            };
            busy.noisy.push(line());
            if who != "Pip" {
                busy.said.push(line());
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
    turns: usize,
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
        turns: busy.said.len(),
    };
    let mut minute = 0;
    for (i, line) in busy.said.iter().enumerate() {
        room.clock.advance((line.minute - minute) * 60_000);
        minute = line.minute;
        let sent = room.say(&line.who, &line.words, &format!("busy-{i}"))?;
        went.unanswered += usize::from(line.asks && sent.is_empty());
        went.several += usize::from(sent.len() > 1);
        // A turn goes on without a quick read the provider refused, but then tests less than it seems.
        if let Some(why) = room.inner.failed.lock().unwrap().take()
            && why.contains("rate limited")
        {
            return Err(why);
        }
        let told = room.outward.told.lock().unwrap();
        went.told += usize::from(told.lines().any(|line| line.starts_with(QUICK_READ)));
        let of = |who: &str, words: &str, asks| Line {
            who: who.into(),
            minute,
            words: words.into(),
            asks,
        };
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
    let reply = (build().complete(&request, &CancelToken::new()))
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

/// Runs `attempt` again after a minute while a rate limit is all that stops it, and `waits` lasts.
fn patiently<T>(waits: &Cell<u32>, attempt: impl Fn() -> Result<T, String>) -> Result<T, String> {
    loop {
        match attempt() {
            Err(e) if waits.get() > 0 && e.contains("rate limited") => {
                waits.set(waits.get() - 1);
                std::thread::sleep(Duration::from_secs(60));
            }
            done => return done,
        }
    }
}

/// A row for `said`, as two readers see it, and how many of them gave no verdict.
fn busy_row(
    name: &str,
    went: &Stretch,
    people: &[String],
    readers: &[(&str, Build)],
    waits: &Cell<u32>,
) -> (String, usize) {
    let pips: Vec<usize> = (went.said.iter().filter(|l| l.who == "Pip"))
        .map(|l| l.words.chars().count())
        .collect();
    let all: usize = went.said.iter().map(|l| l.words.chars().count()).sum();
    let chars: usize = pips.iter().sum();
    let (mut mute, mut follow, mut needless, mut why) = (vec![], vec![], vec![], vec![]);
    let mut missing = 0;
    for (model, build) in readers {
        match patiently(waits, || read_busy(people, &went.said, model, *build)) {
            Ok(v) => {
                let word = |yes: bool| if yes { "yes" } else { "no" }.to_string();
                mute.push(word(v.mute));
                follow.push(word(v.follow));
                needless.push(v.needless.to_string());
                why.push(format!("{model}: {}", v.why));
            }
            Err(e) => {
                missing += 1;
                why.push(format!(
                    "{model}: not counted, {}",
                    e.replace(['|', '\n'], " ")
                ));
            }
        }
    }
    let row = format!(
        "| {name} | {} of {} | {chars} ({}%) | {} | {} | {} | {} of {} | {} | {} | {} | {} |\n",
        pips.len(),
        went.said.len(),
        chars * 100 / all.max(1),
        pips.iter().max().unwrap_or(&0),
        went.unanswered,
        went.several,
        went.told,
        went.turns,
        mute.join(", "),
        follow.join(", "),
        needless.join(", "),
        why.join(" / "),
    );
    (row, missing)
}

/// Plays every half hour `rounds` times with each model at once, and returns how many are missing.
fn play_every_busy(targets: &[(&str, &str, Build)], rounds: usize) -> usize {
    let mut half_hours = busy(include_str!("room.busy.txt"));
    let readers: Vec<(&str, Build)> = targets.iter().take(2).map(|t| (t.1, t.2)).collect();
    println!(
        "Readers: {}. The noisy chat is written by hand: a reader who wouldn't mute it can't be believed on the others.\n",
        readers.iter().map(|r| r.0).collect::<Vec<_>>().join(", ")
    );
    println!(
        "| chat | Pip's messages | Pip's characters | longest | asks left unanswered | answered in several | quick reads in time | mute? | can follow? | needless | why |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    let mut missing = 0;
    for chat in &mut half_hours {
        if chat.noisy.len() > chat.said.len() {
            let said = std::mem::take(&mut chat.noisy);
            let went = Stretch {
                said,
                unanswered: 0,
                several: 4,
                told: 0,
                turns: 0,
            };
            let (row, lost) = busy_row(
                "the noisy chat",
                &went,
                &chat.people,
                &readers,
                &Cell::new(MAX_WAITS),
            );
            print!("{row}");
            missing += lost;
        }
    }
    let (half_hours, readers) = (&half_hours, &readers);
    let played: Vec<(String, usize)> = std::thread::scope(|scope| {
        let each = targets.iter().map(|&(provider, model, build)| {
            scope.spawn(move || {
                let waits = Cell::new(MAX_WAITS);
                let (mut chats, mut missing) = (String::new(), 0);
                for round in 1..=rounds {
                    for half_hour in half_hours {
                        let name = format!("{model}, {} {round}", half_hour.name);
                        match patiently(&waits, || play_busy(half_hour, (provider, model), build)) {
                            Ok(went) => {
                                let (row, lost) =
                                    busy_row(&name, &went, &half_hour.people, readers, &waits);
                                print!("{row}");
                                missing += lost;
                                chats += &format!(
                                    "<details><summary>{name}</summary>\n\n{}\n</details>\n\n",
                                    transcript(&went.said)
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
                (chats, missing)
            })
        });
        let running: Vec<_> = each.collect();
        running.into_iter().map(|t| t.join().unwrap()).collect()
    });
    println!();
    for (chats, lost) in &played {
        print!("{chats}");
        missing += lost;
    }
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
