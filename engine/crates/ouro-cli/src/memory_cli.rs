//! `ouro-v2 memory search`, `obligations`, `sessions` and `friction add`: what the agent
//! remembers, the promises it owes, the conversations it has had, and recording what got in its
//! way, from a shell.
//!
//! - Memory and promises go through `look_up`, the agent's own tool ([`MemoryTools`]), so
//!   the CLI ranks, filters, resolves friends and cites exactly as the agent does: FTS5 BM25
//!   plus recency over `state/ouro.db`, each record's open or closed state read from the record
//!   itself. Neither command creates `state/ouro.db`; refreshing its search index is all they
//!   write.
//! - Sessions come from the database and any histories saved only on disk. Reading them
//!   never starts the runtime or migrates the database.
//! - `friction add` runs the agent's own `report_friction` tool ([`DaemonTools`]), so a record
//!   filed from a shell or a script has the same shape, fingerprint and reopening as one the
//!   agent files.
//!
//! Every reply leaves through [`finish`], which passes the text, the summary, the data, the next
//! steps and the error through the bundle's [`SecretRedactor`]. Text is cut to length only after
//! it is redacted, so a cut never leaves part of a secret behind.

use crate::ax::{
    AxErrorShape, AxRef, EXIT_ERROR, OutcomeBuilder, Postcondition, TOOL_NAME, did_you_mean,
    error_line, next_step, one_line,
};
use crate::{ExecResult, Parsed, Usage, arg, daemon_error_outcome, failure, flag};
use ouro_arc::{
    ArcStore, DEFAULT_MEMORY_LIMIT, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, MAX_LISTED_RECORDS,
    MAX_MEMORY_LIMIT, Moment, MomentKind, Span, bundle_db_path, format_iso8601_utc,
    message_excerpt,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_daemon::{
    ConversationSummary, Daemon, DaemonError, DaemonTools, MemoryTools, PROMISE_KINDS,
    parse_promise_ref, who_sent, who_sessions_are_with,
};
use ouro_mind::prompt::neutralize_turn_context_tags;
use serde_json::{Value, json};
use std::sync::Arc;

/// Most sessions `sessions` lists, and most messages `sessions --show` shows, without `--limit`.
pub(crate) const SESSIONS_DEFAULT_LIMIT: usize = 20;
/// The most `--limit` may ask `sessions` for.
pub(crate) const SESSIONS_MAX_LIMIT: usize = 200;
/// The most `--limit` may ask `obligations` for: one short of what a recall lists, so the reply
/// can say whether there are more. 200: slugger 12-30, the same as `sessions`; guess, not measured.
pub(crate) const OBLIGATIONS_MAX_LIMIT: usize = MAX_LISTED_RECORDS - 1;
/// Characters of one message `sessions --show` gives before cutting it.
const MESSAGE_CHARS: usize = 2_000;
/// Characters of one title, snippet or message on a line of text.
const LINE_CHARS: usize = 160;
/// Characters of a quoted promise or proposed psyche line on a line of text.
const QUOTE_CHARS: usize = 80;
/// Session ids a `session_not_found` refusal lists as valid.
const VALID_SESSIONS: usize = 10;
/// The session the CLI's recall runs under, as each of the agent's tool calls runs under one.
pub(crate) const CLI_SESSION: &str = "ouro-v2-cli";

/// `--limit`, which the parser has already held to its range, or `default`.
fn limit(p: &Parsed, default: usize) -> usize {
    flag(p, "limit")
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

pub(crate) use ouro_core::ouro_cli::{path_word, shell_word};

/// ` --bundle <path>` for the follow-up commands a reply suggests, so running one reaches the
/// same agent; empty when this command was given no agent, since they find it the same way.
fn bundle_scope(p: &Parsed, daemon: &Daemon) -> String {
    if flag(p, "bundle").is_none() && flag(p, "agent").is_none() {
        return String::new();
    }
    format!(
        " --bundle {}",
        shell_word(&daemon.bundle().root().display().to_string())
    )
}

/// The first `n` characters of `text`, stopping short of a `[REDACTED:…]` marker the cut would
/// split, so a cut never leaves half a marker behind.
fn take_chars(text: &str, n: usize) -> String {
    let mut out: String = text.chars().take(n).collect();
    if let Some(open) = out.rfind('[')
        && !out[open..].contains(']')
        && text[open..].starts_with("[REDACTED:")
    {
        out.truncate(open);
    }
    out
}

/// `text` on one line and at most `max` characters, ending in `…` when cut.
fn clip(text: &str, max: usize) -> String {
    let line = one_line(text);
    if line.chars().count() <= max {
        return line;
    }
    let mut out = take_chars(&line, max.saturating_sub(1));
    out.push('…');
    out
}

/// `text` as written but at most `max` characters, ending in `…` when cut, and whether it was.
fn cut(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_string(), false);
    }
    let mut out = take_chars(text, max.saturating_sub(1));
    out.push('…');
    (out, true)
}

/// `1 episode`, `2 episodes`.
pub(crate) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub(crate) fn agent_ref(agent: &str) -> AxRef {
    AxRef {
        kind: "agent".into(),
        id: agent.to_string(),
        name: None,
    }
}

fn conversation_ref(session: &str) -> AxRef {
    AxRef {
        kind: "conversation".into(),
        id: session.to_string(),
        name: None,
    }
}

/// The reply, every string in it redacted: the one way out of these commands.
pub(crate) fn finish(mut out: OutcomeBuilder, text: &str, redactor: &SecretRedactor) -> ExecResult {
    out.summary = redactor.redact(&out.summary);
    out.postcondition.how = redactor.redact(&out.postcondition.how);
    if let Some(target) = out.target.as_mut() {
        target.id = redactor.redact(&target.id);
        target.name = target.name.as_deref().map(|name| redactor.redact(name));
    }
    out.data = out.data.map(|data| redactor.redact_value(&data));
    for step in &mut out.next {
        step.command = redactor.redact(&step.command);
        step.why = redactor.redact(&step.why);
    }
    let text = match out.error.as_mut() {
        Some(error) => {
            error.thing = redactor.redact(&error.thing);
            error.problem = redactor.redact(&error.problem);
            error.fix = error.fix.as_deref().map(|fix| redactor.redact(fix));
            error.valid = error
                .valid
                .as_ref()
                .map(|valid| valid.iter().map(|v| redactor.redact(v)).collect());
            error.detail = error.detail.as_ref().map(|d| redactor.redact_value(d));
            error_line(TOOL_NAME, error)
        }
        None => redactor.redact(text),
    };
    ExecResult::Outcome {
        outcome: Box::new(out),
        text,
    }
}

/// `state/ouro.db` could not be opened or searched.
fn store_failure(action: &str, problem: String, daemon: &Daemon) -> OutcomeBuilder {
    failure(
        action,
        "arc_store_error",
        problem,
        format!(
            "confirm no other process holds an exclusive lock on `{}`, then retry; `{TOOL_NAME} doctor` checks the bundle",
            bundle_db_path(daemon.bundle().root()).display()
        ),
    )
}

/// A saved history could not be read.
fn history_failure(action: &str, e: &DaemonError) -> OutcomeBuilder {
    let fix = match e {
        DaemonError::Arc(_) => "check state/ouro.db with `ouro-v2 doctor` before retrying",
        _ => {
            "check the session history in state/ouro.db and its file in state/sessions before retrying"
        }
    };
    daemon_error_outcome(action, e, "agent-runnable", fix)
}

fn session_store(daemon: &Daemon) -> Result<Option<ArcStore>, String> {
    ArcStore::open_for_status(&bundle_db_path(daemon.bundle().root())).map_err(|e| e.to_string())
}

/// `state/ouro.db` when it is there; these commands never create it.
fn open_store(daemon: &Daemon) -> Result<Option<ArcStore>, String> {
    let path = bundle_db_path(daemon.bundle().root());
    if !path.is_file() {
        return Ok(None);
    }
    ArcStore::open(&path).map(Some).map_err(|e| e.to_string())
}

/// The reply when `state/ouro.db` does not exist yet: nothing is remembered, and nothing was
/// created.
fn no_store(
    action: &str,
    agent: &str,
    scope: &str,
    summary: String,
    mut data: Value,
    redactor: &SecretRedactor,
) -> ExecResult {
    data["db_present"] = json!(false);
    let text = format!("{summary}: {agent} has no memory store yet (no state/ouro.db)");
    let mut out = OutcomeBuilder::done(action, &text);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "found no state/ouro.db, so nothing is remembered yet; nothing was created".into(),
    };
    out.data = Some(data);
    out.next = vec![next_step(
        format!("{TOOL_NAME} migrate-arc{scope} --json"),
        "create state/ouro.db, importing any v1 arc/ records, so there is memory to search",
    )];
    finish(out, &text, redactor)
}

fn memory_tools(daemon: &Daemon, store: ArcStore) -> MemoryTools {
    MemoryTools::new(
        daemon.bundle().root().to_path_buf(),
        Arc::new(store),
        daemon.clock(),
        daemon.redactor(),
    )
}

/// Runs the agent's own `look_up` tool over `store` at family trust (this CLI is run by the
/// bundle's owner) and returns its reply, which the tool has already redacted.
fn recall(daemon: &Daemon, agent: &str, store: ArcStore, input: Value) -> Result<Value, String> {
    let tools = memory_tools(daemon, store).with_most_hits(MAX_LISTED_RECORDS);
    let call = ToolCall {
        id: CLI_SESSION.into(),
        name: "look_up".into(),
        input,
    };
    let ctx = ToolContext {
        bundle_id: agent.to_string(),
        session_id: CLI_SESSION.into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    };
    let outcome = tools.execute(&call, &ctx);
    if outcome.is_error {
        return Err(outcome.content);
    }
    serde_json::from_str(&outcome.content)
        .map_err(|e| format!("look_up replied with text that is not JSON ({e})"))
}

/// A recalled memory as text: its citation, title and due time, then the passage that matched.
fn hit_lines(hit: &Value, with_snippet: bool) -> Vec<String> {
    let cite = hit["cite"].as_str().unwrap_or_default();
    let title = clip(hit["title"].as_str().unwrap_or_default(), LINE_CHARS);
    let due = hit["due"]
        .as_str()
        .map(|due| format!(", due {}", clip(due, QUOTE_CHARS)))
        .unwrap_or_default();
    let to = hit["friend_ids"]
        .as_array()
        .filter(|ids| !ids.is_empty() && !with_snippet)
        .map(|ids| {
            let ids: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
            format!(", to {}", ids.join(", "))
        })
        .unwrap_or_default();
    let newer = hit["newer_entry"]
        .as_str()
        .map(|day| format!(" (newer entry: {day})"))
        .unwrap_or_default();
    let found_as = hit["found_as"]
        .as_str()
        .map(|found_as| format!(" ({found_as})"))
        .unwrap_or_default();
    let mut lines = vec![format!("  {cite} {title}{due}{to}{newer}{found_as}")];
    let snippet = clip(hit["snippet"].as_str().unwrap_or_default(), LINE_CHARS);
    if with_snippet && !snippet.is_empty() && snippet != title {
        lines.push(format!("      {snippet}"));
    }
    lines
}

/// What a search from a shell has to go by.
const WORDS_ONLY: &str = "only these words, so what was written in others may be missing";

/// The newest `limit` messages sent or received that have every word of `query`, and whether
/// there are more. Each has the words around the match and the command that prints it whole.
fn matching_messages(
    daemon: &Daemon,
    agent: &str,
    store: &ArcStore,
    query: &str,
    limit: usize,
    scope: &str,
) -> Result<(Vec<Value>, bool), String> {
    let redactor = daemon.redactor();
    let sent_or_received = |m: &Moment| {
        matches!(
            m.kind,
            MomentKind::Sent | MomentKind::Unconfirmed | MomentKind::Received
        )
    };
    let timeline = store
        .timeline(&Span::default())
        .map_err(|e| e.to_string())?;
    let mut found: Vec<(&Moment, String)> = timeline
        .iter()
        .filter(|m| sent_or_received(m) && message_excerpt(&m.text, query).is_some())
        // Redacted before it is cut, since a secret cut in two no longer looks like one.
        .filter_map(|m| {
            Some((
                m,
                message_excerpt(&redactor.redact_elsewhere(&m.text), query)?,
            ))
        })
        .take(limit + 1)
        .collect();
    let more = found.len() > limit;
    found.truncate(limit);
    let root = daemon.bundle().root();
    let messages: Vec<&Moment> = found.iter().map(|(m, _)| *m).collect();
    let sessions: Vec<&str> = messages.iter().map(|m| m.session.as_str()).collect();
    let with = who_sessions_are_with(store, root, &sessions).map_err(|e| e.to_string())?;
    let from = who_sent(store, root, &messages);
    let shown = found
        .iter()
        .zip(with)
        .zip(from)
        .map(|(((m, excerpt), with), from)| {
            let received = m.kind == MomentKind::Received;
            // One person's chat says who wrote even when the message has no id for them.
            let from = with
                .as_ref()
                .filter(|with| !with.group)
                .map(|with| with.name.clone())
                .or(from);
            json!({
                "id": m.key,
                "session": m.session,
                "with": with,
                "from": if received { from } else { Some(agent.to_string()) },
                "at": format_iso8601_utc(m.at_ms),
                "excerpt": excerpt,
                "whole": format!("{TOOL_NAME} sessions --message {}{scope}", shell_word(&m.key)),
            })
        });
    Ok((shown.collect(), more))
}

/// A matching message as text: when, who from, which session, the words around the match, then
/// the command that prints it whole.
fn message_lines(message: &Value) -> [String; 3] {
    let said = |key: &str| message[key].as_str().unwrap_or_default();
    let from = message["from"]
        .as_str()
        .map(|from| format!(" from {}", clip(from, QUOTE_CHARS)))
        .unwrap_or_default();
    let day = said("at").split('T').next().unwrap_or_default();
    [
        format!("  [message {day}]{from} in session `{}`", said("session")),
        // Already short, and cutting it again could cut the match off.
        format!("      {}", one_line(said("excerpt"))),
        format!("      whole: {}", said("whole")),
    ]
}

/// Says in `data` and `lines` how to read a link whole, when `data` hides one's key.
fn say_whole_link(data: &mut Value, lines: &mut Vec<String>) {
    if data.to_string().contains(ouro_core::redact::LINK_KEY) {
        let how = ouro_daemon::recent_exchange::WHOLE_LINK_IN_RECORD;
        data["hidden"] = json!(how);
        lines.push(how.to_string());
    }
}

/// `ouro-v2 memory search <query...> [--kind <kind>] [--limit N]`.
pub(crate) fn search(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let query = one_line(arg(p, "query").unwrap_or_default());
    let kind = flag(p, "kind");
    let limit = limit(p, DEFAULT_MEMORY_LIMIT);
    let scope = bundle_scope(p, daemon);
    let within = kind.map(|k| format!(" in {k}")).unwrap_or_default();
    let store = match open_store(daemon) {
        Ok(Some(store)) => store,
        Ok(None) => {
            return no_store(
                "memory search",
                agent,
                &scope,
                format!("nothing{within} matches `{query}`"),
                json!({
                    "query": query,
                    "kind": kind,
                    "limit": limit,
                    "hit_count": 0,
                    "hits": [],
                    "message_count": 0,
                    "more_messages": false,
                    "messages": [],
                }),
                &redactor,
            );
        }
        Err(problem) => {
            return finish(
                store_failure("memory search", problem, daemon),
                "",
                &redactor,
            );
        }
    };
    let mut input = json!({"query": query, "limit": limit});
    if let Some(kind) = kind {
        input["kinds"] = json!([kind]);
    }
    // Messages are no kind of memory, so --kind leaves them out.
    let messages = match kind {
        Some(_) => Ok((Vec::new(), false)),
        None => matching_messages(daemon, agent, &store, &query, limit, &scope),
    };
    let searched = messages
        .and_then(|messages| recall(daemon, agent, store, input).map(|reply| (reply, messages)));
    let (mut reply, (messages, more_messages)) = match searched {
        Ok(searched) => searched,
        Err(problem) => {
            return finish(
                store_failure("memory search", problem, daemon),
                "",
                &redactor,
            );
        }
    };
    let hits = reply["hits"].as_array().cloned().unwrap_or_default();
    let shown_query = reply["query"].as_str().unwrap_or_default().to_string();
    // A shell search has no other wordings to offer, so it isn't told to call again with them.
    reply["searched"] = json!(WORDS_ONLY);
    reply["kind"] = json!(kind);
    reply["limit"] = json!(limit);
    reply["db_present"] = json!(true);

    reply["message_count"] = json!(messages.len());
    reply["more_messages"] = json!(more_messages);
    reply["messages"] = json!(messages);

    let memories = count(hits.len(), "memory", "memories");
    let said = count(messages.len(), "message", "messages");
    let found = match (hits.len(), messages.len()) {
        (0, 0) => "nothing".to_string(),
        (_, 0) => memories,
        (0, _) => said,
        _ => format!("{memories} and {said}"),
    };
    let matches = if hits.len() + messages.len() > 1 {
        "match"
    } else {
        "matches"
    };
    let summary = format!("{found}{within} {matches} `{shown_query}`");
    let mut lines = Vec::new();
    // Recall already falls back to any one word matching, so fewer words find no more memories.
    let fewer = kind.is_none() && messages.is_empty() && shown_query.contains(' ');
    if hits.is_empty() && messages.is_empty() {
        let widen = if kind.is_some() {
            "try other words, or drop --kind"
        } else if fewer {
            "try other words, or fewer, since a message is found only when it has them all"
        } else {
            "try other words"
        };
        lines.push(format!("{summary}; {widen}"));
    } else {
        lines.push(format!(
            "{summary}, {}:",
            reply["order"].as_str().unwrap_or_default()
        ));
        for hit in &hits {
            lines.extend(hit_lines(hit, true));
        }
        for message in &messages {
            lines.extend(message_lines(message));
        }
        if more_messages {
            let see = if limit < MAX_MEMORY_LIMIT {
                format!("`--limit {MAX_MEMORY_LIMIT}` shows up to {MAX_MEMORY_LIMIT}")
            } else {
                "add a word to narrow them".to_string()
            };
            lines.push(format!("  … and more messages; {see}"));
        }
        if fewer {
            lines.push(
                "No message has all of these words; fewer may find one. Who sent it isn't searched."
                    .to_string(),
            );
        }
        lines.push(format!("Searched {WORDS_ONLY}."));
    }
    say_whole_link(&mut reply, &mut lines);
    let mut out = OutcomeBuilder::done("memory search", &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "refreshed state/ouro.db's memory index, searched it for every word, then ranked its lines for warnings and close matches; open or closed state comes from each canonical record; without --kind, also looked for every word in each message the journal has as sent or received".into(),
    };
    out.data = Some(reply);
    out.next = Vec::new();
    if hits.is_empty() && kind.is_some() {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} memory search {}{scope} --json",
                shell_word(&shown_query)
            ),
            "search every kind of memory, and messages",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}

/// Whether `look_up` refused `--friend`: no friend, or more than one, goes by it.
fn is_friend_problem(problem: &str) -> bool {
    problem.starts_with("no friend matches")
        || problem.starts_with("friend `")
        || problem.contains("could mean more than one friend")
}

/// The refusal for a `--friend` that names no friend, or more than one: the tool's own words,
/// split into the problem and the fix.
fn friend_failure(friend: &str, problem: &str) -> OutcomeBuilder {
    let code = if problem.contains("could mean more than one friend") {
        "friend_ambiguous"
    } else {
        "friend_not_found"
    };
    let (problem, fix) = match problem.split_once("; pass ") {
        Some((head, _)) if problem.ends_with("(no friend records yet)") => (
            head.to_string(),
            "drop --friend: this bundle has no friend records in friends/ yet".to_string(),
        ),
        Some((head, rest)) => (head.to_string(), format!("pass {rest}")),
        None => (
            problem.to_string(),
            "repair that friend's file in friends/, then retry".to_string(),
        ),
    };
    OutcomeBuilder::failed(
        "obligations",
        AxErrorShape {
            code: code.into(),
            exit: EXIT_ERROR,
            thing: if friend.is_empty() {
                "--friend".to_string()
            } else {
                format!("--friend {friend}")
            },
            problem,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        },
    )
}

/// A count from a JSON number, or 0.
fn as_count(value: &Value) -> usize {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

/// `ouro-v2 obligations [--show <id> | --status pending|closed|all --friend <friend> --limit N]`.
pub(crate) fn obligations(p: &Parsed, daemon: &Daemon, agent: &str) -> Result<ExecResult, Usage> {
    let Some(id) = flag(p, "show") else {
        return Ok(list_promises(p, daemon, agent));
    };
    if let Some(narrows) = ["status", "friend", "limit"]
        .into_iter()
        .find(|name| flag(p, name).is_some())
    {
        return Err(Usage {
            thing: format!("--{narrows}"),
            problem: format!("--{narrows} narrows the list, and --show shows one promise"),
            fix: format!("drop --{narrows} to show the promise, or drop --show to list promises"),
            valid: vec!["--show <promise-id>".into(), format!("--{narrows} <value>")],
        });
    }
    Ok(show_promise(p, daemon, id))
}

/// A record's time as text: ISO text as it is, epoch milliseconds (which v1 wrote) as ISO.
fn when(value: &Value) -> Option<String> {
    match value {
        Value::String(at) if !at.trim().is_empty() => Some(one_line(at)),
        Value::Number(ms) => ms.as_u64().map(format_iso8601_utc),
        _ => None,
    }
}

/// `label: text`, every line after the first indented under it.
fn labelled(label: &str, text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(one_line)
        .filter(|line| !line.is_empty())
        .collect();
    format!("  {label}: {}", lines.join("\n    "))
}

/// What a promise's record says, one labelled line for each thing it has.
fn promise_lines(shown: &Value) -> Vec<String> {
    let record = &shown["record"];
    let mut lines = vec![format!("{}:", shown["cite"].as_str().unwrap_or_default())];
    let mut say = |label: &str, text: Option<String>| {
        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
            lines.push(labelled(label, &text));
        }
    };
    let text = |value: &Value| value.as_str().map(str::to_string);
    let promise = text(&shown["promise"]);
    let words = text(&record["words"]).filter(|words| Some(words) != promise.as_ref());
    say("Promise", promise);
    say("Asked for, in their words", words);
    let to = match shown["friend"]["id"].as_str() {
        Some("self") => Some("itself".to_string()),
        id => shown["friend"]["name"].as_str().or(id).map(str::to_string),
    };
    say("To", to);
    for step in record["steps"].as_array().into_iter().flatten() {
        let step_text = step["step"].as_str().unwrap_or_default();
        match step["done"].as_str() {
            Some(done) => say("Step done", Some(format!("{step_text} ({done})"))),
            None => say("Step left", Some(step_text.to_string())),
        }
    }
    say("Made", when(&record["createdAt"]));
    let channel = text(&record["origin"]["channel"]).filter(|channel| channel != "session");
    say(
        "In conversation",
        text(&record["origin"]["key"]).map(|key| match channel {
            Some(channel) if !key.starts_with(&channel) => format!("{key}, on {channel}"),
            _ => key,
        }),
    );
    say("Due", when(&record["dueAt"]));
    let open = shown["open"] != json!(false);
    say("Kept by", text(&record["keptBy"]));
    say(
        "Answer goes to",
        text(&record["returnTarget"]).map(|target| match target.as_str() {
            "deferred" => "no one yet: v1 put off returning it".into(),
            _ => target.replace('-', " "),
        }),
    );
    say("Next", text(&record["nextAction"]));
    say(
        "Latest note",
        text(&record["latestNote"]).or_else(|| text(&record["note"])),
    );
    // v1 stamped this when it queued the answer, so it doesn't prove anyone got it.
    say("Return recorded", when(&record["returnedAt"]));
    say("Evidence", text(&record["returnEvidenceRef"]));
    say(
        "Closed",
        ["closedAt", "fulfilledAt", "cancelledAt"]
            .iter()
            .find_map(|at| when(&record[*at]))
            .filter(|_| !open),
    );
    lines
}

/// One promise in full.
fn show_promise(p: &Parsed, daemon: &Daemon, requested: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let scope = bundle_scope(p, daemon);
    let list = format!("{TOOL_NAME} obligations --status all{scope}");
    let not_found = |problem: String, fix: String, valid: Vec<String>| {
        let mut out = failure("obligations", "obligation_not_found", problem, fix);
        if let Some(error) = out.error.as_mut() {
            error.thing = format!("--show {requested}");
            error.valid = Some(valid);
        }
        finish(out, "", &redactor)
    };
    let id = match parse_promise_ref(requested) {
        Ok(id) => id,
        Err(problem) => {
            return not_found(
                problem,
                format!("run `{list}` and pass one of the promise ids it lists"),
                Vec::new(),
            );
        }
    };
    let store = match open_store(daemon) {
        Ok(Some(store)) => store,
        Ok(None) => {
            return not_found(
                format!(
                    "no promise has the id `{id}`: there is no memory store yet (no state/ouro.db)"
                ),
                format!(
                    "run `{TOOL_NAME} migrate-arc{scope}` to create it with any v1 records, then `{list}`"
                ),
                Vec::new(),
            );
        }
        Err(problem) => {
            return finish(store_failure("obligations", problem, daemon), "", &redactor);
        }
    };
    let ids: Result<Vec<String>, String> = PROMISE_KINDS
        .iter()
        .map(|kind| store.list(kind).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()
        .map(|lanes| lanes.into_iter().flatten().map(|r| r.id).collect());
    let shown = match memory_tools(daemon, store).promise(&id) {
        // Before anything is clipped: a secret cut short no longer looks like one.
        // Asked for by its id, so its links are whole, as a message's are in `sessions --message`.
        Ok(shown) => shown.map(|shown| redactor.redact_value(&shown)),
        Err(problem) => {
            return finish(store_failure("obligations", problem, daemon), "", &redactor);
        }
    };
    let Some(shown) = shown else {
        let ids = match ids {
            Ok(ids) => ids,
            Err(problem) => {
                return finish(store_failure("obligations", problem, daemon), "", &redactor);
            }
        };
        let known: Vec<&str> = ids.iter().map(String::as_str).collect();
        let fix = match did_you_mean(&id, &known) {
            Some(close) => format!(
                "run `{TOOL_NAME} obligations --show {}{scope}` for the closest id, or `{list}` to list them",
                shell_word(&close)
            ),
            None if ids.is_empty() => "this agent has no promises, open or closed".into(),
            None => format!("run `{list}` and pass one of the promise ids it lists"),
        };
        let problem = format!("no promise has the id `{id}`");
        let valid = ids.into_iter().take(VALID_SESSIONS).collect();
        return not_found(problem, fix, valid);
    };
    let state = match shown["open"].as_bool() {
        Some(false) => "closed",
        _ => "open",
    };
    let mut out = OutcomeBuilder::done("obligations", format!("promise `{id}`, {state}"));
    out.target = Some(AxRef {
        kind: "obligation".into(),
        id: id.clone(),
        name: shown["promise"]
            .as_str()
            .map(|text| clip(text, QUOTE_CHARS)),
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "read the promise's record in state/ouro.db; secrets redacted".into(),
    };
    let session = shown["record"]["origin"]["key"]
        .as_str()
        .map(|key| daemon.canonical_session(key).into_owned())
        .filter(|session| {
            let saved = saved_sessions(daemon).unwrap_or_default();
            saved.iter().any(|s| s["id"] == session.as_str())
        });
    let text = promise_lines(&shown).join("\n");
    out.data = Some(shown);
    out.next = session
        .map(|session| {
            next_step(
                format!(
                    "{TOOL_NAME} sessions --show {}{scope} --json",
                    shell_word(&session)
                ),
                "read the conversation it was made in",
            )
        })
        .into_iter()
        .collect();
    finish(out, &text, &redactor)
}

fn list_promises(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let status = flag(p, "status").unwrap_or("pending");
    let friend = flag(p, "friend").map(str::trim);
    let limit = limit(p, MAX_MEMORY_LIMIT);
    let scope = bundle_scope(p, daemon);
    let adjective = match status {
        "pending" => "open ",
        "closed" => "closed ",
        _ => "",
    };
    if friend == Some("") {
        let out = friend_failure(
            "",
            "`--friend` is empty; pass a friend id from the bundle's friends/ folder",
        );
        return finish(out, "", &redactor);
    }
    let store = match open_store(daemon) {
        Ok(Some(store)) => store,
        Ok(None) => {
            return no_store(
                "obligations",
                agent,
                &scope,
                format!("no {adjective}promises"),
                json!({
                    "status": status,
                    "friend_query": friend,
                    "friend": null,
                    "limit": limit,
                    "count": 0,
                    "more": false,
                    "obligations": [],
                }),
                &redactor,
            );
        }
        Err(problem) => {
            return finish(store_failure("obligations", problem, daemon), "", &redactor);
        }
    };
    // One more than asked for, so the reply can say whether there are more.
    let mut input = json!({
        "kinds": [KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER],
        "limit": limit + 1,
    });
    match status {
        "pending" => input["status"] = json!("open"),
        "closed" => input["status"] = json!("closed"),
        _ => {}
    }
    if let Some(friend) = friend {
        input["friend"] = json!(friend);
    }
    let reply = match recall(daemon, agent, store, input) {
        Ok(reply) => reply,
        Err(problem) => {
            let out = match friend {
                Some(friend) if is_friend_problem(&problem) => friend_failure(friend, &problem),
                _ => store_failure("obligations", problem, daemon),
            };
            return finish(out, "", &redactor);
        }
    };
    let mut promises = reply["hits"].as_array().cloned().unwrap_or_default();
    let more = promises.len() > limit;
    promises.truncate(limit);
    for promise in &mut promises {
        let lane = if promise["kind"] == KIND_OBLIGATIONS_INNER {
            "inner"
        } else {
            "outward"
        };
        promise["lane"] = json!(lane);
    }
    let resolved = reply
        .pointer("/filters/friend")
        .cloned()
        .unwrap_or(Value::Null);
    let to = resolved["name"]
        .as_str()
        .or(resolved["id"].as_str())
        .map(|name| format!(" to {name}"))
        .unwrap_or_default();
    let n = promises.len();
    let summary = match n {
        0 => format!("no {adjective}promises{to}"),
        1 => format!("1 {adjective}promise{to}"),
        n => format!("{n} {adjective}promises{to}"),
    };
    let mut lines = Vec::new();
    if n == 0 {
        lines.push(summary.clone());
    } else {
        lines.push(format!("{summary}, newest first:"));
        for promise in &promises {
            lines.extend(hit_lines(promise, false));
        }
        if more {
            if limit < OBLIGATIONS_MAX_LIMIT {
                lines.push(format!(
                    "  … and more; `--limit {OBLIGATIONS_MAX_LIMIT}` shows up to {OBLIGATIONS_MAX_LIMIT}"
                ));
            } else {
                let narrow = if friend.is_none() {
                    "; --friend narrows it"
                } else {
                    ""
                };
                lines.push(format!(
                    "  … and more; showing {n}, the most one list shows{narrow}"
                ));
            }
        }
    }

    let mut repeat = Vec::new();
    if status != "pending" {
        repeat.push(format!(" --status {status}"));
    }
    if let Some(friend) = friend {
        repeat.push(format!(" --friend {}", shell_word(friend)));
    }
    let repeat = repeat.concat();
    let mut out = OutcomeBuilder::done("obligations", &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "listed the outward and inner obligations in state/ouro.db newest first, each open or closed as its record says and linked to friends as the agent links them".into(),
    };
    let mut data = json!({
        "status": status,
        "friend_query": friend,
        "friend": resolved,
        "limit": limit,
        "order": reply["order"],
        "count": n,
        "more": more,
        "db_present": true,
        "obligations": &promises,
    });
    say_whole_link(&mut data, &mut lines);
    out.data = Some(data);
    out.next = Vec::new();
    if more && limit < OBLIGATIONS_MAX_LIMIT {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} obligations{repeat} --limit {OBLIGATIONS_MAX_LIMIT}{scope} --json"
            ),
            format!("see up to {OBLIGATIONS_MAX_LIMIT} of them"),
        ));
    } else if more && friend.is_none() {
        out.next.push(next_step(
            format!("{TOOL_NAME} obligations{repeat} --friend <friend-id>{scope} --json"),
            "narrow the list to one friend's promises",
        ));
    } else if more && status == "all" {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} obligations --status pending{} --limit {limit}{scope} --json",
                friend
                    .map(|f| format!(" --friend {}", shell_word(f)))
                    .unwrap_or_default()
            ),
            "narrow the list to open promises",
        ));
    }
    if let Some(id) = promises.first().and_then(|promise| promise["id"].as_str()) {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} obligations --show {}{scope} --json",
                shell_word(id)
            ),
            "see the newest one in full",
        ));
    }
    if n == 0 && status == "pending" {
        let friend_flag = friend
            .map(|f| format!(" --friend {}", shell_word(f)))
            .unwrap_or_default();
        out.next.push(next_step(
            format!("{TOOL_NAME} obligations --status all{friend_flag}{scope} --json"),
            "include closed promises too",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}

/// Every saved session, most recently changed first, each under its canonical id with its
/// message count, when it last changed and its last message (which the daemon redacts).
pub(crate) fn saved_sessions(daemon: &Daemon) -> Result<Vec<Value>, DaemonError> {
    let page = daemon.conversation_summaries(usize::MAX)?;
    if let Some(error) = page.store_error {
        return Err(error.into());
    }
    Ok(page.sessions.into_iter().map(saved_session).collect())
}

fn saved_session(c: ConversationSummary) -> Value {
    let ms = c.updated_at_ms;
    json!({
        "id": c.id,
        "message_count": c.message_count,
        "updated_at_ms": ms,
        "updated_at": (ms > 0).then(|| format_iso8601_utc(ms)),
        "last_role": c.last_role,
        "last_message": c.last_preview,
    })
}

/// The refusal for a session id no saved session has, naming the closest one; `None` when
/// `session` is saved. `retry` is the command again with another session id.
fn unknown_session(
    action: &str,
    daemon: &Daemon,
    requested: &str,
    session: &str,
    scope: &str,
    retry: &dyn Fn(&str) -> String,
) -> Option<OutcomeBuilder> {
    let saved = match daemon.saved_conversation_ids() {
        Ok(saved) => saved,
        Err(e) => return Some(history_failure(action, &e)),
    };
    let ids: Vec<&str> = saved.iter().map(String::as_str).collect();
    if ids.contains(&session) {
        return None;
    }
    let fix = match did_you_mean(requested, &ids) {
        Some(close) => format!(
            "run `{}` for `{close}`, the closest saved session, or `{TOOL_NAME} sessions{scope}` to list them",
            retry(&close)
        ),
        None if ids.is_empty() => format!(
            "no session is saved yet; `{TOOL_NAME} run-turn --message <text>{scope}` starts one"
        ),
        None => {
            format!("run `{TOOL_NAME} sessions{scope}` and pass one of the session ids it lists")
        }
    };
    Some(OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: "session_not_found".into(),
            exit: EXIT_ERROR,
            thing: format!("session {requested}"),
            problem: format!("no saved session is called `{requested}`"),
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            valid: Some(
                ids.iter()
                    .take(VALID_SESSIONS)
                    .map(|id| (*id).to_string())
                    .collect(),
            ),
            detail: None,
        },
    ))
}

/// `ouro-v2 sessions [--limit N] [--show <session-id> | --message <message-id>]`.
pub(crate) fn sessions(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    match (flag(p, "message"), flag(p, "show")) {
        (Some(id), _) => show_message(p, daemon, id),
        (None, Some(requested)) => show_session(p, daemon, requested),
        (None, None) => list_sessions(p, daemon, agent),
    }
}

/// One message as its sender wrote it. It comes from the journal, because saved history also
/// holds what the harness put around it.
fn show_message(p: &Parsed, daemon: &Daemon, id: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let named = session_store(daemon).and_then(|store| match store {
        Some(store) => store.moments_named(id, None).map_err(|e| e.to_string()),
        None => Ok(Vec::new()),
    });
    let named = match named {
        Ok(named) => named,
        Err(problem) => return finish(store_failure("sessions", problem, daemon), "", &redactor),
    };
    let [message] = &named[..] else {
        let scope = bundle_scope(p, daemon);
        let (code, problem, fix) = if named.is_empty() {
            (
                "message_not_found",
                format!("no message has the id `{id}`"),
                format!(
                    "pass the `message_id` in its turn context or its `id` in `peek_session`, or run a `whole` command `{TOOL_NAME} sessions --show <session-id>{scope} --json` gives for a clipped message"
                ),
            )
        } else {
            (
                "message_ambiguous",
                format!("{} messages have the id `{id}`", named.len()),
                "pass one of the exact ids listed as valid".to_string(),
            )
        };
        let mut out = failure("sessions", code, problem, fix);
        if let Some(error) = out.error.as_mut() {
            error.valid = Some(named.into_iter().map(|m| m.key).collect());
        }
        return finish(out, "", &redactor);
    };
    let refused = message.is_hidden();
    let exact = !refused && redactor.redact(&message.text) == message.text;
    let mut out = OutcomeBuilder::done("sessions", format!("message `{id}`, whole"));
    out.target = Some(conversation_ref(&message.session));
    out.postcondition = Postcondition {
        checked: true,
        holds: (!refused).then_some(exact),
        how: if refused {
            // What a command prints stays in the chat of the agent that ran it.
            "not its words: a model refused them. The agent can open them with `peek_session`, `message` set to this id".into()
        } else if exact {
            "read from the journal exactly as it was sent".into()
        } else {
            "not an exact copy: secrets in it are shown as [REDACTED:…]".into()
        },
    };
    out.data = Some(json!({
        "id": message.key,
        "session": message.session,
        "at": format_iso8601_utc(message.at_ms),
        "refused": refused,
        "text": message.text,
    }));
    match finish(out, &message.text, &redactor) {
        ExecResult::Outcome { outcome, text } => ExecResult::Exact { outcome, text },
        other => other,
    }
}

/// Adds the channel each session is on and who it is with. The list is still worth having when
/// the store can't say, so the caller shows the error beside it.
fn add_who(sessions: &mut [Value], daemon: &Daemon) -> Result<(), String> {
    let ids: Vec<String> = sessions
        .iter()
        .map(|s| s["id"].as_str().unwrap_or_default().to_string())
        .collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let with = session_store(daemon).and_then(|store| match store {
        Some(store) => {
            who_sessions_are_with(&store, daemon.bundle().root(), &refs).map_err(|e| e.to_string())
        }
        None => Ok(vec![None; refs.len()]),
    });
    let (with, problem) = match with {
        Ok(with) => (with, Ok(())),
        Err(problem) => (vec![None; refs.len()], Err(problem)),
    };
    for ((session, id), with) in sessions.iter_mut().zip(&ids).zip(with) {
        session["channel"] = json!(id.split_once(':').map(|(channel, _)| channel));
        session["with"] = json!(with);
    }
    problem
}

fn list_sessions(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let limit = limit(p, SESSIONS_DEFAULT_LIMIT);
    let scope = bundle_scope(p, daemon);
    let page = match daemon.conversation_summaries(limit) {
        Ok(page) => page,
        Err(e) => return finish(history_failure("sessions", &e), "", &redactor),
    };
    let total = page.total;
    let mut sessions: Vec<Value> = page.sessions.into_iter().map(saved_session).collect();
    let unnamed = add_who(&mut sessions, daemon).err();
    let summary = match &page.store_error {
        Some(error) => format!(
            "{} on disk; list incomplete because state/ouro.db could not be read: {error}",
            count(total, "saved session", "saved sessions")
        ),
        None if total == 0 => "no saved sessions yet".to_string(),
        None => count(total, "saved session", "saved sessions"),
    };
    let mut lines = Vec::new();
    if sessions.is_empty() {
        lines.push(summary.clone());
    } else {
        lines.push(format!("{summary}, most recent first:"));
        let width = sessions
            .iter()
            .filter_map(|s| s["id"].as_str())
            .map(|id| id.chars().count())
            .max()
            .unwrap_or(0)
            .min(32);
        for s in &sessions {
            let id = s["id"].as_str().unwrap_or_default();
            let messages = count(as_count(&s["message_count"]), "message", "messages");
            let when = s["updated_at"]
                .as_str()
                .map(|at| format!(", last changed {at}"))
                .unwrap_or_default();
            let last = match (s["last_role"].as_str(), s["last_message"].as_str()) {
                (Some(role), Some(text)) if !text.trim().is_empty() => {
                    format!("; {role}: {}", clip(text, QUOTE_CHARS))
                }
                _ => String::new(),
            };
            let with = match (s["with"]["name"].as_str(), s["with"]["group"].as_bool()) {
                (Some(name), Some(true)) => format!("group \"{name}\", "),
                (Some(name), _) => format!("with {name}, "),
                _ => String::new(),
            };
            lines.push(format!("  {id:<width$}  {with}{messages}{when}{last}"));
        }
        if total > sessions.len() {
            lines.push(format!(
                "  … {} more; `--limit {}` lists them",
                total - sessions.len(),
                total.min(SESSIONS_MAX_LIMIT)
            ));
        }
        if let Some(problem) = &unnamed {
            lines.push(format!(
                "  who each one is with couldn't be read: {problem}"
            ));
        }
    }
    let newest = sessions
        .first()
        .and_then(|s| s["id"].as_str())
        .map(shell_word);
    let mut out = OutcomeBuilder::done("sessions", &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: page.store_error.is_none().then_some(true),
        how: if page.store_error.is_some() {
            "only state/sessions was readable; state/ouro.db may contain more sessions or newer messages"
        } else {
            "listed saved histories in state/ouro.db and disk-only histories in state/sessions by canonical id; message text redacted"
        }.into(),
    };
    out.data = Some(json!({
        "session_count": total,
        "shown": sessions.len(),
        "limit": limit,
        "more": total > sessions.len(),
        "sessions": sessions,
        "with_error": unnamed,
    }));
    out.next = match newest {
        _ if page.store_error.is_some() => vec![next_step(
            format!("{TOOL_NAME} doctor{scope} --json"),
            "check why the database could not be read",
        )],
        Some(id) => vec![next_step(
            format!("{TOOL_NAME} sessions --show {id}{scope} --json"),
            "read the newest session's recent messages",
        )],
        None => vec![next_step(
            format!("{TOOL_NAME} run-turn --message <text>{scope} --json"),
            "start a conversation",
        )],
    };
    finish(out, &lines.join("\n"), &redactor)
}

fn show_session(p: &Parsed, daemon: &Daemon, requested: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let limit = limit(p, SESSIONS_DEFAULT_LIMIT);
    let scope = bundle_scope(p, daemon);
    let session = daemon.canonical_session(requested).into_owned();
    let conversation = match daemon.read_conversation(&session) {
        Ok(conversation) => conversation,
        Err(e) => return finish(history_failure("sessions", &e), "", &redactor),
    };
    let all = conversation["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let retry = |id: &str| format!("{TOOL_NAME} sessions --show {}{scope}", shell_word(id));
    if all.is_empty()
        && let Some(out) = unknown_session("sessions", daemon, requested, &session, &scope, &retry)
    {
        return finish(out, "", &redactor);
    }
    let total = all.len();
    let first = total.saturating_sub(limit);
    let span = Span {
        session: Some(&session),
        ..Span::default()
    };
    let store = session_store(daemon).ok().flatten();
    let sent = store.and_then(|s| s.timeline(&span).ok());
    // The commands that print what a user turn holds: one turn can hold several messages, each on
    // lines of its own. Longest first, so a message that quotes a shorter one is not split.
    let mut sent: Vec<(String, String, bool)> = sent
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            matches!(
                m.kind,
                MomentKind::Received
                    | MomentKind::Handed
                    | MomentKind::Sent
                    | MomentKind::Unconfirmed
                    | MomentKind::NotSent
            )
        })
        .map(|m| {
            let said = match m.kind {
                // Its first line says why nobody knows whether it arrived.
                MomentKind::Unconfirmed => m.text.split_once('\n').map_or("", |(_, said)| said),
                _ => &m.text,
            };
            let text = redactor.redact_elsewhere(&neutralize_turn_context_tags(said));
            let theirs = matches!(m.kind, MomentKind::Received | MomentKind::Handed);
            (format!("\n{text}\n"), m.key, !theirs)
        })
        .filter(|(text, ..)| !text.trim().is_empty())
        .collect();
    sent.sort_by_key(|(text, ..)| std::cmp::Reverse(text.len()));
    let whole = |turn: &str, by_agent: bool| -> Vec<String> {
        let mut left = format!("\n{turn}\n");
        let mut found = Vec::new();
        for (text, key, _) in sent.iter().filter(|(.., own)| *own == by_agent) {
            if let Some(at) = left.find(text) {
                // Same length, so every place found still counts from the start of the turn.
                left.replace_range(at + 1..at + text.len() - 1, &"\0".repeat(text.len() - 2));
                found.push((at, key));
            }
        }
        found.sort_unstable();
        let command = |key| format!("{TOOL_NAME} sessions --message {}{scope}", shell_word(key));
        found.into_iter().map(|(_, key)| command(key)).collect()
    };
    let messages: Vec<Value> = all
        .iter()
        .enumerate()
        .skip(first)
        .map(|(index, m)| {
            let said = m["text"].as_str().unwrap_or_default();
            let full = &redactor.redact_elsewhere(said);
            let (text, clipped) = cut(full, MESSAGE_CHARS);
            let mut shown = json!({
                "index": index,
                "role": m["role"],
                "text": text,
                "clipped": clipped,
                "blocks": m["blocks"],
            });
            if m["role"] == "user" && (clipped || full != said) {
                shown["whole"] = json!(whole(full, false));
            } else if full != said {
                shown["whole"] = json!(whole(full, true));
            }
            shown
        })
        .collect();
    let summary = format!(
        "session `{session}`: {}",
        count(total, "message", "messages")
    );
    let mut lines = Vec::new();
    if total == 0 {
        lines.push(format!("session `{session}` has no messages yet"));
    } else if first == 0 {
        lines.push(format!("{summary}:"));
    } else if first + 1 == total {
        lines.push(format!("{summary}, the last one (#{first}):"));
    } else {
        lines.push(format!(
            "{summary}, the last {} (#{first} to #{}):",
            messages.len(),
            total - 1
        ));
    }
    for m in &messages {
        let text = m["text"].as_str().unwrap_or_default();
        let shown = if text.trim().is_empty() {
            "(no spoken text)".to_string()
        } else {
            clip(text, LINE_CHARS)
        };
        lines.push(format!(
            "  #{} {}: {shown}",
            m["index"],
            m["role"].as_str().unwrap_or("unknown")
        ));
        for command in m["whole"].as_array().into_iter().flatten() {
            lines.push(format!(
                "      whole: {}",
                command.as_str().unwrap_or_default()
            ));
        }
    }
    let word = shell_word(&session);
    let mut out = OutcomeBuilder::done("sessions", &summary);
    out.target = Some(conversation_ref(&session));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: format!(
            "read the saved history of `{session}` under its canonical id; message text redacted, each message at most {MESSAGE_CHARS} characters"
        ),
    };
    out.data = Some(json!({
        "session": session,
        "message_count": total,
        "shown": messages.len(),
        "limit": limit,
        "first_index": first,
        "messages": messages,
    }));
    out.next = Vec::new();
    if first > 0 {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} sessions --show {word} --limit {}{scope} --json",
                total.min(SESSIONS_MAX_LIMIT)
            ),
            "see more of it",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}

/// `ouro-v2 friction add <symptom>`: the agent's `report_friction` tool, run at family trust,
/// then the record read back from disk to check it is open with the count the tool reported.
pub(crate) fn friction_add(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let root = daemon.bundle().root();
    let mut input = json!({"symptom": arg(p, "symptom").unwrap_or_default()});
    for (flag_name, key) in [
        ("component", "component"),
        ("severity", "severity"),
        ("fingerprint", "fingerprint"),
        ("evidence", "evidence"),
        ("suggested-fix", "suggested_fix"),
    ] {
        if let Some(value) = flag(p, flag_name) {
            input[key] = json!(value);
        }
    }
    let tools =
        DaemonTools::new(root.to_path_buf(), daemon.clock()).with_redactor(Arc::clone(&redactor));
    let call = ToolCall {
        id: CLI_SESSION.into(),
        name: "report_friction".into(),
        input,
    };
    let ctx = ToolContext {
        bundle_id: agent.to_string(),
        session_id: CLI_SESSION.into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
        action_key: None,
        room_bytes: None,
    };
    let outcome = tools.execute(&call, &ctx);
    let reply = (!outcome.is_error)
        .then(|| serde_json::from_str::<Value>(&outcome.content).ok())
        .flatten();
    let Some(reply) = reply else {
        let fix = format!(
            "check that `{}` is writable, then retry",
            root.join("desk").join("_friction").display()
        );
        let out = failure(
            "friction add",
            "friction_write_failed",
            outcome.content,
            fix,
        );
        return finish(out, "", &redactor);
    };
    let fingerprint = reply["fingerprint"].as_str().unwrap_or_default();
    let occurrences = reply["occurrences"].as_u64().unwrap_or_default();
    let on_disk = std::fs::read_to_string(root.join(reply["path"].as_str().unwrap_or_default()))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_default();
    let holds = on_disk["status"] == "open" && on_disk["occurrences"].as_u64() == Some(occurrences);
    let did = if reply["reopened"] == true {
        "reopened friction"
    } else if reply["deduplicated"] == true {
        "counted again: friction"
    } else {
        "recorded new friction"
    };
    let summary = format!(
        "{did} `{fingerprint}` ({}, seen {}). {}",
        reply["severity"].as_str().unwrap_or_default(),
        count(occurrences as usize, "time", "times"),
        reply["receipt"]
            .as_str()
            .unwrap_or("Worker acceptance unknown.")
    );
    let mut out = OutcomeBuilder::done("friction add", &summary);
    out.target = Some(AxRef {
        kind: "friction".into(),
        id: fingerprint.to_string(),
        name: None,
    });
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(holds),
        how: format!(
            "read {} back: status {}, {} occurrences",
            reply["path"].as_str().unwrap_or_default(),
            on_disk["status"].as_str().unwrap_or("missing"),
            on_disk["occurrences"]
        ),
    };
    out.data = Some(reply);
    finish(out, &summary, &redactor)
}
