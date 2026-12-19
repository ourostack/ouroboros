//! `ouro-v2 memory search`, `obligations`, `sessions`, `reflect` and `friction add`: what the
//! agent remembers, the promises it owes, the conversations it has had, reflecting on one, and
//! recording what got in its way, from a shell.
//!
//! - Memory and promises go through `recall_memory`, the agent's own tool ([`MemoryTools`]), so
//!   the CLI ranks, filters, resolves friends and cites exactly as the agent does: FTS5 BM25
//!   plus recency over `state/ouro.db`, each record's open or closed state read from the record
//!   itself. Neither command creates `state/ouro.db`; refreshing its search index is all they
//!   write.
//! - Sessions are read from their saved histories, under the canonical ids their turns run
//!   under.
//! - `friction add` runs the agent's own `report_friction` tool ([`DaemonTools`]), so a record
//!   filed from a shell or a script has the same shape, fingerprint and reopening as one the
//!   agent files.
//! - `reflect` runs the deterministic reflection (no model call) in the live daemon when one is
//!   up, and in this process otherwise.
//!
//! Every reply leaves through [`finish`], which passes the text, the summary, the data, the next
//! steps and the error through the bundle's [`SecretRedactor`]. Text is cut to length only after
//! it is redacted, so a cut never leaves part of a secret behind.

use crate::ax::{
    AxErrorShape, AxRef, EXIT_ERROR, OutcomeBuilder, Postcondition, TOOL_NAME, did_you_mean,
    error_line, next_step, one_line,
};
use crate::{ExecResult, Parsed, arg, daemon_error_outcome, flag, live_client_for};
use ouro_arc::{
    ArcStore, DEFAULT_MEMORY_LIMIT, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER, MAX_MEMORY_LIMIT,
    bundle_db_path, format_iso8601_utc,
};
use ouro_core::redact::SecretRedactor;
use ouro_core::{ToolCall, ToolContext, ToolExecutor, Trust};
use ouro_daemon::{Daemon, DaemonError, DaemonTools, MemoryTools};
use serde_json::{Value, json};
use std::sync::Arc;

/// Most sessions `sessions` lists, and most messages `sessions --show` shows, without `--limit`.
pub(crate) const SESSIONS_DEFAULT_LIMIT: usize = 20;
/// The most `--limit` may ask `sessions` for.
pub(crate) const SESSIONS_MAX_LIMIT: usize = 200;
/// Characters of one message `sessions --show` gives before cutting it.
const MESSAGE_CHARS: usize = 2_000;
/// Characters of one title, snippet or message on a line of text.
const LINE_CHARS: usize = 160;
/// Characters of a quoted promise or proposed psyche line on a line of text.
const QUOTE_CHARS: usize = 80;
/// Promises, episodes, obligations and psyche lines a `reflect` reply lists as text; `--json`
/// carries them all.
const REFLECT_LINES: usize = 10;
/// Session ids a `session_not_found` refusal lists as valid.
const VALID_SESSIONS: usize = 10;
/// The session the CLI's recall runs under, as each of the agent's tool calls runs under one.
const CLI_SESSION: &str = "ouro-v2-cli";

/// `--limit`, which the parser has already held to its range, or `default`.
fn limit(p: &Parsed, default: usize) -> usize {
    flag(p, "limit")
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

/// `text` as one shell word: as it is when that is safe, else in single quotes.
pub(crate) fn shell_word(text: &str) -> String {
    let safe = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:@%+=,".contains(c));
    if safe {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// ` --bundle <path>` for the follow-up commands a reply suggests, so running one reaches the
/// same agent; empty when this command read the current directory, as they would too.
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
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn agent_ref(agent: &str) -> AxRef {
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
fn finish(mut out: OutcomeBuilder, text: &str, redactor: &SecretRedactor) -> ExecResult {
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

/// A failure the agent can repair by running `fix`.
fn failure(action: &str, code: &str, problem: String, fix: String) -> OutcomeBuilder {
    OutcomeBuilder::failed(
        action,
        AxErrorShape {
            code: code.into(),
            exit: EXIT_ERROR,
            thing: action.into(),
            problem,
            fix: Some(fix),
            actor: Some("agent-runnable".into()),
            valid: None,
            detail: None,
        },
    )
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
    daemon_error_outcome(
        action,
        e,
        "agent-runnable",
        "repair or move aside the history file the problem names, then retry",
    )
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

/// Runs the agent's own `recall_memory` tool over `store` at family trust (this CLI is run by the
/// bundle's owner) and returns its reply, which the tool has already redacted.
fn recall(daemon: &Daemon, agent: &str, store: ArcStore, input: Value) -> Result<Value, String> {
    let tools = MemoryTools::new(
        daemon.bundle().root().to_path_buf(),
        Arc::new(store),
        daemon.clock(),
        daemon.redactor(),
    );
    let call = ToolCall {
        id: CLI_SESSION.into(),
        name: "recall_memory".into(),
        input,
    };
    let ctx = ToolContext {
        bundle_id: agent.to_string(),
        session_id: CLI_SESSION.into(),
        trust: Trust::Family,
        approved: false,
        subagent_depth: 0,
    };
    let outcome = tools.execute(&call, &ctx);
    if outcome.is_error {
        return Err(outcome.content);
    }
    serde_json::from_str(&outcome.content)
        .map_err(|e| format!("recall_memory replied with text that is not JSON ({e})"))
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
    let mut lines = vec![format!("  {cite} {title}{due}{to}")];
    let snippet = clip(hit["snippet"].as_str().unwrap_or_default(), LINE_CHARS);
    if with_snippet && !snippet.is_empty() && snippet != title {
        lines.push(format!("      {snippet}"));
    }
    lines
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
                json!({"query": query, "kind": kind, "limit": limit, "hit_count": 0, "hits": []}),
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
    let mut reply = match recall(daemon, agent, store, input) {
        Ok(reply) => reply,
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
    reply["kind"] = json!(kind);
    reply["limit"] = json!(limit);
    reply["db_present"] = json!(true);

    let summary = match hits.len() {
        0 => format!("nothing{within} matches `{shown_query}`"),
        1 => format!("1 memory{within} matches `{shown_query}`"),
        n => format!("{n} memories{within} match `{shown_query}`"),
    };
    let mut lines = Vec::new();
    if hits.is_empty() {
        // Recall already falls back to any one word matching, so fewer words find no more.
        let widen = if kind.is_some() {
            "try other words, or drop --kind"
        } else {
            "try other words"
        };
        lines.push(format!("{summary}; {widen}"));
    } else {
        lines.push(format!("{summary}, most relevant first:"));
        for hit in &hits {
            lines.extend(hit_lines(hit, true));
        }
    }
    let mut out = OutcomeBuilder::done("memory search", &summary);
    out.target = Some(agent_ref(agent));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how: "ranked state/ouro.db's memory index by FTS5 BM25 plus recency after refreshing it; open or closed state comes from each canonical record".into(),
    };
    out.data = Some(reply);
    out.next = Vec::new();
    if hits.is_empty() && kind.is_some() {
        out.next.push(next_step(
            format!(
                "{TOOL_NAME} memory search {}{scope} --json",
                shell_word(&shown_query)
            ),
            "search every kind of memory",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}

/// Whether `recall_memory` refused `--friend`: no friend, or more than one, goes by it.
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

/// `ouro-v2 obligations [--status pending|fulfilled|all] [--friend <friend>] [--limit N]`.
pub(crate) fn obligations(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let status = flag(p, "status").unwrap_or("pending");
    let friend = flag(p, "friend").map(str::trim);
    let limit = limit(p, MAX_MEMORY_LIMIT);
    let scope = bundle_scope(p, daemon);
    let adjective = match status {
        "pending" => "open ",
        "fulfilled" => "fulfilled ",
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
        "limit": (limit + 1).min(MAX_MEMORY_LIMIT),
    });
    match status {
        "pending" => input["status"] = json!("open"),
        "fulfilled" => input["status"] = json!("closed"),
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
    // At the cap one recall cannot tell whether more are left.
    let more = if promises.len() > limit {
        Some(true)
    } else if promises.len() == MAX_MEMORY_LIMIT {
        None
    } else {
        Some(false)
    };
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
        match more {
            Some(true) => lines.push(format!(
                "  … and more; `--limit {MAX_MEMORY_LIMIT}` shows up to {MAX_MEMORY_LIMIT}"
            )),
            None => lines.push(format!(
                "  … {MAX_MEMORY_LIMIT} is the most one list shows and there may be more; --friend or --status narrows it"
            )),
            Some(false) => {}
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
    out.data = Some(json!({
        "status": status,
        "friend_query": friend,
        "friend": resolved,
        "limit": limit,
        "order": reply["order"],
        "count": n,
        "more": more,
        "db_present": true,
        "obligations": promises,
    }));
    out.next = Vec::new();
    match more {
        Some(true) => out.next.push(next_step(
            format!("{TOOL_NAME} obligations{repeat} --limit {MAX_MEMORY_LIMIT}{scope} --json"),
            format!("see up to {MAX_MEMORY_LIMIT} of them"),
        )),
        None if friend.is_none() => out.next.push(next_step(
            format!("{TOOL_NAME} obligations{repeat} --friend <friend-id>{scope} --json"),
            "narrow the list to one friend's promises",
        )),
        _ => {}
    }
    if n == 0 && status == "pending" {
        let friend_flag = friend
            .map(|f| format!(" --friend {}", shell_word(f)))
            .unwrap_or_default();
        out.next.push(next_step(
            format!("{TOOL_NAME} obligations --status all{friend_flag}{scope} --json"),
            "include fulfilled promises too",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}

/// Every saved session, most recently changed first, each under its canonical id with its
/// message count, when it last changed and its last message (which the daemon redacts).
pub(crate) fn saved_sessions(daemon: &Daemon) -> Result<Vec<Value>, DaemonError> {
    let listing = daemon.list_conversations()?;
    let mut sessions: Vec<Value> = listing["conversations"]
        .as_array()
        .map(|all| {
            all.iter()
                .map(|c| {
                    let ms = c["updated_at_ms"].as_u64().unwrap_or(0);
                    json!({
                        "id": c["id"],
                        "message_count": c["message_count"],
                        "updated_at_ms": ms,
                        "updated_at": (ms > 0).then(|| format_iso8601_utc(ms)),
                        "last_role": c["last_role"],
                        "last_message": c["last_preview"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    sessions.sort_by(|a, b| {
        b["updated_at_ms"]
            .as_u64()
            .cmp(&a["updated_at_ms"].as_u64())
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    Ok(sessions)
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
    let saved = match saved_sessions(daemon) {
        Ok(saved) => saved,
        Err(e) => return Some(history_failure(action, &e)),
    };
    let ids: Vec<&str> = saved.iter().filter_map(|s| s["id"].as_str()).collect();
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

/// `ouro-v2 sessions [--limit N] [--show <session-id>]`.
pub(crate) fn sessions(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    match flag(p, "show") {
        Some(requested) => show_session(p, daemon, requested),
        None => list_sessions(p, daemon, agent),
    }
}

fn list_sessions(p: &Parsed, daemon: &Daemon, agent: &str) -> ExecResult {
    let redactor = daemon.redactor();
    let limit = limit(p, SESSIONS_DEFAULT_LIMIT);
    let scope = bundle_scope(p, daemon);
    let mut sessions = match saved_sessions(daemon) {
        Ok(sessions) => sessions,
        Err(e) => return finish(history_failure("sessions", &e), "", &redactor),
    };
    let total = sessions.len();
    sessions.truncate(limit);
    let summary = match total {
        0 => "no saved sessions yet".to_string(),
        n => count(n, "saved session", "saved sessions"),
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
            lines.push(format!("  {id:<width$}  {messages}{when}{last}"));
        }
        if total > sessions.len() {
            lines.push(format!(
                "  … {} more; `--limit {}` lists them",
                total - sessions.len(),
                total.min(SESSIONS_MAX_LIMIT)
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
        holds: Some(true),
        how: "read every saved history under state/sessions, each under its canonical session id; message text redacted".into(),
    };
    out.data = Some(json!({
        "session_count": total,
        "shown": sessions.len(),
        "limit": limit,
        "more": total > sessions.len(),
        "sessions": sessions,
    }));
    out.next = match newest {
        Some(id) => vec![
            next_step(
                format!("{TOOL_NAME} sessions --show {id}{scope} --json"),
                "read the newest session's recent messages",
            ),
            next_step(
                format!("{TOOL_NAME} reflect {id}{scope} --json"),
                "keep the newest session's episodes and promises",
            ),
        ],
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
    let messages: Vec<Value> = all
        .iter()
        .enumerate()
        .skip(first)
        .map(|(index, m)| {
            let (text, clipped) = cut(m["text"].as_str().unwrap_or_default(), MESSAGE_CHARS);
            json!({
                "index": index,
                "role": m["role"],
                "text": text,
                "clipped": clipped,
                "blocks": m["blocks"],
            })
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
    if total > 0 {
        out.next.push(next_step(
            format!("{TOOL_NAME} reflect {word}{scope} --json"),
            "keep this session's episodes and promises",
        ));
    }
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

/// What a reflection found, as text: the counts, then the promises, episodes, obligations and
/// psyche lines it names, then the stretches of turns it skipped and why.
fn reflection_lines(session: &str, report: &Value) -> Vec<String> {
    let list = |key: &str| report[key].as_array().cloned().unwrap_or_default();
    let episodes = list("episodes_saved");
    let promises = list("promises");
    let opened = list("obligations_opened");
    let kept = list("obligations_fulfilled");
    let skipped = list("skipped");
    let proposals = report
        .pointer("/psyche/proposals")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let found: Vec<String> = [
        (episodes.len(), "saved", "episode", "episodes"),
        (promises.len(), "found", "promise", "promises"),
        (opened.len(), "opened", "obligation", "obligations"),
        (kept.len(), "marked kept", "obligation", "obligations"),
        (proposals.len(), "proposed", "psyche line", "psyche lines"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, verb, one, many)| format!("{verb} {}", count(n, one, many)))
    .collect();
    let mut lines = vec![match found.split_last() {
        None => format!("reflected on session `{session}`: nothing new to keep"),
        Some((last, [])) => format!("reflected on session `{session}`: {last}"),
        Some((last, rest)) => format!(
            "reflected on session `{session}`: {} and {last}",
            rest.join(", ")
        ),
    }];
    let and_more = |lines: &mut Vec<String>, total: usize, one: &str, many: &str| {
        if total > REFLECT_LINES {
            lines.push(format!(
                "  … and {} more (--json lists them all)",
                count(total - REFLECT_LINES, one, many)
            ));
        }
    };
    for promise in promises.iter().take(REFLECT_LINES) {
        let quote = clip(
            promise["quotedSnippet"].as_str().unwrap_or_default(),
            QUOTE_CHARS,
        );
        let kind = promise["kind"]
            .as_str()
            .unwrap_or("promise")
            .replace('_', " ");
        let status = promise["status"].as_str().unwrap_or("open");
        let due = promise
            .pointer("/dueHint/text")
            .and_then(Value::as_str)
            .map(|due| format!(", due {}", clip(due, QUOTE_CHARS)))
            .unwrap_or_default();
        let at = format!(
            "{}#{}",
            promise["sessionId"].as_str().unwrap_or(session),
            promise["turnIndex"].as_u64().unwrap_or(0)
        );
        lines.push(format!(
            "  promise: “{quote}” ({kind}, {status}{due}) [{at}]"
        ));
    }
    and_more(&mut lines, promises.len(), "promise", "promises");
    for (ids, what) in [
        (&episodes, "episode saved"),
        (&opened, "obligation opened"),
        (&kept, "obligation kept"),
    ] {
        for id in ids.iter().filter_map(Value::as_str).take(REFLECT_LINES) {
            lines.push(format!("  {what}: {id}"));
        }
        and_more(&mut lines, ids.len(), what, what);
    }
    for proposal in proposals.iter().take(REFLECT_LINES) {
        let file = match proposal["target"].as_str() {
            Some("lore") => "LORE.md",
            _ => "TACIT.md",
        };
        let line = clip(proposal["line"].as_str().unwrap_or_default(), QUOTE_CHARS);
        lines.push(format!(
            "  psyche: proposes “{line}” for {file}; nothing is written until someone applies it"
        ));
    }
    and_more(&mut lines, proposals.len(), "psyche line", "psyche lines");
    if !skipped.is_empty() {
        let mut reasons: Vec<String> = skipped
            .iter()
            .filter_map(|s| s["reason"].as_str())
            .map(|r| r.replace('_', " "))
            .collect();
        reasons.sort();
        reasons.dedup();
        lines.push(format!(
            "  skipped {}: {}",
            count(skipped.len(), "stretch of turns", "stretches of turns"),
            reasons.join(", ")
        ));
    }
    lines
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
        "{did} `{fingerprint}` ({}, seen {})",
        reply["severity"].as_str().unwrap_or_default(),
        count(occurrences as usize, "time", "times")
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
    let text = match reply["next"].as_str() {
        Some(next) => format!("{summary}\n{next}"),
        None => summary.clone(),
    };
    out.data = Some(reply);
    finish(out, &text, &redactor)
}

/// `ouro-v2 reflect <session-id>`.
pub(crate) fn reflect(p: &Parsed, daemon: &Daemon) -> ExecResult {
    let redactor = daemon.redactor();
    let requested = arg(p, "session-id").unwrap_or_default();
    let scope = bundle_scope(p, daemon);
    let session = daemon.canonical_session(requested).into_owned();
    let saved = match daemon.read_conversation(&session) {
        Ok(conversation) => as_count(&conversation["message_count"]),
        Err(e) => return finish(history_failure("reflect", &e), "", &redactor),
    };
    let retry = |id: &str| format!("{TOOL_NAME} reflect {}{scope}", shell_word(id));
    if saved == 0
        && let Some(out) = unknown_session("reflect", daemon, requested, &session, &scope, &retry)
    {
        return finish(out, "", &redactor);
    }
    let (report, daemon_addr) = match live_client_for(daemon.bundle().root()) {
        Some((descriptor, client)) => match client.reflect_session(&session) {
            Ok(report) => (report, Some(descriptor.addr)),
            Err(problem) => {
                let out = failure(
                    "reflect",
                    "control_api_error",
                    format!(
                        "the daemon at {} could not reflect on `{session}`: {problem}",
                        descriptor.addr
                    ),
                    format!(
                        "run `{TOOL_NAME} status{scope}` to check the daemon, then retry; once `{TOOL_NAME} down{scope}` stops it, reflect runs here instead"
                    ),
                );
                return finish(out, "", &redactor);
            }
        },
        None => match daemon.reflect_session(&session) {
            Ok(reflection) => match serde_json::to_value(&reflection) {
                Ok(report) => (report, None),
                Err(e) => {
                    let out = failure(
                        "reflect",
                        "reflection_failed",
                        format!("the reflection on `{session}` could not be written as JSON ({e})"),
                        format!("run `{TOOL_NAME} doctor{scope}` and fix what it reports"),
                    );
                    return finish(out, "", &redactor);
                }
            },
            Err(e) => {
                let out = daemon_error_outcome(
                    "reflect",
                    &e,
                    "agent-runnable",
                    &format!(
                        "run `{TOOL_NAME} doctor{scope}` and fix what it reports, then reflect again"
                    ),
                );
                return finish(out, "", &redactor);
            }
        },
    };
    // Redacted before it is cut into lines, so no line keeps part of a secret.
    let mut report = match redactor.redact_value(&report) {
        Value::Object(fields) => Value::Object(fields),
        other => json!({"report": other}),
    };
    let how = match &daemon_addr {
        Some(addr) => {
            report["via"] = json!("daemon");
            report["daemon_addr"] = json!(addr);
            format!(
                "the live daemon at {addr} reflected on `{session}` under its session lock with the deterministic extractor (no model call) and stored what it reports"
            )
        }
        None => {
            report["via"] = json!("local");
            let exported = daemon.flush_snapshots_now();
            report["snapshots_exported"] = json!(matches!(exported, Ok(Some(_))));
            let snapshots = match exported {
                Ok(Some(_)) => "exported the arc/ snapshots it changed".to_string(),
                Ok(None) => "had no arc/ snapshot to export, since nothing changed".to_string(),
                Err(e) => {
                    report["snapshot_error"] = json!(e.to_string());
                    "could not export the arc/ snapshots".to_string()
                }
            };
            format!(
                "no daemon was running, so this process reflected on `{session}` under its session lock with the deterministic extractor (no model call), stored what it reports and {snapshots}"
            )
        }
    };
    let mut lines = reflection_lines(&session, &report);
    if let Some(problem) = report["snapshot_error"].as_str() {
        lines.push(format!("  the arc/ snapshots were not exported: {problem}"));
    }
    let summary = lines.first().cloned().unwrap_or_default();
    let opened = report["obligations_opened"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty());
    let mut out = OutcomeBuilder::done("reflect", &summary);
    out.target = Some(conversation_ref(&session));
    out.postcondition = Postcondition {
        checked: true,
        holds: Some(true),
        how,
    };
    out.data = Some(report);
    out.next = Vec::new();
    if opened {
        out.next.push(next_step(
            format!("{TOOL_NAME} obligations{scope} --json"),
            "see the promises it opened",
        ));
    }
    finish(out, &lines.join("\n"), &redactor)
}
