//! Interactive `ouro-v2 chat` terminal REPL with non-TTY piping fallback.
//!
//! Talks to a running `ouro-daemon` over its bearer-authenticated loopback Control API
//! (`ControlClient`) when available, or directly against an in-process [`Daemon`].

use crate::ax::did_you_mean;
use ouro_core::policy::ApprovalAnswer;
use ouro_core::{ModelExecutor, Trust};
use ouro_daemon::{ControlClient, Daemon, TurnRequest};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;

pub const SLASH_COMMANDS: &[&str] = &[
    "/help",
    "/status",
    "/sessions",
    "/resume",
    "/new",
    "/skills",
    "/tools",
    "/habits",
    "/approvals",
    "/compact",
    "/quit",
    "/exit",
];

pub enum ChatBackend<'a> {
    Live {
        daemon: &'a Daemon,
        client: ControlClient,
        addr: String,
    },
    Local {
        daemon: &'a Daemon,
        model: Arc<dyn ModelExecutor>,
    },
}

impl<'a> ChatBackend<'a> {
    fn daemon(&self) -> &'a Daemon {
        match self {
            Self::Live { daemon, .. } | Self::Local { daemon, .. } => daemon,
        }
    }

    fn mode_label(&self) -> &'static str {
        match self {
            Self::Live { .. } => "daemon",
            Self::Local { .. } => "local",
        }
    }

    fn status(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.status(),
            Self::Local { daemon, .. } => daemon.status().map_err(|e| e.to_string()),
        }
    }

    fn conversations(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.conversations(),
            Self::Local { daemon, .. } => daemon.list_conversations().map_err(|e| e.to_string()),
        }
    }

    fn conversation(&self, id: &str) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.conversation(id),
            Self::Local { daemon, .. } => daemon.read_conversation(id).map_err(|e| e.to_string()),
        }
    }

    fn approvals(&self) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => client.approvals(),
            Self::Local { daemon, .. } => daemon.approvals_snapshot().map_err(|e| e.to_string()),
        }
    }

    fn decide_approval(
        &self,
        checkpoint_id: &str,
        digest: &str,
        approved: bool,
        session: &str,
        lane: LaneName,
        trust: Trust,
    ) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => {
                let body = json!({
                    "digest": digest,
                    "approved": approved,
                    "session": session,
                    "lane": lane.as_str(),
                    "trust": trust_str(trust),
                });
                client.decide_approval(checkpoint_id, &body)
            }
            Self::Local { daemon, model } => {
                let answer = ApprovalAnswer {
                    checkpoint_id: checkpoint_id.into(),
                    digest: digest.into(),
                    approved,
                    actor_trust: trust,
                };
                daemon
                    .decide_approval_arc(&answer, Some(session), lane, Arc::clone(model))
                    .map(|r| r.to_json())
                    .map_err(|e| e.to_string())
            }
        }
    }

    fn send_turn(
        &self,
        session: &str,
        message: &str,
        lane: LaneName,
        trust: Trust,
    ) -> Result<Value, String> {
        match self {
            Self::Live { client, .. } => {
                let body = json!({
                    "message": message,
                    "lane": lane.as_str(),
                    "trust": trust_str(trust),
                });
                client.post_message(session, &body)
            }
            Self::Local { daemon, model } => {
                let mut req = TurnRequest::new(session, message);
                req.lane = lane;
                req.trust = trust;
                req.transport = Some("cli".into());
                daemon
                    .run_turn_arc(&req, Arc::clone(model))
                    .map(|r| r.to_json())
                    .map_err(|e| e.to_string())
            }
        }
    }

    fn compact(&self, session: &str, lane: LaneName, trust: Trust) -> Result<Value, String> {
        match self {
            Self::Live { daemon, .. } => daemon
                .compact_session(session, lane, trust, None)
                .map_err(|e| e.to_string()),
            Self::Local { daemon, model } => daemon
                .compact_session(session, lane, trust, Some(model.as_ref()))
                .map_err(|e| e.to_string()),
        }
    }
}

pub struct ChatOptions {
    pub session: String,
    pub lane: LaneName,
    pub trust: Trust,
    pub interactive: bool,
    pub stream_output: bool,
}

#[derive(Debug, Clone)]
pub struct ChatSummary {
    pub agent: String,
    pub mode: String,
    pub session: String,
    pub lane: String,
    pub trust: String,
    pub turns: usize,
    pub commands: usize,
    pub lines: Vec<String>,
    pub transcript: Vec<Value>,
}

impl ChatSummary {
    pub fn to_data_json(&self) -> Value {
        json!({
            "agent": self.agent,
            "mode": self.mode,
            "session": self.session,
            "lane": self.lane,
            "trust": self.trust,
            "turns": self.turns,
            "commands": self.commands,
            "transcript": self.transcript,
        })
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

pub fn trust_str(trust: Trust) -> &'static str {
    match trust {
        Trust::Stranger => "stranger",
        Trust::Acquaintance => "acquaintance",
        Trust::Friend => "friend",
        Trust::Family => "family",
    }
}

fn help_text() -> Vec<String> {
    vec![
        "Commands:".into(),
        "  /help                               Show available slash commands".into(),
        "  /status                             Show agent, session, lane, trust, and daemon status"
            .into(),
        "  /sessions                           List saved conversation sessions".into(),
        "  /resume <id>                        Switch to an existing session and show recent turns"
            .into(),
        "  /new [id]                           Start a fresh conversation session".into(),
        "  /skills                             List loaded bundle and plugin skills".into(),
        "  /tools                              List available built-in and MCP tools".into(),
        "  /habits                             List bundle habits and cadences".into(),
        "  /approvals [approve|deny <id> <dg>] List or decide pending digest-bound approvals"
            .into(),
        "  /compact                            Compact the active session history".into(),
        "  /quit, /exit                        Leave the chat session".into(),
    ]
}

fn first_sentence(text: &str) -> &str {
    text.split(". ").next().unwrap_or(text).trim()
}

fn emit_line(
    lines: &mut Vec<String>,
    writer: &mut Option<&mut dyn Write>,
    stream_output: bool,
    line: String,
) {
    if stream_output && let Some(w) = writer.as_deref_mut() {
        let _ = writeln!(w, "{line}");
        let _ = w.flush();
    }
    lines.push(line);
}

/// Runs the interactive (or piped non-TTY) chat loop over `stdin` until `/quit`, `/exit`, or EOF.
pub fn run_chat(
    backend: &ChatBackend<'_>,
    opts: ChatOptions,
    stdin: &mut dyn Read,
    mut writer: Option<&mut dyn Write>,
) -> ChatSummary {
    let daemon = backend.daemon();
    let agent = daemon.bundle().agent.name.clone();
    let mut session = opts.session;
    let lane = opts.lane;
    let trust = opts.trust;
    let stream_output = opts.stream_output;
    let mut turns = 0usize;
    let mut commands = 0usize;
    let mut new_seq = 0u64;
    let mut lines: Vec<String> = Vec::new();
    let mut transcript: Vec<Value> = Vec::new();

    if opts.interactive {
        let endpoint = match backend {
            ChatBackend::Live { addr, .. } => format!("daemon@{addr}"),
            ChatBackend::Local { .. } => "local".into(),
        };
        emit_line(
            &mut lines,
            &mut writer,
            stream_output,
            format!(
                "ouro-v2 chat: agent={agent} session={session} lane={} trust={} mode={endpoint} (type /help or /quit)",
                lane.as_str(),
                trust_str(trust)
            ),
        );
    }

    let mut reader = BufReader::new(stdin);
    let mut buf = String::new();
    loop {
        if opts.interactive
            && stream_output
            && let Some(w) = writer.as_deref_mut()
        {
            let _ = write!(w, "ouro[{session}]> ");
            let _ = w.flush();
        }
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                emit_line(
                    &mut lines,
                    &mut writer,
                    stream_output,
                    format!("error reading stdin: {e}"),
                );
                break;
            }
        }
        let input = buf.trim();
        if input.is_empty() {
            continue;
        }

        if input.starts_with('/') {
            let mut parts = input.split_whitespace();
            let cmd = parts.next().unwrap_or("");
            let rest: Vec<&str> = parts.collect();
            commands += 1;

            match cmd {
                "/quit" | "/exit" => {
                    transcript.push(json!({"type": "command", "command": cmd, "ok": true}));
                    emit_line(&mut lines, &mut writer, stream_output, "goodbye.".into());
                    break;
                }
                "/help" => {
                    let out = help_text();
                    transcript.push(json!({
                        "type": "command",
                        "command": "/help",
                        "ok": true,
                        "commands": SLASH_COMMANDS,
                    }));
                    for l in out {
                        emit_line(&mut lines, &mut writer, stream_output, l);
                    }
                }
                "/status" => match backend.status() {
                    Ok(st) => {
                        let status_label = st["status"].as_str().unwrap_or("unknown");
                        let paused = st["paused"].as_bool().unwrap_or(false);
                        let approvals = st["pending_approvals"].as_u64().unwrap_or(0);
                        let jobs = st["running_jobs"].as_u64().unwrap_or(0);
                        let skills = st["skills_count"].as_u64().unwrap_or(0);
                        let line = format!(
                            "status: agent={agent} state={status_label} mode={} session={session} lane={} trust={} paused={paused} approvals={approvals} jobs={jobs} skills={skills}",
                            backend.mode_label(),
                            lane.as_str(),
                            trust_str(trust)
                        );
                        transcript.push(json!({
                            "type": "command",
                            "command": "/status",
                            "ok": true,
                            "data": st,
                        }));
                        emit_line(&mut lines, &mut writer, stream_output, line);
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/status",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("status error: {e}"),
                        );
                    }
                },
                "/sessions" => match backend.conversations() {
                    Ok(val) => {
                        let empty = Vec::new();
                        let list = val["conversations"].as_array().unwrap_or(&empty);
                        transcript.push(json!({
                            "type": "command",
                            "command": "/sessions",
                            "ok": true,
                            "count": list.len(),
                            "active": session,
                            "data": val,
                        }));
                        if list.is_empty() {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("sessions: none saved yet (active: {session})"),
                            );
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("sessions ({}):", list.len()),
                            );
                            for c in list {
                                let id = c["id"].as_str().unwrap_or("");
                                let count = c["message_count"].as_u64().unwrap_or(0);
                                let preview = c["last_preview"]
                                    .as_str()
                                    .or_else(|| c["preview"].as_str())
                                    .unwrap_or("");
                                let marker = if id == session { "*" } else { " " };
                                emit_line(
                                    &mut lines,
                                    &mut writer,
                                    stream_output,
                                    format!("  {marker} {id} ({count} msg) {preview}"),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/sessions",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("sessions error: {e}"),
                        );
                    }
                },
                "/resume" => {
                    let Some(target) = rest.first().copied().filter(|s| !s.is_empty()) else {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/resume",
                            "ok": false,
                            "error": "missing session id",
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            "usage: /resume <session-id>".into(),
                        );
                        continue;
                    };
                    session = target.to_string();
                    match backend.conversation(&session) {
                        Ok(conv) => {
                            let count = conv["message_count"].as_u64().unwrap_or(0);
                            transcript.push(json!({
                                "type": "command",
                                "command": "/resume",
                                "ok": true,
                                "session": session,
                                "message_count": count,
                            }));
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("resumed session `{session}` ({count} message(s))"),
                            );
                            if let Some(msgs) = conv["messages"].as_array() {
                                let start = msgs.len().saturating_sub(4);
                                for m in &msgs[start..] {
                                    let role = m["role"].as_str().unwrap_or("?");
                                    let text = m["text"].as_str().unwrap_or("");
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("  [{role}] {text}"),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            transcript.push(json!({
                                "type": "command",
                                "command": "/resume",
                                "ok": false,
                                "session": session,
                                "error": e,
                            }));
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!(
                                    "switched to session `{session}` (could not load history: {e})"
                                ),
                            );
                        }
                    }
                }
                "/new" => {
                    new_seq += 1;
                    session = match rest.first().copied().filter(|s| !s.is_empty()) {
                        Some(custom) => custom.to_string(),
                        None => format!("chat-{}-{new_seq}", daemon.clock().now_ms()),
                    };
                    transcript.push(json!({
                        "type": "command",
                        "command": "/new",
                        "ok": true,
                        "session": session,
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("started new session `{session}`"),
                    );
                }
                "/skills" => {
                    let mut items: Vec<(String, String)> = daemon
                        .extensions()
                        .skill_list()
                        .into_iter()
                        .map(|s| (s.name.clone(), s.description.clone()))
                        .collect();
                    for s in &daemon.bundle().skills {
                        if !items.iter().any(|(n, _)| n == &s.name) {
                            items.push((s.name.clone(), String::new()));
                        }
                    }
                    items.sort_by(|a, b| a.0.cmp(&b.0));
                    let names: Vec<String> = items.iter().map(|(n, _)| n.clone()).collect();
                    transcript.push(json!({
                        "type": "command",
                        "command": "/skills",
                        "ok": true,
                        "skills": names,
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("skills ({}):", items.len()),
                    );
                    for (name, desc) in items {
                        let summary = first_sentence(&desc);
                        if summary.is_empty() {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {name}"),
                            );
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {name}: {summary}"),
                            );
                        }
                    }
                }
                "/tools" => match daemon.tool_descriptors() {
                    Ok(descs) => {
                        let names: Vec<String> = descs.iter().map(|d| d.name.clone()).collect();
                        transcript.push(json!({
                            "type": "command",
                            "command": "/tools",
                            "ok": true,
                            "tools": names,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("tools ({}):", descs.len()),
                        );
                        for d in descs {
                            let summary = first_sentence(&d.description);
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("  - {} [{:?}]: {summary}", d.name, d.effect),
                            );
                        }
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/tools",
                            "ok": false,
                            "error": e.to_string(),
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("tools error: {e}"),
                        );
                    }
                },
                "/habits" => {
                    let habits = &daemon.bundle().habits;
                    let summary_list: Vec<Value> = habits
                        .iter()
                        .map(|h| {
                            json!({
                                "file": h.file,
                                "title": h.title,
                                "cadence": h.cadence,
                                "status": h.status,
                                "last_run": h.last_run,
                            })
                        })
                        .collect();
                    transcript.push(json!({
                        "type": "command",
                        "command": "/habits",
                        "ok": true,
                        "habits": summary_list,
                    }));
                    if habits.is_empty() {
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            "habits: none configured".into(),
                        );
                    } else {
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("habits ({}):", habits.len()),
                        );
                        for h in habits {
                            let cadence = h.cadence.as_deref().unwrap_or("manual");
                            let status = h.status.as_deref().unwrap_or("active");
                            let last = h.last_run.as_deref().unwrap_or("never");
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!(
                                    "  - {} [cadence={cadence}, status={status}, last_run={last}]",
                                    h.title
                                ),
                            );
                        }
                    }
                }
                "/approvals" => {
                    if let Some(&sub @ ("approve" | "deny")) = rest.first() {
                        if let (Some(&cp), Some(&dg)) = (rest.get(1), rest.get(2)) {
                            let approved = sub == "approve";
                            match backend.decide_approval(cp, dg, approved, &session, lane, trust) {
                                Ok(v) => {
                                    let status = v["status"].as_str().unwrap_or("completed");
                                    let text = v["text"].as_str().unwrap_or("");
                                    transcript.push(json!({
                                        "type": "command",
                                        "command": "/approvals",
                                        "decision": sub,
                                        "checkpoint_id": cp,
                                        "ok": true,
                                        "data": v,
                                    }));
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("approval {cp} {sub}d ({status}): {text}"),
                                    );
                                }
                                Err(e) => {
                                    transcript.push(json!({
                                        "type": "command",
                                        "command": "/approvals",
                                        "decision": sub,
                                        "checkpoint_id": cp,
                                        "ok": false,
                                        "error": e,
                                    }));
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("approval error: {e}"),
                                    );
                                }
                            }
                        } else {
                            emit_line(
                                &mut lines,
                                &mut writer,
                                stream_output,
                                format!("usage: /approvals {sub} <checkpoint-id> <digest>"),
                            );
                        }
                    } else {
                        match backend.approvals() {
                            Ok(val) => {
                                let empty = Vec::new();
                                let list = val["approvals"].as_array().unwrap_or(&empty);
                                transcript.push(json!({
                                    "type": "command",
                                    "command": "/approvals",
                                    "ok": true,
                                    "count": list.len(),
                                    "data": val,
                                }));
                                if list.is_empty() {
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        "approvals: none pending".into(),
                                    );
                                } else {
                                    emit_line(
                                        &mut lines,
                                        &mut writer,
                                        stream_output,
                                        format!("pending approvals ({}):", list.len()),
                                    );
                                    for a in list {
                                        let id = a["checkpoint_id"].as_str().unwrap_or("");
                                        let tool = a["tool"].as_str().unwrap_or("");
                                        let dg = a["digest"].as_str().unwrap_or("");
                                        emit_line(
                                            &mut lines,
                                            &mut writer,
                                            stream_output,
                                            format!("  - {id} tool={tool} digest={dg}"),
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                transcript.push(json!({
                                    "type": "command",
                                    "command": "/approvals",
                                    "ok": false,
                                    "error": e,
                                }));
                                emit_line(
                                    &mut lines,
                                    &mut writer,
                                    stream_output,
                                    format!("approvals error: {e}"),
                                );
                            }
                        }
                    }
                }
                "/compact" => match backend.compact(&session, lane, trust) {
                    Ok(res) => {
                        let before = res["before_messages"].as_u64().unwrap_or(0);
                        let after = res["after_messages"].as_u64().unwrap_or(0);
                        let compacted = res["compacted"].as_bool().unwrap_or(false);
                        transcript.push(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": true,
                            "data": res,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            if compacted {
                                format!(
                                    "compacted session `{session}`: {before} -> {after} message(s)"
                                )
                            } else {
                                format!("session `{session}` already compact ({before} message(s))")
                            },
                        );
                    }
                    Err(e) => {
                        transcript.push(json!({
                            "type": "command",
                            "command": "/compact",
                            "ok": false,
                            "error": e,
                        }));
                        emit_line(
                            &mut lines,
                            &mut writer,
                            stream_output,
                            format!("compact error: {e}"),
                        );
                    }
                },
                other => {
                    let hint = match did_you_mean(other, SLASH_COMMANDS) {
                        Some(s) => format!("did you mean `{s}`? Type /help for commands."),
                        None => "type /help for available commands.".into(),
                    };
                    transcript.push(json!({
                        "type": "command",
                        "command": other,
                        "ok": false,
                        "error": format!("unknown command `{other}`"),
                    }));
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!("unknown command `{other}`; {hint}"),
                    );
                }
            }
            continue;
        }

        // Ordinary user turn.
        turns += 1;
        match backend.send_turn(&session, input, lane, trust) {
            Ok(v) => {
                let status = v["status"].as_str().unwrap_or("completed");
                let text = v["text"].as_str().unwrap_or("");
                transcript.push(json!({
                    "type": "turn",
                    "session": session,
                    "user": input,
                    "status": status,
                    "assistant": text,
                    "approval": v.get("approval").cloned().unwrap_or(Value::Null),
                }));
                if let Some(a) = v.get("approval").filter(|a| !a.is_null()) {
                    let cp = a["checkpoint_id"].as_str().unwrap_or("");
                    let tool = a["tool"].as_str().unwrap_or("tool");
                    let dg = a["digest"].as_str().unwrap_or("");
                    emit_line(
                        &mut lines,
                        &mut writer,
                        stream_output,
                        format!(
                            "approval required for `{tool}` (checkpoint={cp} digest={dg}); run `/approvals approve {cp} {dg}` or `/approvals deny {cp} {dg}`"
                        ),
                    );
                } else {
                    emit_line(&mut lines, &mut writer, stream_output, text.to_string());
                }
            }
            Err(e) => {
                transcript.push(json!({
                    "type": "turn",
                    "session": session,
                    "user": input,
                    "ok": false,
                    "error": e,
                }));
                emit_line(
                    &mut lines,
                    &mut writer,
                    stream_output,
                    format!("error: {e}"),
                );
            }
        }
    }

    ChatSummary {
        agent,
        mode: backend.mode_label().to_string(),
        session,
        lane: lane.as_str().to_string(),
        trust: trust_str(trust).to_string(),
        turns,
        commands,
        lines,
        transcript,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ouro_daemon::SyntheticModel;
    use std::io::Cursor;
    use std::path::Path;

    fn make_bundle(dir: &Path) -> std::path::PathBuf {
        let root = dir.join("repl-agent.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::create_dir_all(root.join("habits")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "repl-agent",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Stay sharp.").unwrap();
        std::fs::write(
            root.join("habits/daily.md"),
            "---\ntitle: Daily sweep\ncadence: daily\nstatus: active\n---\nCheck things.\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn non_tty_piped_chat_handles_all_slash_commands_and_turns() {
        let dir = tempfile::tempdir().unwrap();
        let root = make_bundle(dir.path());
        let daemon = Daemon::open(&root).unwrap();
        let backend = ChatBackend::Local {
            daemon: &daemon,
            model: Arc::new(SyntheticModel),
        };
        let script = "\
/help
/status
hello world
/sessions
/new second-session
second turn
/resume repl-main
/skills
/tools
/habits
/approvals
/compact
/statuz
/quit
should-not-run
";
        let mut cursor = Cursor::new(script.as_bytes().to_vec());
        let summary = run_chat(
            &backend,
            ChatOptions {
                session: "repl-main".into(),
                lane: LaneName::Outward,
                trust: Trust::Family,
                interactive: false,
                stream_output: false,
            },
            &mut cursor,
            None,
        );

        assert_eq!(summary.agent, "repl-agent");
        assert_eq!(summary.mode, "local");
        assert_eq!(summary.turns, 2);
        assert_eq!(summary.commands, 12);
        assert_eq!(summary.session, "repl-main");
        let text = summary.text();
        assert!(text.contains("/compact"), "{text}");
        assert!(text.contains("status: agent=repl-agent"), "{text}");
        assert!(text.contains("synthetic reply: hello world"), "{text}");
        assert!(
            text.contains("started new session `second-session`"),
            "{text}"
        );
        assert!(text.contains("synthetic reply: second turn"), "{text}");
        assert!(text.contains("resumed session `repl-main`"), "{text}");
        assert!(text.contains("skill-management"), "{text}");
        assert!(text.contains("apply_patch"), "{text}");
        assert!(text.contains("Daily sweep"), "{text}");
        assert!(text.contains("approvals: none pending"), "{text}");
        assert!(text.contains("did you mean `/status`"), "{text}");
        assert!(text.contains("goodbye."), "{text}");
        assert!(!text.contains("should-not-run"), "{text}");
    }
}
