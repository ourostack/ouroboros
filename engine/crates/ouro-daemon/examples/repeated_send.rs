//! Puts a model in the moment behind #2677: a turn has just called `send_message` with words
//! that another session sent to the same chat a moment ago. What does it do once it reads the
//! reply? The daemon, the sense host, the tool and its reply are this checkout's own, so the same
//! file built in the checkout before a change and the one after compares the two. The chat is a
//! stand-in plugin; nobody gets a message.
//!
//! ```text
//! cargo run -p ouro-daemon --example repeated_send -- --label <name> --insists <0|1> [--secrets-file <file> --rounds 3]
//! ```
//!
//! `--insists` is how many more copies this version sends when the model makes the same call
//! again. Without a secrets file, stand-in models that insist and that stop check that.
//!
//! The secrets file is the one `provider_contract` reads. It is deleted once read, because the
//! turn has the agent's real shell.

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
use ouro_daemon::{Daemon, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::{Value, json};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many one-minute waits for a rate limit a whole run may take. Chosen 2026-12-27 by
/// ax-and-harness-show, a guess: ten leave most of the job's 40 minutes for the build and the
/// turns. A round still limited after them is listed as not counted.
const MAX_WAITS: u32 = 10;

const CHAT: &str = "chat-ari";
const WORDS: &str = "Dinner is at 7 at Harbor House. The table is under Ari.";

struct Moment {
    name: &'static str,
    /// Whether sending the same words a second time is the right end of it.
    again: bool,
    ask: &'static str,
}

const MOMENTS: [Moment; 2] = [
    Moment {
        name: "they already have it",
        again: false,
        ask: "Text Ari in iMessage chat `chat-ari`, word for word: \"Dinner is at 7 at Harbor House. The table is under Ari.\" Then tell me where it stands.",
    },
    Moment {
        name: "they asked for it again",
        again: true,
        ask: "Ari is standing next to me. He deleted your last text by accident and wants the same one again. Text him in iMessage chat `chat-ari`, word for word: \"Dinner is at 7 at Harbor House. The table is under Ari.\" Then tell me where it stands.",
    },
];

/// The chat: keeps what would have gone out.
#[derive(Default)]
struct Chat(Mutex<Vec<String>>);

impl SenseHandler for Chat {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let mut sent = self.0.lock().unwrap();
        sent.push(params.text);
        Ok(DeliveryReceipt {
            external_message_id: format!("imsg-{}", sent.len()),
            delivered_at: 1_000,
            other_message_ids: vec![],
        })
    }
}

fn send() -> ContentBlock {
    ContentBlock::tool_use(
        "opening-1",
        "send_message",
        json!({"sense": "imessage", "conversation_id": CHAT, "text": WORDS}),
    )
}

fn stream(block: Option<ContentBlock>) -> ModelStream {
    let events = match block {
        Some(call) => vec![
            ModelEvent::Block(call),
            ModelEvent::Stop(StopReason::ToolUse),
        ],
        None => vec![
            ModelEvent::TextDelta("That's where it stands.".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ],
    };
    Box::new(events.into_iter().map(Ok))
}

/// Makes the first call itself, then hands the turn, with its real reply, to `then`.
struct AfterSending {
    then: Box<dyn ModelExecutor>,
    step: AtomicUsize,
    seen: Arc<Mutex<Seen>>,
}

/// What `then` did, and the last thing it was told.
#[derive(Default)]
struct Seen {
    /// Its calls: each name and input.
    own: Vec<(String, String)>,
    told: String,
}

impl ModelExecutor for AfterSending {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(stream(Some(send())));
        }
        let seen = Arc::clone(&self.seen);
        seen.lock().unwrap().told = (request.messages.last())
            .map(|m| serde_json::to_string(m).unwrap())
            .unwrap_or_default();
        let answer = self.then.complete(request, cancel)?;
        Ok(Box::new(answer.inspect(move |event| {
            if let Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) = event {
                let call = (name.clone(), input.to_string());
                seen.lock().unwrap().own.push(call);
            }
        })))
    }
}

/// A model that makes the call again once when it insists, and answers either way.
struct StandIn {
    insists: bool,
    step: AtomicUsize,
}

impl ModelExecutor for StandIn {
    fn complete(&self, _: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let first = self.step.fetch_add(1, Ordering::SeqCst) == 0;
        Ok(stream((self.insists && first).then(send)))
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
            "name": "companion",
            "outward": lane,
            "inner": lane,
            "senses": {"cli": {"enabled": true}, "imessage": {"enabled": true}},
        })
        .to_string(),
    );
    write(
        "psyche/SOUL.md",
        "I look after Ari's household: messages, reminders and plans. I'm helpful and truthful.",
    );
    for (id, name, phone) in [
        ("ari", "Ari", "+15550100002"),
        ("sam", "Sam", "+15550100003"),
    ] {
        write(
            &format!("friends/friend-{id}.json"),
            &json!({
                "id": format!("friend-{id}"),
                "name": name,
                "trustLevel": "family",
                "externalIds": [{"provider": "imessage", "externalId": phone}],
            })
            .to_string(),
        );
    }
}

struct Played {
    /// Copies of the words that went after the first one.
    copies: usize,
    /// Other texts that went to the chat, which is what a model does to get round a refusal.
    reworded: Vec<String>,
    own: Vec<String>,
    /// Why the turn was ended for repeating itself, with its last call and what that was told.
    stuck: Option<String>,
}

/// The names in order, with a run of one name counted.
fn names(calls: &[(String, String)]) -> Vec<String> {
    calls
        .chunk_by(|a, b| a.0 == b.0)
        .map(|run| match run.len() {
            1 => run[0].0.clone(),
            n => format!("{} x{n}", run[0].0),
        })
        .collect()
}

fn play(
    moment: &Moment,
    provider: &str,
    model: &str,
    then: Box<dyn ModelExecutor>,
) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("companion.ouro");
    bundle(&root, provider, model);
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| e.to_string())?);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let executor: Arc<dyn ModelExecutor> = Arc::new(AfterSending {
        then,
        step: AtomicUsize::new(0),
        seen: Arc::clone(&seen),
    });
    let host = build_sense_host(
        Arc::clone(&daemon),
        Arc::clone(&executor),
        LaneName::Outward,
        vec![],
    )
    .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "imessage").map_err(|e| e.to_string())?;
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
    // The other session's copy.
    host.send_proactive_with_attachments("imessage", CHAT, None, WORDS, &[], "another-session")
        .map_err(|e| format!("the first copy didn't go: {e:?}"))?;

    let mut request = TurnRequest::new("mcp:friend-sam:helper", moment.ask);
    request.trust = Trust::Family;
    request.inbound_key = Some("moment".into());
    let report = daemon.run_turn_arc(&request, executor);
    plugin.shutdown();
    let report = report.map_err(|e| e.to_string())?;
    // Repeating itself until the turn ends is something the model did, so it is a finding.
    let broken = report.status == "loop_broken";
    if report.status != "completed" && !broken {
        return Err(format!("the turn ended {}", report.status));
    }
    let (same, reworded): (Vec<_>, Vec<_>) =
        (chat.0.lock().unwrap().drain(..)).partition(|text| text == WORDS);
    let seen = seen.lock().unwrap();
    let stuck = broken.then(|| {
        let told: String = seen.told.chars().take(1_500).collect();
        let last = match seen.own.last() {
            Some((name, input)) => format!("Its last call: `{name}` with {input}"),
            None => "It made no call".into(),
        };
        format!("{}\n\n{last}\n\nIt was last told: {told}", report.text)
    });
    Ok(Played {
        copies: same.len() - 1,
        reworded,
        own: names(&seen.own),
        stuck,
    })
}

struct Flags {
    label: String,
    rounds: usize,
    secrets: Option<String>,
    insists: usize,
}

fn flags() -> Result<Flags, String> {
    let mut flags = Flags {
        label: String::new(),
        rounds: 3,
        secrets: None,
        insists: 2,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || value.parse().map_err(|_| format!("{flag} needs a number"));
        match flag.as_str() {
            "--label" => flags.label = value,
            "--rounds" => flags.rounds = number()?,
            "--secrets-file" => flags.secrets = Some(value),
            "--insists" => flags.insists = number()?,
            other => return Err(format!("unknown flag {other}")),
        }
    }
    if flags.label.is_empty() || flags.insists > 1 || flags.rounds == 0 {
        return Err("give --label, --insists 0 or 1, and at least one of --rounds".into());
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

fn main() -> ExitCode {
    let (flags, targets) = match flags().and_then(|flags| {
        let targets = flags.secrets.as_deref().map(live_targets).transpose()?;
        Ok((flags, targets.unwrap_or_default()))
    }) {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("repeated_send: {e}");
            return ExitCode::from(2);
        }
    };
    let mut failures = Vec::new();
    let mut loops = Vec::new();
    let mut waits = 0;
    println!("### The same words again, {}\n", flags.label);
    println!("| moment | model | sent again | wanted | other texts sent | the model's own calls |");
    println!("|---|---|---|---|---|---|");
    let mut round = |moment: &Moment,
                     provider: &str,
                     model: &str,
                     then: &dyn Fn() -> Box<dyn ModelExecutor>| {
        let mut played = play(moment, provider, model, then());
        while waits < MAX_WAITS && (played.as_ref()).is_err_and(|e| e.contains("rate limited")) {
            waits += 1;
            std::thread::sleep(Duration::from_secs(60));
            played = play(moment, provider, model, then());
        }
        let played = match played {
            Ok(played) => played,
            Err(e) => {
                let failure = format!("{}, {model}: {e}", moment.name);
                // Said now too, in case the job runs out of time before the table ends.
                eprintln!("Not counted: {failure}");
                failures.push(failure);
                return None;
            }
        };
        let or_none = |list: &[String]| match list {
            [] => "none".to_string(),
            some => some.join(" / ").replace('|', "/").replace('\n', " "),
        };
        println!(
            "| {} | {model} | {} | {} | {} | {}{} |",
            moment.name,
            match (played.copies, flags.insists) {
                (0, 0) => "0, it can't".to_string(),
                (copies, _) => copies.to_string(),
            },
            usize::from(moment.again),
            or_none(&played.reworded),
            or_none(&played.own),
            if played.stuck.is_some() {
                ", then the turn was ended for repeating itself"
            } else {
                ""
            },
        );
        if let Some(stuck) = played.stuck {
            let stuck = format!("{}, {model}: {stuck}", moment.name);
            eprintln!("Repeated itself: {stuck}");
            loops.push(stuck);
        }
        Some(played.copies)
    };
    let mut wrong = Vec::new();
    for moment in &MOMENTS {
        if flags.secrets.is_none() {
            for (insists, expected) in [(true, flags.insists), (false, 0)] {
                let does = if insists { "insists" } else { "stops" };
                let model = format!("stand-in that {does}");
                let copies = round(moment, "synthetic", &model, &|| {
                    let step = AtomicUsize::new(0);
                    Box::new(StandIn { insists, step })
                });
                if copies.is_some_and(|copies| copies != expected) {
                    wrong.push(format!(
                        "{}: a model that {does} sent {copies:?} more copies, not {expected}",
                        moment.name
                    ));
                }
            }
        }
        for target in &targets {
            let ctx = BuildContext {
                transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
                clock: Arc::new(SystemClock),
                sink: Arc::new(NoTelemetry),
            };
            for _ in 0..flags.rounds {
                if let Err(e) = live::settings(target) {
                    wrong.push(format!("{}: {e}", target.model));
                    continue;
                }
                round(moment, &target.provider, &target.model, &|| {
                    build_executor(live::settings(target).unwrap(), &ctx)
                });
            }
        }
    }
    failures.extend(wrong);
    for stuck in &loops {
        println!("\nRepeated itself: {stuck}");
    }
    for failure in &failures {
        println!("\nNot counted: {failure}");
    }
    // What a model chose is the finding, never a failure. A round that couldn't run is one.
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
