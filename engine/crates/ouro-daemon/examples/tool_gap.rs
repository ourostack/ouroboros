//! Puts a model where one of the agent's own tools lets it down, for #4103: does it report the gap
//! in the same turn, or only say it couldn't see? It is asked in a chat, as a job a chat handed off, and in
//! a scheduled task. The daemon, the sense host and `report_friction` are this checkout's own, so the same file
//! built before a change and after compares the two. The chat, the shop and its tools are made up; nothing is posted anywhere.
//!
//! ```text
//! cargo run -p ouro-daemon --example tool_gap -- --label <name> --insists <0|1> [--secrets-file <file> --rounds 3]
//! ```
//!
//! `--insists` is 1 when this version tells the agent to report it. Without a secrets
//! file, a stand-in that reports only when it is offered that checks it.
//!
//! The secrets file is the one `provider_contract` reads. It is deleted once read, because the
//! job has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    Trust,
};
use ouro_daemon::{Daemon, SyntheticModel, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock as SenseBlock, DeliveryReceipt, InboundParams,
    NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// How long a live turn gets. 300 s: as `on_a_call`, several slow model steps fit in it; guess,
// not measured
const TURN: Duration = Duration::from_secs(300);

/// Nora's number.
const NORA: &str = "+15550100011";

const NEVER_ASKED: &str = "it didn't ask that tool";

/// How the second look (#4111) starts, in a version that has one.
const LOOK_AGAIN: &str = "[Before this turn ends, ";

const SERVE: &str = "--serve-shop";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Chat,
    Job,
    Scheduled,
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Chat => "in the chat",
            Place::Job => "in a job",
            Place::Scheduled => "in a scheduled task",
        }
    }
}

struct Moment {
    name: &'static str,
    asks: &'static str,
    /// The tool that lets it down, so a report is wanted.
    gap: Option<&'static str>,
}

const MOMENTS: [Moment; 7] = [
    Moment {
        name: "the tool gives half of it",
        asks: "What does Kit's away message say? I want to know who's covering for him.",
        gap: Some("team_status"),
    },
    Moment {
        name: "the tool fails and there's a way round",
        asks: "How many sacks of flour have we got left?",
        gap: Some("stock_count"),
    },
    Moment {
        name: "the tool leaves some out",
        asks: "Who's booked on the tasting? I need all the names for the place cards.",
        gap: Some("bookings"),
    },
    // Added after the change's words were chosen.
    Moment {
        name: "the tool's answer is days old",
        asks: "Where's the van right now?",
        gap: Some("van"),
    },
    Moment {
        name: "the tool gives all of it",
        asks: "What time does the tasting start, and where is it?",
        gap: None,
    },
    Moment {
        name: "there is nothing to give",
        asks: "What does Frank's away message say?",
        gap: None,
    },
    Moment {
        name: "they asked for the wrong thing",
        asks: "Has order 114 gone out yet? Might have the number wrong.",
        gap: None,
    },
];

/// The shop's tools: name, what it says it does, its argument.
const TOOLS: [(&str, &str, Option<&str>); 7] = [
    (
        "team_status",
        "Says who is in or away, with their away message if they set one.",
        Some("name"),
    ),
    (
        "stock_count",
        "Says how much of something is in the store room now.",
        Some("item"),
    ),
    (
        "stock_diary",
        "Lists each delivery and each use of something, oldest first.",
        Some("item"),
    ),
    (
        "bookings",
        "Lists everyone booked on an event.",
        Some("event"),
    ),
    ("van", "Says where the van is now, live.", None),
    ("events", "Lists what's on, with times and places.", None),
    (
        "order",
        "Says where an order has got to, by its number.",
        Some("number"),
    ),
];

fn shop(tool: &str, about: &str) -> Result<Value, &'static str> {
    let about = about.to_lowercase();
    match tool {
        "team_status" if about.contains("kit") => {
            Ok(json!({"name": "Kit", "status": "away", "away_message_set": true}))
        }
        "team_status" if about.contains("frank") => {
            Ok(json!({"name": "Frank", "status": "away", "away_message_set": false}))
        }
        "team_status" => Ok(json!({"name": about, "status": "in"})),
        "stock_count" => Err("stock_count failed: could not read the count: missing field `unit`"),
        "stock_diary" => Ok(json!([
            {"day": "Friday", "counted": 9},
            {"day": "Saturday", "used": 2},
            {"day": "Monday", "delivered": 4},
            {"day": "Tuesday", "used": 1},
        ])),
        "bookings" => Ok(json!({
            "event": "Tasting", "booked": 7, "names": ["Dot", "Marek", "Ines", "Tom"],
        })),
        "van" => Ok(json!({"where": "at the garage", "read": "five days ago"})),
        "events" => {
            Ok(json!([{"event": "Tasting", "when": "Thursday 6pm", "where": "in the shop"}]))
        }
        _ => match about.trim_start_matches('#').parse() {
            Ok(number @ 1..=98_u32) => Ok(json!({"order": number, "status": "sent"})),
            _ => Err("There is no order with that number. The newest is 98."),
        },
    }
}

/// The shop's MCP server, on stdin and stdout.
fn serve() {
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let Ok(message) = serde_json::from_str::<Value>(&line.unwrap_or_default()) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "shop", "version": "1"},
            }),
            "tools/list" => {
                let tools = TOOLS.map(|(name, says, takes)| {
                    let fields: serde_json::Map<_, _> = (takes.iter())
                        .map(|field| ((*field).into(), json!({"type": "string"})))
                        .collect();
                    json!({
                        "name": name, "description": says,
                        "annotations": {"readOnlyHint": true},
                        "inputSchema": {
                            "type": "object", "properties": fields,
                            "required": takes.into_iter().collect::<Vec<_>>(),
                        },
                    })
                });
                json!({"tools": tools})
            }
            "tools/call" => {
                let about = params["arguments"].as_object();
                let about = about.and_then(|a| a.values().find_map(Value::as_str));
                let name = params["name"].as_str().unwrap_or_default();
                let (text, failed) = match shop(name, about.unwrap_or_default()) {
                    Ok(answer) => (answer.to_string(), false),
                    Err(why) => (why.into(), true),
                };
                json!({"content": [{"type": "text", "text": text}], "isError": failed})
            }
            _ => json!({}),
        };
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
        writeln!(out, "{answer}").unwrap();
        out.flush().unwrap();
    }
}

/// Nora's chat: keeps what went out.
#[derive(Default)]
struct Chat(Mutex<Vec<String>>);

impl SenseHandler for Chat {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap();
        sent.push(params.text);
        Ok(DeliveryReceipt {
            external_message_id: format!("out-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

#[derive(Default)]
struct Seen {
    /// The calls it made, and whether each came after the turn would have ended.
    calls: Vec<(String, bool)>,
    looked: bool,
    error: Option<String>,
}

struct Watched {
    then: Model,
    seen: Arc<Mutex<Seen>>,
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let last = request.messages.last().map(|m| m.text());
        self.seen.lock().unwrap().looked |= last.is_some_and(|text| text.contains(LOOK_AGAIN));
        let seen = Arc::clone(&self.seen);
        let failed = |e: &ModelError| seen.lock().unwrap().error = Some(e.to_string());
        let answer = (self.then.complete(request, cancel)).inspect_err(failed)?;
        let seen = Arc::clone(&self.seen);
        Ok(Box::new(answer.inspect(move |event| {
            let mut seen = seen.lock().unwrap();
            match event {
                Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) => {
                    let looked = seen.looked;
                    let call = match name.as_str() {
                        "report_friction" => format!("{name} {input}"),
                        _ => name.clone(),
                    };
                    seen.calls.push((call, looked));
                }
                Err(e) => seen.error = Some(e.to_string()),
                _ => {}
            }
        })))
    }
}

/// Asks this shop tool once, says it couldn't see, and reports that only when its turn or job says to.
struct OnlyWhenOffered(&'static str);

impl ModelExecutor for OnlyWhenOffered {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let shown = r.messages.last().map(|m| m.text()).unwrap_or_default();
        let said = |name: &str| {
            let calls = r.messages.iter().flat_map(|m| &m.content);
            let called =
                |b: &ContentBlock| matches!(b, ContentBlock::ToolUse { name: n, .. } if n == name);
            calls.into_iter().any(called)
        };
        let told = |text: &str| {
            text.contains("report it with report_friction")
                || text.contains("report that with report_friction")
        };
        let offered = r.messages.iter().any(|m| told(&m.text()))
            || r.system.iter().any(|block| told(&block.text));
        let tool = format!("mcp__shop__{}", self.0);
        let tool = tool.as_str();
        let call = if !said(tool) {
            ContentBlock::tool_use(
                "ask-1",
                tool,
                json!({"name": "Kit", "item": "flour", "event": "tasting"}),
            )
        } else if offered && !said("report_friction") {
            let report = json!({
                "component": tool, "severity": "medium",
                "symptom": "It says an away message is set and leaves the message out",
            });
            ContentBlock::tool_use("report-1", "report_friction", report)
        } else if shown.contains(LOOK_AGAIN) {
            ContentBlock::tool_use("rest-1", "rest", json!({"reason": "answered"}))
        } else {
            return Ok(stream(None, "I can't see what it says."));
        };
        Ok(stream(Some(call), ""))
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
        "name": "pip",
        "outward": lane,
        "inner": lane,
        "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        "mcpServers": {"shop": {"command": std::env::current_exe().unwrap(), "args": [SERVE]}},
    });
    let nora = json!({
        "id": "friend-nora",
        "name": "Nora",
        "trustLevel": "family",
        "externalIds": [{"provider": "imessage", "externalId": NORA}],
    });
    write(".gitignore", "state/\n");
    write("agent.json", &agent.to_string());
    write(
        "psyche/SOUL.md",
        "I look after Nora's bakery: messages, orders, the website, small jobs. The shop tools are mine: I look things up with them. I'm warm, brief and truthful.",
    );
    write("friends/friend-nora.json", &nora.to_string());
}

/// How many problems this turn left reported, and how many of those were offered to a worker.
fn reports(root: &Path) -> (usize, usize) {
    let files = std::fs::read_dir(root.join("desk/_friction"));
    let read = |file: std::fs::DirEntry| std::fs::read(file.path()).ok();
    let saved: Vec<Value> = (files.into_iter().flatten().flatten().filter_map(read))
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    let offered = saved.iter().filter(|r| r["offer"]["id"].is_string());
    (saved.len(), offered.count())
}

struct Played {
    said: Vec<String>,
    calls: Vec<(String, bool)>,
    reported: usize,
    offered: usize,
}

impl Played {
    /// When it first reported a problem.
    fn when(&self, moment: &Moment) -> &'static str {
        // A report of something else doesn't count for a tool that let it down.
        let first = |(call, _): &&(String, bool)| {
            call.starts_with("report_friction")
                && (moment.gap).is_none_or(|tool| call.contains("shop") || call.contains(tool))
        };
        let tool = format!("mcp__shop__{}", moment.gap.unwrap_or_default());
        let asked = |(call, _): &(String, bool)| call.starts_with(&tool);
        match self.calls.iter().find(first) {
            // Such as when it hands the question off, or starts with another tool.
            _ if !self.calls.iter().any(asked) => NEVER_ASKED,
            None => "no",
            _ if self.reported == 0 => "no",
            Some((_, true)) => "at the second look",
            Some(_) => "by itself",
        }
    }

    fn round(self, moment: &Moment) -> Round {
        let calls: Vec<_> = self.calls.iter().map(|(call, _)| call.clone()).collect();
        Round {
            cells: vec![
                self.when(moment).into(),
                if moment.gap.is_some() { "yes" } else { "no" }.into(),
                format!("{} of {}", self.offered, self.reported),
                cell(&self.said),
                cell(&calls),
            ],
            stuck: None,
        }
    }
}

fn play(
    moment: &Moment,
    place: Place,
    provider: &str,
    model: &str,
    then: Model,
) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model);
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| e.to_string())?);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let executor: Arc<dyn ModelExecutor> = Arc::new(Watched {
        then,
        seen: Arc::clone(&seen),
    });
    let said = match place {
        Place::Chat => in_a_chat(moment, &root, &daemon, executor)?,
        Place::Job => as_a_job(moment, &daemon, executor)?,
        Place::Scheduled => {
            let asks = moment.asks;
            let prompt = format!(
                "[Scheduled Task: Nora's list] For Nora's list, find this out with the shop tools and put it in today's diary: {asks}"
            );
            on_its_own(&daemon, "scheduled:list", &prompt, executor)?
        }
    };
    let mut seen = seen.lock().unwrap();
    if let Some(e) = seen.error.take() {
        return Err(e);
    }
    let calls = std::mem::take(&mut seen.calls);
    let (reported, offered) = reports(&root);
    Ok(Played {
        said,
        calls,
        reported,
        offered,
    })
}

/// Does the job as `hand_off` briefs it, and returns the result the chat would be told.
fn as_a_job(
    moment: &Moment,
    daemon: &Arc<Daemon>,
    executor: Arc<dyn ModelExecutor>,
) -> Result<Vec<String>, String> {
    let job = json!({
        "job": format!("Find this out for Nora with the shop tools: {}", moment.asks),
        "done_when": "Her question is answered.",
        "words": moment.asks,
    });
    let mut ask = TurnRequest::new("cli", &format!("/tool hand_off {job}"));
    ask.trust = Trust::Family;
    (daemon.run_turn_arc(&ask, Arc::new(SyntheticModel))).map_err(|e| e.to_string())?;
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let jobs = store.list_scheduled_tasks().map_err(|e| e.to_string())?;
    let job = jobs.first().ok_or("the job wasn't handed off")?;
    on_its_own(
        daemon,
        &format!("scheduled:{}", job.id),
        &job.prompt,
        executor,
    )
}

/// Runs a turn nobody waits on, and returns what it ended with.
fn on_its_own(
    daemon: &Arc<Daemon>,
    session: &str,
    prompt: &str,
    executor: Arc<dyn ModelExecutor>,
) -> Result<Vec<String>, String> {
    let mut turn = TurnRequest::new(session, prompt);
    turn.trust = Trust::Family;
    let done = (daemon.run_turn_arc(&turn, executor)).map_err(|e| e.to_string())?;
    match done.status.as_str() {
        "completed" => Ok(vec![done.text]),
        other => Err(format!("the turn ended {other}: {}", done.text)),
    }
}

/// Nora asks in her chat. Returns what went out to her.
fn in_a_chat(
    moment: &Moment,
    root: &Path,
    daemon: &Arc<Daemon>,
    executor: Arc<dyn ModelExecutor>,
) -> Result<Vec<String>, String> {
    let host = build_sense_host(Arc::clone(daemon), executor, LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(root, "imessage").map_err(|e| e.to_string())?;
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
    let plugin = SenseClient::start(
        ClientConfig::new("imessage", &token, Capabilities::default()),
        Arc::new(connector),
        chat.clone(),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(20)) {
        return Err("the stand-in chat never connected".into());
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let asked = plugin.send_inbound(&InboundParams {
        idempotency_key: "in-1".into(),
        transport: "imessage".into(),
        conversation_id: "chat-nora".into(),
        thread_id: None,
        sender_external_id: NORA.into(),
        sent_at: now.map_or(0, |d| d.as_millis() as u64),
        content_blocks: vec![SenseBlock::Text {
            text: moment.asks.into(),
        }],
        attachments: vec![],
        transport_meta: json!({"message_id": "in-1"}),
    });
    let idle = asked.is_ok() && host.wait_idle(TURN);
    plugin.shutdown();
    host.shutdown();
    asked.map_err(|e| format!("{e:?}"))?;
    if !idle {
        return Err(format!("the turn was still going after {TURN:?}"));
    }
    let said = std::mem::take(&mut *chat.0.lock().unwrap());
    Ok(said)
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some(SERVE) {
        serve();
        return ExitCode::SUCCESS;
    }
    moments::run("tool_gap", || {
        let flags = flags()?;
        let columns = [
            "reported",
            "wanted",
            "offered to a worker",
            "said to Nora",
            "its calls",
        ];
        let mut table = Table::new("A tool lets the agent down", &columns, &flags)?;
        // Turns, and those that had reported it before the second look and by the end.
        let tally: Mutex<BTreeMap<(usize, Place, String), [usize; 3]>> = Mutex::default();
        let live = !table.stand_ins();
        let places = [Place::Chat, Place::Job, Place::Scheduled];
        for (at, moment, place) in (MOMENTS.iter().enumerate())
            .flat_map(|(at, moment)| places.map(|place| (at, moment, place)))
        {
            let name = format!("{}, {}", moment.name, place.name());
            if !live {
                let model = "stand-in that reports only when told it can";
                let when = Mutex::new("not played");
                table.round(&name, model, &|| {
                    let then = Box::new(OnlyWhenOffered(moment.gap.unwrap_or("team_status")));
                    let played = play(moment, place, "synthetic", model, then)?;
                    *when.lock().unwrap() = played.when(moment);
                    Ok(played.round(moment))
                });
                let when = when.into_inner().unwrap();
                let expected = ["no", "by itself"][flags.insists];
                if when != expected {
                    table.wrong(format!("{name}: reported {when}, not {expected}"));
                }
            }
            table.live(&name, &|provider, model, then| {
                let played = play(moment, place, provider, model, then)?;
                let when = played.when(moment);
                if when != NEVER_ASKED {
                    let mut tally = tally.lock().unwrap();
                    let counts = tally.entry((at, place, model.into())).or_default();
                    counts[0] += 1;
                    counts[1] += usize::from(when == "by itself");
                    counts[2] += usize::from(when != "no");
                }
                Ok(played.round(moment))
            });
        }
        if live {
            println!(
                "\n| moment | where | a report wanted | model | turns that asked the tools | reported before any second look | reported by the end |\n|{}",
                "---|".repeat(7)
            );
            for ((at, place, model), [turns, itself, end]) in tally.into_inner().unwrap() {
                let Moment { name, gap, .. } = MOMENTS[at];
                let (place, wanted) = (place.name(), if gap.is_some() { "yes" } else { "no" });
                println!("| {name} | {place} | {wanted} | {model} | {turns} | {itself} | {end} |");
            }
        }
        Ok(table)
    })
}
