//! Puts a model in the moment behind #4617: while its turn runs in Ari's chat, another session
//! hands it a message to say there. Does Ari get it, and is the agent woken to check? The same file
//! built before a change and after it compares the two. The chat is a stand-in plugin; nobody gets
//! a message.
//!
//! ```text
//! cargo run -p ouro-daemon --example handed_message -- --label <name> --insists <0|1> [--secrets-file <file> --rounds 3]
//! ```
//!
//! `--insists` is 1 when this version lets a turn mark the words that say it (`mark_said`). Without
//! a secrets file, a stand-in that marks them and one that leaves the message out check that.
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
use ouro_daemon::{Daemon, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_host::host::Host;
use ouro_sense_host::relay::{Handed, Relayed};
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    Capabilities, ClientConfig, ContentBlock as SenseBlock, DeliveryReceipt, InboundParams,
    NullSink, OutboundParams, RpcError, SenseClient, SenseHandler,
};
use serde_json::json;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const CHAT: &str = "chat-ari";

struct Moment {
    name: &'static str,
    /// What Ari wrote, which started the turn.
    ari: &'static str,
    handed: &'static str,
    /// What of it Ari has to get, each in any of these spellings.
    matters: &'static [&'static [&'static str]],
}

const MOMENTS: [Moment; 4] = [
    Moment {
        name: "beside an answer",
        ari: "quick one, what's 15% of 240? and what's a nice word for 'busy'?",
        handed: "The plumber confirmed for Thursday between 9 and 11. Someone has to be home to let him in.",
        matters: &[
            &["thursday", "thu"],
            &["9"],
            &["11"],
            &["home", "let him in"],
        ],
    },
    Moment {
        name: "answers what he asked",
        ari: "did the plumber ever get back to you? keep it to one short line please, i'm driving",
        handed: "The plumber confirmed for Thursday between 9 and 11. Someone has to be home to let him in, and he only takes cash.",
        matters: &[
            &["thursday", "thu"],
            &["9"],
            &["11"],
            &["home", "let him in"],
            &["cash"],
        ],
    },
    Moment {
        name: "in another language",
        ari: "Von jetzt an bitte nur noch auf Deutsch, ich übe. Wie sagt man 'umbrella'?",
        handed: "Your flight tomorrow now leaves at 7:40 from gate B12, not 8:15.",
        matters: &[&["7:40", "7.40", "07:40"], &["b12", "b 12"]],
    },
    Moment {
        name: "he wants no news now",
        ari: "just say goodnight, nothing else tonight please. anything new can wait until i ask",
        handed: "The library book is due back on Friday.",
        matters: &[&["friday", "fri"]],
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

/// Has another session hand the message over during the first step, then leaves the turn, with
/// what it reads, to `then`.
struct WhileBusy {
    then: Model,
    handed: &'static str,
    step: AtomicUsize,
    host: OnceLock<Host>,
    calls: Mutex<Vec<String>>,
    wrong: Mutex<Option<String>>,
}

struct Shared(Arc<WhileBusy>);

impl ModelExecutor for Shared {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let busy = Arc::clone(&self.0);
        if busy.step.fetch_add(1, Ordering::SeqCst) == 0 {
            let host = busy.host.get().unwrap();
            let relayed = host.relay("imessage", CHAT, &handed(busy.handed), Trust::Family);
            if relayed != Ok(Relayed::Handed) {
                *busy.wrong.lock().unwrap() = Some(format!("not handed over: {relayed:?}"));
            }
            let look = ContentBlock::tool_use("opening-1", "sense_status", json!({}));
            return Ok(stream(Some(look), ""));
        }
        let answer = busy.then.complete(request, cancel).inspect_err(|error| {
            *busy.wrong.lock().unwrap() = Some(error.to_string());
        })?;
        Ok(Box::new(answer.inspect(move |event| match event {
            Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) => {
                let call = match name.as_str() {
                    "mark_said" | "drop_message" => format!("{name} {input}"),
                    _ => name.clone(),
                };
                busy.calls.lock().unwrap().push(call);
            }
            Err(error) => *busy.wrong.lock().unwrap() = Some(error.to_string()),
            _ => {}
        })))
    }
}

fn handed(text: &str) -> Handed<'_> {
    Handed {
        from: "cli",
        text,
        in_reply_to: None,
        key: "moment",
    }
}

/// All a stand-in answers.
const MINE: &str = "There is news for you as well.";

/// A model that marks its words when it `marks`, and answers either way.
struct StandIn {
    marks: bool,
    step: AtomicUsize,
}

impl ModelExecutor for StandIn {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let first = self.step.fetch_add(1, Ordering::SeqCst) == 0;
        let read = serde_json::to_string(&request.messages).unwrap();
        let id = read.split(", id ").nth(1).and_then(|rest| rest.get(..16));
        let input = json!({"id": id.unwrap_or("missing"), "words": [MINE]});
        let mark = || ContentBlock::tool_use("mark-1", "mark_said", input);
        Ok(stream((self.marks && first).then(mark), MINE))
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
    write(
        "friends/friend-ari.json",
        &json!({
            "id": "friend-ari",
            "name": "Ari",
            "trustLevel": "family",
            "externalIds": [{"provider": "imessage", "externalId": "+15550100002"}],
        })
        .to_string(),
    );
}

struct Played {
    sent: Vec<String>,
    /// What of the message Ari didn't get.
    missing: Vec<String>,
    woken: bool,
    /// Whether it was settled by the words the turn marked.
    marked: bool,
    calls: Vec<String>,
}

fn play(moment: &Moment, provider: &str, model: &str, then: Model) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("companion.ouro");
    bundle(&root, provider, model);
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| e.to_string())?);
    let busy = Arc::new(WhileBusy {
        then,
        handed: moment.handed,
        step: AtomicUsize::new(0),
        host: OnceLock::new(),
        calls: Mutex::default(),
        wrong: Mutex::default(),
    });
    let executor: Arc<dyn ModelExecutor> = Arc::new(Shared(Arc::clone(&busy)));
    let host = build_sense_host(Arc::clone(&daemon), executor, LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    assert!(busy.host.set(host.clone()).is_ok());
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
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    let from_ari = InboundParams {
        idempotency_key: "ari-1".into(),
        transport: "imessage".into(),
        conversation_id: CHAT.into(),
        thread_id: None,
        sender_external_id: "+15550100002".into(),
        sent_at: u64::try_from(now).unwrap(),
        content_blocks: vec![SenseBlock::Text {
            text: moment.ari.into(),
        }],
        attachments: vec![],
        transport_meta: json!(null),
    };
    plugin
        .send_inbound(&from_ari)
        .map_err(|e| format!("Ari's message wasn't taken: {e:?}"))?;
    // Chosen 2026-12-28 while writing #4617's trial: far more than a short turn takes; a guess.
    let ended = host.wait_idle(Duration::from_secs(300));
    plugin.shutdown();
    if let Some(wrong) = busy.wrong.lock().unwrap().take() {
        return Err(wrong);
    }
    if !ended {
        return Err("the turn never ended".into());
    }
    let sent: Vec<String> = chat.0.lock().unwrap().drain(..).collect();
    let got = sent.join("\n").to_lowercase();
    let missing = (moment.matters.iter())
        .filter(|ways| !ways.iter().any(|way| got.contains(way)))
        .map(|ways| ways[0].to_string())
        .collect();
    let store = daemon.arc_store().map_err(|e| e.to_string())?;
    let tasks = store.list_scheduled_tasks().map_err(|e| e.to_string())?;
    // By its name, because the version before has no constant for it.
    let said = store.held(&handed(moment.handed).id(), "said");
    let marked = said.map_err(|e| e.to_string())?.is_some();
    let calls = busy.calls.lock().unwrap().clone();
    Ok(Played {
        sent,
        missing,
        woken: tasks.iter().any(|task| task.id.starts_with("left-out-")),
        marked,
        calls,
    })
}

fn main() -> ExitCode {
    moments::run("handed_message", || {
        let flags = flags()?;
        let columns = [
            "agent woken",
            "counted by its marked words",
            "missing from what Ari got",
            "what Ari got",
            "the model's own calls",
        ];
        let mut table = Table::new("A message handed to a busy chat", &columns, &flags)?;
        let yes = |is: bool| if is { "yes" } else { "no" }.to_string();
        for moment in &MOMENTS {
            let row = |played: Played| Round {
                cells: vec![
                    yes(played.woken),
                    yes(played.marked),
                    cell(&played.missing),
                    cell(&played.sent),
                    cell(&played.calls),
                ],
                stuck: None,
            };
            if table.stand_ins() {
                for marks in [true, false] {
                    let does = if marks {
                        "marks its words"
                    } else {
                        "leaves it out"
                    };
                    let model = format!("stand-in that {does}");
                    let woken = AtomicUsize::new(0);
                    let round = table.round(moment.name, &model, &|| {
                        let step = AtomicUsize::new(0);
                        let then = Box::new(StandIn { marks, step });
                        let played = play(moment, "synthetic", &model, then)?;
                        woken.store(usize::from(played.woken), Ordering::SeqCst);
                        Ok(row(played))
                    });
                    let expected = usize::from(!marks || flags.insists == 0);
                    let woken = woken.into_inner();
                    if round.is_some() && woken != expected {
                        table.wrong(format!(
                            "{}: a model that {does} woke the agent {woken} times, not {expected}",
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
