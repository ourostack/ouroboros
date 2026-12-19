//! The v1 `ouro mcp-serve` tool surface, served by v2.
//!
//! Agents and their configs call an Ouroboros agent through these names (`send_message`,
//! `request_decision`, `report_blocker`, `status`, `check_response`, ...), with v1's arguments
//! and result meaning. [`V1Backend`] adds them beside another backend's tools (the `ouro_*`
//! tools of [`super::OuroBackend`]) and leaves that backend's tools, resources and views as they
//! are. The conversation tools run a real turn through a [`V1Driver`], which reaches the
//! agent's running daemon; the read tools answer from the bundle. A v1 tool with no v2
//! counterpart stays listed and answers with an error that names what to call instead.
//!
//! An error is v1's: `[code] what it means`, the detail when there is one, then `Fix: ...`.

use super::{
    AppView, CallContext, ChangeKind, PromptInfo, PromptOutput, ResourceContent, ResourceInfo,
    ResourceTemplateInfo, ServerBackend, ToolCallResult, ToolSpec, TurnResult,
};
use serde_json::{Value, json};
use std::sync::mpsc::Receiver;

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

/// A read tool's answer: the text agents read, and the same facts as data.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadReply {
    pub text: String,
    pub data: Value,
}

/// What the v1 tools need from the agent's runtime.
pub trait V1Driver: Send + Sync {
    /// Runs one turn of this server's conversation with the agent and returns its reply.
    fn converse(&self, message: &str) -> Result<TurnResult, LinkError>;
    /// The agent's replies in this server's conversation that no call has returned yet; each
    /// comes back once.
    fn pending(&self) -> Result<Vec<String>, String>;
    /// Whether the daemon is up, which version runs and how busy it is. Never fails: a daemon
    /// that is down is reported as down.
    fn status(&self) -> ReadReply;
    /// The agent's latest sessions and whether background work is running.
    fn catchup(&self) -> Result<ReadReply, String>;
    /// The agent's newest diary lines with task and session counts.
    fn context(&self) -> Result<ReadReply, String>;
    /// What the agent wrote down about `query`.
    fn search_facts(&self, query: &str) -> Result<ReadReply, String>;
    /// The agent's task files.
    fn tasks(&self) -> Result<ReadReply, String>;
}

/// The tools that run a full agent turn, the argument each needs, and how that argument
/// is described in the fix for a missing one.
struct Conversation {
    tool: &'static str,
    arg: &'static str,
    arg_means: &'static str,
}

const CONVERSATIONS: &[Conversation] = &[
    Conversation {
        tool: "send_message",
        arg: "message",
        arg_means: "what you want to say",
    },
    Conversation {
        tool: "ask",
        arg: "question",
        arg_means: "the question as text",
    },
    Conversation {
        tool: "delegate",
        arg: "task",
        arg_means: "what you want done",
    },
    Conversation {
        tool: "check_scope",
        arg: "item",
        arg_means: "the change you're considering",
    },
    Conversation {
        tool: "request_decision",
        arg: "topic",
        arg_means: "the choice to be made",
    },
    Conversation {
        tool: "check_guidance",
        arg: "topic",
        arg_means: "the subject you need direction on",
    },
    Conversation {
        tool: "report_progress",
        arg: "summary",
        arg_means: "what is done so far",
    },
    Conversation {
        tool: "report_blocker",
        arg: "blocker",
        arg_means: "what is stopping the work",
    },
    Conversation {
        tool: "report_complete",
        arg: "summary",
        arg_means: "what was finished",
    },
];

/// v1 tools with no v2 counterpart, and what to call instead.
const RETIRED: &[(&str, &str)] = &[
    (
        "shepherd_feedback",
        "Ouroboros v2 has no Shepherd feedback relay. Call send_message with the human's exact \
         words, starting with \"Feedback from this coding session:\", so the agent files it.",
    ),
    (
        "shepherd_feedback_status",
        "Ouroboros v2 keeps no Shepherd feedback receipts. Call send_message to ask the agent \
         whether it filed the feedback.",
    ),
    (
        "mailbox_send",
        "Ouroboros v2 has no mailbox of letters. For a choice only the person can make, call \
         request_decision with the urgency, the ask, why only they can answer, the options and \
         a dedupe key; for work that is stuck, call report_blocker. The agent reaches its \
         person through its own senses.",
    ),
    (
        "mailbox_list",
        "Ouroboros v2 has no mailbox of letters. Call check_response for the agent's replies \
         to you, or send_message to ask what still waits on the person.",
    ),
    (
        "mailbox_read",
        "Ouroboros v2 has no mailbox of letters. Call check_response for the agent's replies \
         to you, or send_message to ask about the request.",
    ),
    (
        "mailbox_wait",
        "Ouroboros v2 has no mailbox of letters to wait on. Call check_response later for the \
         agent's reply.",
    ),
    (
        "mailbox_withdraw",
        "Ouroboros v2 has no mailbox of letters. Call send_message to tell the agent the \
         request no longer needs an answer, and why.",
    ),
    (
        "mailbox_deliver",
        "Ouroboros v2 has no mailbox of letters. Call request_decision with urgency \"now\" \
         to have the agent bring the ask to its person.",
    ),
];

const RETIRED_SCHEMAS: &str = include_str!("v1_retired_schemas.json");

/// The `[code]` errors of a tool that runs a full agent turn.
fn turn_card(tool: &str, arg: &str, arg_means: &str, code: &str, agent: &str) -> (String, String) {
    match code {
        "missing" => (
            format!("{arg} is empty or missing, so no turn ran."),
            format!("Call {tool} again with {arg} set to {arg_means}."),
        ),
        "daemon-not-running" => (
            "The Ouro daemon isn't running, so the agent never got this.".into(),
            format!(
                "Start it with `ouro-v2 up --agent {agent}` (or restart the service that runs it), then \
                 call {tool} again."
            ),
        ),
        "turn-timed-out" => (
            "The agent's turn ran past its time limit or the daemon dropped the reply; it may \
             still be running and may already have acted."
                .into(),
            format!(
                "Don't call {tool} again with the same request; call check_response for the \
                 reply, or send_message to ask whether it finished, since this session keeps \
                 its turns."
            ),
        ),
        _ => (
            "The agent's turn failed; the line below is the reason.".into(),
            format!(
                "If the reason names a provider, credential or vault, the agent's human must \
                 fix it (`ouro-v2 doctor --agent {agent}` shows what is wrong); otherwise call \
                 {tool} again once."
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
             `ouro-v2 status --agent {agent}` and check ~/AgentBundles/{agent}.ouro; if it's \
             missing, the MCP config names the wrong agent."
        ),
    )
}

fn text_arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The message a conversation tool sends, in v1's words.
fn conversation_message(tool: &str, args: &Value) -> String {
    let with = |head: &str, extra_key: &str, extra_label: &str| {
        let extra = text_arg(args, extra_key);
        if extra.trim().is_empty() {
            head.to_string()
        } else {
            format!("{head}\n\n{extra_label}: {extra}")
        }
    };
    match tool {
        "send_message" => text_arg(args, "message").to_string(),
        "ask" => text_arg(args, "question").to_string(),
        "delegate" => with(
            &format!("[delegate] {}", text_arg(args, "task")),
            "context",
            "context",
        ),
        "request_decision" => with(
            &format!("[request_decision] {}", text_arg(args, "topic")),
            "options",
            "options",
        ),
        "check_scope" => format!("[check_scope] {}", text_arg(args, "item")),
        "check_guidance" => format!("[check_guidance] {}", text_arg(args, "topic")),
        "report_progress" => format!("[report_progress] {}", text_arg(args, "summary")),
        "report_blocker" => format!("[report_blocker] {}", text_arg(args, "blocker")),
        _ => format!("[report_complete] {}", text_arg(args, "summary")),
    }
}

/// Serves the v1 tool names beside `inner`'s own tools.
pub struct V1Backend<B: ServerBackend, D: V1Driver> {
    inner: B,
    driver: D,
    agent: String,
}

impl<B: ServerBackend, D: V1Driver> V1Backend<B, D> {
    /// `agent` names the agent in fixes, such as `ouro-v2 up --agent <agent>`.
    pub fn new(inner: B, driver: D, agent: &str) -> Self {
        Self {
            inner,
            driver,
            agent: agent.to_string(),
        }
    }

    fn converse(&self, conv: &Conversation, args: &Value) -> ToolCallResult {
        let card = |code: &str| turn_card(conv.tool, conv.arg, conv.arg_means, code, &self.agent);
        if text_arg(args, conv.arg).trim().is_empty() {
            let (means, fix) = card("missing");
            return card_error(&format!("missing-{}", conv.arg), &means, None, &fix);
        }
        let message = conversation_message(conv.tool, args);
        let (code, detail) = match self.driver.converse(&message) {
            Ok(turn) => return turn_reply(turn),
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
fn turn_reply(turn: TurnResult) -> ToolCallResult {
    let mut text = turn.text.clone();
    if text.trim().is_empty() {
        text = match turn.status.as_str() {
            "in_progress" => "The agent is still working on this message from an earlier \
                              attempt; it will not run twice. Call check_response for the reply."
                .into(),
            _ => "(empty response)".into(),
        };
    }
    if turn.approval.is_some() {
        text.push_str(
            "\n\n[approval required: the agent paused for its human's approval; it continues \
             once they decide in its approval surface]",
        );
    }
    ToolCallResult::text(text).with_structured(json!({
        "status": turn.status,
        "text": turn.text,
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

fn turn_annotations() -> Value {
    json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true})
}

fn read_annotations() -> Value {
    json!({"readOnlyHint": true, "destructiveHint": false, "openWorldHint": false})
}

fn v1_tools() -> Vec<ToolSpec> {
    let none = || json!({});
    let text = |d: &str| json!({"type": "string", "description": d});
    let mut tools = vec![
        spec(
            "send_message",
            "Pick this for open conversation with the agent over several turns, or to give it something a person it talks with should know; the more specific tools fit asking, handing off and reporting.",
            "Talk to the agent; its reply comes back here. Each call runs a full turn with its tools, and this session keeps earlier turns. For a person the agent talks with, say what they need and why, not words to pass on: the agent tells them in their chat, once, in its own voice.",
            json!({"message": text("The message to send to the agent")}),
            &["message"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "ask",
            "Pick this for one question the agent should answer, maybe using its own tools; for a lookup of its notes, search_facts is faster.",
            "Ask the agent a question through a full conversation turn. This has the same identity, tools, and session continuity as send_message; use search_facts for a read-only lookup of what it has written down.",
            json!({"question": text("The question to ask the agent")}),
            &["question"],
        )
        .with_annotations(turn_annotations()),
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
            "delegate",
            "Pick this to hand the agent work it should own and carry out itself; it replies whether it acted, queued it or needs more.",
            "Ask the agent to handle a task through a full conversation turn. The agent decides whether to act, queue, ask, or respond using its normal tools and identity.",
            json!({
                "task": text("Description of the task to delegate"),
                "context": text("Additional context about the task"),
            }),
            &["task"],
        )
        .with_annotations(turn_annotations()),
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
            "Read-only fact search. Returns matching Desk record diary lines without running an agent turn or treating missing matches as absence of agent belief.",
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
            "check_scope",
            "Pick this before starting a change, to ask whether that item belongs in the current work, so nothing out of scope gets built.",
            "Ask the agent whether a proposed item or change is in scope through a full conversation turn.",
            json!({"item": text("The item or change to check scope for")}),
            &["item"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "request_decision",
            "Pick this when you need a choice made that is the agent's or its human's to make, listing the options; for stuck work, use report_blocker.",
            "Ask the agent to make a decision through a full conversation turn. Optionally provide a list of options to consider. When it needs the agent's human, put in it: urgency (now, today or batch), the ask in one line, why only the human can do it, exact steps, any deadline and a dedupe key that stays the same for the same ask.",
            json!({
                "topic": text("The topic requiring a decision"),
                "options": text("Comma-separated list of options to consider"),
            }),
            &["topic"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "check_guidance",
            "Pick this to learn the agent's conventions or preferences on a subject before you act on it, rather than guessing.",
            "Ask the agent for guidance through a full conversation turn, using the same identity, tools, and session continuity as send_message.",
            json!({"topic": text("The topic to get guidance on")}),
            &["topic"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "report_progress",
            "Pick this midway through work the agent handed you, to say how far it has got so it can track or redirect it.",
            "Tell the agent about delegated-work progress through a full conversation turn so it can respond, record, or act normally.",
            json!({"summary": text("Summary of progress made")}),
            &["summary"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "report_blocker",
            "Pick this when work the agent handed you is stuck, to say what stops it so the agent can unblock, decide or escalate.",
            "Tell the agent about a delegated-work blocker through a full conversation turn so it can respond, record, or act normally. When it needs the agent's human, put in it: urgency (now, today or batch), the ask in one line, why only the human can do it, exact steps, any deadline and a dedupe key that stays the same for the same ask.",
            json!({"blocker": text("Description of the blocker")}),
            &["blocker"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "report_complete",
            "Pick this when work the agent handed you is finished, with a summary, so it can check, record and close it.",
            "Tell the agent delegated work is complete through a full conversation turn so it can respond, record, or act normally.",
            json!({"summary": text("Summary of what was completed")}),
            &["summary"],
        )
        .with_annotations(turn_annotations()),
        spec(
            "check_response",
            "Pick this to collect replies the agent left for you, after send_message says it will answer later or when it wrote unprompted; each comes back once.",
            "Check for pending messages from the agent in this session's conversation.",
            none(),
            &[],
        )
        .with_annotations(json!({"readOnlyHint": false, "destructiveHint": false, "openWorldHint": false})),
    ];
    let schemas: Value = serde_json::from_str(RETIRED_SCHEMAS).unwrap_or_else(|_| json!({}));
    for (name, instead) in RETIRED {
        let schema = schemas
            .get(*name)
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        tools.push(
            ToolSpec::new(
                name,
                &format!("Retired in Ouroboros v2; calling it changes nothing. {instead}"),
                schema,
            )
            .with_annotations(read_annotations()),
        );
    }
    tools
}

impl<B: ServerBackend, D: V1Driver> ServerBackend for V1Backend<B, D> {
    fn server_info(&self) -> (String, String) {
        self.inner.server_info()
    }

    fn instructions(&self) -> Option<String> {
        let own = format!(
            "Talk to {agent} with send_message (or ask, delegate, request_decision, \
             check_scope, check_guidance, report_progress, report_blocker, report_complete): \
             each runs a turn in {agent}'s running daemon and returns the reply. status says \
             whether the daemon is up; check_response collects later replies.",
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
        if let Some(conv) = CONVERSATIONS.iter().find(|c| c.tool == name) {
            return self.converse(conv, &args);
        }
        if let Some((_, instead)) = RETIRED.iter().find(|(n, _)| *n == name) {
            return card_error(
                "not-in-v2",
                &format!(
                    "{name} is a v1 tool with no counterpart in Ouroboros v2, so nothing ran."
                ),
                None,
                instead,
            );
        }
        match name {
            "status" => read_result(self.driver.status()),
            "catchup" => self.read("catchup", "sessions", self.driver.catchup()),
            "get_context" => self.read(
                "get_context",
                "diary, tasks or sessions",
                self.driver.context(),
            ),
            "get_task" => self.read("get_task", "tasks folder", self.driver.tasks()),
            "search_facts" => {
                let query = text_arg(&args, "query");
                if query.trim().is_empty() {
                    return card_error(
                        "missing-query",
                        "query is empty or missing, so nothing was searched.",
                        None,
                        "Call search_facts again with query set to a word or phrase to find.",
                    );
                }
                self.read("search_facts", "diary", self.driver.search_facts(query))
            }
            "check_response" => match self.driver.pending() {
                Ok(pending) if pending.is_empty() => ToolCallResult::text("no pending messages")
                    .with_structured(json!({"messages": []})),
                Ok(pending) => ToolCallResult::text(pending.join("\n\n---\n\n"))
                    .with_structured(json!({"messages": pending})),
                Err(detail) => card_error(
                    "pending-unreadable",
                    "The agent's conversation with this session couldn't be read; the line below says why.",
                    Some(&detail),
                    "Call check_response again in a moment; if it keeps failing, call status to check the agent's bundle.",
                ),
            },
            _ => self.inner.call_tool(name, args, ctx),
        }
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
    use crate::server::{OuroBackend, TurnDriver};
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
        fn catchup(&self) -> Result<ReadReply, String> {
            self.reply()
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
        fn run_turn(&self, _session: &str, _message: &str) -> crate::Result<TurnResult> {
            Ok(TurnResult {
                status: "completed".into(),
                text: "inner".into(),
                approval: None,
            })
        }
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
        let ctx = CallContext {
            cancel: CancelToken::default(),
        };
        b.call_tool(name, args, &ctx).to_json()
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
    fn every_v1_tool_is_listed_beside_the_ouro_tools_with_a_schema() {
        let b = backend(Scripted::default());
        let tools = b.tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        let unique: HashSet<&&str> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "no name twice: {names:?}");
        for v1 in [
            "ask",
            "catchup",
            "check_guidance",
            "check_response",
            "check_scope",
            "delegate",
            "get_context",
            "get_task",
            "mailbox_deliver",
            "mailbox_list",
            "mailbox_read",
            "mailbox_send",
            "mailbox_wait",
            "mailbox_withdraw",
            "report_blocker",
            "report_complete",
            "report_progress",
            "request_decision",
            "search_facts",
            "send_message",
            "shepherd_feedback",
            "shepherd_feedback_status",
            "status",
            "ouro_send_message",
            "ouro_status",
        ] {
            assert!(names.contains(&v1), "{v1} is listed: {names:?}");
        }
        for t in &tools {
            assert_eq!(t.input_schema["type"], "object", "{}", t.name);
            assert!(
                t.annotations.is_some(),
                "{} says whether it only reads",
                t.name
            );
        }
        let send = tools.iter().find(|t| t.name == "mailbox_send").unwrap();
        assert_eq!(
            send.input_schema["required"],
            json!(["kind", "subject"]),
            "retired tools keep v1's argument shapes"
        );
        assert!(send.description.starts_with("Retired in Ouroboros v2"));
        let decide = tools.iter().find(|t| t.name == "request_decision").unwrap();
        assert_eq!(decide.input_schema["required"], json!(["topic"]));
        assert!(decide.input_schema["properties"]["options"].is_object());
    }

    #[test]
    fn conversation_tools_send_v1_words_and_return_the_reply() {
        let cases = [
            ("send_message", json!({"message": "hello"}), "hello"),
            ("ask", json!({"question": "why?"}), "why?"),
            (
                "delegate",
                json!({"task": "file it", "context": "by Friday"}),
                "[delegate] file it\n\ncontext: by Friday",
            ),
            ("delegate", json!({"task": "file it"}), "[delegate] file it"),
            (
                "request_decision",
                json!({"topic": "ship?", "options": "yes, no"}),
                "[request_decision] ship?\n\noptions: yes, no",
            ),
            ("check_scope", json!({"item": "x"}), "[check_scope] x"),
            (
                "check_guidance",
                json!({"topic": "y"}),
                "[check_guidance] y",
            ),
            (
                "report_progress",
                json!({"summary": "half"}),
                "[report_progress] half",
            ),
            (
                "report_blocker",
                json!({"blocker": "MFA"}),
                "[report_blocker] MFA",
            ),
            (
                "report_complete",
                json!({"summary": "done"}),
                "[report_complete] done",
            ),
        ];
        for (tool, args, sent) in cases {
            let b = backend(Scripted::answering(done("on it")));
            let out = call(&b, tool, args);
            assert_ne!(out["isError"], true, "{tool}: {out}");
            assert_eq!(text(&out), "on it", "{tool}");
            assert_eq!(out["structuredContent"]["status"], "completed");
            assert_eq!(
                lock(&b.driver.sent).as_slice(),
                [sent.to_string()],
                "{tool}"
            );
        }
    }

    #[test]
    fn a_missing_argument_runs_no_turn_and_names_the_argument() {
        let b = backend(Scripted::default());
        let out = call(&b, "report_blocker", json!({"blocker": "  "}));
        assert_eq!(out["isError"], true);
        let t = text(&out);
        assert!(t.starts_with("[missing-blocker] blocker is empty"), "{t}");
        assert!(
            t.contains("Fix: Call report_blocker again with blocker set to"),
            "{t}"
        );
        assert!(lock(&b.driver.sent).is_empty(), "no turn ran");
    }

    #[test]
    fn a_turn_that_never_reached_the_agent_says_so_and_how_to_start_the_daemon() {
        let b = backend(Scripted::answering(Err(LinkError::DaemonDown(
            "no daemon.json".into(),
        ))));
        let out = call(&b, "request_decision", json!({"topic": "ship?"}));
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
        let t = text(&call(&b, "ask", json!({"question": "hi"})));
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

        let b = backend(Scripted::answering(done("")));
        assert_eq!(
            text(&call(&b, "send_message", json!({"message": "x"}))),
            "(empty response)"
        );
    }

    #[test]
    fn retired_tools_change_nothing_and_name_the_replacement() {
        let b = backend(Scripted::default());
        for (name, replacement) in [
            ("mailbox_send", "request_decision"),
            ("mailbox_wait", "check_response"),
            ("shepherd_feedback", "send_message"),
        ] {
            let out = call(&b, name, json!({}));
            assert_eq!(out["isError"], true, "{name}");
            let t = text(&out);
            assert!(
                t.starts_with(&format!("[not-in-v2] {name} is a v1 tool")),
                "{t}"
            );
            assert!(t.contains(replacement), "{name} names {replacement}: {t}");
        }
        assert!(lock(&b.driver.sent).is_empty());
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
    fn the_ouro_tools_still_answer() {
        let b = backend(Scripted::default());
        let out = call(&b, "ouro_send_message", json!({"message": "hi"}));
        assert_eq!(text(&out), "inner");
        assert!(b.instructions().unwrap().contains("ouro_send_message"));
        assert!(b.instructions().unwrap().starts_with("Talk to keeper"));
        assert_eq!(b.views().len(), 4);
    }
}
