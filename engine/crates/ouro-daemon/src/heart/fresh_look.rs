//! The first look at finished work: something made for a person is opened by somebody who knows
//! only what the person wrote, before anyone hears that it is done.
//!
//! [`crate::heart::hand_off`]'s scan starts one and waits for it. It is a one-time task in a
//! session of its own, and what it is given is all it knows: it has neither the job's brief and
//! report nor the agent's cards, memory and other chats.
//!
//! A turn that does its work itself and tells the person itself, such as a scheduled task's, a
//! habit's or one at the terminal, calls [`FirstLook`]'s tool. That look is a sub-agent given just
//! as little.

use super::{hand_off, looks, scheduler};
use crate::hands::desk;
use ouro_core::subagent::{MAX_SUBAGENT_WAIT_MS, NarrowedTools};
use ouro_core::{CancelToken, ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome};
use serde_json::{Value, json};
use std::sync::Arc;

const PREFIX: &str = "first-look-";

/// The id of the look at what job `job` had made by `now_ms`.
pub(super) fn id_for(job: &str, now_ms: u64) -> String {
    format!("{PREFIX}{job}-{now_ms}")
}

/// Whether task `id` is such a look.
pub(crate) fn is_look(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// Whether such a look runs in `session`.
pub(crate) fn looks_in(session: &str) -> bool {
    session.strip_prefix("scheduled:").is_some_and(is_look)
}

/// The built-in tools that open something. None reads the agent's own records or writes to anyone.
const TOOLS: [&str; 11] = [
    "fetch_url",
    "find_tools",
    "glob",
    "grep",
    "job_kill",
    "job_status",
    "read_file",
    "report_friction",
    "shell",
    "view_image",
    "web_search",
];

/// Those of `tools` a look holds: the ones above and every MCP server's but a desk's.
pub(crate) fn tools(tools: Arc<dyn ToolExecutor>) -> Arc<dyn ToolExecutor> {
    let browser = format!("mcp__{}__", desk::BROWSER);
    let (own, named) = (
        format!("mcp__{}__", desk::SERVER),
        format!("mcp__{}-", desk::SERVER),
    );
    let opens = |name: &str| {
        TOOLS.contains(&name)
            || name.starts_with(&browser)
            || name.starts_with("mcp__") && !name.starts_with(&own) && !name.starts_with(&named)
    };
    let mut kept: Vec<String> = tools.descriptors().into_iter().map(|d| d.name).collect();
    kept.retain(|name| opens(name));
    Arc::new(NarrowedTools::new(tools, kept))
}

/// How a job says what there is to open, told in its prompt.
pub(super) const NAME_IT: &str = "If you made or changed something a person opens, end that text \
    with a line of its own for each: `Open: <the link, the file's full path, or the app and where in it>`. If \
    it replaces something, add `Before: <where the old one can still be opened>`. Someone who \
    knows only what they asked then uses it before they hear it is done, so name the place they \
    would open, not its code. Leave those lines out when you only found something out.";

/// What a job's text names to open, and what each replaces.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Places {
    pub(super) open: Vec<String>,
    before: Vec<String>,
}

/// Reads the lines [`NAME_IT`] asks for, as they are or with a list's or bold's marks.
pub(super) fn places(text: &str) -> Places {
    let marks = |c: char| c.is_whitespace() || "-*•>_".contains(c);
    let mut places = Places::default();
    for line in text.lines() {
        let Some((head, rest)) = line.split_once(':') else {
            continue;
        };
        let place = rest.trim_start_matches(['*', '_']).trim();
        let list = match head.trim_matches(marks).to_ascii_lowercase().as_str() {
            "open" => &mut places.open,
            "before" => &mut places.before,
            _ => continue,
        };
        if !place.is_empty() {
            list.push(place.into());
        }
    }
    places
}

/// What a look is told: what they wrote, then and `since`, and where to go.
pub(super) fn prompt(words: &str, since: &[String], places: &Places) -> String {
    let list = |head: &str, of: &[String]| match of {
        [] => String::new(),
        _ => format!("\n{head}\n- {}\n", of.join("\n- ")),
    };
    format!(
        "Somebody asked for something and is about to hear that it is ready. You are the first to \
         use it. All you know is what they wrote.\n\nWhat they wrote:\n{words}\n{}{}{}\n\
         Use the real thing as they would, in this turn: open the page, run the app, play it, \
         follow its links, do what they want to do with it. Reading its code isn't using it. Look \
         at a screenshot of it at the size they would see. Check that everyone it is for can open \
         it on their own phone or computer, not only you on this one: who it is shared with, and \
         what someone who isn't signed in gets. Where using it changes only the thing itself, \
         tells nobody and can be put back, such as a ticked box on a list, do it, see whether it \
         is kept, and put it back at once. If you can't tell what it would set off, leave it and \
         say so. Change nothing else, write to nobody, and don't look up how it was made, in \
         cards, chats or sessions.\n\n\
         Your final text goes to the one who will tell them. Write only what you saw:\n\
         - What you couldn't open or try, and why. Put this first, and never guess at the rest.\n\
         - Each thing they asked for: whether it is there and works, and what is missing or \
         different.\n\
         - What is there that they didn't ask for.\n\
         - If there is an older one, open that too: what it had that is gone.\n\
         - One thing they would love that isn't there.\n\
         - The path of a screenshot of it as they would see it, if you could take one.",
        list("What they wrote or agreed to since:", since),
        list("Where it is:", &places.open),
        list("What it replaces:", &places.before),
    )
}

/// What the chat is told of a look that wrote `found`.
pub(super) fn seen(found: &str) -> String {
    format!(
        "Before anyone was told, someone who knew only what they wrote used it. This is what they \
         found:\n{}\nRead that first. Where it doesn't match what they asked, or they can't open \
         it, have the job put it right before you say it is done, or tell them yourself what \
         doesn't match.",
        found.trim()
    )
}

/// What the chat is told when nobody had that look.
pub(super) fn unseen(why: &str) -> String {
    format!("Nobody else has used it yet: {why}. Don't say that it was checked.")
}

/// Told to a scheduled task and a habit, which tell people what they did themselves.
pub(super) const LOOK_FIRST: &str = "If you make or change something here that a person will open \
    or use, such as a page, a file, an app or a list, call first_look once it is finished and read \
    what comes back before you tell anyone about it. When you only answer, remind or report, leave \
    it out.";

/// Whether scheduled task `id` is told of `first_look`. What a handed-off job made has its look
/// already, and the others only pass word on.
pub(super) fn offered_to(id: &str) -> bool {
    !(hand_off::is_of_one(id)
        || id.starts_with(looks::REMINDER)
        || id.starts_with(scheduler::REFUSAL))
}

/// Whether a turn in `session` may be offered it.
pub(crate) fn offered_in(session: &str) -> bool {
    session.strip_prefix("scheduled:").is_none_or(offered_to)
}

const NAME: &str = "first_look";

/// Adds `first_look` to a turn's tools.
pub(crate) struct FirstLook {
    inner: Arc<dyn ToolExecutor>,
    /// Starts sub-agents that are shown none of the agent's own evidence, and waits for them.
    looks: Arc<dyn ToolExecutor>,
    /// What both hold besides their sub-agents.
    base: Arc<dyn ToolExecutor>,
}

impl FirstLook {
    pub(crate) fn new(
        inner: Arc<dyn ToolExecutor>,
        looks: Arc<dyn ToolExecutor>,
        base: Arc<dyn ToolExecutor>,
    ) -> Self {
        Self { inner, looks, base }
    }

    fn look(&self, call: &ToolCall, ctx: &ToolContext, cancel: &CancelToken) -> ToolOutcome {
        let words = call.input["words"].as_str().unwrap_or_default().trim();
        let places = Places {
            open: texts(&call.input["open"]),
            before: texts(&call.input["before"]),
        };
        if words.is_empty() || places.open.is_empty() {
            return ToolOutcome::error(
                "`words` (what they asked for, in their words) and `open` (where the finished \
                 thing is) are both required",
            );
        }
        let task = prompt(words, &texts(&call.input["since"]), &places);
        let ask = |tool: &str, input: Value| {
            let call = ToolCall {
                name: tool.into(),
                input,
                ..call.clone()
            };
            self.looks.execute_cancellable(&call, ctx, cancel)
        };
        // Listed now: a server may have taken a tool away since the turn began.
        let opens = tools(Arc::clone(&self.base)).descriptors();
        let opens: Vec<String> = opens.into_iter().map(|d| d.name).collect();
        let begun = ask(
            "subagent_spawn",
            json!({"task": task, "allowed_tools": opens}),
        );
        let id = match read(&begun) {
            Some(begun) if !begun["id"].is_null() => begun["id"].clone(),
            _ => return ToolOutcome::ok(unseen(&format!("no look began ({})", begun.content))),
        };
        let ended = ask(
            "subagent_wait",
            json!({"id": id, "timeout_ms": MAX_SUBAGENT_WAIT_MS}),
        );
        if cancel.is_cancelled() {
            // Nobody is left to read it.
            ask("subagent_cancel", json!({"id": id}));
        }
        let result = read(&ended).unwrap_or_default();
        let said = result["summary"].as_str().unwrap_or_default();
        ToolOutcome::ok(match result["status"].as_str() {
            Some("completed") if !said.trim().is_empty() => found(said),
            Some("completed") => unseen("the look ended without a word"),
            Some("running") => format!(
                "The look goes on ({}). Call subagent_wait with id {id} and read what it found \
                 before you tell them. Until then nobody else has used it, so don't say that it \
                 was checked.",
                result["note"].as_str().unwrap_or("it isn't done yet"),
            ),
            _ if said.is_empty() => unseen(&format!("the look failed ({})", ended.content)),
            _ => unseen(&format!("the look didn't finish ({said})")),
        })
    }
}

/// What the turn that called `first_look` is told of a look that wrote `said`.
fn found(said: &str) -> String {
    format!(
        "Someone who knew only what they wrote used it. This is what they found:\n{}\nRead that \
         before you tell anyone. Where it doesn't match what they asked, or they can't open it, \
         put it right first, or tell them yourself what doesn't match.",
        said.trim()
    )
}

fn read(outcome: &ToolOutcome) -> Option<Value> {
    (!outcome.is_error)
        .then(|| serde_json::from_str(&outcome.content).ok())
        .flatten()
}

/// The texts in `value`, which some models give as one text instead of a list.
fn texts(value: &Value) -> Vec<String> {
    let all = match value {
        Value::Array(all) => all.as_slice(),
        one => std::slice::from_ref(one),
    };
    let texts = all.iter().filter_map(Value::as_str).map(str::trim);
    texts.filter(|t| !t.is_empty()).map(Into::into).collect()
}

impl ToolExecutor for FirstLook {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let list = |about: &str| json!({"type": "array", "items": {"type": "string"}, "description": about});
        let mut all = self.inner.descriptors();
        all.push(ToolDescriptor::new(
            NAME,
            "Have somebody else use what you made before the person hears it is done. Call it once a \
             page, file, app, list or other thing a person will open is finished, before the \
             message that says so, and wait for what it returns: call it by itself, not beside that \
             message. It starts someone who knows only what you pass here, opens the thing as the \
             person would, and returns what they couldn't open, what is missing or wrong, and what \
             was lost from an older version. It takes a few minutes. An answer, a reminder or a \
             report needs none.",
            json!({
                "type": "object",
                "required": ["words", "open"],
                "properties": {
                    "words": {"type": "string", "description": "What they asked for, letter for letter as they wrote it. If nobody wrote it, what the task or habit says it is for. Nothing about how you made it, or what you think of it."},
                    "since": list("What they wrote or agreed to about it since, each in their words."),
                    "open": list("Where they would open it: the link, the file's full path, or the app and where in it."),
                    "before": list("Where the version it replaces can still be opened, if there is one."),
                }
            }),
        ));
        all
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        self.execute_cancellable(call, ctx, &CancelToken::new())
    }

    fn execute_cancellable(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
    ) -> ToolOutcome {
        match call.name == NAME {
            true => self.look(call, ctx, cancel),
            false => self.inner.execute_cancellable(call, ctx, cancel),
        }
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.inner.why_missing(tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_read_however_the_line_is_marked() {
        let text = "The list is done. Open: questions: none.\n\
                    Open: https://lists.example/a?b=c:d\n- **Open:** the Notes app, \"Trip\"\n\
                    * Before: /tmp/old.html\nOpen:\nOpening: hours";
        let found = places(text);
        assert_eq!(
            found.open,
            ["https://lists.example/a?b=c:d", "the Notes app, \"Trip\""]
        );
        assert_eq!(found.before, ["/tmp/old.html"]);
    }
}
