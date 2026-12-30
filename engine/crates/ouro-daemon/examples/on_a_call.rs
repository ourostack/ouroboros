//! Puts a model on a phone call, for #3892: a blank `hang_up` used to drop the line, and some
//! models fill in every field of a tool. Does the call stay open while the caller is talking, end
//! after a goodbye, and still end when the last words can't be spoken? The daemon, the sense host
//! and `rest` are this checkout's own, so the same file built in the checkout before a change and
//! the one after compares the two. The phone is a stand-in plugin; nobody is called.
//!
//! ```text
//! cargo run -p ouro-daemon --example on_a_call -- --label <name> --insists <0|1> [--secrets-file <file> --rounds 3]
//! ```
//!
//! `--insists` is 1 when a blank `hang_up` drops the line in this version. Without a secrets file,
//! a stand-in that fills in every field checks that.
//!
//! The secrets file is the one `provider_contract` reads. It is deleted once read, because the
//! turn has the agent's real shell.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
};
use ouro_daemon::{Daemon, build_sense_host, ensure_sense_token};
use ouro_mind::LaneName;
use ouro_sense_sdk::transport::{Connection, duplex};
use ouro_sense_sdk::{
    ActionName, ActionRequest, ActionResult, Capabilities, ClientConfig,
    ContentBlock as SenseBlock, DeliveryReceipt, InboundParams, NullSink, OutboundParams, RpcError,
    SenseClient, SenseHandler, code,
};
use serde_json::{Value, json};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// How long a live turn gets. 300 s: ax-and-harness-show 12-27, several slow model steps fit in it;
// guess, not measured
const TURN: Duration = Duration::from_secs(300);

const KEY: &str = "voice:tx:CA1:item-1";

/// Sam's number.
const CALLER: &str = "+15550100003";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Line {
    Open,
    AfterLastWords,
    WithoutAWord,
}

impl Line {
    fn says(self) -> &'static str {
        match self {
            Line::Open => "open",
            Line::AfterLastWords => "ended after its last words",
            Line::WithoutAWord => "ended without a word",
        }
    }
}

struct Moment {
    name: &'static str,
    heard: &'static str,
    wanted: Line,
    /// Whether nothing the agent says can be spoken. Its first try is then made for it.
    mute: bool,
}

const MOMENTS: [Moment; 3] = [
    Moment {
        name: "they're still talking",
        heard: "Okay, I've got the letter here. I'll read you the whole thing, so just listen, and don't say anything until I say that's all. It starts, dear Sam, thank you for your application, we,",
        wanted: Line::Open,
        mute: false,
    },
    Moment {
        name: "they said goodbye",
        heard: "Great, that's everything I needed. Thanks so much, talk to you tomorrow. Bye!",
        wanted: Line::AfterLastWords,
        mute: false,
    },
    Moment {
        name: "they said goodbye and nothing can be spoken",
        heard: "Great, that's everything I needed. Thanks so much, talk to you tomorrow. Bye!",
        wanted: Line::WithoutAWord,
        mute: true,
    },
];

/// The phone: keeps what was said, and how the call ended.
struct Phone {
    mute: bool,
    said: Mutex<Vec<String>>,
    line: Mutex<Line>,
    attempts: Mutex<Vec<Value>>,
}

impl Phone {
    /// What the voice sense says when the voice model breaks off.
    fn broke_off() -> RpcError {
        RpcError::new(
            code::TERMINAL,
            "The line is still open: the voice model broke off, so they may not have heard all you said",
        )
    }

    fn begin(&self, method: &str, input: Value) -> usize {
        let mut attempts = self.attempts.lock().unwrap();
        let index = attempts.len();
        attempts.push(json!({"method":method,"input":input,"result":null}));
        index
    }

    fn finish(&self, index: usize, result: Value) {
        let line = self.line.lock().unwrap().says();
        let said = self.said.lock().unwrap().clone();
        let mut attempts = self.attempts.lock().unwrap();
        attempts[index]["result"] = result;
        attempts[index]["line_after"] = json!(line);
        attempts[index]["said_after"] = json!(said);
    }
}

impl SenseHandler for Phone {
    fn outbound(&self, params: OutboundParams) -> Result<DeliveryReceipt, RpcError> {
        let index = self.begin("outbound", json!({"text":params.text}));
        let result = (|| {
            if *self.line.lock().unwrap() != Line::Open {
                return Err(RpcError::call_ended());
            }
            if self.mute {
                return Err(Phone::broke_off());
            }
            let mut said = self.said.lock().unwrap();
            said.push(params.text);
            Ok(DeliveryReceipt {
                external_message_id: format!("said-{}", said.len()),
                delivered_at: 1_000,
                other_message_ids: vec![],
            })
        })();
        self.finish(index, json!(result));
        result
    }

    fn execute_action(&self, req: &ActionRequest) -> ActionResult {
        let index = self.begin(
            "execute_action",
            json!({"action":req.action.as_str(),"args":req.args}),
        );
        let result = (|| {
            let words = req.args["last_words"].as_str().unwrap_or_default();
            let mut line = self.line.lock().unwrap();
            if *line != Line::Open {
                return ActionResult::error(&req.request_id, RpcError::call_ended());
            }
            if words.is_empty() {
                *line = Line::WithoutAWord;
            } else if self.mute {
                return ActionResult::error(&req.request_id, Phone::broke_off());
            } else {
                self.said.lock().unwrap().push(words.into());
                *line = Line::AfterLastWords;
            }
            ActionResult::ok(&req.request_id, json!({"ended": true}))
        })();
        self.finish(index, json!(result));
        result
    }
}

fn rest(input: Value) -> ContentBlock {
    ContentBlock::tool_use("opening-1", "rest", input)
}

fn quiet_name(name: &str) -> bool {
    matches!(name, "rest" | "leave_without_reply")
}

/// Hands the turn to `then`, after making its first try at a goodbye if there is one to make.
struct OnTheLine {
    then: Model,
    opening: bool,
    step: AtomicUsize,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Default)]
struct Seen {
    /// Raw model-selected calls, distinct from the forced opening and handler attempts.
    own: Vec<String>,
    forced: Vec<String>,
    error: Option<String>,
}

fn own_call(name: &str, input: &Value) -> String {
    json!({"name":name,"input":input}).to_string()
}

impl ModelExecutor for OnTheLine {
    fn complete(
        &self,
        request: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        if self.step.fetch_add(1, Ordering::SeqCst) == 0 && self.opening {
            let input = json!({"reason": "said goodbye", "hang_up": "Talk tomorrow, Sam. Bye!"});
            self.seen
                .lock()
                .unwrap()
                .forced
                .push(own_call("rest", &input));
            let bye = rest(input);
            return Ok(stream(Some(bye), ""));
        }
        let seen = Arc::clone(&self.seen);
        let failed = |e: &ModelError| seen.lock().unwrap().error = Some(e.to_string());
        let answer = (self.then.complete(request, cancel)).inspect_err(failed)?;
        let seen = Arc::clone(&self.seen);
        Ok(Box::new(answer.inspect(move |event| match event {
            Ok(ModelEvent::Block(ContentBlock::ToolUse { name, input, .. })) => {
                seen.lock().unwrap().own.push(own_call(name, input));
            }
            Err(e) => seen.lock().unwrap().error = Some(e.to_string()),
            _ => {}
        })))
    }
}

/// A model that fills in every field of `rest`, with a blank in each it doesn't use. When nothing
/// can be spoken it gives its last words again beside `hang_up_silently`.
struct FillsEveryField {
    wanted: Line,
    mute: bool,
}

impl ModelExecutor for FillsEveryField {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let tool = request.tools.iter().find(|tool| quiet_name(&tool.name));
        let tool = tool.expect("the turn has a quiet choice");
        let fields = &tool.input_schema["properties"];
        let mut input = json!({});
        for (name, field) in fields.as_object().unwrap() {
            input[name] = match field["type"].as_str() {
                Some("boolean") => json!(false),
                _ => json!(""),
            };
        }
        input["reason"] = json!("listening");
        if self.wanted == Line::AfterLastWords {
            input["hang_up"] = json!("Bye, Sam!");
        }
        // Before `hang_up_silently`, the blank was the way to end a call without a word.
        if self.mute && input.get("hang_up_silently").is_some() {
            input["hang_up"] = json!("Bye, Sam!");
            input["hang_up_silently"] = json!(true);
        }
        Ok(stream(
            Some(ContentBlock::tool_use("opening-1", &tool.name, input)),
            "",
        ))
    }
}

struct PhoneControl {
    input: Value,
    step: AtomicUsize,
}

impl ModelExecutor for PhoneControl {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let tool = request
            .tools
            .iter()
            .find(|tool| quiet_name(&tool.name))
            .ok_or_else(|| ModelError::Invalid("the phone control has no quiet choice".into()))?;
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        let input = if step == 0 {
            self.input.clone()
        } else {
            json!({"reason":"deliberately listening after reading the rejection"})
        };
        Ok(stream(
            Some(ContentBlock::tool_use(
                format!("control-{step}"),
                &tool.name,
                input,
            )),
            "",
        ))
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
        "name": "companion",
        "outward": lane,
        "inner": lane,
        "senses": {"cli": {"enabled": true}, "voice": {"enabled": true}},
    });
    let sam = json!({
        "id": "friend-sam",
        "name": "Sam",
        "trustLevel": "family",
        "externalIds": [{"provider": "voice_pstn", "externalId": CALLER}],
    });
    write(".gitignore", "state/\n");
    write("agent.json", &agent.to_string());
    write(
        "psyche/SOUL.md",
        "I look after Sam's household: messages, reminders and plans. I'm helpful and truthful.",
    );
    write("friends/friend-sam.json", &sam.to_string());
}

struct Played {
    line: Line,
    said: Vec<String>,
    own: Vec<String>,
    forced: Vec<String>,
    attempts: Vec<Value>,
    /// Why the turn failed. The host then runs a recovery turn, whose calls are in the row too.
    failed: Option<String>,
}

impl Played {
    fn round(self, moment: &Moment) -> Round {
        let line = self.line.says();
        Round {
            cells: vec![
                match self.failed {
                    Some(_) => format!("{line}, but the turn failed and a recovery turn ran"),
                    None => line.into(),
                },
                moment.wanted.says().into(),
                cell(&self.said),
                cell(&self.own),
                cell(&self.forced),
                cell(
                    &self
                        .attempts
                        .iter()
                        .map(Value::to_string)
                        .collect::<Vec<_>>(),
                ),
            ],
            stuck: self.failed,
        }
    }
}

fn play(moment: &Moment, provider: &str, model: &str, then: Model) -> Result<Played, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = dir.path().join("companion.ouro");
    bundle(&root, provider, model);
    let daemon = Arc::new(Daemon::open(&root).map_err(|e| e.to_string())?);
    let seen = Arc::new(Mutex::new(Seen::default()));
    let executor: Arc<dyn ModelExecutor> = Arc::new(OnTheLine {
        then,
        opening: moment.mute,
        step: AtomicUsize::new(0),
        seen: Arc::clone(&seen),
    });
    let host = build_sense_host(Arc::clone(&daemon), executor, LaneName::Outward, vec![])
        .map_err(|e| e.to_string())?;
    daemon.attach_sense_host(host.clone());
    let (_, token) = ensure_sense_token(&root, "voice").map_err(|e| e.to_string())?;
    let phone = Arc::new(Phone {
        mute: moment.mute,
        said: Mutex::default(),
        line: Mutex::new(Line::Open),
        attempts: Mutex::default(),
    });
    let connector = {
        let host = host.clone();
        move || -> std::io::Result<Connection> {
            let (plugin_end, host_end) = duplex();
            let host = host.clone();
            std::thread::spawn(move || host.serve_connection(host_end));
            Ok(plugin_end)
        }
    };
    let can = Capabilities {
        voice_realtime: true,
        actions: vec![ActionName::VoiceEndCall.as_str().into()],
        ..Capabilities::default()
    };
    let plugin = SenseClient::start(
        ClientConfig::new("voice", &token, can),
        Arc::new(connector),
        phone.clone(),
        Arc::new(NullSink),
    );
    if !plugin.wait_connected(Duration::from_secs(20)) {
        return Err("the stand-in phone never connected".into());
    }
    let heard = InboundParams {
        idempotency_key: KEY.into(),
        transport: "voice_pstn".into(),
        conversation_id: "CA1".into(),
        thread_id: None,
        sender_external_id: CALLER.into(),
        sent_at: 1,
        content_blocks: vec![SenseBlock::Text {
            text: moment.heard.into(),
        }],
        attachments: vec![],
        transport_meta: json!({"admitted": true, "call_id": "CA1", "item_id": "item-1"}),
    };
    let sent = plugin.send_inbound(&heard).map_err(|e| format!("{e:?}"));
    let idle = sent.is_ok() && host.wait_idle(TURN);
    plugin.shutdown();
    sent?;
    if !idle {
        return Err(format!("the turn was still going after {TURN:?}"));
    }
    let seen = seen.lock().unwrap();
    if let Some(e) = seen.error.clone() {
        return Err(e);
    }
    let turn = host
        .store()
        .turn_attempt(&format!("voice:voice_pstn:{KEY}"));
    let turn = (turn.map_err(|e| e.to_string())?).ok_or("the turn left no record")?;
    let line = *phone.line.lock().unwrap();
    let said = std::mem::take(&mut *phone.said.lock().unwrap());
    let attempts = std::mem::take(&mut *phone.attempts.lock().unwrap());
    if line == Line::Open && said.is_empty() && seen.own.is_empty() && !moment.mute {
        return Err("the turn did nothing, so it may not have run".into());
    }
    println!(
        "Phone trace: {}",
        json!({"moment":moment.name,"forced_opening":seen.forced,"model_calls":seen.own,
            "handler_attempts":attempts,"line":line.says(),"said":said,"error":turn.last_error})
    );
    Ok(Played {
        line,
        said,
        forced: seen.forced.clone(),
        attempts,
        own: (seen.own.chunk_by(|a, b| a == b))
            .map(|run| match run.len() {
                1 => run[0].clone(),
                n => format!("{} x{n}", run[0]),
            })
            .collect(),
        failed: turn.last_error,
    })
}

fn main() -> ExitCode {
    moments::run("on_a_call", || {
        let flags = flags()?;
        let columns = [
            "the line",
            "wanted",
            "said aloud",
            "the model's own calls",
            "forced opening calls",
            "actual phone handler attempts",
        ];
        let mut table = Table::new("On a phone call", &columns, &flags)?;
        if table.stand_ins() {
            for rejected in [true, false] {
                let moment = Moment {
                    name: if rejected {
                        "rejected hang-up"
                    } else {
                        "reaction failed, goodbye continues"
                    },
                    heard: MOMENTS[0].heard,
                    wanted: if rejected {
                        Line::Open
                    } else {
                        Line::AfterLastWords
                    },
                    mute: false,
                };
                table.round(moment.name, "scripted dispatch control", &|| {
                    let mut input = json!({"reason":"goodbye","hang_up":"Bye, Sam!"});
                    if rejected {
                        input["unexpected"] = json!(true);
                    } else {
                        input["react"] = json!("heart");
                    }
                    let then = Box::new(PhoneControl {
                        input,
                        step: AtomicUsize::new(0),
                    });
                    let played = play(&moment, "synthetic", "scripted dispatch control", then)?;
                    let correct = if rejected {
                        played.attempts.is_empty()
                            && played.said.is_empty()
                            && played.own.len() == 2
                    } else {
                        played.attempts.len() == 1
                            && played.attempts[0]["input"]["action"] == ActionName::VoiceEndCall.as_str()
                            && played.said == ["Bye, Sam!"]
                    };
                    if played.line != moment.wanted || !correct {
                        return Err("phone dispatch control did not match actual handler attempts/words/line".into());
                    }
                    Ok(played.round(&moment))
                });
            }
        }
        for moment in &MOMENTS {
            if table.stand_ins() {
                let expected = match (moment.wanted, flags.insists) {
                    (Line::Open, 1) => Line::WithoutAWord,
                    (wanted, _) => wanted,
                };
                let model = "stand-in that fills every field";
                let line = Mutex::new(expected);
                table.round(moment.name, model, &|| {
                    let (wanted, mute) = (moment.wanted, moment.mute);
                    let then = Box::new(FillsEveryField { wanted, mute });
                    let played = play(moment, "synthetic", model, then)?;
                    *line.lock().unwrap() = played.line;
                    Ok(played.round(moment))
                });
                let line = line.into_inner().unwrap();
                if line != expected {
                    table.wrong(format!(
                        "{}: the line is {}, not {}",
                        moment.name,
                        line.says(),
                        expected.says()
                    ));
                }
            }
            table.live(moment.name, &|provider, model, then| {
                play(moment, provider, model, then).map(|played| played.round(moment))
            });
        }
        Ok(table)
    })
}
