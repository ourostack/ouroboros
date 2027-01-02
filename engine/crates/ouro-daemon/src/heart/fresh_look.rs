//! The first look at finished work: a handed-off job that made something is opened by a turn that
//! knows only what the person wrote, before the chat that asked hears that it is done.
//!
//! [`crate::heart::hand_off`]'s scan starts one and waits for it. It is a one-time task in a
//! session of its own, and what it is given is all it knows: it has neither the job's brief and
//! report nor the agent's cards, memory and other chats.

use crate::hands::desk;
use ouro_core::ToolExecutor;
use ouro_core::subagent::NarrowedTools;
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
