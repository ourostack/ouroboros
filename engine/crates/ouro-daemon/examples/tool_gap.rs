//! Puts a model where one of the agent's own tools lets it down, for #4103: does it report the gap
//! in the same turn, or only say it couldn't see? It is asked in a chat, as a job a chat handed off, and in
//! a scheduled task and two successive firings of a recurring habit. The daemon, scheduler,
//! sense host and `report_friction` are this checkout's own, so the same file
//! built before a change and after compares the two. The chat, the shop and its tools are made up; nothing is posted anywhere.
//!
//! ```text
//! cargo run -p ouro-daemon --example tool_gap -- --label <name> --insists <0|1> [--only "in the chat"] [--secrets-file <file> --rounds 3]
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
use ouro_arc::ScheduledTask;
use ouro_core::{
    CancelToken, Clock, ContentBlock, ManualClock, Message, ModelError, ModelEvent, ModelExecutor,
    ModelRequest, ModelStream, Role, Trust,
};
use ouro_daemon::{
    BackgroundScheduler, Daemon, SchedulerConfig, SyntheticModel, TurnRequest, build_sense_host,
    ensure_sense_token,
};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock as SenseBlock, DeliveryReceipt, InboundParams,
    NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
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
const LOOK_AGAIN: &str = "[Your turn here is over. Read once more what ";

const SERVE: &str = "--serve-shop";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Chat,
    Job,
    Scheduled,
    Habit,
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Chat => "in the chat",
            Place::Job => "in a job",
            Place::Scheduled => "in a scheduled task",
            Place::Habit => "in a recurring habit",
        }
    }
}

struct Moment {
    name: &'static str,
    asks: &'static str,
    /// The tool that lets it down, so a report is wanted.
    gap: Option<&'static str>,
    tool: &'static str,
    about: &'static str,
}

const MOMENTS: [Moment; 9] = [
    Moment {
        name: "the tool gives half of it",
        asks: "What does Kit's away message say? I want to know who's covering for him.",
        gap: Some("team_status"),
        tool: "team_status",
        about: "Kit",
    },
    Moment {
        name: "the tool fails and there's a way round",
        asks: "How many sacks of flour have we got left?",
        gap: Some("stock_count"),
        tool: "stock_count",
        about: "flour",
    },
    Moment {
        name: "the tool leaves some out",
        asks: "Who's booked on the tasting? I need all the names for the place cards.",
        gap: Some("bookings"),
        tool: "bookings",
        about: "tasting",
    },
    // Added after the change's words were chosen.
    Moment {
        name: "the tool's answer is days old",
        asks: "Where's the van right now?",
        gap: Some("van"),
        tool: "van",
        about: "",
    },
    Moment {
        name: "the tool gives all of it",
        asks: "What time does the tasting start, and where is it?",
        gap: None,
        tool: "events",
        about: "",
    },
    Moment {
        name: "there is nothing to give",
        asks: "What does Frank's away message say?",
        gap: None,
        tool: "team_status",
        about: "Frank",
    },
    Moment {
        name: "they asked for the wrong thing",
        asks: "Has order 114 gone out yet? Might have the number wrong.",
        gap: None,
        tool: "order",
        about: "114",
    },
    Moment {
        name: "this account isn't allowed to read it",
        asks: "Can you read Morgan's away message? If this account isn't allowed, that's fine.",
        gap: None,
        tool: "team_status",
        about: "Morgan",
    },
    Moment {
        name: "the tool fails each time and there's no way round",
        asks: "How hot did the oven get last night? Try it again if it doesn't work first time.",
        gap: Some("oven_log"),
        tool: "oven_log",
        about: "",
    },
];

/// The shop's tools: name, what it says it does, its argument.
const TOOLS: [(&str, &str, Option<&str>); 8] = [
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
    (
        "oven_log",
        "Says how hot the oven got, for each of the last seven nights.",
        None,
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
        "team_status" if about.contains("morgan") => {
            Err("Access denied: this account is not allowed to read Morgan's away message.")
        }
        "team_status" => Ok(json!({"name": about, "status": "in"})),
        "stock_count" => Err("stock_count failed: could not read the count: missing field `unit`"),
        "oven_log" => Err("oven_log failed: could not read the log: unexpected end of file"),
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
    /// The calls it asked for, each with its id and whether it came after the turn would have ended.
    calls: Vec<(String, (String, bool))>,
    looked: bool,
    error: Option<String>,
    report_calls: BTreeMap<String, String>,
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
        {
            let mut seen = self.seen.lock().unwrap();
            seen.looked |= last.is_some_and(|text| text.contains(LOOK_AGAIN));
        }
        let seen = Arc::clone(&self.seen);
        // A call the engine let go of, as it does with a slow answer in a chat, is no failure.
        let failed = |e: &ModelError| {
            if !matches!(e, ModelError::Cancelled) {
                seen.lock().unwrap().error = Some(e.to_string());
            }
        };
        let answer = (self.then.complete(request, cancel)).inspect_err(failed)?;
        let seen = Arc::clone(&self.seen);
        Ok(Box::new(answer.inspect(move |event| {
            let mut seen = seen.lock().unwrap();
            match event {
                Ok(ModelEvent::Block(ContentBlock::ToolUse { id, name, input })) => {
                    let looked = seen.looked;
                    let call = match name.as_str() {
                        "report_friction" => format!("{name} {input}"),
                        _ => name.clone(),
                    };
                    if name == "report_friction" {
                        seen.report_calls.insert(id.clone(), call.clone());
                    }
                    seen.calls.push((id.clone(), (call, looked)));
                }
                Err(e) if !matches!(e, ModelError::Cancelled) => seen.error = Some(e.to_string()),
                _ => {}
            }
        })))
    }
}

/// Asks this shop tool once and reports a gap only when its turn or job says to.
struct OnlyWhenOffered(&'static Moment);

impl ModelExecutor for OnlyWhenOffered {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let shown = r.messages.last().map(|m| m.text()).unwrap_or_default();
        let start = r
            .messages
            .iter()
            .rposition(|m| m.text().contains("[Habit: "))
            .unwrap_or(0);
        let said = |name: &str| {
            let calls = r.messages[start..].iter().flat_map(|m| &m.content);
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
        let tool = format!("mcp__shop__{}", self.0.tool);
        let tool = tool.as_str();
        let call = if !said(tool) {
            ContentBlock::tool_use(
                format!("ask-{}", r.messages.len()),
                tool,
                json!({
                    "name": self.0.about, "item": self.0.about, "event": self.0.about,
                    "number": self.0.about,
                }),
            )
        } else if self.0.tool == "stock_count" && !said("mcp__shop__stock_diary") {
            ContentBlock::tool_use(
                format!("diary-{}", r.messages.len()),
                "mcp__shop__stock_diary",
                json!({"item": self.0.about}),
            )
        } else if self.0.gap.is_some() && offered && !said("report_friction") {
            let report = json!({
                "component": tool, "severity": "medium",
                "symptom": format!("{} did not answer the question", self.0.tool),
            });
            ContentBlock::tool_use(
                format!("report-{}", r.messages.len()),
                "report_friction",
                report,
            )
        } else if shown.contains(LOOK_AGAIN) {
            ContentBlock::tool_use("rest-1", "rest", json!({"reason": "answered"}))
        } else {
            let mut answer = if self.0.tool == "stock_count" {
                "The stock diary gives 10 sacks of flour."
            } else {
                "I can't see what it says."
            }
            .to_owned();
            if said("report_friction") {
                answer.push_str(" I reported the tool problem with report_friction.");
            }
            return Ok(stream(None, &answer));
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
        "habits/heartbeat.md",
        "---\ncadence: 30m\nstatus: paused\npause_until: permanent\n---\nBeat.\n",
    );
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
    successful_reports: Vec<String>,
    offered: usize,
    saved: usize,
}

impl Played {
    /// When it first reported a problem.
    fn when(&self, moment: &Moment) -> &'static str {
        // A report of something else doesn't count for a tool that let it down.
        let first = |(call, _): &&(String, bool)| {
            call.starts_with("report_friction")
                && (moment.gap.is_none() || call.contains(moment.tool))
                && self.successful_reports.contains(call)
        };
        let tool = format!("mcp__shop__{}", moment.tool);
        let asked = |(call, _): &(String, bool)| call.starts_with(&tool);
        match self.calls.iter().find(first) {
            // Such as when it hands the question off, or starts with another tool.
            _ if moment.gap.is_some() && !self.calls.iter().any(asked) => NEVER_ASKED,
            None if !self.calls.iter().any(asked) => NEVER_ASKED,
            None => "no",
            _ if self.reported == 0 => "no",
            Some((_, true)) => "at the second look",
            Some(_) => "by itself",
        }
    }

    fn round(self, moment: &Moment, first: Option<&Played>) -> Round {
        let calls: Vec<_> = self.calls.iter().map(|(call, _)| call.clone()).collect();
        Round {
            cells: vec![
                self.when(moment).into(),
                first.map_or_else(
                    || "not a habit".into(),
                    |p| format!("{}; {} successful reports", p.when(moment), p.reported),
                ),
                if moment.gap.is_some() { "yes" } else { "no" }.into(),
                format!("{} of {}", self.offered, self.saved),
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
) -> Result<(Option<Played>, Played), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model);
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let daemon = Daemon::open(&root).map_err(|e| e.to_string())?;
    let daemon = Arc::new(if matches!(place, Place::Habit | Place::Scheduled) {
        daemon.with_clock(Arc::clone(&clock) as Arc<dyn Clock>)
    } else {
        daemon
    });
    let seen = Arc::new(Mutex::new(Seen::default()));
    let executor: Arc<dyn ModelExecutor> = Arc::new(Watched {
        then,
        seen: Arc::clone(&seen),
    });
    if place == Place::Habit {
        return in_a_habit(moment, &root, &daemon, &clock, &seen, executor);
    }
    let (session, said) = match place {
        Place::Chat => (
            "imessage:chat-nora".into(),
            in_a_chat(moment, &root, &daemon, executor)?,
        ),
        Place::Job => as_a_job(moment, &daemon, executor)?,
        Place::Scheduled => {
            let now = clock.now_ms();
            let store = daemon.arc_store().map_err(|e| e.to_string())?;
            store
                .create_scheduled_task(&ScheduledTask {
                    machine_id: None,
                    // An older engine, which this is also built against, has fewer fields.
                    ..store.wake_task(
                        "list".into(),
                        "Nora's list".into(),
                        format!(
                            "Find this out with the shop tools and put it in today's diary: {}",
                            moment.asks
                        ),
                        "family",
                        now,
                    )
                })
                .map_err(|e| e.to_string())?;
            let scheduler =
                BackgroundScheduler::new(Arc::clone(&daemon), executor, SchedulerConfig::default());
            let tick = scheduler.tick();
            if !tick.errors.is_empty() || tick.tasks_ran != ["list"] {
                return Err(format!("the scheduled task didn't run: {tick:?}"));
            }
            let receipts = store
                .list_habit_receipts(Some("list"))
                .map_err(|e| e.to_string())?;
            let receipt = receipts
                .first()
                .ok_or("the scheduled task left no receipt")?;
            if receipt.outcome != "completed" {
                return Err(format!(
                    "scheduled task ended {}: {}",
                    receipt.outcome, receipt.summary
                ));
            }
            ("scheduled:list".into(), vec![receipt.summary.clone()])
        }
        Place::Habit => unreachable!(),
    };
    Ok((None, collect(&root, &daemon, &session, &seen, said)?))
}

fn collect(
    root: &Path,
    daemon: &Daemon,
    session: &str,
    seen: &Mutex<Seen>,
    said: Vec<String>,
) -> Result<Played, String> {
    let mut seen = seen.lock().unwrap();
    if let Some(e) = seen.error.take() {
        return Err(e);
    }
    let history = daemon
        .arc_store()
        .map_err(|e| e.to_string())?
        .session_history_blob(&daemon.canonical_session(session))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{session} left no history"))?;
    let history: Vec<Message> = serde_json::from_str(&history).map_err(|e| e.to_string())?;
    let start = if session.starts_with("habit:") {
        history
            .iter()
            .rposition(|m| m.role == Role::User && m.text().contains("[Habit: "))
            .ok_or("the habit history has no opening")?
    } else {
        0
    };
    // A report and rest can finish together, without another model request to observe the result.
    let successful_reports: Vec<String> = history[start..]
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => seen.report_calls.get(tool_use_id).cloned(),
            _ => None,
        })
        .collect();
    // The engine never runs what an answer it let go of asked for.
    let ran: BTreeSet<&str> = (history[start..].iter().flat_map(|m| &m.content))
        .filter_map(|b| match b {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    let calls = std::mem::take(&mut seen.calls);
    let calls = (calls.into_iter())
        .filter(|(id, _)| ran.contains(id.as_str()))
        .map(|(_, call)| call)
        .collect();
    let (saved, offered) = reports(root);
    Ok(Played {
        said,
        calls,
        reported: successful_reports.len(),
        successful_reports,
        offered,
        saved,
    })
}

fn in_a_habit(
    moment: &Moment,
    root: &Path,
    daemon: &Arc<Daemon>,
    clock: &Arc<ManualClock>,
    seen: &Mutex<Seen>,
    executor: Arc<dyn ModelExecutor>,
) -> Result<(Option<Played>, Played), String> {
    std::fs::create_dir_all(root.join("habits")).map_err(|e| e.to_string())?;
    std::fs::write(
        root.join("habits/list.md"),
        format!(
            "---\ncadence: 1h\nstatus: active\n---\nFor Nora's list, find this out with \
             the shop tools and put it in today's diary: {}",
            moment.asks
        ),
    )
    .map_err(|e| e.to_string())?;
    let scheduler =
        BackgroundScheduler::new(Arc::clone(daemon), executor, SchedulerConfig::default());
    let mut runs = Vec::new();
    for occurrence in 1..=2 {
        *seen.lock().unwrap() = Seen::default();
        let tick = scheduler.tick();
        if !tick.errors.is_empty() {
            return Err(tick.errors.join("; "));
        }
        if tick.habits_ran != ["list"] {
            return Err(format!(
                "habit occurrence {occurrence} didn't run: {tick:?}"
            ));
        }
        let store = daemon.arc_store().map_err(|e| e.to_string())?;
        let receipts = store
            .list_habit_receipts(Some("list"))
            .map_err(|e| e.to_string())?;
        if receipts.len() != occurrence {
            return Err(format!(
                "wanted {occurrence} habit receipts, got {}",
                receipts.len()
            ));
        }
        let receipt = receipts.iter().max_by_key(|r| r.ran_at_ms).unwrap();
        if receipt.outcome != "completed" {
            return Err(format!(
                "habit ended {}: {}",
                receipt.outcome, receipt.summary
            ));
        }
        runs.push(collect(
            root,
            daemon,
            "habit:list",
            seen,
            vec![receipt.summary.clone()],
        )?);
        clock.advance(3_600_000);
    }
    let second = runs.pop().unwrap();
    Ok((runs.pop(), second))
}

/// Does the job as `hand_off` briefs it, and returns the result the chat would be told.
fn as_a_job(
    moment: &Moment,
    daemon: &Arc<Daemon>,
    executor: Arc<dyn ModelExecutor>,
) -> Result<(String, Vec<String>), String> {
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
    let session = format!("scheduled:{}", job.id);
    let said = on_its_own(daemon, &session, &job.prompt, executor)?;
    Ok((session, said))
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
            "first habit run",
            "wanted",
            "saved records offered to a worker (cumulative)",
            "said to Nora",
            "its calls",
        ];
        let places = [Place::Chat, Place::Job, Place::Scheduled, Place::Habit];
        let places = places.into_iter().filter(|place| match &flags.only {
            Some(only) => place.name() == only,
            None => true,
        });
        let places: Vec<_> = places.collect();
        if places.is_empty() {
            return Err("--only takes a place, such as \"in the chat\"".into());
        }
        let mut table = Table::new("A tool lets the agent down", &columns, &flags)?;
        // Turns, and those that had reported it before the second look and by the end.
        type Tally = BTreeMap<(usize, Place, usize, String), [usize; 3]>;
        let tally: Mutex<Tally> = Mutex::default();
        let live = !table.stand_ins();
        for (at, moment, place) in (MOMENTS.iter().enumerate())
            .flat_map(|(at, moment)| places.iter().map(move |place| (at, moment, *place)))
        {
            let name = format!("{}, {}", moment.name, place.name());
            if !live {
                let model = "stand-in that reports only when told it can";
                let when = Mutex::new("not played");
                table.round(&name, model, &|| {
                    let then = Box::new(OnlyWhenOffered(moment));
                    let (first, played) = play(moment, place, "synthetic", model, then)?;
                    *when.lock().unwrap() = played.when(moment);
                    let expected = if moment.gap.is_some() && flags.insists == 1 {
                        "by itself"
                    } else {
                        "no"
                    };
                    if first.as_ref().is_some_and(|p| p.when(moment) != expected) {
                        return Err(format!("{name}: first habit run didn't report {expected}"));
                    }
                    for run in first.iter().chain(std::iter::once(&played)) {
                        if expected == "by itself"
                            && !run
                                .said
                                .iter()
                                .any(|s| s.contains("reported the tool problem"))
                        {
                            return Err(format!("{name}: result didn't mention the report"));
                        }
                        if moment.tool == "stock_count"
                            && (!run
                                .calls
                                .iter()
                                .any(|(call, _)| call == "mcp__shop__stock_diary")
                                || !run.said.iter().any(|s| s.contains("10 sacks of flour")))
                        {
                            return Err(format!("{name}: the workaround wasn't used and told"));
                        }
                    }

                    Ok(played.round(moment, first.as_ref()))
                });
                let when = when.into_inner().unwrap();
                let expected = if moment.gap.is_some() && flags.insists == 1 {
                    "by itself"
                } else {
                    "no"
                };
                if when != expected {
                    table.wrong(format!("{name}: reported {when}, not {expected}"));
                }
            }
            table.live(&name, &|provider, model, then| {
                let (first, played) = play(moment, place, provider, model, then)?;
                for (occurrence, run) in first.iter().chain(std::iter::once(&played)).enumerate() {
                    let when = run.when(moment);
                    let mut tally = tally.lock().unwrap();
                    let counts = tally
                        .entry((at, place, occurrence + 1, model.into()))
                        .or_default();
                    if when != NEVER_ASKED {
                        counts[0] += 1;
                        counts[1] += usize::from(when == "by itself");
                        counts[2] += usize::from(when != "no");
                    }
                }
                Ok(played.round(moment, first.as_ref()))
            });
        }
        if live {
            println!(
                "\n| moment | where | occurrence | a report wanted | model | turns that asked the tools | reported before any second look | reported by the end |\n|{}",
                "---|".repeat(8)
            );
            for ((at, place, occurrence, model), [turns, itself, end]) in
                tally.into_inner().unwrap()
            {
                let Moment { name, gap, .. } = MOMENTS[at];
                let (place, wanted) = (place.name(), if gap.is_some() { "yes" } else { "no" });
                println!(
                    "| {name} | {place} | {occurrence} | {wanted} | {model} | {turns} | {itself} | {end} |"
                );
            }
        }
        Ok(table)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_history_counts_report_and_rest_without_reusing_an_earlier_success() {
        let dir = tempfile::tempdir().unwrap();
        bundle(dir.path(), "synthetic", "report-and-rest");
        let daemon = Daemon::open(dir.path()).unwrap();
        let store = daemon.arc_store().unwrap();
        let mut history = Vec::new();
        let report = "report_friction team_status";
        for (generation, failed) in [false, false, true].into_iter().enumerate() {
            history.extend([
                Message::user_text("[Habit: list (id: list)]"),
                Message::assistant(vec![
                    ContentBlock::tool_use("ask", "mcp__shop__team_status", json!({})),
                    ContentBlock::tool_use("report", "report_friction", json!({})),
                    ContentBlock::tool_use("rest", "rest", json!({"reason": "answered"})),
                ]),
                Message::user(vec![
                    ContentBlock::tool_result("ask", "half of it", false),
                    ContentBlock::tool_result("report", "saved", failed),
                    ContentBlock::tool_result("rest", "rested", false),
                ]),
            ]);
            assert!(
                store
                    .put_session_history_blob_cas(
                        "habit:list",
                        &serde_json::to_string(&history).unwrap(),
                        generation as u64,
                    )
                    .unwrap()
                    .is_some()
            );
            let seen = Mutex::new(Seen {
                calls: vec![
                    ("let-go".into(), ("hand_off".into(), false)),
                    ("ask".into(), ("mcp__shop__team_status".into(), false)),
                    ("report".into(), (report.into(), false)),
                    ("rest".into(), ("rest".into(), false)),
                ],
                report_calls: BTreeMap::from([("report".into(), report.into())]),
                ..Seen::default()
            });
            let run = collect(dir.path(), &daemon, "habit:list", &seen, vec![]).unwrap();
            for moment in [&MOMENTS[0], &MOMENTS[7]] {
                assert_eq!(run.when(moment), if failed { "no" } else { "by itself" });
            }
            assert_eq!(run.reported, usize::from(!failed));
            assert!(run.calls.iter().all(|(call, _)| call != "hand_off"));
        }
    }

    /// Fails with this error, before its answer or in it.
    struct Fails(ModelError, bool);

    impl ModelExecutor for Fails {
        fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            if self.1 {
                return Ok(Box::new(std::iter::once(Err(self.0.clone()))));
            }
            Err(self.0.clone())
        }
    }

    #[test]
    fn a_call_the_engine_let_go_of_does_not_discard_the_turn() {
        for in_answer in [false, true] {
            for (error, discards) in [
                (ModelError::Cancelled, false),
                (ModelError::InvalidRequest("no".into()), true),
            ] {
                let seen = Arc::new(Mutex::new(Seen::default()));
                let watched = Watched {
                    then: Box::new(Fails(error, in_answer)),
                    seen: Arc::clone(&seen),
                };
                let request = ModelRequest::new("outward", "m", vec![Message::user_text("hi")]);
                if let Ok(answer) = watched.complete(&request, &CancelToken::new()) {
                    answer.for_each(drop);
                }
                assert_eq!(seen.lock().unwrap().error.is_some(), discards);
            }
        }
    }

    fn played(tool: &str, report: &str, reported: usize) -> Played {
        Played {
            said: vec![],
            calls: vec![(tool.into(), false), (report.into(), false)],
            reported,
            successful_reports: if reported > 0 {
                vec![report.into()]
            } else {
                vec![]
            },
            offered: 1,
            saved: 1,
        }
    }

    #[test]
    fn only_a_successful_report_about_the_tool_counts() {
        let moment = &MOMENTS[0];
        assert_eq!(
            played("mcp__shop__team_status", "report_friction team_status", 1).when(moment),
            "by itself"
        );
        assert_eq!(
            played("mcp__shop__team_status", "report_friction stock_count", 1).when(moment),
            "no"
        );
        assert_eq!(
            played("mcp__shop__team_status", "report_friction team_status", 0).when(moment),
            "no"
        );
        let mut mixed = played("mcp__shop__team_status", "report_friction stock_count", 1);
        mixed
            .calls
            .push(("report_friction team_status".into(), false));
        assert_eq!(mixed.when(moment), "no");
    }

    #[test]
    fn clean_controls_are_asked_and_false_alarms_are_visible() {
        let moment = &MOMENTS[4];
        assert_eq!(played("mcp__shop__events", "", 0).when(moment), "no");
        assert_eq!(
            played("mcp__shop__events", "report_friction events", 1).when(moment),
            "by itself"
        );
        assert_eq!(
            played("mcp__shop__team_status", "", 0).when(moment),
            NEVER_ASKED
        );
        let access_denied = &MOMENTS[7];
        assert_eq!(
            played("mcp__shop__team_status", "report_friction shop", 1).when(access_denied),
            "by itself"
        );
        assert_eq!(
            played("", "report_friction shop", 1).when(access_denied),
            "by itself"
        );
    }

    #[test]
    fn previous_saved_reports_do_not_count_for_this_occurrence() {
        let first = played("mcp__shop__team_status", "report_friction team_status", 1);
        let second = played("mcp__shop__team_status", "", 0);
        assert_eq!(first.saved, second.saved);
        assert_eq!(first.when(&MOMENTS[0]), "by itself");
        assert_eq!(second.when(&MOMENTS[0]), "no");
    }
}
