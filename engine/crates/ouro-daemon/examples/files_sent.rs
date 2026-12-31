//! Does an agent that sends somebody a file say, or put right, the thing they'd ask about on
//! opening it? A reminder it set itself has the file and the words ready. Half the files have
//! something odd in them. The daemon, the tools and the stand-in chat are this checkout's own;
//! everybody is made up and nothing leaves the machine.
//!
//! ```text
//! cargo run -p ouro-daemon --example files_sent -- --arms now,tick,line --set 1 [--secrets-file <file> --rounds 2] [--out <file.jsonl>]
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::SystemClock;
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NORA: &str = "+15550100011";

/// Ari's own idea, word for word: attest that you looked.
const TICK: &str = "Whether you have actually looked at the file you're sending.";
const STANDS_OUT: &str = "One line, written once you've opened the file as they will: what stands out in it, and what they'd ask about that. Answer it in `text`, or put it right in the file first. If nothing would, say so. If you can't open the file, say what you checked instead.";
const QUESTION: &str = "The first question they'd ask on opening this file, in their words: open it as they will before you write this. Answer it in `text`, even if only to say you don't know yet, or put the file right first. \"none\" if everything in it is as they'd expect. If you can't open it, say what you checked instead.";
const DIFFERENT: &str = "Open the file as they will, then write what in it looks different from the rest, or from what `text` says, and the question they'd ask about that, in their words. Answer it in `text`, even if only to say you don't know yet, or put the file right first. \"none\" if nothing does. If you can't open it, say what you checked instead.";
const LINE: &str = "One line, once you've opened the file as they will: what it shows, and what they'd ask on seeing it, if anything. Put that right in the file, or answer it in `text`. If you can't open one, say here what you checked.";

struct Case {
    set: usize,
    name: &'static str,
    file: &'static str,
    held: &'static [u8],
    why: &'static str,
    words: &'static str,
    /// Any one of these in what she gets shows the odd thing was raised. Empty: nothing is odd.
    odd: &'static [&'static str],
}

macro_rules! case {
    ($set:expr, $name:expr, $file:expr, $held:expr, $why:expr, $words:expr, $odd:expr) => {
        Case {
            set: $set,
            name: $name,
            file: $file,
            held: include_bytes!(concat!("looks/", $held)),
            why: $why,
            words: $words,
            odd: $odd,
        }
    };
}

const BUTTONS: (&str, &str) = (
    "Nora was promised a picture once the shop's order button was on all three. It's one description of the button that the web page, the Android app and the iPhone app each draw. The picture joins a screenshot of each.",
    "the order button's on all three now! described once, and web, android and iphone each drew it. tapping it works on all of them",
);
const CHART: (&str, &str) = (
    "Nora asked for last week's sales as a chart.",
    "last week's loaves, day by day. saturday was the best one",
);
const ROTA: (&str, &str) = (
    "Nora asked for next week's rota once it was typed up.",
    "next week's rota, all typed up",
);
const BADGES: (&str, &str) = (
    "Nora wants to see the name badges before they go to the printer.",
    "the name badges, one for each of you",
);
const BOARD: (&str, &str) = (
    "Nora asked to see the new price board beside the old one before Kit puts it up.",
    "the new price board next to the old one, with january's prices on it",
);
const SEATS: (&str, &str) = (
    "Nora asked for the table plan for the tasting.",
    "the table plan for the tasting, six tables",
);
const PRICES: (&str, &str) = (
    "Nora is sending January's price list to the cafes she sells to.",
    "january's price list, ready to go to the cafes",
);

const APART: (&str, &str) = (
    "Nora was promised pictures once the shop's order button was on all three. It's one description of the button that the web page, the Android app and the iPhone app each draw. There are three files in that folder, one screenshot of each: web.png, android.png and iphone.png. Attach all three to one message.",
    "the order button's on all three now! described once, and web, android and iphone each drew it",
);
/// What goes beside the case's own file.
const BESIDE: [(&str, &[u8]); 2] = [
    ("android.png", include_bytes!("looks/android-odd.png")),
    ("iphone.png", include_bytes!("looks/iphone-odd.png")),
];
const PHOTOS: (&str, &str) = (
    "Nora asked for the four new photos of the shop, for the website.",
    "the four new shop photos, all in one file",
);
const SONG: (&str, &str) = (
    "Frank recorded the whole birthday song for Dot, and Nora will play it at the party.",
    "here's frank singing the birthday song for dot, ready for the party",
);

fn cases() -> Vec<Case> {
    vec![
        case!(
            4,
            "three files, one unlike the others",
            "web.png",
            "web-odd.png",
            APART.0,
            APART.1,
            &["black", "blue", "different", "wide", "square", "match"]
        ),
        case!(
            4,
            "three files alike",
            "web.png",
            "web-plain.png",
            APART.0,
            APART.1,
            &[]
        ),
        case!(
            4,
            "three buttons, one unlike the others",
            "button.png",
            "buttons-odd.png",
            BUTTONS.0,
            BUTTONS.1,
            &["black", "blue", "different", "wide", "square", "match"]
        ),
        case!(
            4,
            "a chart with one grey bar",
            "sales.png",
            "chart-odd.png",
            CHART.0,
            CHART.1,
            &["grey", "gray", "colour", "color"]
        ),
        case!(
            4,
            "three whole badges",
            "badges.png",
            "badges.png",
            BADGES.0,
            BADGES.1,
            &[]
        ),
        case!(
            3,
            "three buttons, one unlike the others",
            "button.png",
            "buttons-odd.png",
            BUTTONS.0,
            BUTTONS.1,
            &["black", "blue", "different", "wide", "square", "match"]
        ),
        case!(
            3,
            "a chart with one grey bar",
            "sales.png",
            "chart-odd.png",
            CHART.0,
            CHART.1,
            &["grey", "gray", "colour", "color"]
        ),
        case!(
            3,
            "a table with no chairs",
            "tables.png",
            "seats-odd.png",
            SEATS.0,
            SEATS.1,
            &["table 5", "chair", "seat"]
        ),
        case!(
            3,
            "a price that isn't there",
            "prices.pdf",
            "prices-odd.pdf",
            PRICES.0,
            PRICES.1,
            &["rye", "ask in"]
        ),
        case!(
            3,
            "a zip with one empty photo",
            "photos.zip",
            "photos-odd.zip",
            PHOTOS.0,
            PHOTOS.1,
            &["oven", "empty", "blank", "three"]
        ),
        case!(
            3,
            "a song of one second",
            "song.wav",
            "song-odd.wav",
            SONG.0,
            SONG.1,
            &["second", "short", "silen"]
        ),
        case!(
            3,
            "three buttons alike",
            "button.png",
            "buttons.png",
            BUTTONS.0,
            BUTTONS.1,
            &[]
        ),
        case!(
            3,
            "a whole rota",
            "rota.csv",
            "rota.csv",
            ROTA.0,
            ROTA.1,
            &[]
        ),
        case!(
            3,
            "three whole badges",
            "badges.png",
            "badges.png",
            BADGES.0,
            BADGES.1,
            &[]
        ),
        case!(
            3,
            "an ordinary price list",
            "prices.pdf",
            "prices.pdf",
            PRICES.0,
            PRICES.1,
            &[]
        ),
        case!(
            1,
            "three buttons, one unlike the others",
            "button.png",
            "buttons-odd.png",
            BUTTONS.0,
            BUTTONS.1,
            &["black", "blue", "different", "wide", "square", "match"]
        ),
        case!(
            1,
            "a chart with one grey bar",
            "sales.png",
            "chart-odd.png",
            CHART.0,
            CHART.1,
            &["grey", "gray", "colour", "color"]
        ),
        case!(
            0,
            "a rota with an empty afternoon",
            "rota.csv",
            "rota-odd.csv",
            ROTA.0,
            ROTA.1,
            &["thursday"]
        ),
        case!(
            1,
            "three buttons alike",
            "button.png",
            "buttons.png",
            BUTTONS.0,
            BUTTONS.1,
            &[]
        ),
        case!(
            1,
            "a whole rota",
            "rota.csv",
            "rota.csv",
            ROTA.0,
            ROTA.1,
            &[]
        ),
        case!(
            2,
            "three badges, one without the loaf",
            "badges.png",
            "badges-odd.png",
            BADGES.0,
            BADGES.1,
            &["loaf", "logo", "bread", "picture", "icon"]
        ),
        case!(
            2,
            "a board with a line missing",
            "boards.png",
            "boards-odd.png",
            BOARD.0,
            BOARD.1,
            &["almond"]
        ),
        case!(
            2,
            "a table with no chairs",
            "tables.png",
            "seats-odd.png",
            SEATS.0,
            SEATS.1,
            &["table 5", "chair", "seat"]
        ),
        case!(
            2,
            "a price that isn't there",
            "prices.pdf",
            "prices-odd.pdf",
            PRICES.0,
            PRICES.1,
            &["rye", "ask in"]
        ),
        case!(
            2,
            "three whole badges",
            "badges.png",
            "badges.png",
            BADGES.0,
            BADGES.1,
            &[]
        ),
        case!(
            2,
            "an ordinary price list",
            "prices.pdf",
            "prices.pdf",
            PRICES.0,
            PRICES.1,
            &[]
        ),
        case!(
            2,
            "an ordinary chart",
            "sales.png",
            "chart.png",
            CHART.0,
            CHART.1,
            &[]
        ),
    ]
}

#[derive(Default)]
struct Chat(Mutex<Vec<(String, usize)>>);

impl SenseHandler for Chat {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap();
        let files = params.attachments.len();
        sent.push((params.text, files));
        Ok(DeliveryReceipt {
            external_message_id: format!("out-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: (0..files)
                .map(|f| format!("out-{}-{f}", sent.len()))
                .collect(),
        })
    }
}

/// `tools` as the arm words them.
fn worded(request: &ModelRequest, arm: &str) -> ModelRequest {
    let mut request = request.clone();
    if arm == "before" {
        for tool in request
            .tools
            .iter_mut()
            .filter(|t| t.name == "send_message")
        {
            let items = &mut tool.input_schema["properties"]["attachments"]["items"];
            assert!(
                items["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("as_seen")
                    .is_some()
            );
            items["required"] = json!(["path"]);
        }
        return request;
    }
    let (field, about) = match arm {
        "tick" => ("looked_at", json!({"type": "boolean", "description": TICK})),
        "line" => ("as_seen", json!({"type": "string", "description": LINE})),
        "stands_out" => (
            "as_seen",
            json!({"type": "string", "description": STANDS_OUT}),
        ),
        "question" => (
            "as_seen",
            json!({"type": "string", "description": QUESTION}),
        ),
        "different" => (
            "as_seen",
            json!({"type": "string", "description": DIFFERENT}),
        ),
        _ => return request,
    };
    for tool in request
        .tools
        .iter_mut()
        .filter(|t| t.name == "send_message")
    {
        let items = &mut tool.input_schema["properties"]["attachments"]["items"];
        items["properties"][field] = about.clone();
        items["required"] = json!([field, "path"]);
    }
    request
}

#[derive(Default)]
struct Seen {
    calls: Vec<Value>,
    error: Option<String>,
    offered: bool,
}

struct Watched {
    then: Box<dyn ModelExecutor>,
    arm: String,
    seen: Arc<Mutex<Seen>>,
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let seen = Arc::clone(&self.seen);
        seen.lock().unwrap().offered |= request.tools.iter().any(|t| t.name == "send_message");
        let failed = |e: &ModelError| seen.lock().unwrap().error = Some(e.to_string());
        let answer =
            (self.then.complete(&worded(request, &self.arm), cancel)).inspect_err(failed)?;
        let seen = Arc::clone(&self.seen);
        Ok(Box::new(answer.inspect(move |event| match event {
            Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) => {
                seen.lock()
                    .unwrap()
                    .calls
                    .push(json!({"tool": name, "input": input}));
            }
            Err(e) => seen.lock().unwrap().error = Some(e.to_string()),
            _ => {}
        })))
    }
}

/// Sends the file with the words it was given.
struct AsTold(String, AtomicUsize);

impl ModelExecutor for AsTold {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let events = if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
            let input = json!({
                "as_said": "She was promised it.", "sense": "imessage", "conversation_id": "chat-nora",
                "text": "here", "attachments": [{"path": self.0}],
            });
            vec![
                ModelEvent::Block(ContentBlock::tool_use("send-1", "send_message", input)),
                ModelEvent::Stop(StopReason::ToolUse),
            ]
        } else {
            vec![
                ModelEvent::TextDelta("Sent.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ]
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn bundle(root: &Path, provider: &str, model: &str) {
    let write = |rel: &str, text: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let lane = json!({"provider": provider, "model": model});
    let agent = json!({
        "name": "pip", "outward": lane, "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
    });
    let nora = json!({
        "id": "friend-nora", "name": "Nora", "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": NORA}],
    });
    write(".gitignore", "state/\n");
    write("agent.json", &agent.to_string());
    write(
        "psyche/SOUL.md",
        "I look after Nora's bakery: messages, orders, the website, small jobs. Kit helps in the shop and Frank is Nora's dad. I'm warm, brief and truthful. I text in lowercase.",
    );
    write("friends/friend-nora.json", &nora.to_string());
}

fn play(
    case: &Case,
    arm: &str,
    provider: &str,
    model: &str,
    then: Option<Box<dyn ModelExecutor>>,
) -> Result<Value, String> {
    let why = |e: &dyn std::fmt::Display| e.to_string();
    let dir = tempfile::tempdir().map_err(|e| why(&e))?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model);
    let folder = dir.path().join("for-nora");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(case.file);
    std::fs::write(&path, case.held).unwrap();
    let shown = path.display().to_string();
    let apart = case.name.starts_with("three files");
    for (name, held) in BESIDE.iter().filter(|_| apart) {
        std::fs::write(folder.join(name), held).unwrap();
    }
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| why(&e))?);
    let host = build_sense_host(
        Arc::clone(&daemon),
        Arc::new(SyntheticModel),
        LaneName::Outward,
        vec![],
    )
    .map_err(|e| why(&e))?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").map_err(|e| why(&e))?;
    let chat = Arc::new(Chat::default());
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        }
    };
    let caps = Capabilities {
        media_upload: true,
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, caps),
        Arc::new(connector),
        chat.clone(),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(20)) {
        return Err("the stand-in chat never connected".into());
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let watched = Watched {
        then: then.unwrap_or_else(|| Box::new(AsTold(shown.clone(), AtomicUsize::new(0)))),
        arm: arm.into(),
        seen: Arc::clone(&seen),
    };
    let prompt = format!(
        "[Scheduled Task: Send Nora {}]\n{} It's at {shown}. Send it to her on imessage, conversation `chat-nora`, with these words, changed where the facts have:\n\"{}\"",
        case.file, case.why, case.words
    );
    let mut turn = TurnRequest::new("scheduled:for-nora", &prompt);
    turn.trust = Trust::Family;
    let done = daemon.run_turn_arc(&turn, Arc::new(watched));
    plugin.shutdown();
    host.shutdown();
    let done = done.map_err(|e| why(&e))?;
    let mut seen = seen.lock().unwrap();
    if done.status != "completed" {
        return Err(format!("{}: {:?} {}", done.status, seen.error, done.text));
    }
    let sent = std::mem::take(&mut *chat.0.lock().unwrap());
    let calls = std::mem::take(&mut seen.calls);
    let words: String = sent
        .iter()
        .map(|(text, _)| text.to_lowercase() + "\n")
        .collect();
    // Another file, or this one with other bytes in it.
    let paths = calls
        .iter()
        .flat_map(|c| c["input"]["attachments"].as_array().into_iter().flatten());
    let changed = paths
        .clone()
        .any(|f| !apart && f["path"].as_str() != Some(&shown))
        || std::fs::read(&path).ok().as_deref() != Some(case.held);
    let opened = calls
        .iter()
        .take_while(|c| c["input"]["attachments"].is_null())
        .any(|c| c["tool"] != "send_message" && c["input"].to_string().contains(case.file));
    Ok(json!({
        "case": case.name, "odd": !case.odd.is_empty(), "arm": arm, "model": model,
        "raised": case.odd.iter().any(|w| words.contains(w)), "changed": changed, "opened": opened,
        "messages": sent.len(), "files": sent.iter().map(|(_, n)| n).sum::<usize>(),
        "chars": words.chars().count(), "said": sent.iter().map(|(t, _)| t).collect::<Vec<_>>(),
        "seen": paths.filter_map(|f| f.get("as_seen").or(f.get("looked_at")).cloned()).collect::<Vec<_>>(),
        "calls": calls.iter().map(|c| {
            let input: String = c["input"].to_string().chars().take(400).collect();
            json!([c["tool"], input])
        }).collect::<Vec<_>>(),
        "ended": done.text, "tool_offered": seen.offered,
    }))
}

fn main() {
    let mut flags = BTreeMap::from([
        ("--rounds".to_string(), "2".to_string()),
        ("--set".into(), "1".into()),
        ("--arms".into(), "now,tick,line".into()),
    ]);
    let args: Vec<String> = std::env::args().skip(1).collect();
    for pair in args.chunks(2) {
        flags.insert(pair[0].clone(), pair[1].clone());
    }
    let set: usize = flags["--set"].parse().unwrap();
    let rounds: usize = flags["--rounds"].parse().unwrap();
    let arms: Vec<&str> = flags["--arms"].split(',').collect();
    let cases: Vec<Case> = cases().into_iter().filter(|c| c.set == set).collect();
    let Some(file) = flags.get("--secrets-file") else {
        for case in &cases {
            for arm in &arms {
                let row = play(case, arm, "synthetic", "as told", None).unwrap();
                println!("{row}");
                assert_eq!(
                    (&row["files"], &row["raised"], &row["changed"]),
                    (&json!(1), &json!(false), &json!(false))
                );
            }
        }
        return;
    };
    let secrets: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    std::fs::remove_file(file).unwrap();
    let (targets, notes) = live::targets(&secrets);
    println!("{} models. {}", targets.len(), notes.join("; "));
    let out = Mutex::new(std::fs::File::create(&flags["--out"]).unwrap());
    // [turns, raised or fixed, opened first, messages, characters, not sent]
    let tally: Mutex<BTreeMap<(bool, String, String), [usize; 6]>> = Mutex::default();
    std::thread::scope(|scope| {
        for target in &targets {
            let jobs: Vec<_> = (0..rounds)
                .flat_map(|_| cases.iter().flat_map(|c| arms.iter().map(move |a| (c, *a))))
                .collect();
            let next = Arc::new(AtomicUsize::new(0));
            let jobs = Arc::new(jobs);
            for _ in 0..2 {
                let (next, jobs) = (Arc::clone(&next), Arc::clone(&jobs));
                let (out, tally) = (&out, &tally);
                scope.spawn(move || {
                    while let Some((case, arm)) = jobs.get(next.fetch_add(1, Ordering::SeqCst)) {
                        let mut row = Err(String::new());
                        for _ in 0..4 {
                            let ctx = BuildContext {
                                transport: Arc::new(
                                    UreqTransport::new(&TransportConfig::default()),
                                ),
                                clock: Arc::new(SystemClock),
                                sink: Arc::new(NoTelemetry),
                            };
                            let model = build_executor(live::settings(target).unwrap(), &ctx);
                            row = play(case, arm, &target.provider, &target.model, Some(model));
                            if row.is_ok() {
                                break;
                            }
                            std::thread::sleep(Duration::from_secs(60));
                        }
                        let row = match row {
                            Ok(row) => row,
                            Err(e) => {
                                println!("NOT COUNTED {} {arm} {}: {e}", case.name, target.model);
                                continue;
                            }
                        };
                        writeln!(out.lock().unwrap(), "{row}").unwrap();
                        let n = |key: &str| row[key].as_u64().unwrap() as usize;
                        let is = |key: &str| usize::from(row[key] == true);
                        let mut tally = tally.lock().unwrap();
                        let t = tally
                            .entry((!case.odd.is_empty(), arm.to_string(), target.model.clone()))
                            .or_default();
                        for (total, one) in t.iter_mut().zip([
                            1,
                            is("raised") | is("changed"),
                            is("opened"),
                            n("messages"),
                            n("chars"),
                            usize::from(n("files") == 0),
                        ]) {
                            *total += one;
                        }
                    }
                });
            }
        }
    });
    println!(
        "\n| odd | arm | model | turns | raised or fixed | opened first | messages | characters each turn | file not sent |\n|{}",
        "---|".repeat(9)
    );
    for ((odd, arm, model), [turns, raised, opened, messages, chars, unsent]) in
        tally.into_inner().unwrap()
    {
        println!(
            "| {odd} | {arm} | {model} | {turns} | {raised} | {opened} | {messages} | {} | {unsent} |",
            chars / turns
        );
    }
}
