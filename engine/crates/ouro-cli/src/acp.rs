//! `acp-serve`'s agent: each ACP prompt runs as a streamed daemon turn that `session/cancel`
//! can stop.
//!
//! - Text streams as `agent_message_chunk`s while the model writes. When the turn ends, only
//!   text the client has not been sent yet is added.
//! - `session/cancel` stops the running turn, model and tools, through the turn's cancel token,
//!   and no more text is sent for it.
//! - A tool call that needs approval appears as an ACP tool call with the tool's input, then
//!   the permission request. Allowing it moves the call to in progress, then completed;
//!   rejecting it marks it failed ("Not approved"), and the agent carries on without it. An
//!   approval left unanswered because the client cancelled is declined, without running
//!   anything, before the session's next prompt, so the conversation can go on.
//! - The stop reason says `refusal` only for a turn that failed before the daemon saved any of
//!   it, because ACP defines `refusal` as a prompt left out of the conversation from then on.
//!   A turn that fails after finishing a step keeps its prompt, so it ends with `end_turn`.
//!
//! Turns run unjournaled, like sense turns: the inbound journal deduplicates redelivered
//! messages, which ACP over stdio never sends, and its turns cannot be cancelled.

use ouro_core::policy::ApprovalAnswer;
use ouro_core::{CancelToken, ModelExecutor, Trust};
use ouro_daemon::{Daemon, TurnReport, TurnRequest};
use ouro_mcp::{
    AcpStopReason, AgentDriver, ApprovalRequest, DriverEvent, DriverOutcome, ToolStatus, serve_acp,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

/// The transport the turn is rendered as coming from.
const TRANSPORT: &str = "acp";

pub struct AcpDriver {
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
    /// Approvals the client is being asked about, by checkpoint id.
    asked: Mutex<HashMap<String, Asked>>,
}

/// An approval put to the client. The digest stays here so the permission request can show
/// the tool's input instead of approval bookkeeping.
struct Asked {
    session_id: String,
    digest: String,
}

impl AcpDriver {
    pub fn new(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        lane: LaneName,
        trust: Trust,
    ) -> Self {
        Self {
            daemon,
            model,
            lane,
            trust,
            asked: Mutex::new(HashMap::new()),
        }
    }

    /// The daemon session an ACP session's turns run in.
    fn session(session_id: &str) -> String {
        format!("{TRANSPORT}:{session_id}")
    }

    fn request(&self, session_id: &str, message: &str) -> TurnRequest {
        let mut req = TurnRequest::new(&Self::session(session_id), message);
        req.lane = self.lane;
        req.trust = self.trust;
        req.transport = Some(TRANSPORT.into());
        req
    }

    /// What the daemon has saved for the session: its message count and last message. A turn
    /// changes it as soon as it saves a finished step.
    fn saved(&self, session_id: &str) -> Value {
        self.daemon
            .read_conversation(&Self::session(session_id))
            .map(|c| {
                json!([
                    c["message_count"],
                    c["messages"].as_array().and_then(|m| m.last())
                ])
            })
            .unwrap_or(Value::Null)
    }

    /// Ends a prompt from the daemon's report. `streamed` is the text the client already has.
    fn finish(
        &self,
        session_id: &str,
        report: TurnReport,
        streamed: &str,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        if cancel.is_cancelled() {
            return DriverOutcome::done(AcpStopReason::Cancelled);
        }
        if let Some(approval) = report.approval {
            return self.ask(session_id, &approval, emit);
        }
        let text = match report.status.as_str() {
            "budget_exceeded" => "Stopped: this turn reached its token budget.".to_string(),
            "timed_out" => "Stopped: this turn ran out of time.".to_string(),
            _ => report.text,
        };
        if let Some(rest) = unseen(streamed, &text) {
            emit(DriverEvent::Text(rest));
        }
        DriverOutcome::done(stop_for(&report.status))
    }

    /// Shows the tool call waiting on `approval`, then hands the question to the client.
    fn ask(
        &self,
        session_id: &str,
        approval: &Value,
        emit: &mut dyn FnMut(DriverEvent),
    ) -> DriverOutcome {
        let text = |key: &str| approval[key].as_str().unwrap_or_default().to_string();
        let id = text("checkpoint_id");
        let tool = text("tool");
        let title = if tool.is_empty() {
            "Approve this action".to_string()
        } else {
            tool.clone()
        };
        let input = approval
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                id.clone(),
                Asked {
                    session_id: session_id.into(),
                    digest: text("digest"),
                },
            );
        emit(DriverEvent::ToolCall {
            id: id.clone(),
            title: title.clone(),
            kind: kind_for(&tool).into(),
            raw_input: Some(input.clone()),
        });
        DriverOutcome {
            stop: AcpStopReason::EndTurn,
            approval: Some(ApprovalRequest {
                id,
                title,
                detail: input,
            }),
        }
    }

    /// Declines the approvals put to this session's client that it never answered, because
    /// it cancelled while asked. The cancelled token records each call as skipped and ends
    /// there, so nothing runs and the daemon's history pairs every tool call with a result.
    fn decline_unanswered(&self, session_id: &str) {
        let unanswered: Vec<(String, String)> = {
            let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
            let ids: Vec<String> = asked
                .iter()
                .filter(|(_, a)| a.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| asked.remove(&id).map(|a| (id, a.digest)))
                .collect()
        };
        let stopped = CancelToken::new();
        stopped.cancel();
        for (checkpoint_id, digest) in unanswered {
            let answer = ApprovalAnswer {
                checkpoint_id,
                digest,
                approved: false,
                actor_trust: self.trust,
            };
            // A checkpoint that expired or was answered elsewhere has nothing left to close.
            let _ = self.daemon.resume_with_cancel_arc(
                &self.request(session_id, ""),
                &answer,
                Arc::clone(&self.model),
                stopped.clone(),
            );
        }
    }
}

impl AgentDriver for AcpDriver {
    fn prompt(
        &self,
        session_id: &str,
        text: &str,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        if cancel.is_cancelled() {
            return DriverOutcome::done(AcpStopReason::Cancelled);
        }
        self.decline_unanswered(session_id);
        let before = self.saved(session_id);
        let req = self.request(session_id, text);
        let mut streamed = String::new();
        let report = self.daemon.run_turn_unjournaled_arc_streaming(
            &req,
            Arc::clone(&self.model),
            cancel.clone(),
            &mut |delta: &str| {
                if !cancel.is_cancelled() && !delta.is_empty() {
                    streamed.push_str(delta);
                    emit(DriverEvent::Text(delta.to_string()));
                }
            },
        );
        match report {
            Ok(report) => self.finish(session_id, report, &streamed, emit, cancel),
            // A model stopped by the cancel fails the turn; the client asked for that.
            Err(_) if cancel.is_cancelled() => DriverOutcome::done(AcpStopReason::Cancelled),
            Err(e) => {
                let lead = if streamed.is_empty() { "" } else { "\n\n" };
                // Nothing saved means the prompt is not part of the conversation any more:
                // what `refusal` tells the client. The steps a turn finished are kept with it.
                if self.saved(session_id) == before {
                    emit(DriverEvent::Text(format!(
                        "{lead}The turn could not run: {e}"
                    )));
                    DriverOutcome::done(AcpStopReason::Refusal)
                } else {
                    emit(DriverEvent::Text(format!(
                        "{lead}The turn stopped partway: {e}"
                    )));
                    DriverOutcome::done(AcpStopReason::EndTurn)
                }
            }
        }
    }

    fn answer_approval(
        &self,
        session_id: &str,
        approval: &ApprovalRequest,
        allowed: bool,
        emit: &mut dyn FnMut(DriverEvent),
        cancel: &CancelToken,
    ) -> DriverOutcome {
        let digest = self
            .asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&approval.id)
            .map(|a| a.digest)
            .unwrap_or_default();
        let update = |status, content: Option<&str>| DriverEvent::ToolCallUpdate {
            id: approval.id.clone(),
            status,
            content: content.map(String::from),
        };
        emit(if allowed {
            update(ToolStatus::InProgress, None)
        } else {
            update(ToolStatus::Failed, Some("Not approved"))
        });
        let answer = ApprovalAnswer {
            checkpoint_id: approval.id.clone(),
            digest,
            approved: allowed,
            actor_trust: self.trust,
        };
        let req = self.request(session_id, "");
        match self.daemon.resume_with_cancel_arc(
            &req,
            &answer,
            Arc::clone(&self.model),
            cancel.clone(),
        ) {
            Ok(report) => {
                if allowed && !cancel.is_cancelled() && report.status != "cancelled" {
                    emit(update(ToolStatus::Completed, None));
                }
                self.finish(session_id, report, "", emit, cancel)
            }
            Err(_) if cancel.is_cancelled() => DriverOutcome::done(AcpStopReason::Cancelled),
            // The prompt that led here is already in the daemon's history, so this is not a
            // `refusal`: the turn ends with the reason it stopped.
            Err(e) => {
                let why = format!("The turn could not continue: {e}");
                if allowed {
                    emit(update(ToolStatus::Failed, Some(&why)));
                }
                emit(DriverEvent::Text(why));
                DriverOutcome::done(AcpStopReason::EndTurn)
            }
        }
    }
}

/// The ACP stop reason for a daemon turn status. A turn the daemon finished and kept in its
/// history never maps to `refusal`.
fn stop_for(status: &str) -> AcpStopReason {
    match status {
        "cancelled" => AcpStopReason::Cancelled,
        "completed_truncated" | "budget_exceeded" => AcpStopReason::MaxTokens,
        _ => AcpStopReason::EndTurn,
    }
}

/// The part of the turn's final `text` the client has not been sent, given the `streamed`
/// text. The final text is usually the last of what streamed, the reply after any narration
/// between tool calls, so most turns add nothing.
fn unseen(streamed: &str, text: &str) -> Option<String> {
    let final_text = text.trim();
    if final_text.is_empty() {
        return None;
    }
    if streamed.trim().is_empty() {
        return Some(text.to_string());
    }
    if streamed.trim_end().ends_with(final_text) {
        return None;
    }
    if let Some(rest) = text.strip_prefix(streamed) {
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    Some(format!("\n\n{final_text}"))
}

/// The ACP tool kind clients pick an icon by, from words in the tool's name; `other` when
/// no word says.
fn kind_for(tool: &str) -> &'static str {
    tool.split(|c: char| !c.is_ascii_alphanumeric())
        .find_map(|word| match word.to_ascii_lowercase().as_str() {
            "read" | "get" | "list" | "view" => Some("read"),
            "write" | "edit" | "update" | "patch" | "create" | "append" | "set" => Some("edit"),
            "delete" | "remove" => Some("delete"),
            "move" | "rename" => Some("move"),
            "search" | "find" | "grep" | "query" => Some("search"),
            "shell" | "exec" | "execute" | "run" | "bash" | "command" => Some("execute"),
            "fetch" | "http" | "download" | "browse" => Some("fetch"),
            _ => None,
        })
        .unwrap_or("other")
}

/// Serves ACP on `reader`/`writer` until the client closes its end.
pub fn serve(
    driver: &AcpDriver,
    reader: &mut dyn Read,
    writer: Box<dyn Write + Send>,
) -> std::io::Result<()> {
    serve_acp(reader, writer, driver)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ouro_core::{
        ContentBlock, Effect, ModelError, ModelEvent, ModelRequest, ModelStream, StopReason,
        ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Usage,
    };
    use ouro_daemon::SyntheticModel;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn bundle(dir: &Path) -> PathBuf {
        let root = dir.join("acp-agent.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "acp-agent",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
        root
    }

    /// `wire_money` needs approval; it counts how often it really ran. `read_balance` needs none.
    struct Wire(Arc<AtomicUsize>);

    impl ToolExecutor for Wire {
        fn descriptors(&self) -> Vec<ToolDescriptor> {
            vec![
                ToolDescriptor::new("wire_money", "Send money.", json!({"type": "object"}))
                    .with_effect(Effect::Consequential, true),
                ToolDescriptor::new(
                    "read_balance",
                    "Read the balance.",
                    json!({"type": "object"}),
                ),
            ]
        }

        fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolOutcome {
            if call.name != "wire_money" {
                return ToolOutcome::ok("42");
            }
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOutcome::ok("sent")
        }
    }

    /// Replies "Hel", "lo ", "there." in pieces. Told to `wait`, it writes "Working on it" and
    /// then waits until the turn is cancelled. Told to `fail`, it rejects the request. Told to
    /// `look`, it calls `read_balance`, then finds the provider down.
    struct Pieces;

    impl ModelExecutor for Pieces {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let last = request.messages.last();
            if last.is_some_and(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            }) {
                return Err(ModelError::Unavailable("synthetic outage".into()));
            }
            // What the editor typed: the harness's `<turn_context>` evidence leads the turn.
            let user = last
                .map(|m| {
                    let text = m.text();
                    let evidence = ouro_mind::prompt::turn_context_of(m).unwrap_or_default();
                    text.strip_prefix(evidence)
                        .map(str::to_string)
                        .unwrap_or(text)
                })
                .unwrap_or_default();
            if user.starts_with("fail") {
                return Err(ModelError::Invalid("synthetic bad request".into()));
            }
            if user.starts_with("look") {
                let call = ContentBlock::ToolUse {
                    id: "look-1".into(),
                    name: "read_balance".into(),
                    input: json!({}),
                };
                return Ok(Box::new(
                    [
                        Ok(ModelEvent::Block(call)),
                        Ok(ModelEvent::Usage(Usage::default())),
                        Ok(ModelEvent::Stop(StopReason::ToolUse)),
                    ]
                    .into_iter(),
                ));
            }
            let text = |t: &str| Ok(ModelEvent::TextDelta(t.into()));
            if !user.starts_with("wait") {
                let end = [
                    Ok(ModelEvent::Usage(Usage::default())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ];
                let pieces = [text("Hel"), text("lo "), text("there.")];
                return Ok(Box::new(pieces.into_iter().chain(end)));
            }
            let cancel = cancel.clone();
            let wait = std::iter::once_with(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !cancel.is_cancelled() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(ModelError::Cancelled)
            });
            Ok(Box::new(std::iter::once(text("Working on it")).chain(wait)))
        }
    }

    /// The synthetic model, refusing a conversation in which a tool call has no result, as
    /// real providers do.
    struct Strict;

    impl ModelExecutor for Strict {
        fn complete(
            &self,
            request: &ModelRequest,
            cancel: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let blocks = || request.messages.iter().flat_map(|m| &m.content);
            let answered = |id: &str| {
                blocks().any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id))
            };
            for block in blocks() {
                if let ContentBlock::ToolUse { id, .. } = block
                    && !answered(id)
                {
                    return Err(ModelError::Invalid(format!("tool call {id} has no result")));
                }
            }
            SyntheticModel.complete(request, cancel)
        }
    }

    struct Editor {
        stream: TcpStream,
        lines: BufReader<TcpStream>,
        next_id: u64,
        session: String,
    }

    impl Editor {
        fn send(&mut self, v: Value) {
            let mut line = v.to_string();
            line.push('\n');
            self.stream.write_all(line.as_bytes()).unwrap();
        }

        fn recv(&mut self) -> Value {
            let mut line = String::new();
            self.lines.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        }

        fn request(&mut self, method: &str, params: Value) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            id
        }

        /// Reads until the reply to `id`; returns it and the updates sent before it.
        fn until(&mut self, id: u64) -> (Value, Vec<Value>) {
            let mut updates = Vec::new();
            loop {
                let v = self.recv();
                if v["id"] == json!(id) && v.get("method").is_none() {
                    return (v, updates);
                }
                updates.push(v);
            }
        }

        fn prompt(&mut self, text: &str) -> u64 {
            let session = self.session.clone();
            self.request(
                "session/prompt",
                json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
            )
        }

        /// Reads until the permission request, answers it, and returns the updates before it.
        fn answer_permission(&mut self, option: &str) -> (Value, Vec<Value>) {
            let mut updates = Vec::new();
            loop {
                let v = self.recv();
                if v["method"] == "session/request_permission" {
                    self.send(json!({"jsonrpc": "2.0", "id": v["id"],
                        "result": {"outcome": {"outcome": "selected", "optionId": option}}}));
                    return (v, updates);
                }
                updates.push(v);
            }
        }
    }

    fn texts(updates: &[Value]) -> Vec<String> {
        updates
            .iter()
            .filter(|u| u["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
            .map(|u| {
                u["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    fn tool_updates(updates: &[Value]) -> Vec<Value> {
        updates
            .iter()
            .map(|u| u["params"]["update"].clone())
            .filter(|u| {
                u["sessionUpdate"] == "tool_call" || u["sessionUpdate"] == "tool_call_update"
            })
            .collect()
    }

    fn with_editor<T>(
        daemon: Arc<Daemon>,
        model: Arc<dyn ModelExecutor>,
        f: impl FnOnce(&mut Editor) -> T,
    ) -> T {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let driver = AcpDriver::new(daemon, model, LaneName::Outward, Trust::Family);
        std::thread::scope(|s| {
            s.spawn(|| {
                let (conn, _) = listener.accept().unwrap();
                let mut reader = conn.try_clone().unwrap();
                serve(&driver, &mut reader, Box::new(conn)).unwrap();
            });
            let stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut editor = Editor {
                lines: BufReader::new(stream.try_clone().unwrap()),
                stream,
                next_id: 1,
                session: String::new(),
            };
            let id = editor.request("initialize", json!({"protocolVersion": 1}));
            editor.until(id);
            let id = editor.request("session/new", json!({"cwd": "/work", "mcpServers": []}));
            editor.session = editor.until(id).0["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_string();
            let out = f(&mut editor);
            editor.stream.shutdown(std::net::Shutdown::Both).unwrap();
            out
        })
    }

    #[test]
    fn text_streams_in_pieces_and_is_not_repeated_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(bundle(dir.path())).unwrap();
        with_editor(Arc::new(daemon), Arc::new(Pieces), |editor| {
            let id = editor.prompt("hi");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            assert_eq!(texts(&updates), ["Hel", "lo ", "there."]);
        });
    }

    #[test]
    fn cancel_stops_the_running_turn_and_answers_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::open(bundle(dir.path())).unwrap();
        with_editor(Arc::new(daemon), Arc::new(Pieces), |editor| {
            let id = editor.prompt("wait for a long job");
            let first = editor.recv();
            assert_eq!(
                first["params"]["update"]["content"]["text"],
                "Working on it"
            );
            let asked = Instant::now();
            let session = editor.session.clone();
            editor.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}}));
            let (done, after) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
            assert!(
                asked.elapsed() < Duration::from_secs(5),
                "the model was stopped"
            );
            assert!(
                texts(&after).is_empty(),
                "nothing is sent after the cancel: {after:?}"
            );

            // The session takes the next prompt as usual.
            let id = editor.prompt("hi again");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            assert_eq!(texts(&updates).concat(), "Hello there.");
        });
    }

    #[test]
    fn an_approval_shows_the_tool_call_and_runs_it_only_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::open(bundle(dir.path()))
            .unwrap()
            .with_tools(Box::new(Wire(Arc::clone(&ran))));
        with_editor(Arc::new(daemon), Arc::new(Strict), |editor| {
            let id = editor.prompt(r#"/tool wire_money {"amount":5}"#);
            let (asked, before) = editor.answer_permission("allow_once");
            let calls = tool_updates(&before);
            assert_eq!(calls.len(), 1, "{calls:?}");
            let call = &calls[0];
            assert_eq!(call["sessionUpdate"], "tool_call");
            assert_eq!(call["title"], "wire_money");
            assert_eq!(call["status"], "pending");
            assert_eq!(call["rawInput"], json!({"amount": 5}));
            let call_id = call["toolCallId"].clone();
            assert_eq!(asked["params"]["toolCall"]["toolCallId"], call_id);
            assert_eq!(
                asked["params"]["toolCall"]["rawInput"],
                json!({"amount": 5})
            );

            let (done, after) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            let statuses: Vec<_> = tool_updates(&after)
                .iter()
                .map(|u| (u["toolCallId"].clone(), u["status"].clone()))
                .collect();
            assert_eq!(
                statuses,
                [
                    (call_id.clone(), json!("in_progress")),
                    (call_id.clone(), json!("completed"))
                ]
            );
            assert_eq!(texts(&after), ["synthetic: tool result: sent"]);
            assert_eq!(ran.load(Ordering::SeqCst), 1);

            let id = editor.prompt(r#"/tool wire_money {"amount":7}"#);
            let (_, before) = editor.answer_permission("reject_once");
            let call_id = tool_updates(&before)[0]["toolCallId"].clone();
            let (done, after) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            let rejected = &tool_updates(&after)[0];
            assert_eq!(rejected["toolCallId"], call_id);
            assert_eq!(rejected["status"], "failed");
            assert_eq!(rejected["content"][0]["content"]["text"], "Not approved");
            assert_eq!(ran.load(Ordering::SeqCst), 1, "a rejected tool never runs");
        });
    }

    #[test]
    fn a_cancel_during_the_permission_request_leaves_the_session_usable() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let daemon = Arc::new(
            Daemon::open(bundle(dir.path()))
                .unwrap()
                .with_tools(Box::new(Wire(Arc::clone(&ran)))),
        );
        let pending = |daemon: &Daemon| {
            daemon.approvals_snapshot().unwrap()["approvals"]
                .as_array()
                .unwrap()
                .len()
        };
        with_editor(Arc::clone(&daemon), Arc::new(Strict), |editor| {
            let id = editor.prompt(r#"/tool wire_money {"amount":5}"#);
            while editor.recv()["method"] != "session/request_permission" {}
            let session = editor.session.clone();
            editor.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}}));
            let (done, _) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
            assert_eq!(pending(&daemon), 1, "the client never answered");

            let id = editor.prompt("hi again");
            let (done, updates) = editor.until(id);
            assert_eq!(
                done["result"]["stopReason"], "end_turn",
                "{done} {updates:?}"
            );
            assert_eq!(texts(&updates).concat(), "synthetic reply: hi again");
            assert_eq!(pending(&daemon), 0, "the unanswered approval was declined");
            assert_eq!(
                ran.load(Ordering::SeqCst),
                0,
                "the cancelled tool never ran"
            );
        });
    }

    /// The messages the daemon saved for the editor's session.
    fn saved_messages(daemon: &Daemon, editor: &Editor) -> u64 {
        daemon
            .read_conversation(&AcpDriver::session(&editor.session))
            .unwrap()["message_count"]
            .as_u64()
            .unwrap()
    }

    #[test]
    fn a_turn_that_cannot_run_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(bundle(dir.path())).unwrap());
        with_editor(Arc::clone(&daemon), Arc::new(Pieces), |editor| {
            let id = editor.prompt("fail please");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "refusal", "{done}");
            let said = texts(&updates).concat();
            assert!(said.starts_with("The turn could not run: "), "{said}");
            assert!(said.contains("synthetic bad request"), "{said}");
            assert_eq!(saved_messages(&daemon, editor), 0, "nothing of it was kept");
        });
    }

    #[test]
    fn a_turn_that_fails_partway_keeps_its_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Arc::new(
            Daemon::open(bundle(dir.path()))
                .unwrap()
                .with_tools(Box::new(Wire(Arc::new(AtomicUsize::new(0))))),
        );
        with_editor(Arc::clone(&daemon), Arc::new(Pieces), |editor| {
            let id = editor.prompt("look up my balance");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            let said = texts(&updates).concat();
            assert!(said.starts_with("The turn stopped partway: "), "{said}");
            assert!(said.contains("synthetic outage"), "{said}");
            assert!(
                saved_messages(&daemon, editor) > 0,
                "the finished step was kept"
            );
        });
    }

    #[test]
    fn stop_reasons_keep_exchanges_the_daemon_kept() {
        assert_eq!(stop_for("completed"), AcpStopReason::EndTurn);
        assert_eq!(stop_for("cancelled"), AcpStopReason::Cancelled);
        assert_eq!(stop_for("completed_truncated"), AcpStopReason::MaxTokens);
        assert_eq!(stop_for("budget_exceeded"), AcpStopReason::MaxTokens);
        for kept in ["loop_broken", "timed_out", "awaiting_approval"] {
            assert_eq!(stop_for(kept), AcpStopReason::EndTurn, "{kept}");
        }
    }

    #[test]
    fn only_unseen_final_text_is_added() {
        assert_eq!(unseen("", "Hello"), Some("Hello".into()));
        assert_eq!(unseen("Checking. Hello", "Hello"), None);
        assert_eq!(unseen("Hello  \n", "Hello"), None);
        assert_eq!(unseen("Hel", "Hello"), Some("lo".into()));
        assert_eq!(unseen("Hello", "Hello"), None);
        assert_eq!(unseen("Draft", "Final"), Some("\n\nFinal".into()));
        assert_eq!(unseen("anything", "  "), None);
    }

    #[test]
    fn tool_kinds_come_from_words_in_the_name() {
        assert_eq!(kind_for("read_file"), "read");
        assert_eq!(kind_for("mcp__github__create_issue"), "edit");
        assert_eq!(kind_for("delete_account"), "delete");
        assert_eq!(kind_for("shell"), "execute");
        assert_eq!(kind_for("fetch_url"), "fetch");
        assert_eq!(kind_for("desk_search"), "search");
        assert_eq!(kind_for("wire_money"), "other");
        assert_eq!(kind_for(""), "other");
    }
}
