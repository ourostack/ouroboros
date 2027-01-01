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

/// `vault item get`, with or without a flag such as `--why` between the words.
#[allow(clippy::expect_used)]
static GET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bvault\s+(?:-.*\s)?item\s+(?:-.*\s)?get\b").expect("a valid pattern")
});

/// Where one command ends and another begins, once quotes are gone.
#[allow(clippy::expect_used)]
static NEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[;&|\n`]|[$<>]\(").expect("a valid pattern"));

/// Programs that only search for or record the words.
const ONLY_MENTION: [&str; 5] = ["grep", "egrep", "rg", "git", "gh"];

/// Programs that only say the words, while nothing in the command could run what they say.
const ONLY_SAY: [&str; 2] = ["echo", "printf"];

/// A function named like one of those, whose body does run.
#[allow(clippy::expect_used)]
static DEFINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\S+\s*\(\s*\)").expect("a valid pattern"));

/// A pipe, a variable or a substitution, which could run what [`ONLY_SAY`] says.
#[allow(clippy::expect_used)]
static COULD_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[$`|]|[<>]\(").expect("a valid pattern"));

/// `cat` writing a here-document to a file, up to the first line of its text. With its end word in quotes, the shell reads
/// nothing in that text.
#[allow(clippy::expect_used)]
static WRITES_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    let end = r#"<<[ \t]*(?:'(\w+)'|"(\w+)")"#;
    let file = r"[ \t]+>>?[ \t]*[\w./~-]+";
    Regex::new(&format!(
        r"(?:^|[;&|\n])[ \t]*cat(?:{file}[ \t]+{end}|[ \t]+{end}{file})[ \t]*\n"
    ))
    .expect("a valid pattern")
});

/// `command` without the text it only writes to files. What it can't tell apart stays in.
fn without_written_text(command: &str) -> String {
    let mut kept = String::new();
    let mut rest = command;
    while let Some(found) = WRITES_TEXT.captures(rest) {
        let Some(start) = found.get(0) else { break };
        // Any of these could mean the shell doesn't read this `cat` as a command.
        if rest[..start.start()].contains(['\'', '"', '\\', '<', '#', '`']) {
            break;
        }
        let end = (1..found.len()).find_map(|i| found.get(i));
        let text = &rest[start.end()..];
        let mut read = 0;
        let ends = text.split_inclusive('\n').find_map(|line| {
            read += line.len();
            (Some(line.trim_end_matches('\n')) == end.map(|e| e.as_str())).then_some(read)
        });
        let Some(ends) = ends else { break };
        kept.push_str(&rest[..start.end()]);
        rest = &text[ends..];
    }
    kept + rest
}

/// Programs that pass on what they read, so the value would be this call's output, and ones that run another program,
/// which could be one of those.
const SHOWS: &str = "awk base bat cat column cut dd echo egrep expand fmt fold gawk grep head hexdump iconv jq less more nl od openssl paste pr printf rev rg sed sort strings tac tail tee tr uniq xxd yq \
    ! builtin busybox caffeinate command doas env eval exec nice nohup script setsid source stdbuf sudo time timeout uv uvx xargs";

/// Programs that take a script's path, and without one run or show whatever they are given.
const TAKES_SCRIPT: &str = "bash bun dash deno fish ksh node osascript perl php python ruby sh zsh";

/// Why the shell won't run `command` for the agent whose bundle this is, if it reads a vault item other than straight into
/// another command.
pub(crate) fn refusal(command: &str, trust: Trust, bundle: &Path) -> Option<String> {
    // A shell joins continued lines before it reads a word, but not after a comment, so both readings count.
    let joined = &command.replace("\\\r\n", "").replace("\\\n", "");
    let reads = [command, joined].into_iter().any(|text| {
        let bare = without_written_text(text).replace(['\'', '"', '\\'], "");
        let said = !COULD_RUN.is_match(&bare);
        NEXT.split(&bare).any(|part| {
            let program = part.split_whitespace().next().map_or("", name);
            GET.is_match(part)
                && (DEFINES.is_match(part)
                    || !ONLY_MENTION.contains(&program) && !(said && ONLY_SAY.contains(&program)))
        })
    });
    if !reads {
        return None;
    }
    let parts = pipeline(joined);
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
            // `python3.12` as `python`.
            let program = name(&to[0]).trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
            let listed = |list: &str| list.split_whitespace().any(|p| p == program);
            let script = to.get(1).is_some_and(|word| {
                !word.starts_with('-')
                    && (!word.starts_with('/') || Path::new(word).extension().is_some())
            });
            if owners != [agent] {
                "an agent reads only its own vault"
            } else if listed(SHOWS) || (listed(TAKES_SCRIPT) && !script) {
                "that command would show the value in this chat, or could"
            } else if program.is_empty() || program.contains('=') || GET.is_match(&to.join(" ")) {
                "the value has to go to a command that uses it"
            } else {
                return None;
            }
        }
        _ => "this shell's output is kept in the chat",
    };
    let agent = ouro_core::ouro_cli::shell_word(agent);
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
