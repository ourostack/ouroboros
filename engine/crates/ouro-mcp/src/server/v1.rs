//! The v1 `ouro mcp-serve` tool surface, served by v2.
//!
//! Agents and their configs call an Ouroboros agent through these names (`send_message`,
//! `check_response`, `status` and the read tools), with v1's arguments and result meaning.
//! [`V1Backend`] adds them beside another backend's tools (the `ouro_*` tools of
//! [`super::OuroBackend`]) and leaves that backend's tools, resources and views as they are.
//! `send_message` runs a real turn through a [`V1Driver`], which reaches the agent's running
//! daemon; the read tools answer from the bundle. v1's other conversation
//! tools (`ask`, `delegate`, `request_decision`, `report_*`, ...) each ran the same turn with
//! a tag on the message, so they are not listed: say what you need in `send_message`.
//!
//! An error is v1's: `[code] what it means`, the detail when there is one, then `Fix: ...`.

use super::{
    AppView, CallContext, ChangeKind, PromptInfo, PromptOutput, ResourceContent, ResourceInfo,
    ResourceTemplateInfo, ServerBackend, Stage, ToolCallResult, ToolSpec,
};
use crate::util::lock;
use serde_json::{Value, json};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// Why a conversation turn did not come back with a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// No daemon answered, so nothing reached the agent. The detail says why.
    DaemonDown(String),
    /// The message went out and no reply came back: the turn may still be running and may
    /// already have acted.
    Unknown(String),
    /// The daemon answered with a failure.
    Failed(String),
}

/// A finished turn: how it ended and the agent's reply.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub status: String,
    pub text: String,
    /// A pending approval the caller must resolve in the agent's own approval surface.
    pub approval: Option<Value>,
}

/// A read tool's answer: the text agents read, and the same facts as data.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadReply {
    pub text: String,
    pub data: Value,
}

/// What the v1 tools need from the agent's runtime.
pub trait V1Driver: Send + Sync {
    /// A separate conversation and read cursor for each client of a shared HTTP listener.
    fn http_session(&self) -> Box<dyn V1Driver>;
    /// Runs one turn of this server's conversation with the agent and returns its reply.
    fn converse(&self, message: &str) -> Result<TurnResult, LinkError>;
    /// The agent's replies in this server's conversation that no call has returned yet; each
    /// comes back once.
    fn pending(&self) -> Result<Vec<String>, String>;
    /// Whether the daemon is up, which version runs and how busy it is. Never fails: a daemon
    /// that is down is reported as down.
    fn status(&self) -> ReadReply;
    /// Check whether this session's reply can be previewed after reading the summaries:
    /// the turn may have finished while the read was in progress.
    fn catchup(&self, can_preview_reply: &dyn Fn() -> bool) -> Result<ReadReply, String>;
    /// The agent's newest diary lines with task and session counts.
    fn context(&self) -> Result<ReadReply, String>;
    /// What the agent wrote down about `query`.
    fn search_facts(&self, query: &str) -> Result<ReadReply, String>;
    /// The agent's task files.
    fn tasks(&self) -> Result<ReadReply, String>;
}

/// Stdio already has a driver per process. HTTP shares a backend across connections,
/// but neither a conversation nor a missed response belongs to the listener.
#[derive(Default)]
pub(super) struct Session {
    http_driver: Option<OnceLock<Box<dyn V1Driver>>>,
    replies: Arc<Mutex<Replies>>,
}

#[derive(Default)]
struct Replies {
    sending: usize,
    // Only the latest answer can be a preview. Its delivery or recovery owns it
    // until it starts to go out, and again if that write fails.
    latest: Weak<String>,
    latest_going_out: bool,
    missed: Vec<Arc<String>>,
    announce: bool,
}

impl Session {
    pub(super) fn http() -> Self {
        Self {
            http_driver: Some(OnceLock::new()),
            ..Self::default()
        }
    }

    fn driver<'a>(&'a self, driver: &'a dyn V1Driver) -> &'a dyn V1Driver {
        match &self.http_driver {
            Some(slot) => slot.get_or_init(|| driver.http_session()).as_ref(),
            None => driver,
        }
    }

    // The driver's cursor has already advanced. Keep only answers the transport
    // couldn't return, and re-arm a notice if its own response is lost.
    fn track(&self, ctx: &CallContext, mut sending: bool, mut messages: Vec<Arc<String>>) {
        if sending && let Some(answer) = messages.last() {
            let mut replies = lock(&self.replies);
            replies.latest = Arc::downgrade(answer);
            replies.latest_going_out = false;
        }
        let replies = Arc::clone(&self.replies);
        ctx.delivery.on_stage(move |stage| {
            let mut replies = lock(&replies);
            // As it starts to go out, not once it has: a caller that has read it may ask again
            // before the write returns, and must not be told to keep waiting for it.
            if std::mem::take(&mut sending) {
                replies.sending -= 1;
            }
            // An older answer's write says nothing about the newest one.
            if let Some(latest) = replies.latest.upgrade()
                && messages.iter().any(|m| Arc::ptr_eq(m, &latest))
            {
                replies.latest_going_out = stage != Stage::Lost;
            }
            if stage == Stage::Lost {
                replies.missed.append(&mut messages);
                replies.announce = !replies.missed.is_empty();
            }
        });
    }

    fn collect(&self, ctx: &CallContext, driver: &dyn V1Driver) -> Result<ToolCallResult, String> {
        let mut replies = lock(&self.replies);
        // A turn can be on disk before converse returns it and advances the cursor.
        // Don't let a concurrent poll claim that answer as well.
        let pending = if replies.sending == 0 {
            driver.pending()?
        } else {
            Vec::new()
        };
        let mut messages = std::mem::take(&mut replies.missed);
        replies.announce = false;
        messages.extend(pending.into_iter().map(Arc::new));
        if messages.is_empty() {
            let text = if replies.sending == 0 {
                "no pending messages"
            } else {
                "No reply yet. Call check_response later. Don't resend the message."
            };
            return Ok(ToolCallResult::text(text).with_structured(json!({"messages": []})));
        }
        drop(replies);
        let text: Vec<_> = messages.iter().map(|m| m.as_str()).collect();
        let result = ToolCallResult::text(text.join("\n\n---\n\n"))
            .with_structured(json!({"messages": text}));
        self.track(ctx, false, messages);
        Ok(result)
    }
}

/// The `[code]` errors of `send_message`, which runs a full agent turn.
fn turn_card(code: &str, agent: &str) -> (String, String) {
    match code {
        "missing" => (
            "message is empty or missing, so no turn ran.".into(),
            "Call send_message again with message set to what you want to say.".into(),
        ),
        "daemon-not-running" => (
            "The Ouro daemon isn't running, so the agent never got this.".into(),
            format!(
                "Start it with `ouro-v2 up --agent {}` (or restart the service that runs it), then \
                 call send_message again.",
                ouro_core::ouro_cli::shell_word(agent)
            ),
        ),
        "turn-timed-out" => (
            "The agent's turn ran past its time limit or the daemon dropped the reply; it may \
             still be running and may already have acted."
                .into(),
            "Don't call send_message again with the same request; call check_response for \
             the reply, or send_message to ask whether it finished, since this session keeps \
             its turns."
                .into(),
        ),
        _ => (
            "The agent's turn failed; the line below is the reason.".into(),
            format!(
                "If the reason names a provider, credential or vault, the agent's human must \
                 fix it (`ouro-v2 doctor --agent {}` shows what is wrong); otherwise call \
                 send_message again once.",
                ouro_core::ouro_cli::shell_word(agent)
            ),
        ),
    }
}

fn card_error(code: &str, means: &str, detail: Option<&str>, fix: &str) -> ToolCallResult {
    let mut lines = vec![format!("[{code}] {means}")];
    if let Some(d) = detail.map(str::trim).filter(|d| !d.is_empty()) {
        lines.push(d.to_string());
    }
    lines.push(format!("Fix: {fix}"));
    ToolCallResult::error(lines.join("\n")).with_structured(json!({
        "code": code,
        "means": means,
        "detail": detail,
        "fix": fix,
    }))
}

fn unreadable(tool: &str, what: &str, detail: &str, agent: &str) -> ToolCallResult {
    card_error(
        "agent-unreadable",
        &format!("{tool} couldn't read the agent's {what}; the line below says why."),
        Some(detail),
        &format!(
            "The bundle for this server's --agent may be missing or unreadable: run \
             `ouro-v2 status --agent {}` and check ~/AgentBundles/{agent}.ouro; if it's \
             missing, the MCP config names the wrong agent.",
            ouro_core::ouro_cli::shell_word(agent)
        ),
    )
}

fn text_arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Serves the v1 tool names beside `inner`'s own tools.
pub struct V1Backend<B: ServerBackend, D: V1Driver> {
    inner: B,
    driver: D,
    agent: String,
}

impl<B: ServerBackend, D: V1Driver> V1Backend<B, D> {
    /// `agent` names the agent in fixes, such as `ouro-v2 up --bundle <bundle>`.
    pub fn new(inner: B, driver: D, agent: &str) -> Self {
        Self {
            inner,
            driver,
            agent: agent.to_string(),
        }
    }

    fn send_message(
        &self,
        args: &Value,
        driver: &dyn V1Driver,
        recover: &mut Vec<Arc<String>>,
    ) -> ToolCallResult {
        let card = |code: &str| turn_card(code, &self.agent);
        let message = text_arg(args, "message");
        if message.trim().is_empty() {
            let (means, fix) = card("missing");
            return card_error("missing-message", &means, None, &fix);
        }
        let (code, detail) = match driver.converse(message) {
            Ok(turn) => return turn_reply(turn, recover),
            Err(LinkError::DaemonDown(d)) => ("daemon-not-running", d),
            Err(LinkError::Unknown(d)) => ("turn-timed-out", d),
            Err(LinkError::Failed(d)) => ("turn-failed", d),
        };
        let (means, fix) = card(code);
        card_error(code, &means, Some(&detail), &fix)
    }

    fn read(&self, tool: &str, what: &str, reply: Result<ReadReply, String>) -> ToolCallResult {
        match reply {
            Ok(r) => read_result(r),
            Err(detail) => unreadable(tool, what, &detail, &self.agent),
        }
    }
}

fn read_result(r: ReadReply) -> ToolCallResult {
    let data = if r.data.is_object() {
        r.data
    } else {
        json!({"value": r.data})
    };
    ToolCallResult::text(r.text).with_structured(data)
}

/// A finished turn as v1 answered it: the agent's reply text.
fn turn_reply(turn: TurnResult, recover: &mut Vec<Arc<String>>) -> ToolCallResult {
    if turn.status == "refused" {
        recover.push(Arc::new(turn.text.clone()));
        return ToolCallResult::text(turn.text.clone()).with_structured(json!({
            "status": "refused", "text": turn.text, "received": true, "retryable": false,
            "silent": false, "approval": null,
        }));
    }
    // A reply that is only the NO_REPLY marker (or nothing) is never handed back as the reply.
    let empty = ouro_core::is_silent_reply(&turn.text);
    let reply = if empty { "" } else { turn.text.as_str() };
    let silent = empty && turn.status != "in_progress" && turn.approval.is_none();
    let mut text = if silent {
        "(no reply: the agent chose not to answer this message)".to_string()
    } else if empty && turn.status == "in_progress" {
        "The agent is still working on this message from an earlier attempt; it will not run \
         twice. Call check_response for the reply."
            .to_string()
    } else {
        reply.to_string()
    };
    if turn.approval.is_some() {
        text.push_str(
            "\n\n[approval required: the agent paused for its human's approval; it continues \
             once they decide in its approval surface]",
        );
    }
    let text = text.trim_start().to_string();
    if !silent && turn.status != "in_progress" {
        recover.push(Arc::new(text.clone()));
    }
    ToolCallResult::text(text).with_structured(json!({
        "status": turn.status,
        "text": reply,
        "silent": silent,
        "approval": turn.approval,
    }))
}

/// `when` leads the description, so an agent choosing from the list reads it first.
fn spec(
    name: &str,
    when: &str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> ToolSpec {
    ToolSpec::new(
        name,
        &format!("{when} {description}"),
        json!({"type": "object", "properties": properties, "required": required}),
    )
}

fn read_annotations() -> Value {
    json!({"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false})
}

fn v1_tools() -> Vec<ToolSpec> {
    let none = || json!({});
    let text = |d: &str| json!({"type": "string", "description": d});
    vec![
        spec(
            "send_message",
            "Pick this for anything you want to say to the agent: a question, work to hand off, a decision you need, progress, a blocker or a finished job; say which it is in your words.",
            "Talk to the agent; its reply comes back here. If the call times out, call check_response in this session. Don't resend the message. Each call runs a full turn with its tools, and this session keeps earlier turns. For a person the agent talks with, say what they need and why, not words to pass on: the agent tells them in their chat, once, in its own voice. When you need the agent's human, put in it: the ask in one line, why only the human can do it, exact steps, any deadline and a dedupe key that stays the same for the same ask.",
            json!({"message": text("The message to send to the agent")}),
            &["message"],
        )
        .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true})),
        spec(
            "status",
            "Pick this first to see whether the agent and its daemon are up, which version runs, and how busy it is.",
            "Get the agent's current status including whether its daemon runs, active turns, pending approvals, running jobs and its senses.",
            none(),
            &[],
        )
        .with_annotations(read_annotations()),
        spec(
            "catchup",
            "Pick this to learn what the agent did lately: its five latest sessions and whether its background work is running, so you can pick up its thread.",
            "Get a summary of the agent's recent activity including recent sessions and what it has been working on.",
            none(),
            &[],
        )
        .with_annotations(read_annotations()),
        spec(
            "get_context",
            "Pick this to orient before working with the agent: its newest diary lines plus task and session counts, in one snapshot.",
            "Get the agent's current working context including Desk record summary, active tasks, and relevant state.",
            none(),
            &[],
        )
        .with_annotations(read_annotations()),
        spec(
            "search_facts",
            "Pick this to look up what the agent wrote down about a term; an empty result means nothing written, not that it doesn't know.",
            "Read-only fact search. Returns matching Desk record diary lines, newest first and dated, without running an agent turn or treating missing matches as absence of agent belief.",
            json!({"query": text("Search term to look for in agent facts")}),
            &["query"],
        )
        .with_annotations(read_annotations()),
        spec(
            "get_task",
            "Pick this to list the agent's task files by name, in-progress ones when there are any, to see what work it owns now.",
            "Get details about the agent's current task or list of active tasks.",
            none(),
            &[],
        )
        .with_annotations(read_annotations()),
        spec(
            "check_response",
            "Pick this to collect replies after send_message times out, when a reply is waiting or when the agent wrote unprompted; each comes back once.",
            "Check for pending messages from the agent in this session's conversation.",
            none(),
            &[],
        )
        .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false})),
    ]
}

impl<B: ServerBackend, D: V1Driver> ServerBackend for V1Backend<B, D> {
    fn server_info(&self) -> (String, String) {
        self.inner.server_info()
    }

    fn instructions(&self) -> Option<String> {
        let own = format!(
            "Talk to {agent} with send_message: it runs a turn in {agent}'s running daemon \
             and returns the reply. status says whether the daemon is up; check_response \
             collects later replies.",
            agent = self.agent
        );
        Some(match self.inner.instructions() {
            Some(inner) => format!("{own} {inner}"),
            None => own,
        })
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = v1_tools();
        tools.extend(self.inner.tools());
        tools
    }

    fn call_tool(&self, name: &str, args: Value, ctx: &CallContext) -> ToolCallResult {
        let session = ctx.session;
        let driver = session.driver(&self.driver);
        if name == "check_response" {
            return session.collect(ctx, driver).unwrap_or_else(|detail| card_error(
                "pending-unreadable",
                "The agent's conversation with this session couldn't be read; the line below says why.",
                Some(&detail),
                "Call check_response again in a moment; if it keeps failing, call status to check the agent's bundle.",
            ));
        }
        let mut recover = Vec::new();
        let mut result = match name {
            "send_message" => {
                lock(&session.replies).sending += 1;
                self.send_message(&args, driver, &mut recover)
            }
            "status" => read_result(driver.status()),
            "catchup" => self.read(
                "catchup",
                "sessions",
                driver.catchup(&|| {
                    let replies = lock(&session.replies);
                    replies.sending == 0
                        && (replies.latest_going_out || replies.latest.upgrade().is_none())
                }),
            ),
            "get_context" => self.read("get_context", "diary, tasks or sessions", driver.context()),
            "get_task" => self.read("get_task", "tasks folder", driver.tasks()),
            "search_facts" => {
                let query = text_arg(&args, "query");
                if query.trim().is_empty() {
                    card_error(
                        "missing-query",
                        "query is empty or missing, so nothing was searched.",
                        None,
                        "Call search_facts again with query set to a word or phrase to find.",
                    )
                } else {
                    self.read("search_facts", "diary", driver.search_facts(query))
                }
            }
            _ => self.inner.call_tool(name, args, ctx),
        };
        let announce = std::mem::take(&mut lock(&session.replies).announce);
        if announce {
            result.content.push(json!({
                "type": "text",
                "text": "A reply to an earlier message is ready. Call check_response to read it. Don't resend the message."
            }));
        }
        if announce || name == "send_message" {
            session.track(ctx, name == "send_message", recover);
        }
        result
    }

    fn resources(&self) -> Vec<ResourceInfo> {
        self.inner.resources()
    }

    fn read_resource(&self, uri: &str) -> Option<Vec<ResourceContent>> {
        self.inner.read_resource(uri)
    }

    fn resource_templates(&self) -> Vec<ResourceTemplateInfo> {
        self.inner.resource_templates()
    }

    fn prompts(&self) -> Vec<PromptInfo> {
        self.inner.prompts()
    }

    fn get_prompt(&self, name: &str, arguments: &Value) -> Option<PromptOutput> {
        self.inner.get_prompt(name, arguments)
    }

    fn views(&self) -> Vec<AppView> {
        self.inner.views()
    }

    fn take_changes(&self) -> Option<Receiver<ChangeKind>> {
        self.inner.take_changes()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::server::{Delivery, OuroBackend, TurnDriver};
    use crate::util::lock;
    use ouro_core::CancelToken;
    use std::collections::HashSet;
    use std::sync::Mutex;

    /// Plays back one scripted answer per call and records what each turn was sent.
    #[derive(Default)]
    struct Scripted {
        turns: Mutex<Vec<Result<TurnResult, LinkError>>>,
        sent: Mutex<Vec<String>>,
        pending: Mutex<Option<Result<Vec<String>, String>>>,
        unreadable: bool,
    }

    impl Scripted {
        fn answering(turn: Result<TurnResult, LinkError>) -> Self {
            Self {
                turns: Mutex::new(vec![turn]),
                ..Self::default()
            }
        }

        fn reply(&self) -> Result<ReadReply, String> {
            if self.unreadable {
                Err("no such directory".into())
            } else {
                Ok(ReadReply {
                    text: "read".into(),
                    data: json!({"ok": true}),
                })
            }
        }
    }

    impl V1Driver for Scripted {
        fn http_session(&self) -> Box<dyn V1Driver> {
            Box::new(Self::default())
        }
        fn converse(&self, message: &str) -> Result<TurnResult, LinkError> {
            lock(&self.sent).push(message.to_string());
            lock(&self.turns).remove(0)
        }
        fn pending(&self) -> Result<Vec<String>, String> {
            lock(&self.pending).take().unwrap_or(Ok(Vec::new()))
        }
        fn status(&self) -> ReadReply {
            ReadReply {
                text: "agent=keeper\tdaemon=running".into(),
                data: json!({"daemon": {"running": true}}),
            }
        }
        fn catchup(&self, can_preview_reply: &dyn Fn() -> bool) -> Result<ReadReply, String> {
            let mut reply = self.reply()?;
            reply.data["last_message"] = json!(if can_preview_reply() {
                "latest answer"
            } else {
                ""
            });
            Ok(reply)
        }
        fn context(&self) -> Result<ReadReply, String> {
            self.reply()
        }
        fn search_facts(&self, _query: &str) -> Result<ReadReply, String> {
            self.reply()
        }
        fn tasks(&self) -> Result<ReadReply, String> {
            self.reply()
        }
    }

    struct NoTurns;

    impl TurnDriver for NoTurns {
        fn status(&self) -> Value {
            json!({"ready": true})
        }
        fn search(&self, _query: &str) -> Value {
            json!({})
        }
        fn delegate(&self, _task: &str) -> Value {
            json!({})
        }
    }

    fn backend(driver: Scripted) -> V1Backend<OuroBackend<NoTurns>, Scripted> {
        V1Backend::new(OuroBackend::new(NoTurns), driver, "keeper")
    }

    fn call(b: &V1Backend<OuroBackend<NoTurns>, Scripted>, name: &str, args: Value) -> Value {
        request(b, &Session::default(), name, args, true)
    }

    fn request(
        b: &V1Backend<OuroBackend<NoTurns>, Scripted>,
        session: &Session,
        name: &str,
        args: Value,
        written: bool,
    ) -> Value {
        let delivery = Delivery::default();
        let ctx = CallContext {
            cancel: CancelToken::default(),
            session,
            delivery: &delivery,
        };
        let result = b.call_tool(name, args, &ctx).to_json();
        delivery.finish(written);
        result
    }

    fn text(result: &Value) -> String {
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    fn done(text: &str) -> Result<TurnResult, LinkError> {
        Ok(TurnResult {
            status: "completed".into(),
            text: text.into(),
            approval: None,
        })
    }

    #[test]
    fn the_v1_tools_are_listed_beside_the_ouro_tools_with_a_schema() {
        let b = backend(Scripted::default());
        let tools = b.tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        let unique: HashSet<&&str> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "no name twice: {names:?}");
        for v1 in [
            "catchup",
            "check_response",
            "get_context",
            "get_task",
            "search_facts",
            "send_message",
            "status",
            "ouro_status",
        ] {
            assert!(names.contains(&v1), "{v1} is listed: {names:?}");
        }
        for gone in [
            "ask",
            "delegate",
            "request_decision",
            "report_blocker",
            "ouro_send_message",
        ] {
            assert!(!names.contains(&gone), "{gone} is not listed: {names:?}");
        }
        for t in &tools {
            assert_eq!(t.input_schema["type"], "object", "{}", t.name);
            assert!(
                t.annotations.is_some(),
                "{} says whether it only reads",
                t.name
            );
        }
    }

    #[test]
    fn send_message_sends_the_words_as_given_and_returns_the_reply() {
        let b = backend(Scripted::answering(done("on it")));
        let out = call(&b, "send_message", json!({"message": "Blocked: MFA"}));
        assert_ne!(out["isError"], true, "{out}");
        assert_eq!(text(&out), "on it");
        assert_eq!(out["structuredContent"]["status"], "completed");
        assert_eq!(
            lock(&b.driver.sent).as_slice(),
            ["Blocked: MFA".to_string()]
        );
    }

    #[test]
    fn a_missing_message_runs_no_turn_and_says_so() {
        let b = backend(Scripted::default());
        let out = call(&b, "send_message", json!({"message": "  "}));
        assert_eq!(out["isError"], true);
        let t = text(&out);
        assert!(t.starts_with("[missing-message] message is empty"), "{t}");
        assert!(
            t.contains("Fix: Call send_message again with message set to"),
            "{t}"
        );
        assert!(lock(&b.driver.sent).is_empty(), "no turn ran");
    }

    #[test]
    fn a_turn_that_never_reached_the_agent_says_so_and_how_to_start_the_daemon() {
        let b = backend(Scripted::answering(Err(LinkError::DaemonDown(
            "no daemon.json".into(),
        ))));
        let out = call(&b, "send_message", json!({"message": "ship?"}));
        assert_eq!(out["isError"], true);
        let t = text(&out);
        assert!(
            t.starts_with("[daemon-not-running] The Ouro daemon isn't running"),
            "{t}"
        );
        assert!(t.contains("\nno daemon.json\n"), "{t}");
        assert!(t.contains("`ouro-v2 up --agent keeper`"), "{t}");
        assert_eq!(out["structuredContent"]["code"], "daemon-not-running");
    }

    #[test]
    fn a_lost_reply_and_a_failed_turn_are_told_apart() {
        let b = backend(Scripted::answering(Err(LinkError::Unknown(
            "timed out".into(),
        ))));
        let t = text(&call(&b, "send_message", json!({"message": "hi"})));
        assert!(t.starts_with("[turn-timed-out]"), "{t}");
        assert!(t.contains("Don't call send_message again"), "{t}");

        let b = backend(Scripted::answering(Err(LinkError::Failed(
            "HTTP 409: lane incomplete".into(),
        ))));
        let t = text(&call(&b, "send_message", json!({"message": "hi"})));
        assert!(t.starts_with("[turn-failed]"), "{t}");
        assert!(t.contains("HTTP 409: lane incomplete"), "{t}");
    }

    #[test]
    fn an_approval_or_an_empty_reply_still_explains_itself() {
        let b = backend(Scripted::answering(Ok(TurnResult {
            status: "awaiting_approval".into(),
            text: "I need a yes first.".into(),
            approval: Some(json!({"tool": "send_mail"})),
        })));
        let t = text(&call(&b, "send_message", json!({"message": "mail it"})));
        assert!(t.starts_with("I need a yes first."), "{t}");
        assert!(t.contains("[approval required"), "{t}");

        let b = backend(Scripted::answering(Ok(TurnResult {
            status: "in_progress".into(),
            text: String::new(),
            approval: None,
        })));
        let t = text(&call(&b, "send_message", json!({"message": "again"})));
        assert!(t.contains("Call check_response"), "{t}");
    }

    #[test]
    fn a_silent_reply_says_the_agent_chose_not_to_answer_and_never_returns_the_marker() {
        for reply in ["", "NO_REPLY", "no_reply.", "NO_REPLY nothing to add"] {
            let b = backend(Scripted::answering(done(reply)));
            let out = call(&b, "send_message", json!({"message": "thanks!"}));
            assert_ne!(out["isError"], true, "{out}");
            let t = text(&out);
            assert_eq!(
                t, "(no reply: the agent chose not to answer this message)",
                "{reply:?}"
            );
            assert_eq!(out["structuredContent"]["text"], "", "{reply:?}");
            assert_eq!(out["structuredContent"]["silent"], true, "{reply:?}");
        }
        let out = call(
            &backend(Scripted::answering(done("NO_REPLYING is a word"))),
            "send_message",
            json!({"message": "x"}),
        );
        assert_eq!(text(&out), "NO_REPLYING is a word");
        assert_eq!(out["structuredContent"]["silent"], false);
    }

    #[test]
    fn read_tools_answer_from_the_driver_and_name_an_unreadable_bundle() {
        let b = backend(Scripted::default());
        for tool in ["catchup", "get_context", "get_task"] {
            let out = call(&b, tool, json!({}));
            assert_ne!(out["isError"], true, "{tool}");
            assert_eq!(text(&out), "read");
        }
        let out = call(&b, "search_facts", json!({"query": "launch"}));
        assert_eq!(out["structuredContent"]["ok"], true);
        let t = text(&call(&b, "search_facts", json!({})));
        assert!(t.starts_with("[missing-query]"), "{t}");
        let status = call(&b, "status", json!({}));
        assert_eq!(status["structuredContent"]["daemon"]["running"], true);

        let b = backend(Scripted {
            unreadable: true,
            ..Scripted::default()
        });
        let t = text(&call(&b, "get_task", json!({})));
        assert!(
            t.starts_with("[agent-unreadable] get_task couldn't read"),
            "{t}"
        );
        assert!(t.contains("no such directory"), "{t}");
    }

    #[test]
    fn check_response_returns_each_pending_reply_or_says_there_are_none() {
        let b = backend(Scripted::default());
        assert_eq!(
            text(&call(&b, "check_response", json!({}))),
            "no pending messages"
        );
        *lock(&b.driver.pending) = Some(Ok(vec!["one".into(), "two".into()]));
        assert_eq!(
            text(&call(&b, "check_response", json!({}))),
            "one\n\n---\n\ntwo"
        );
        *lock(&b.driver.pending) = Some(Err("disk".into()));
        let t = text(&call(&b, "check_response", json!({})));
        assert!(t.starts_with("[pending-unreadable]"), "{t}");
    }

    #[test]
    fn cancellation_while_waiting_to_write_keeps_the_answer_for_a_direct_check() {
        use crate::server::{Connection, McpServer};
        let server = McpServer::new(Arc::new(backend(Scripted::answering(done("ready")))));
        let conn = Connection::new();
        let call = |id, name| {
            json!({"jsonrpc":"2.0", "id":id, "method":"tools/call",
            "params":{"name":name, "arguments":{"message":"Is it ready?"}}})
        };
        server.handle(
            &conn,
            json!({"jsonrpc":"2.0", "id":1, "method":"initialize"}),
        );
        let delivery = Delivery::default();
        let held = server
            .handle_tracked(&conn, call(2, "send_message"), &delivery)
            .unwrap();
        let preview = |id| {
            server.handle(&conn, call(id, "catchup")).unwrap()["result"]["structuredContent"]["last_message"].clone()
        };
        assert_eq!(preview(6), "");
        let poll = server.handle(&conn, call(3, "check_response")).unwrap();
        assert!(text(&poll["result"]).contains("No reply yet"));
        server.handle(
            &conn,
            json!({"jsonrpc":"2.0", "method":"notifications/cancelled",
            "params":{"requestId":2}}),
        );
        let ready = conn.begin_write(&held);
        assert!(!ready);
        delivery.finish(ready);
        let collection = Delivery::default();
        let check = server
            .handle_tracked(&conn, call(4, "check_response"), &collection)
            .unwrap();
        assert_eq!(
            check["result"]["structuredContent"]["messages"],
            json!(["ready"])
        );
        assert_eq!(preview(7), "");
        collection.finish(conn.begin_write(&check));
        assert_eq!(preview(8), "latest answer");
        let status = server.handle(&conn, call(5, "status")).unwrap();
        assert_eq!(status["result"]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_caller_that_has_read_the_reply_is_not_told_to_wait_for_it() {
        let refused = Ok(TurnResult {
            status: "refused".into(),
            text: "Your message was received, but the model refused the turn.".into(),
            approval: None,
        });
        for turn in [refused, done("ready"), done("NO_REPLY")] {
            for written in [true, false] {
                let b = backend(Scripted::answering(turn.clone()));
                let session = Session::default();
                let delivery = Delivery::default();
                let ctx = CallContext {
                    cancel: CancelToken::default(),
                    session: &session,
                    delivery: &delivery,
                };
                let sent = b.call_tool("send_message", json!({"message":"Ship it?"}), &ctx);
                let preview = || {
                    let shown = request(&b, &session, "catchup", json!({}), true);
                    shown["structuredContent"]["last_message"].clone()
                };
                delivery.write(|| {
                    // The bytes are out, and the server doesn't know it yet.
                    let check = request(&b, &session, "check_response", json!({}), true);
                    assert_eq!(text(&check), "no pending messages");
                    assert_eq!(preview(), "latest answer");
                    written
                });
                let silent = sent.to_json()["structuredContent"]["silent"] == true;
                if !written && !silent {
                    assert_eq!(preview(), "", "the caller hasn't had it");
                }
                let again = request(&b, &session, "check_response", json!({}), true);
                assert_eq!(preview(), "latest answer");
                if written || silent {
                    assert_eq!(text(&again), "no pending messages");
                } else {
                    assert_eq!(text(&again), text(&sent.to_json()), "it comes back once");
                }
                assert_eq!(lock(&b.driver.sent).len(), 1);
            }
        }
    }

    #[test]
    fn an_older_replys_failed_write_doesnt_change_what_the_newest_one_previews() {
        for newer_written in [true, false] {
            let b = backend(Scripted::answering(done("older")));
            lock(&b.driver.turns).push(done("newer"));
            let session = Session::default();
            let (older, newer, collected) = <(Delivery, Delivery, Delivery)>::default();
            let ask = |tool: &str, args: Value, delivery: &Delivery| {
                let ctx = CallContext {
                    cancel: CancelToken::default(),
                    session: &session,
                    delivery,
                };
                b.call_tool(tool, args, &ctx).to_json()
            };
            let preview = || {
                ask("catchup", json!({}), &Delivery::default())["structuredContent"]["last_message"]
                    .clone()
            };
            ask("send_message", json!({"message":"One"}), &older);
            older.write(|| {
                ask("send_message", json!({"message":"Two"}), &newer);
                assert_eq!(preview(), "", "the newest hasn't started to go out");
                newer.write(|| newer_written);
                false
            });
            let shown = if newer_written { "latest answer" } else { "" };
            assert_eq!(preview(), shown);
            let missed = ask("check_response", json!({}), &collected);
            assert!(text(&missed).contains("older"));
            assert_eq!(text(&missed).contains("newer"), !newer_written);
            assert_eq!(preview(), shown, "collected, but not yet going out");
            collected.write(|| true);
            assert_eq!(preview(), "latest answer");
        }
    }

    #[test]
    fn a_failed_write_loses_neither_the_notice_nor_the_collected_answer() {
        let b = backend(Scripted::answering(done("ready")));
        let session = Session::default();
        let read = |tool, written| request(&b, &session, tool, json!({}), written);
        request(
            &b,
            &session,
            "send_message",
            json!({"message":"done?"}),
            false,
        );
        let lost = read("ouro_status", false);
        assert_eq!(lost["structuredContent"]["ready"], true);
        assert_eq!(lost["content"].as_array().unwrap().len(), 2);
        let error = read("search_facts", true);
        assert_eq!(error["isError"], true);
        assert_eq!(error["structuredContent"]["code"], "missing-query");
        assert_eq!(error["content"][1], lost["content"][1]);
        assert_eq!(read("status", true)["content"].as_array().unwrap().len(), 1);
        *lock(&b.driver.pending) = Some(Ok(vec!["also ready".into()]));
        let first = read("check_response", false);
        assert_eq!(
            first["structuredContent"]["messages"],
            json!(["ready", "also ready"])
        );
        assert_eq!(read("check_response", true), first);
        assert_eq!(text(&read("check_response", true)), "no pending messages");
        assert_eq!(read("status", true)["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_server_deadline_or_silent_turn_is_not_a_waiting_answer() {
        let b = backend(Scripted {
            turns: Mutex::new(vec![
                Err(LinkError::Unknown("timed out".into())),
                done("NO_REPLY"),
            ]),
            ..Scripted::default()
        });
        let session = Session::default();
        let timeout = request(
            &b,
            &session,
            "send_message",
            json!({"message":"hello"}),
            true,
        );
        assert_eq!(timeout["structuredContent"]["code"], "turn-timed-out");
        assert!(text(&timeout).contains("check_response"));
        *lock(&b.driver.pending) = Some(Ok(vec!["from the daemon".into()]));
        assert_eq!(
            text(&request(&b, &session, "check_response", json!({}), true)),
            "from the daemon"
        );
        request(
            &b,
            &session,
            "send_message",
            json!({"message":"thanks"}),
            false,
        );
        assert_eq!(
            request(&b, &session, "get_task", json!({}), true),
            call(&b, "get_task", json!({}))
        );
        assert_eq!(
            text(&request(&b, &session, "check_response", json!({}), true)),
            "no pending messages"
        );
    }

    #[test]
    fn the_ouro_tools_still_answer() {
        let b = backend(Scripted::default());
        let out = call(&b, "ouro_status", json!({}));
        assert_eq!(out["structuredContent"]["ready"], true);
        let said = b.instructions().unwrap();
        assert!(said.contains("ouro_status"), "{said}");
        assert!(!said.contains("ouro_send_message"), "{said}");
        assert!(b.instructions().unwrap().starts_with("Talk to keeper"));
        assert_eq!(b.views().len(), 4);
    }
}
