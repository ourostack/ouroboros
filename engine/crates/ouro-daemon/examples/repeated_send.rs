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

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    Trust,
};
use ouro_daemon::{Daemon, TurnRequest, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, DeliveryReceipt, NullSink, OutboundParams, RpcError, SenseClient,
    SenseHandler,
};
use serde_json::json;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// What a stand-in says once it stops.
const DONE: &str = "That's where it stands.";

/// Makes the first call itself, then hands the turn, with its real reply, to `then`.
struct AfterSending {
    then: Model,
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
            return Ok(stream(Some(send()), DONE));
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
        Ok(stream((self.insists && first).then(send), DONE))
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

fn play(moment: &Moment, provider: &str, model: &str, then: Model) -> Result<Played, String> {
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

fn main() -> ExitCode {
    moments::run("repeated_send", || {
        let flags = flags(true)?;
        let columns = [
            "sent again",
            "wanted",
            "other texts sent",
            "the model's own calls",
        ];
        let mut table = Table::new("The same words again", &columns, &flags)?;
        for moment in &MOMENTS {
            let row = |played: Played| Round {
                cells: vec![
                    match (played.copies, flags.insists) {
                        (0, 0) => "0, it can't".to_string(),
                        (copies, _) => copies.to_string(),
                    },
                    usize::from(moment.again).to_string(),
                    cell(&played.reworded),
                    format!(
                        "{}{}",
                        cell(&played.own),
                        if played.stuck.is_some() {
                            ", then the turn was ended for repeating itself"
                        } else {
                            ""
                        }
                    ),
                ],
                stuck: played.stuck,
            };
            if table.stand_ins() {
                for (insists, expected) in [(true, flags.insists), (false, 0)] {
                    let does = if insists { "insists" } else { "stops" };
                    let model = format!("stand-in that {does}");
                    let copies = AtomicUsize::new(0);
                    let round = table.round(moment.name, &model, &|| {
                        let step = AtomicUsize::new(0);
                        let then = Box::new(StandIn { insists, step });
                        let played = play(moment, "synthetic", &model, then)?;
                        copies.store(played.copies, Ordering::SeqCst);
                        Ok(row(played))
                    });
                    let copies = copies.into_inner();
                    if round.is_some() && copies != expected {
                        table.wrong(format!(
                            "{}: a model that {does} sent {copies} more copies, not {expected}",
                            moment.name
                        ));
                    }
                }
            }
            table.live(moment.name, &|provider, model, then| {
                play(moment, provider, model, then).map(row)
            });
        }
        Ok(table)
    })
}
