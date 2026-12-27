//! Keeps a value saved in the agent's vault out of the conversation.
//!
//! A shell call's output goes into the chat and the agent's database. `ouro vault item get` writes only to a pipe, but the pipe
//! this shell reads output through looks the same to it. So the shell runs it only as
//! `ouro vault item get --agent <itself> ... | <a command that uses the value>`. v1's shell has the same rule in
//! `src/repertoire/guardrails.ts`, and both are tested on `tests/vault_pipe_cases.json`.
//!
//! This catches mistakes, not intent: a script the agent writes can still do what it likes.

use ouro_core::Trust;
use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

#[allow(clippy::expect_used)]
static GET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bvault\s+item\s+get\b").expect("a valid pattern"));

/// Programs that only search for or record the words.
const ONLY_MENTION: [&str; 5] = ["grep", "egrep", "rg", "git", "gh"];

/// Programs that pass on what they read, so the value would be this call's output.
const DISPLAY: [&str; 20] = [
    "awk", "base64", "cat", "cut", "grep", "head", "hexdump", "jq", "less", "more", "nl", "od",
    "rev", "sed", "sort", "strings", "tail", "tee", "tr", "xxd",
];

/// Programs that run the command after them.
const RUNNERS: [&str; 6] = ["command", "env", "exec", "nohup", "sudo", "time"];

/// Why the shell won't run `command` for the agent whose bundle this is, if it reads a vault item other than straight into
/// another command.
pub(crate) fn refusal(command: &str, trust: Trust, bundle: &Path) -> Option<String> {
    let bare = command.replace(['\'', '"', '\\'], "");
    let reads = bare
        .split([';', '&', '|', '\n', '(', ')', '`'])
        .any(|part| {
            let program = part.split_whitespace().next().map_or("", name);
            GET.is_match(part) && !ONLY_MENTION.contains(&program)
        });
    if !reads {
        return None;
    }
    let parts = pipeline(command);
    if let Some([get]) = parts.as_deref()
        && name(&get[0]) == "ouro"
        && (get.get(1).is_some_and(|word| word == "help")
            || get.iter().any(|word| word == "--help" || word == "-h"))
    {
        return None;
    }
    if trust != Trust::Family {
        return Some("reading a vault item needs Family trust, so nothing ran".into());
    }
    let agent = bundle.file_name().unwrap_or_default().to_string_lossy();
    let agent = agent.strip_suffix(".ouro").unwrap_or(&agent);
    let why = match parts.as_deref() {
        Some([get, to])
            if name(&get[0]) == "ouro" && get[1..].starts_with(&GET_WORDS.map(String::from)) =>
        {
            let owners: Vec<_> = get
                .windows(2)
                .filter(|w| w[0] == "--agent")
                .map(|w| &w[1])
                .collect();
            let program = to
                .iter()
                .find(|word| !word.contains('=') && !RUNNERS.contains(&name(word)))
                .map_or("", |word| name(word));
            if owners != [agent] {
                "an agent reads only its own vault"
            } else if DISPLAY.contains(&program) {
                "that command would show the value in this chat"
            } else if program.is_empty() || GET.is_match(&to.join(" ")) {
                "the value has to go to a command that uses it"
            } else {
                return None;
            }
        }
        _ => "this shell's output is kept in the chat",
    };
    Some(format!(
        "a vault value goes only through one pipe into the command that uses it, and nothing ran: {why}. Fix: run `ouro vault item get --agent {agent} --item <path> | <command that reads it on stdin>`, with no other operator, `$` or backtick. Put anything longer in a script that reads stdin and pipe to that"
    ))
}

const GET_WORDS: [&str; 3] = ["vault", "item", "get"];

/// `/a/b/ouro` as `ouro`.
fn name(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// The words of `command`'s one or two parts, when a single `|` is the only thing in it a shell would act on.
fn pipeline(command: &str) -> Option<Vec<Vec<String>>> {
    let mut parts = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = command.trim().chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.get_or_insert_default().push(c),
            (_, '$' | '`') => return None,
            (_, '\\') => word.get_or_insert_default().push(chars.next()?),
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, ';' | '&' | '<' | '>' | '(' | ')' | '#' | '\n') => return None,
            (None, '|') => {
                parts.last_mut()?.extend(word.take());
                parts.push(Vec::new());
            }
            (None, c) if c.is_whitespace() => parts.last_mut()?.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    parts.last_mut()?.extend(word.take());
    (quote.is_none() && parts.len() <= 2 && parts.iter().all(|p| !p.is_empty())).then_some(parts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_vault_value_goes_only_into_the_command_that_uses_it() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/vault_pipe_cases.json")).unwrap();
        let bundle = Path::new("/bundles/fixture.ouro");
        let list = |name: &str| {
            let list = cases[name].as_array().unwrap().iter();
            list.map(|c| c.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        for command in list("runs_for_family") {
            assert_eq!(refusal(&command, Trust::Family, bundle), None, "{command}");
            assert!(
                refusal(&command, Trust::Friend, bundle).is_some(),
                "{command}"
            );
        }
        for command in list("runs_for_a_friend") {
            assert_eq!(refusal(&command, Trust::Friend, bundle), None, "{command}");
            assert_eq!(refusal(&command, Trust::Family, bundle), None, "{command}");
        }
        for command in list("never_runs") {
            let why = refusal(&command, Trust::Family, bundle);
            assert!(
                why.is_some_and(|w| w.contains("--agent fixture")),
                "{command}"
            );
        }
    }
}
