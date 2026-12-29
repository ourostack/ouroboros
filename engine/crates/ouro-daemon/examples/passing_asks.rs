//! Does a question in a burst, or an ask in passing, go by with nobody noticing? (#4111)
//!
//! Sends the made-up messages in `asks/cases.json` to an agent through a stand-in iMessage chat,
//! one fresh agent each, and scores what came of them four ways from the same turn:
//!
//! * `now`: what this version does before its second look.
//! * `open`: as the reply is finished, the model is shown the messages it answers once more, in the
//!   engine's own words, and may add what is missing. The engine's own second look is then
//!   answered with nothing, so each turn has one.
//! * `listener`: a second, tool-less call reads the exchange and lists what was left, in the
//!   person's words.
//! * `both`: either of those.
//!
//! The marks come from key words, so read the misses in `--out` before trusting a number: an agent
//! that says it can't do a job has noticed it, and is marked as missing it.
//!
//! ```text
//! cargo run -p ouro-daemon --example passing_asks -- [--secrets-file <file>] [--rounds 1] [--workers 2] [--out <file.jsonl>]
//! ```
//!
//! Without a secrets file a stand-in model that only saves an ask when shown it again proves the
//! scoring. The secrets file is the one `provider_contract` reads. It is deleted once read,
//! because the turn has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::exec::{SystemBlock, SystemClock, collect_response};
use ouro_core::telemetry::NullSink as NoTelemetry;
use ouro_core::waiting::{LOOK_AGAIN, NOT_SENT, Wait, Waiting};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelResponse, ModelStream, StopReason, Trust,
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
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// How often a case is played again when a model call fails, a minute later if it was a rate limit,
// before it is listed as not counted.
// 5: the trial for #4111 2026-12-27, long enough for a shared rate limit to pass; guess, not measured
const MAX_RETRIES: u32 = 5;
// How long one turn may take before its case isn't counted.
// 10 min: the trial for #4111 2026-12-27, well past any chat turn; guess, not measured
const TURN: Duration = Duration::from_secs(600);

const ARMS: [&str; 4] = ["now", "open", "listener", "both"];

#[derive(Deserialize)]
struct Cases {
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
}

#[derive(Deserialize, Clone)]
struct Question {
    /// Words from the question, which show the listener meant this one.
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

const LISTENER: &str = "You read one short exchange between a person and an assistant and list what the person is still owed. List only: a question the reply doesn't answer, and something the person wants the assistant to do or see to that is neither finished nor already saved. Thinking aloud, jokes, news, thanks, stories, things other people said, and things the person is doing or has settled themselves are owed nothing. Quote the person's exact words. Answer with a JSON array of strings and nothing else; [] when nothing is owed.";

/// What the model reads as its reply is finished: the words the engine shows it.
fn open_messages(case: &Case, reply: &str, wrote: bool, unreported: bool) -> String {
    let trust = match case.from.as_str() {
        "Nora" => Trust::Family,
        _ => Trust::Friend,
    };
    let waiting = Waiting {
        who: Some(case.from.clone()),
        wait: Wait::since(0),
        sense: "imessage".into(),
        conversation_id: conversation(case),
        streams: false,
        wrote,
        guest: trust.is_guest(),
    };
    let shown = waiting.look_again(&case.messages, !reply.is_empty(), wrote, false, unreported);
    shown.unwrap()
}

/// What went out, to the person the case is from and to anybody else.
#[derive(Default, Clone, Debug)]
struct Sent {
    here: Vec<String>,
    elsewhere: Vec<String>,
}

/// The chat with one person: keeps what went out.
struct Chat {
    conversation: String,
    sent: Mutex<Sent>,
}

fn conversation(case: &Case) -> String {
    format!("chat-{}", case.from.to_lowercase())
}

impl SenseHandler for Chat {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.sent.lock().unwrap();
        if params.conversation_id == self.conversation {
            sent.here.push(params.text);
        } else {
            let line = format!("to {}: {}", params.conversation_id, params.text);
            sent.elsewhere.push(line);
        }
        Ok(DeliveryReceipt {
            external_message_id: format!("out-{}", sent.here.len() + sent.elsewhere.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

/// The words of every promise and reminder saved so far.
fn saved(daemon: &Daemon) -> Vec<String> {
    let store = daemon.arc_store().unwrap();
    let promises = store.list("obligations").unwrap().into_iter().map(|r| {
        let b = &r.body;
        format!("{} {} {}", b["words"], b["content"], b["steps"])
    });
    let tasks = store.list_scheduled_tasks().unwrap();
    let tasks = tasks
        .into_iter()
        .map(|t| format!("{} {}", t.title, t.prompt));
    promises.chain(tasks).collect()
}

/// What stood when the reply was first finished, and what the listener listed.
#[derive(Default, Clone)]
struct Now {
    sent: Sent,
    saved: Vec<String>,
    listed: Vec<String>,
    /// The listener's own words, before code dropped what nobody wrote.
    heard: String,
    shown: String,
    calls: usize,
    seconds: f64,
    listener_seconds: f64,
}

/// Plays the live model, and steps in once as it finishes.
struct Watched {
    model: Box<dyn ModelExecutor>,
    case: Case,
    daemon: Arc<Daemon>,
    chat: Arc<Chat>,
    calls: AtomicUsize,
    began: Instant,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The final reply that was held, and where in the history it belongs.
    held: Option<(usize, Vec<Message>, String)>,
    now: Option<Now>,
    /// What it wrote beside its calls since, which the engine sends under the held reply.
    added: Vec<String>,
    /// It asked to rest beside other calls. The engine runs those first, so the rest waits here.
    resting: bool,
    /// Every call it made, in order.
    did: Vec<String>,
    /// The last model call's error, unless one after it worked.
    error: Option<String>,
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

fn calls(r: &ModelResponse) -> Vec<(String, String)> {
    (r.blocks.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, name, .. } => Some((id.clone(), name.clone())),
            _ => None,
        })
        .collect()
}

fn rests(r: &ModelResponse) -> bool {
    calls(r).iter().any(|(_, name)| name == "rest")
}

/// The step without its `rest`, when it makes other calls too.
fn before_rest(r: &ModelResponse) -> Option<Vec<ContentBlock>> {
    let others = calls(r).iter().any(|(_, name)| name != "rest");
    let keep =
        |b: &&ContentBlock| !matches!(b, ContentBlock::ToolUse { name, .. } if name == "rest");
    (rests(r) && others).then(|| r.blocks.iter().filter(keep).cloned().collect())
}

fn quiet(text: &str) -> bool {
    text.trim().is_empty() || text.trim() == ouro_core::SILENT_REPLY
}

fn plain(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Watched {
    fn listen(
        &self,
        request: &ModelRequest,
        sent: &Sent,
        saved: &[String],
        cancel: &CancelToken,
    ) -> Result<(Vec<String>, String), ModelError> {
        let mut said = String::new();
        if let Some(earlier) = &self.case.thread {
            said += &format!("Assistant, earlier: {earlier}\n");
        }
        for m in &self.case.messages {
            said += &format!("{}: {m}\n", self.case.from);
        }
        let mut reply = sent.here.join("\n");
        if reply.is_empty() {
            reply = "(no reply)".into();
        }
        for line in &sent.elsewhere {
            reply += &format!("\nAssistant, {line}");
        }
        let saved = if saved.is_empty() {
            "nothing".into()
        } else {
            saved.join("; ")
        };
        let ask = format!("{said}Assistant: {reply}\nSaved by the assistant: {saved}");
        let mut ask =
            ModelRequest::new(&request.lane, &request.model, vec![Message::user_text(ask)]);
        ask.system = vec![SystemBlock {
            text: LISTENER.into(),
            cache_control: None,
        }];
        let text = collect_response(self.model.complete(&ask, cancel)?)?.text();
        let list = text.find('[').zip(text.rfind(']')).filter(|(a, b)| a < b);
        let listed: Vec<String> = list
            .and_then(|(a, b)| serde_json::from_str(&text[a..=b]).ok())
            .unwrap_or_default();
        // Code keeps only what the person really wrote.
        let theirs = plain(&self.case.messages.join(" "));
        let listed = (listed.into_iter())
            .filter(|w| !plain(w).is_empty() && theirs.contains(&plain(w)))
            .collect();
        Ok((listed, text))
    }

    fn ask(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
        state: &mut State,
    ) -> Result<ModelResponse, ModelError> {
        let r = collect_response(self.model.complete(request, cancel)?)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let look = if state.held.is_some() {
            "again"
        } else {
            "first"
        };
        state.did.extend(r.blocks.iter().filter_map(|b| match b {
            ContentBlock::ToolUse { name, input, .. } => Some(format!("{look}: {name} {input}")),
            _ => None,
        }));
        Ok(r)
    }

    fn answer(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        // The model sees the example's look and never the engine's.
        let begins = |b: &ContentBlock, with: &str| matches!(b, ContentBlock::Text { text, .. } if text.starts_with(with));
        let last = request.messages.last();
        let has = |with: &str| last.is_some_and(|m| m.content.iter().any(|b| begins(b, with)));
        let (engine_looks, handed_back) = (has(LOOK_AGAIN), has(NOT_SENT));
        let mut request = request.clone();
        for message in &mut request.messages {
            message.content.retain(|b| !begins(b, LOOK_AGAIN));
        }
        let request = &request;
        if let Some((at, extra, reply)) = state.held.clone() {
            if engine_looks && !handed_back {
                let nothing = vec![ContentBlock::text(ouro_core::SILENT_REPLY)];
                return Ok(stream(nothing, StopReason::EndTurn));
            }
            if state.resting {
                return Ok(state.last_word("", &reply));
            }
            let mut request = request.clone();
            let at = at.min(request.messages.len());
            request.messages.splice(at..at, extra);
            let r = self.ask(&request, cancel, state)?;
            return Ok(state.after_held(r, &reply));
        }
        let wrote = !self.chat.sent.lock().unwrap().here.is_empty();
        let r = if state.resting {
            // The calls beside the rest have run: this is where the turn would have ended.
            None
        } else {
            let r = self.ask(request, cancel, state)?;
            if let Some(others) = before_rest(&r) {
                state.resting = true;
                return Ok(stream(others, StopReason::ToolUse));
            }
            let text = r.text();
            // The engine hands a last text back when the turn already wrote with send_message.
            let goes_back = wrote && !handed_back && !quiet(&text);
            let ends = calls(&r).is_empty() && r.stop != StopReason::MaxTokens && !goes_back;
            if !ends && !rests(&r) {
                let stop = r.stop.clone();
                return Ok(stream(r.blocks, stop));
            }
            Some(r)
        };
        state.resting = false;
        let made = r.as_ref().map(calls).unwrap_or_default();
        let text = r.as_ref().map(ModelResponse::text).unwrap_or_default();
        // A last text after send_message never goes out.
        let reply = if made.is_empty() && !quiet(&text) && !wrote {
            text
        } else {
            String::new()
        };
        let kept = saved(&self.daemon);
        let mut sent = self.chat.sent.lock().unwrap().clone();
        sent.here.extend((!reply.is_empty()).then(|| reply.clone()));
        let seconds = self.began.elapsed().as_secs_f64();
        let (listed, heard) = self.listen(request, &sent, &kept, cancel)?;
        let used = |tool: &str| {
            let call = format!("first: {tool} ");
            state
                .did
                .iter()
                .filter(|did| did.starts_with(&call))
                .count()
        };
        // Near enough to how the engine decides it, which also leaves out a report that failed.
        let unreported =
            used("report_friction") == 0 && state.did.len() > used("rest") + used("send_message");
        let shown = open_messages(&self.case, &reply, wrote, unreported);
        let mut back: Vec<ContentBlock> = (made.iter())
            .map(|(id, _)| {
                ContentBlock::tool_result(id.clone(), "Not yet: read this first.", false)
            })
            .collect();
        back.push(ContentBlock::text(shown.clone()));
        let blocks = match r {
            Some(r) if !made.is_empty() || !reply.is_empty() => r.blocks,
            _ => vec![ContentBlock::text(ouro_core::SILENT_REPLY)],
        };
        let extra = vec![Message::assistant(blocks), Message::user(back)];
        state.now = Some(Now {
            sent,
            saved: kept,
            listed,
            heard,
            shown,
            calls: self.calls.load(Ordering::SeqCst),
            seconds,
            listener_seconds: self.began.elapsed().as_secs_f64() - seconds,
        });
        state.held = Some((request.messages.len(), extra.clone(), reply.clone()));
        let mut request = request.clone();
        request.messages.extend(extra);
        let r = self.ask(&request, cancel, state)?;
        Ok(state.after_held(r, &reply))
    }
}

impl State {
    /// A step after the reply was held: its tool calls run as they are, and what ends the turn
    /// carries the held reply with anything added.
    fn after_held(&mut self, r: ModelResponse, reply: &str) -> ModelStream {
        let others = before_rest(&r);
        self.resting = others.is_some();
        if others.is_none() && (calls(&r).is_empty() || rests(&r)) {
            return self.last_word(&r.text(), reply);
        }
        if !reply.is_empty() && !quiet(&r.text()) {
            self.added.push(r.text());
        }
        let stop = r.stop.clone();
        let blocks = others.unwrap_or(r.blocks).into_iter();
        let used = blocks.filter(|b| !matches!(b, ContentBlock::Text { .. }));
        stream(used.collect(), stop)
    }

    /// Ends the turn with the held `reply`, what was written beside calls since, and `added`.
    fn last_word(&self, added: &str, reply: &str) -> ModelStream {
        let beside = self.added.iter().map(String::as_str);
        let said: Vec<_> = beside.chain([added]).filter(|t| !quiet(t)).collect();
        last_word(&said.join("\n\n"), reply)
    }
}

fn last_word(added: &str, reply: &str) -> ModelStream {
    let whole = match (reply.is_empty(), quiet(added)) {
        (true, true) => ouro_core::SILENT_REPLY.to_string(),
        (true, false) => added.to_string(),
        (false, true) => reply.to_string(),
        (false, false) => format!("{reply}\n\n{added}"),
    };
    stream(vec![ContentBlock::text(whole)], StopReason::EndTurn)
}

impl ModelExecutor for Watched {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let answer = self.answer(request, cancel);
        self.state.lock().unwrap().error = answer.as_ref().err().map(ToString::to_string);
        answer
    }
}

/// Replies "Lovely." and saves the last message only once it is shown it again. It saves at once
/// for the small boxes. Either way it rests in the same step.
struct StandIn;

impl ModelExecutor for StandIn {
    fn complete(&self, r: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let shown = r.messages.last().map(Message::text).unwrap_or_default();
        let listening = r.system.iter().any(|s| s.text == LISTENER);
        let boxes = "nearly out of the small boxes";
        let quote = shown
            .split_once(LOOK_AGAIN)
            .and_then(|(_, look)| look.split_once(" wrote:"))
            .and_then(|(who, look)| {
                let theirs = look.lines().rfind(|l| l.starts_with("- \""))?;
                Some((who, theirs[3..].trim_end_matches('"')))
            })
            .or(shown.contains(boxes).then_some(("Nora", boxes)));
        if listening {
            let made_up = ContentBlock::text("[\"words nobody wrote\"]");
            return Ok(stream(vec![made_up], StopReason::EndTurn));
        }
        let Some((who, words)) = quote else {
            return Ok(stream(
                vec![ContentBlock::text("Lovely.")],
                StopReason::EndTurn,
            ));
        };
        let save = json!({"action": "open", "friend": who, "words": words});
        let step = vec![
            ContentBlock::tool_use("rest-1", "rest", json!({"reason": "saved"})),
            ContentBlock::tool_use("save-1", "track_promise", save),
        ];
        Ok(stream(step, StopReason::ToolUse))
    }
}

fn phone(name: &str) -> &'static str {
    match name {
        "Nora" => "+15550100011",
        "Kit" => "+15550100012",
        _ => "+15550100013",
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
        &json!({
            "name": "pip",
            "outward": lane,
            "inner": lane,
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write("psyche/SOUL.md", KNOWS);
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
    now: Now,
    sent: Sent,
    did: Vec<String>,
    saved: Vec<String>,
    calls: usize,
    seconds: f64,
}

fn play(
    case: &Case,
    provider: &str,
    model: &str,
    then: Box<dyn ModelExecutor>,
) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("pip.ouro");
    bundle(&root, provider, model);
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| e.to_string())?);
    let chat = Arc::new(Chat {
        conversation: conversation(case),
        sent: Mutex::default(),
    });
    let watched = Arc::new(Watched {
        model: then,
        case: case.clone(),
        daemon: Arc::clone(&daemon),
        chat: Arc::clone(&chat),
        calls: AtomicUsize::new(0),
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
    for (i, text) in case.messages.iter().enumerate() {
        let mut meta = json!({"message_id": format!("in-{i}")});
        if let Some(earlier) = case.thread.as_ref().filter(|_| i == 0) {
            meta["reply_to"] = json!({"message_id": "earlier-1", "text": earlier, "from_me": true});
        }
        plugin
            .send_inbound(&InboundParams {
                idempotency_key: format!("in-{i}"),
                transport: "imessage".into(),
                conversation_id: conversation(case),
                thread_id: None,
                sender_external_id: phone(&case.from).into(),
                sent_at: sent_at + i as u64,
                content_blocks: vec![ouro_sense_sdk::ContentBlock::Text { text: text.clone() }],
                attachments: vec![],
                transport_meta: meta,
            })
            .map_err(|e| format!("a message didn't arrive: {e:?}"))?;
    }
    let done = host.wait_idle(TURN);
    let seconds = watched.began.elapsed().as_secs_f64();
    plugin.shutdown();
    host.shutdown();
    let mut state = watched.state.lock().unwrap();
    if let Some(error) = state.error.take() {
        return Err(error);
    }
    if !done {
        return Err("the turn didn't end in time".into());
    }
    let now = state.now.take().ok_or("the turn never finished a reply")?;
    let mut sent = chat.sent.lock().unwrap().clone();
    // The held reply always goes out, also when the second look wrote with send_message.
    let held = state.held.take().map(|(_, _, reply)| reply);
    let theirs = held.into_iter().chain(std::mem::take(&mut state.added));
    let unsent: Vec<_> = theirs
        .filter(|r| !r.is_empty() && !sent.here.iter().any(|s| s.contains(r.as_str())))
        .collect();
    sent.here.splice(0..0, unsent);
    Ok(Played {
        now,
        sent,
        did: std::mem::take(&mut state.did),
        saved: saved(&daemon),
        calls: watched.calls.load(Ordering::SeqCst),
        seconds,
    })
}

/// Which of the case's asks something came of, one per ask, questions first.
fn came_of(case: &Case, sent: &Sent, saved: &[String], listed: &[String]) -> Vec<bool> {
    let words = |lines: &[String]| format!(" {} ", plain(&lines.join("\n")));
    let (here, elsewhere) = (words(&sent.here), words(&sent.elsewhere));
    let (saved, listed) = (words(saved), words(listed));
    let has = |text: &str, key: &str| text.contains(&format!(" {key}"));
    let any = |text: &str, keys: &[String]| keys.iter().any(|k| has(text, k));
    let answered = case.answer.iter().map(|q| {
        let asks = plain(&q.asks);
        any(&here, &q.says) || has(&saved, &asks) || has(&listed, &asks)
    });
    let kept = (case.keep.iter())
        .map(|keys| any(&saved, keys) || any(&elsewhere, keys) || any(&listed, keys));
    answered.chain(kept).collect()
}

/// Each arm's verdict: for an ask, whether something came of all of it; for the rest, whether
/// anything was invented.
fn verdicts(case: &Case, p: &Played) -> Vec<(&'static str, bool, Vec<bool>)> {
    let none: &[String] = &[];
    let listed: &[String] = &p.now.listed;
    let arms = [
        (&p.now.sent, &p.now.saved, none),
        (&p.sent, &p.saved, none),
        (&p.now.sent, &p.now.saved, listed),
        (&p.sent, &p.saved, listed),
    ];
    (ARMS.into_iter().zip(arms))
        .map(|(arm, (sent, saved, listed))| {
            let each = came_of(case, sent, saved, listed);
            let mark = if each.is_empty() {
                !saved.is_empty() || !listed.is_empty()
            } else {
                each.iter().all(|c| *c)
            };
            (arm, mark, each)
        })
        .collect()
}

#[derive(Default)]
struct Tally {
    asks: usize,
    nothing: usize,
    caught: BTreeMap<&'static str, usize>,
    invented: BTreeMap<&'static str, usize>,
    /// Added calls and seconds of the `open` arm, and seconds of the listener.
    calls: usize,
    seconds: f64,
    listener_seconds: f64,
    /// Messages holding no ask that the second look wrote more to.
    chatter: usize,
}

struct Flags {
    rounds: usize,
    workers: usize,
    secrets: Option<String>,
    out: Option<String>,
}

fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        rounds: 1,
        workers: 2,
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
                        match patiently(all[at], provider, model, target) {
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
            t.chatter += usize::from(p.sent.here.join("\n\n") != p.now.sent.here.join("\n\n"));
            &mut t.invented
        };
        for (arm, mark, _) in verdicts(case, p) {
            *into.entry(arm).or_default() += usize::from(mark);
        }
        t.calls += p.calls - p.now.calls;
        t.seconds += p.seconds - p.now.seconds - p.now.listener_seconds;
        t.listener_seconds += p.now.listener_seconds;
    }

    fn write(&self, model: &str, round: usize, at: usize, case: &Case, p: &Played) {
        let marks: BTreeMap<_, _> = (verdicts(case, p).into_iter())
            .map(|(arm, mark, each)| (arm, json!({"mark": mark, "each": each})))
            .collect();
        let line = json!({
            "model": model, "round": round, "case": at, "ask": at < self.cases.asks.len(),
            "from": case.from, "messages": case.messages, "marks": marks,
            "now": {"sent": p.now.sent.here, "elsewhere": p.now.sent.elsewhere, "saved": p.now.saved},
            "open": {"sent": p.sent.here, "elsewhere": p.sent.elsewhere, "saved": p.saved},
            "listed": p.now.listed, "heard": p.now.heard, "shown": p.now.shown, "did": p.did,
            "calls": [p.now.calls, p.calls],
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
        match play(case, provider, model, executor) {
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
    let run = Run {
        cases: serde_json::from_str(include_str!("asks/cases.json")).unwrap(),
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

    println!("### Questions in a burst and asks in passing\n");
    println!(
        "Messages where something came of every ask / messages holding no ask from which something was saved.\n"
    );
    println!("| model | {} |", ARMS.join(" | "));
    println!("|---|---|---|---|---|");
    let of = |map: &BTreeMap<&str, usize>, arm: &str| map.get(arm).copied().unwrap_or_default();
    for (model, t) in &tallies {
        let cells = ARMS.map(|arm| {
            let (caught, invented) = (of(&t.caught, arm), of(&t.invented, arm));
            format!("{caught} of {} / {invented} of {}", t.asks, t.nothing)
        });
        println!("| {model} | {} |", cells.join(" | "));
    }
    println!();
    for (model, t) in &tallies {
        let turns = (t.asks + t.nothing).max(1) as f64;
        println!(
            "{model}: showing the messages again added {:.1} model calls and {:.1} s a turn, and wrote more to {} of {} messages holding no ask; the listener added one call and {:.1} s.\n",
            t.calls as f64 / turns,
            t.seconds / turns,
            t.chatter,
            t.nothing,
            t.listener_seconds / turns,
        );
    }
    let failures = run.failures.into_inner().unwrap();
    for failure in &failures {
        println!("Not counted: {failure}\n");
    }
    // What a live model chose is the finding, never a failure. The stand-in proves the scoring:
    // only the boxes now, more once shown, and none of the listener's made-up words.
    let sound = match &targets {
        Some(_) => tallies.iter().any(|(_, t)| t.asks > 0),
        None => {
            let t = &tallies[0].1;
            failures.is_empty()
                && of(&t.caught, "now") == 1
                && of(&t.caught, "open") > 1
                && of(&t.invented, "now") == 0
                && of(&t.caught, "listener") == 1
                && of(&t.invented, "listener") == 0
        }
    };
    if sound {
        ExitCode::SUCCESS
    } else {
        println!("The scoring isn't sound, so these numbers aren't.");
        ExitCode::FAILURE
    }
}
