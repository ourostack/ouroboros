//! Serves an agent's own tools over MCP on stdin and stdout, for a caller that stands in for its
//! model. AX Feel (ourostack/ouro-ui) uses it to have real agents do real jobs with them.
//!
//! Each call runs inside a real turn of a real daemon, as that turn's model would make it, so it
//! meets the same checks and gets the same words back. Two differences: `rest` ends its turn, so
//! its answer is made here, and the subagent tools aren't served, because a subagent would run on
//! this caller too and take its calls. Point it only at a made-up agent: the tools are real, the
//! shell included.
//!
//! ```text
//! cargo run -p ouro-daemon --example serve_tools -- <bundle folder>
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_core::{
    CancelToken, ContentBlock, ModelError, ModelEvent, ModelExecutor, ModelRequest, ModelStream,
    StopReason, ToolDescriptor, Trust,
};
use ouro_daemon::{Daemon, TurnRequest};
use ouro_mcp::{CallContext, McpServer, ServerBackend, ToolCallResult, ToolSpec, serve_stdio};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

struct Call {
    name: String,
    input: Value,
    reply: Sender<ToolCallResult>,
}

/// Stands in for the turn's model: makes the caller's calls and hands each answer back.
struct Caller {
    calls: Mutex<Receiver<Call>>,
    /// The call the turn is working on: its id, and who waits for it.
    waiting: Mutex<Option<(String, Sender<ToolCallResult>)>>,
    tools: Sender<Vec<ToolDescriptor>>,
    made: Mutex<usize>,
}

impl Caller {
    /// Answers the waiting caller, if there is one.
    fn settle(&self, answer: impl FnOnce(&str) -> ToolCallResult) {
        if let Some((id, reply)) = self.waiting.lock().unwrap().take() {
            let _ = reply.send(answer(&id));
        }
    }
}

fn result_of(request: &ModelRequest, id: &str) -> Option<ToolCallResult> {
    (request.messages.iter().rev())
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } if tool_use_id == id => Some(if *is_error {
                ToolCallResult::error(content.clone())
            } else {
                ToolCallResult::text(content.clone())
            }),
            _ => None,
        })
}

impl ModelExecutor for Caller {
    fn complete(&self, request: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
        let _ = self.tools.send(request.tools.clone());
        self.settle(|id| {
            result_of(request, id)
                .unwrap_or_else(|| ToolCallResult::error("The turn gave this call no result."))
        });
        let events = match self.calls.lock().unwrap().recv() {
            Ok(call) => {
                let mut made = self.made.lock().unwrap();
                *made += 1;
                let id = format!("call-{made}");
                *self.waiting.lock().unwrap() = Some((id.clone(), call.reply));
                vec![
                    ModelEvent::Block(ContentBlock::tool_use(id, call.name, call.input)),
                    ModelEvent::Stop(StopReason::ToolUse),
                ]
            }
            Err(_) => vec![
                ModelEvent::TextDelta("That's done.".into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ],
        };
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

struct Tools {
    list: Vec<ToolDescriptor>,
    calls: Mutex<Sender<Call>>,
}

impl ServerBackend for Tools {
    fn server_info(&self) -> (String, String) {
        ("ouro-v2".into(), env!("CARGO_PKG_VERSION").into())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        (self.list.iter())
            .filter(|tool| !tool.name.starts_with("subagent_"))
            .map(|tool| ToolSpec::new(&tool.name, &tool.description, tool.input_schema.clone()))
            .collect()
    }

    fn call_tool(&self, name: &str, arguments: Value, _: &CallContext) -> ToolCallResult {
        let (reply, answer) = channel();
        let call = Call {
            name: name.into(),
            input: arguments,
            reply,
        };
        let sent = self.calls.lock().unwrap().send(call);
        match sent.map(|()| answer.recv()) {
            Ok(Ok(answer)) => answer,
            _ => ToolCallResult::error("The daemon has stopped."),
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).expect("give a bundle folder"));
    let daemon = Arc::new(Daemon::open(&root).expect("the agent opens"));
    let (calls, from_caller) = channel();
    let (tools, listed) = channel();
    let caller = Arc::new(Caller {
        calls: Mutex::new(from_caller),
        waiting: Mutex::new(None),
        tools,
        made: Mutex::new(0),
    });
    std::thread::spawn(move || {
        // A turn can end while the caller still has calls to make, such as at an approval.
        for turn in 1.. {
            let mut request = TurnRequest::new("cli:trial", "Do what you were asked.");
            request.trust = Trust::Family;
            request.inbound_key = Some(format!("turn-{turn}"));
            let ended = daemon.run_turn_arc(&request, caller.clone());
            let why = match &ended {
                Ok(report) => format!("The turn ended {}. {}", report.status, report.text),
                Err(error) => format!("The turn failed: {error}"),
            };
            caller.settle(
                |_| match ended.as_ref().ok().and_then(|report| report.rest.as_ref()) {
                    Some(rest) => ToolCallResult::text(format!("rested: {}", rest.reason)),
                    None => ToolCallResult::error(why.clone()),
                },
            );
            if ended.is_err() {
                eprintln!("{why}");
                return;
            }
        }
    });
    let list = listed.recv().expect("the first turn starts");
    let server = McpServer::new(Arc::new(Tools {
        list,
        calls: Mutex::new(calls),
    }));
    serve_stdio(&server, std::io::stdin(), std::io::stdout()).expect("stdin and stdout work");
}
