//! `acp-serve`'s agent: each ACP session works in the folder its client opened, and each prompt
//! runs as a streamed daemon turn that `session/cancel` can stop.
//!
//! - `session/new` resolves `cwd` to the real folder it names and opens a daemon for that
//!   session alone, rooted there: its file and shell tools work in that folder, never in the
//!   agent's bundle, and the MCP servers the client declared join its tools. It refuses a `cwd`
//!   that is missing or not a folder, the root of the filesystem, or inside the agent's runtime
//!   state. The reply's `_meta.ouro` names the folder and the MCP servers the session took.
//! - `session/load` opens a chat an earlier `acp-serve` saved, with the checks of `session/new`,
//!   and sends the client what was said in it. A chat held at a higher trust than this server's
//!   is refused: its words would reach someone they weren't meant for.
//! - Sessions share nothing but the bundle: each daemon has its own tools, MCP servers and
//!   conversation, and uses the credentials, clock, sandbox and lane executors of the daemon
//!   `acp-serve` opened, which runs no turns itself. A session's daemon opens the bundle's
//!   database before `session/new` replies, one session at a time, so the sessions' turns
//!   can run at once.
//! - A client's MCP server joins as `mcp__<name>__<tool>`, started in the session's folder. Its
//!   destructive tools ask the client first. A server whose name the agent's own MCP servers
//!   already use, or whose `env` or `headers` name the agent's vault, is refused.
//! - Text streams as `agent_message_chunk`s while the model writes. When the turn ends, only
//!   text the client has not been sent yet is added.
//! - `session/cancel` stops the running turn, model and tools, through the turn's cancel token,
//!   and no more text is sent for it.
//! - A tool call that needs approval appears as an ACP tool call with the tool's input, then
//!   the permission request. Allowing it moves the call to in progress, then completed;
//!   rejecting it marks it failed ("Not approved"), and the agent carries on without it. An
//!   approval left unanswered because the client cancelled is declined, without running
//!   anything, before the session's next prompt, so the conversation can go on. So is one that
//!   was still waiting when its server ended, once the chat is loaded.
//! - The stop reason says `refusal` only for a turn that failed before the daemon saved any of
//!   it, because ACP defines `refusal` as a prompt left out of the conversation from then on.
//!   A turn that fails after finishing a step keeps its prompt, so it ends with `end_turn`.
//!
//! Turns run unjournaled, like sense turns: the inbound journal deduplicates redelivered
//! messages, which ACP over stdio never sends, and its turns cannot be cancelled.

use ouro_core::policy::ApprovalAnswer;
use ouro_core::turn::TurnError;
use ouro_core::{CancelToken, ModelError, ModelExecutor, Role, Trust};
use ouro_daemon::hands::mcp_client::{McpEntryTransport, McpServerEntry, exposed_name};
use ouro_daemon::{Daemon, DaemonError, McpClientTools, TurnReport, TurnRequest};
use ouro_mcp::jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS};
use ouro_mcp::{
    AcpMcpServer, AcpStopReason, AgentDriver, ApprovalRequest, DriverEvent, DriverOutcome,
    NewSession, RpcError, ToolStatus, no_saved_chat, serve_acp,
};
use ouro_mind::LaneName;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The transport the turn is rendered as coming from.
const TRANSPORT: &str = "acp";

/// Opens the agent's bundle again, for a new session's daemon.
type Reopen = dyn Fn() -> ouro_daemon::Result<Daemon> + Send + Sync;

pub struct AcpDriver {
    /// The daemon `acp-serve` opened on the bundle. It runs no turns: each session's daemon
    /// shares its credentials, clock, sandbox and lane executors.
    daemon: Arc<Daemon>,
    model: Arc<dyn ModelExecutor>,
    lane: LaneName,
    trust: Trust,
    reopen: Box<Reopen>,
    /// Each session's daemon, rooted at the folder its client opened, by ACP session id.
    sessions: Mutex<HashMap<String, Arc<Daemon>>>,
    /// Held while a session's daemon opens the bundle's database.
    opening: Mutex<()>,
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
        let root = daemon.bundle().root().to_path_buf();
        Self {
            daemon,
            model,
            lane,
            trust,
            reopen: Box::new(move || Daemon::open(&root)),
            sessions: Mutex::new(HashMap::new()),
            opening: Mutex::new(()),
            asked: Mutex::new(HashMap::new()),
        }
    }

    /// Opens each session's daemon with `reopen` instead of the bundle as it is on disk, so a
    /// test can give sessions its own tools.
    #[cfg(test)]
    fn with_reopen(
        mut self,
        reopen: impl Fn() -> ouro_daemon::Result<Daemon> + Send + Sync + 'static,
    ) -> Self {
        self.reopen = Box::new(reopen);
        self
    }

    /// The daemon session an ACP session's turns run in.
    fn session(session_id: &str) -> String {
        format!("{TRANSPORT}:{session_id}")
    }

    /// The daemon `session_id`'s turns run in; `None` for a session
    /// `session/new` or `session/load` never opened.
    fn daemon_for(&self, session_id: &str) -> Option<Arc<Daemon>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .cloned()
    }

    /// The folder a session works in: `cwd` resolved to the real folder it names. Refuses a
    /// path that is missing or not a folder, the root of the filesystem, and the agent's own
    /// runtime state, where its database and every conversation live.
    fn workspace(&self, cwd: &str) -> Result<PathBuf, RpcError> {
        let refuse = |problem: &str| {
            RpcError::new(
                INVALID_PARAMS,
                format!(
                    "cwd `{cwd}` {problem}: send the absolute path of the project folder this session works in"
                ),
            )
            .with_data(json!({"field": "cwd", "cwd": cwd}))
        };
        let real = match std::fs::canonicalize(cwd) {
            Ok(real) => plain(real),
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(refuse("does not exist")),
            Err(e) => return Err(refuse(&format!("cannot be opened ({e})"))),
        };
        if !real.is_dir() {
            return Err(refuse("is not a folder"));
        }
        if real.parent().is_none() {
            return Err(refuse("is the root of the filesystem"));
        }
        let state = self.daemon.bundle().root().join("state");
        if std::fs::canonicalize(state)
            .map(plain)
            .is_ok_and(|state| real.starts_with(state))
        {
            return Err(refuse("is inside the agent's own runtime state"));
        }
        Ok(real)
    }

    /// The daemon's entries for the MCP servers a client declared, started in `workspace`.
    /// Refuses a name the agent's own MCP servers already use, since its tools would share
    /// their names, and an `env` or `headers` value that names the agent's vault, which the
    /// daemon fills only for servers the agent's owner configured.
    fn client_servers(
        &self,
        servers: &[AcpMcpServer],
        workspace: &Path,
    ) -> Result<Vec<McpServerEntry>, RpcError> {
        let (own, _) = self.daemon.mcp_entries();
        // Tool names are `mcp__<name>__<tool>` with the name sanitized, so compare that.
        let mut taken: Vec<String> = own.iter().map(|e| exposed_name(&e.name, "")).collect();
        servers
            .iter()
            .enumerate()
            .map(|(i, server)| {
                let at = format!("mcpServers[{i}]");
                let key = exposed_name(server.name(), "");
                if taken.contains(&key) {
                    return Err(RpcError::new(
                        INVALID_PARAMS,
                        format!(
                            "{at}.name `{}` gives its tools the names of an MCP server the agent already has: rename it",
                            server.name()
                        ),
                    )
                    .with_data(json!({"field": format!("{at}.name")})));
                }
                taken.push(key);
                let transport = match server {
                    AcpMcpServer::Stdio {
                        command, args, env, ..
                    } => {
                        no_vault(env, &format!("{at}.env"))?;
                        McpEntryTransport::Stdio {
                            command: command.clone(),
                            args: args.clone(),
                            env: env.clone(),
                            cwd: Some(workspace.to_path_buf()),
                        }
                    }
                    AcpMcpServer::Http { url, headers, .. } => {
                        no_vault(headers, &format!("{at}.headers"))?;
                        McpEntryTransport::Http {
                            url: url.clone(),
                            headers: headers.clone(),
                        }
                    }
                };
                Ok(McpServerEntry {
                    name: server.name().to_string(),
                    transport,
                    require_approval: true,
                    // A client's own servers don't borrow the agent's model.
                    sampling: false,
                })
            })
            .collect()
    }

    /// A daemon for one session: the bundle opened again, rooted at `workspace`, with the
    /// client's MCP servers `servers` and everything else the base daemon's.
    fn open_daemon(
        &self,
        workspace: &Path,
        servers: Vec<McpServerEntry>,
    ) -> ouro_daemon::Result<Daemon> {
        let base = &self.daemon;
        let mut daemon = (self.reopen)()?
            .with_desk(base.desk_home())
            .with_workspace(workspace)
            .with_clock(base.clock())
            .with_sandbox(Arc::clone(base.sandbox()))
            .with_credentials(Arc::clone(base.credentials()));
        if !servers.is_empty() {
            let tools = McpClientTools::from_entries(
                base.bundle().root(),
                servers,
                Vec::new(),
                Arc::clone(daemon.credentials()),
                daemon.redactor(),
            );
            daemon = daemon.with_extra_tools(Arc::new(tools));
        }
        // The executors the base daemon would adopt on its first turn: its other lane looks
        // its credential up the way `acp-serve` was told to.
        daemon.set_lane_executors(base.lane_executors_for(self.lane, Arc::clone(&self.model)));
        // Open the bundle's database and the session's tools now, one session at a time:
        // daemons opening a new database at once race to create it ("database is locked"),
        // and a session's turns run beside the others'.
        let _one_at_a_time = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        daemon.arc_store()?;
        Ok(daemon)
    }

    fn request(&self, session_id: &str, message: &str) -> TurnRequest {
        let mut req = TurnRequest::new(&Self::session(session_id), message);
        req.lane = self.lane;
        req.trust = self.trust;
        req.transport = Some(TRANSPORT.into());
        req
    }

    /// What `daemon` has saved for the session: its message count and last message. A turn
    /// changes it as soon as it saves a finished step.
    fn saved(daemon: &Daemon, session_id: &str) -> Value {
        daemon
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

    /// Why this server can't go on with a chat that has had a turn of higher trust, since a
    /// server started with that trust can load the same chat.
    fn outranked(&self, daemon: &Daemon, session_id: &str) -> ouro_daemon::Result<Option<String>> {
        let held = daemon.recorded_trust(&Self::session(session_id))?;
        Ok(held.filter(|held| *held > self.trust).map(|held| {
            let (held, here) = (held.as_str(), self.trust.as_str());
            format!(
                "This chat was since held at trust `{held}`, and this server runs at `{here}`: start acp-serve with `--trust {held}` to go on with it."
            )
        }))
    }

    /// Declines the approvals put to this session's client that it never answered, because
    /// it cancelled while asked. The cancelled token records each call as skipped and ends
    /// there, so nothing runs and the daemon's history pairs every tool call with a result.
    fn decline_unanswered(&self, daemon: &Daemon, session_id: &str) -> ouro_daemon::Result<()> {
        let unanswered: Vec<(String, String)> = {
            let asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
            asked
                .iter()
                .filter(|(_, a)| a.session_id == session_id)
                .map(|(id, a)| (id.clone(), a.digest.clone()))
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
            let _resume = daemon.resume_with_cancel_arc_detailed(
                &self.request(session_id, ""),
                &answer,
                Arc::clone(&self.model),
                stopped.clone(),
            );
            // A blocked decline still owes a result. Keep its id for the next prompt,
            // unless another caller already retired the checkpoint.
            #[cfg(windows)]
            if !_resume.checkpoint_retired
                && let Err(error) = _resume.result
            {
                use ouro_core::policy::ApprovalError;
                if !matches!(
                    error,
                    DaemonError::Turn(TurnError::Approval(ApprovalError::Unknown(_)))
                ) {
                    return Err(error);
                }
            }
            self.asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&answer.checkpoint_id);
        }
        Ok(())
    }
}

/// `path` without the `\\?\` prefix Windows gives canonical paths, spelled the way clients
/// spell folders.
fn plain(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{share}"));
        }
        if let Some(local) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(local);
        }
    }
    path
}

/// Refuses an `env` or `headers` value the daemon would fill from the agent's vault
/// (`vault:` or `vault?:`); `at` names the list, as `mcpServers[0].env`.
fn no_vault(pairs: &[(String, String)], at: &str) -> Result<(), RpcError> {
    let Some(j) = pairs
        .iter()
        .position(|(_, value)| value.starts_with("vault:") || value.starts_with("vault?:"))
    else {
        return Ok(());
    };
    Err(RpcError::new(
        INVALID_PARAMS,
        format!(
            "{at}[{j}] names a secret in the agent's vault, which the agent fills only for MCP servers its owner configured: send the value itself"
        ),
    )
    .with_data(json!({"field": format!("{at}[{j}].value")})))
}

/// Ends a prompt for a session never opened here, so no folder is bound to it.
fn unbound(emit: &mut dyn FnMut(DriverEvent)) -> DriverOutcome {
    emit(DriverEvent::Text(
        "This session has no folder bound to it: start a new session.".into(),
    ));
    DriverOutcome::done(AcpStopReason::Refusal)
}

impl AgentDriver for AcpDriver {
    fn open_session(
        &self,
        session_id: &str,
        session: &NewSession,
    ) -> Result<Option<Value>, RpcError> {
        let workspace = self.workspace(&session.cwd)?;
        let servers = self.client_servers(&session.mcp_servers, &workspace)?;
        let daemon = self.open_daemon(&workspace, servers).map_err(|e| {
            RpcError::new(
                INTERNAL_ERROR,
                format!("the agent's bundle could not be opened for this session: {e}"),
            )
        })?;
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session_id.into(), Arc::new(daemon));
        let names: Vec<&str> = session.mcp_servers.iter().map(AcpMcpServer::name).collect();
        Ok(Some(json!({"ouro": {
            "workspace": workspace.to_string_lossy(),
            "mcpServers": names,
        }})))
    }

    fn load_session(
        &self,
        session_id: &str,
        session: &NewSession,
        emit: &mut dyn FnMut(DriverEvent),
    ) -> Result<Option<Value>, RpcError> {
        let unreadable = |e: DaemonError| {
            RpcError::new(
                INTERNAL_ERROR,
                format!("the saved chat `{session_id}` could not be read: {e}"),
            )
        };
        let chat = self
            .daemon
            .saved_chat(&Self::session(session_id), self.trust)
            .map_err(unreadable)?
            .ok_or_else(|| no_saved_chat(session_id))?;
        if chat.held_at > self.trust {
            let (held, here) = (chat.held_at.as_str(), self.trust.as_str());
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "the saved chat `{session_id}` was held at trust `{held}` and this server runs at `{here}`: start acp-serve with `--trust {held}` to open it"
                ),
            )
            .with_data(json!({"field": "sessionId"})));
        }
        let meta = self.open_session(session_id, session)?;
        // The next prompt declines what the chat still waits for: whoever was asked has gone, or
        // has the chat open here now.
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(chat.waiting.into_iter().map(|(id, digest)| {
                let session_id = session_id.into();
                (id, Asked { session_id, digest })
            }));
        for (role, text) in chat.said {
            emit(match role {
                Role::User => DriverEvent::UserText(text),
                Role::Assistant => DriverEvent::Text(text),
            });
        }
        Ok(meta)
    }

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
        let Some(daemon) = self.daemon_for(session_id) else {
            return unbound(emit);
        };
        let refused = match self.outranked(&daemon, session_id) {
            Ok(None) => self
                .decline_unanswered(&daemon, session_id)
                .err()
                .map(|error| format!("The turn could not run: {error}")),
            Ok(outranked) => outranked,
            Err(error) => Some(format!("The turn could not run: {error}")),
        };
        if let Some(why) = refused {
            emit(DriverEvent::Text(why));
            return DriverOutcome::done(AcpStopReason::Refusal);
        }
        let before = Self::saved(&daemon, session_id);
        let req = self.request(session_id, text);
        let mut streamed = String::new();
        let report = daemon.run_turn_unjournaled_arc_streaming(
            &req,
            Arc::clone(&self.model),
            cancel.clone(),
            &mut |delta: &str| {
                let step_end = delta == ouro_core::turn::STEP_END;
                if !cancel.is_cancelled() && !delta.is_empty() && !step_end {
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
                let e = why(&daemon, &e);
                let lead = if streamed.is_empty() { "" } else { "\n\n" };
                // Nothing saved means the prompt is not part of the conversation any more:
                // what `refusal` tells the client. The steps a turn finished are kept with it.
                if Self::saved(&daemon, session_id) == before {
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
        let Some(daemon) = self.daemon_for(session_id) else {
            return unbound(emit);
        };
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
        match daemon.resume_with_cancel_arc(&req, &answer, Arc::clone(&self.model), cancel.clone())
        {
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
                let why = format!("The turn could not continue: {}", why(&daemon, &e));
                if allowed {
                    emit(update(ToolStatus::Failed, Some(&why)));
                }
                emit(DriverEvent::Text(why));
                DriverOutcome::done(AcpStopReason::EndTurn)
            }
        }
    }
}

/// What stopped a turn, with what the models said when they refused it.
fn why(daemon: &Daemon, e: &DaemonError) -> String {
    match e {
        DaemonError::Turn(TurnError::Model(ModelError::Refused(why))) => match why.asked() {
            Some(asked) => format!("{e}\n\n{}", daemon.redactor().redact(asked)),
            None => e.to_string(),
        },
        _ => e.to_string(),
    }
}

/// The ACP stop reason for a daemon turn status. A turn the daemon finished and kept in its
/// history never maps to `refusal`.
fn stop_for(status: &str) -> AcpStopReason {
    match status {
        "cancelled" => AcpStopReason::Cancelled,
        "budget_exceeded" => AcpStopReason::MaxTokens,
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
    use ouro_core::policy::ApprovalStage;
    use ouro_core::{
        ContentBlock, Effect, ModelEvent, ModelRequest, ModelStream, StopReason, ToolCall,
        ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Usage,
    };
    use ouro_daemon::SyntheticModel;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::patience::{PATIENCE, eventually};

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
    /// then waits until the turn is cancelled, and notes that the cancel reached it. Told to
    /// `fail`, it rejects the request. Told to `look`, it says so and calls `read_balance`, then
    /// finds the provider down.
    #[derive(Default)]
    struct Pieces(Arc<AtomicBool>);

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
                        Ok(ModelEvent::TextDelta("Looking.".into())),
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
            let stopped = Arc::clone(&self.0);
            let wait = std::iter::once_with(move || {
                if !eventually(|| cancel.is_cancelled()) {
                    return Err(ModelError::Invalid("the cancel never came".into()));
                }
                stopped.store(true, Ordering::SeqCst);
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

        #[track_caller]
        fn recv(&mut self) -> Value {
            let mut line = String::new();
            self.lines
                .read_line(&mut line)
                .expect("the driver's next line");
            serde_json::from_str(&line).unwrap()
        }

        fn request(&mut self, method: &str, params: Value) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            id
        }

        /// Reads until the reply to `id`; returns it and the updates sent before it.
        #[track_caller]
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
        #[track_caller]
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

    /// `acp-serve`'s driver over a bundle made in `dir`, answering with `model`.
    fn driver_in(dir: &Path, model: impl ModelExecutor + 'static) -> AcpDriver {
        let daemon = Daemon::open(bundle(dir)).unwrap();
        AcpDriver::new(
            Arc::new(daemon),
            Arc::new(model),
            LaneName::Outward,
            Trust::Family,
        )
    }

    /// `driver_in`, its sessions' daemons given only the `Wire` tools, which count into `ran`.
    fn wired_in(
        dir: &Path,
        model: impl ModelExecutor + 'static,
        ran: &Arc<AtomicUsize>,
    ) -> AcpDriver {
        let ran = Arc::clone(ran);
        let driver = driver_in(dir, model);
        let root = driver.daemon.bundle().root().to_path_buf();
        driver.with_reopen(move || {
            Daemon::open(&root).map(|d| d.with_tools(Box::new(Wire(Arc::clone(&ran)))))
        })
    }

    /// The folder beside the bundle that `with_editor`'s session works in.
    fn workspace(driver: &AcpDriver) -> PathBuf {
        let folder = driver.daemon.bundle().root().with_file_name("workspace");
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// Opens a session the way `session/new` does, without a client.
    fn open(
        driver: &AcpDriver,
        cwd: impl AsRef<Path>,
        mcp_servers: Vec<AcpMcpServer>,
    ) -> Result<Option<Value>, RpcError> {
        let cwd = cwd.as_ref().to_string_lossy().into_owned();
        driver.open_session("sess_direct", &NewSession { cwd, mcp_servers })
    }

    /// The messages the editor's session's daemon saved for it.
    fn saved_messages(driver: &AcpDriver, editor: &Editor) -> u64 {
        driver
            .daemon_for(&editor.session)
            .unwrap()
            .read_conversation(&AcpDriver::session(&editor.session))
            .unwrap()["message_count"]
            .as_u64()
            .unwrap()
    }

    /// Serves `driver` to an editor whose session works in `workspace(driver)`.
    fn with_editor<T>(driver: &AcpDriver, f: impl FnOnce(&mut Editor) -> T) -> T {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cwd = workspace(driver);
        std::thread::scope(|s| {
            s.spawn(|| {
                let (conn, _) = listener.accept().unwrap();
                let mut reader = conn.try_clone().unwrap();
                serve(driver, &mut reader, Box::new(conn)).unwrap();
            });
            let stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(PATIENCE)).unwrap();
            let mut editor = Editor {
                lines: BufReader::new(stream.try_clone().unwrap()),
                stream,
                next_id: 1,
                session: String::new(),
            };
            let id = editor.request("initialize", json!({"protocolVersion": 1}));
            editor.until(id);
            let id = editor.request("session/new", json!({"cwd": cwd, "mcpServers": []}));
            let (opened, _) = editor.until(id);
            editor.session = opened["result"]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("{opened}"))
                .to_string();
            let out = f(&mut editor);
            editor.stream.shutdown(std::net::Shutdown::Both).unwrap();
            out
        })
    }

    /// Loads the chat `session` in the editor's folder; returns the reply and the updates sent
    /// before it.
    fn load(driver: &AcpDriver, editor: &mut Editor, session: &str) -> (Value, Vec<Value>) {
        let id = editor.request(
            "session/load",
            json!({"sessionId": session, "cwd": workspace(driver), "mcpServers": []}),
        );
        editor.session = session.to_string();
        editor.until(id)
    }

    /// Answers with everything people said in the conversation it is sent.
    struct Recall;

    impl ModelExecutor for Recall {
        fn complete(
            &self,
            request: &ModelRequest,
            _: &CancelToken,
        ) -> Result<ModelStream, ModelError> {
            let heard: Vec<String> = request
                .messages
                .iter()
                .filter(|m| m.role == Role::User)
                .filter_map(|m| m.content.last())
                .filter_map(|b| match b {
                    ContentBlock::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            Ok(Box::new(
                [
                    Ok(ModelEvent::TextDelta(format!("heard {}", heard.join(", ")))),
                    Ok(ModelEvent::Usage(Usage::default())),
                    Ok(ModelEvent::Stop(StopReason::EndTurn)),
                ]
                .into_iter(),
            ))
        }
    }

    #[test]
    fn a_loaded_chat_shows_what_was_said_and_the_agent_still_knows_it() {
        let dir = tempfile::tempdir().unwrap();
        let session = with_editor(&driver_in(dir.path(), Recall), |editor| {
            let id = editor.prompt("the heron is blue");
            editor.until(id);
            editor.session.clone()
        });
        let later = driver_in(dir.path(), Recall);
        with_editor(&later, |editor| {
            let (reply, updates) = load(&later, editor, &session);
            assert!(reply.get("error").is_none(), "{reply}");
            let shown: Vec<_> = updates
                .iter()
                .map(|u| &u["params"]["update"])
                .map(|u| (u["sessionUpdate"].as_str(), u["content"]["text"].as_str()))
                .collect();
            assert_eq!(
                shown,
                [
                    (Some("user_message_chunk"), Some("the heron is blue")),
                    (Some("agent_message_chunk"), Some("heard the heron is blue")),
                ]
            );
            let id = editor.prompt("what colour is it?");
            let (_, updates) = editor.until(id);
            assert_eq!(
                texts(&updates).concat(),
                "heard the heron is blue, what colour is it?"
            );
        });
    }

    #[test]
    fn a_loaded_chat_that_was_waiting_for_an_approval_goes_on_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let session = with_editor(&wired_in(dir.path(), Strict, &ran), |editor| {
            editor.prompt(r#"/tool wire_money {"amount":5}"#);
            while editor.recv()["method"] != "session/request_permission" {}
            editor.session.clone()
        });
        let later = wired_in(dir.path(), Strict, &ran);
        with_editor(&later, |editor| {
            let (reply, _) = load(&later, editor, &session);
            assert!(reply.get("error").is_none(), "{reply}");
            let id = editor.prompt("never mind");
            let (_, updates) = editor.until(id);
            assert_eq!(texts(&updates).concat(), "synthetic reply: never mind");
        });
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_loaded_chat_clears_an_approval_that_expired_unanswered() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(ouro_core::exec::ManualClock::new(1_000));
        let at = |driver: AcpDriver| {
            let daemon = Daemon::open(driver.daemon.bundle().root()).unwrap();
            AcpDriver {
                daemon: Arc::new(daemon.with_clock(clock.clone())),
                ..driver
            }
        };
        let session = with_editor(&at(wired_in(dir.path(), Strict, &ran)), |editor| {
            editor.prompt(r#"/tool wire_money {"amount":5}"#);
            while editor.recv()["method"] != "session/request_permission" {}
            editor.session.clone()
        });
        clock.advance(24 * 60 * 60 * 1_000);
        let later = at(wired_in(dir.path(), SyntheticModel, &ran));
        let left = || {
            let store = later.daemon.arc_store().unwrap();
            store.list_approvals(None).unwrap().len()
        };
        assert_eq!(left(), 1);
        with_editor(&later, |editor| {
            let (reply, _) = load(&later, editor, &session);
            assert!(reply.get("error").is_none(), "{reply}");
            let id = editor.prompt("never mind");
            let (_, updates) = editor.until(id);
            assert_eq!(texts(&updates).concat(), "synthetic reply: never mind");
        });
        assert_eq!(left(), 0);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_loaded_chat_leaves_a_call_that_was_already_approved() {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let driver = wired_in(dir.path(), Strict, &ran);
        let session = with_editor(&driver, |editor| {
            editor.prompt(r#"/tool wire_money {"amount":5}"#);
            while editor.recv()["method"] != "session/request_permission" {}
            editor.session.clone()
        });
        let waiting = || {
            let saved = driver
                .daemon
                .saved_chat(&AcpDriver::session(&session), driver.trust);
            saved.unwrap().unwrap().waiting.len()
        };
        assert_eq!(waiting(), 1);
        let store = driver.daemon.arc_store().unwrap();
        let id = store.list_approvals(None).unwrap()[0].id.clone();
        let mut stored = store.get_approval_with_generation(&id).unwrap().unwrap();
        stored.checkpoint.stage = ApprovalStage::Executing {
            approved: true,
            owner_pid: 0,
            owner_host: String::new(),
            claim_id: String::new(),
            lease_expires_at_ms: 0,
        };
        let update = [(stored.generation, &stored.checkpoint)];
        assert!(
            store
                .retire_and_update_approvals_atomic(&[], &update)
                .unwrap()
        );
        assert_eq!(waiting(), 0);
    }

    #[test]
    fn an_open_chat_is_refused_once_a_server_of_higher_trust_went_on_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut lower = driver_in(dir.path(), Recall);
        lower.trust = Trust::Own;
        let higher = driver_in(dir.path(), Recall);
        with_editor(&lower, |editor| {
            let id = editor.prompt("the heron is blue");
            editor.until(id);
            let session = editor.session.clone();
            with_editor(&higher, |editor| {
                let (reply, _) = load(&higher, editor, &session);
                assert!(reply.get("error").is_none(), "{reply}");
                let id = editor.prompt("the key is under the mat");
                editor.until(id);
            });
            let id = editor.prompt("what do you know?");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "refusal", "{done}");
            let said = texts(&updates).concat();
            assert!(said.contains("`--trust family`"), "{said}");
            assert!(!said.contains("mat"), "{said}");
        });
    }

    #[test]
    fn text_streams_in_pieces_and_is_not_repeated_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        with_editor(&driver_in(dir.path(), Pieces::default()), |editor| {
            let id = editor.prompt("hi");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            assert_eq!(texts(&updates), ["Hel", "lo ", "there."]);
        });
    }

    #[test]
    fn cancel_stops_the_running_turn_and_answers_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let model = Pieces(Arc::clone(&stopped));
        with_editor(&driver_in(dir.path(), model), |editor| {
            let id = editor.prompt("wait for a long job");
            let first = editor.recv();
            assert_eq!(
                first["params"]["update"]["content"]["text"],
                "Working on it"
            );
            let session = editor.session.clone();
            editor.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}}));
            let (done, after) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
            assert!(stopped.load(Ordering::SeqCst), "the model was stopped");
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
        with_editor(&wired_in(dir.path(), Strict, &ran), |editor| {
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
        cancelled_permission(false);
    }

    #[cfg(windows)]
    #[test]
    fn windows_blocked_decline_keeps_the_cancelled_permission_until_exit() {
        cancelled_permission(true);
    }

    fn hold_command(driver: &AcpDriver, editor: &Editor) -> impl FnOnce() + use<> {
        let jobs = driver.daemon.bundle().root().join("state/foreground-jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        let path = jobs.join("shared.job");
        let record = json!({"session":AcpDriver::session(&editor.session),"invocation":"shared"});
        std::fs::write(&path, format!("{record}\nobserving\n")).unwrap();
        move || std::fs::write(path, format!("{record}\nobserving\nexited\n")).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn windows_acp_waits_for_a_command_from_control_in_the_same_session() {
        use ouro_daemon::{ControlConfig, ControlServer};
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), Strict);
        with_editor(&driver, |editor| {
            let session = AcpDriver::session(&editor.session);
            let server = ControlServer::start(
                driver.daemon.clone(),
                driver.model.clone(),
                None,
                ControlConfig::default(),
            )
            .unwrap();
            server
                .client()
                .post_message(&session, &json!({"message":"hello"}))
                .unwrap();
            drop(server);
            let before = saved_messages(&driver, editor);
            assert!(before > 0, "Control addressed the editor's session");
            let exited = hold_command(&driver, editor);
            let id = editor.prompt("too early");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "refusal", "{updates:?}");
            assert_eq!(saved_messages(&driver, editor), before);
            exited();
            let id = editor.prompt("ready");
            let (_, updates) = editor.until(id);
            assert_eq!(texts(&updates).concat(), "synthetic reply: ready");
        });
    }

    fn cancelled_permission(held: bool) {
        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(AtomicUsize::new(0));
        let driver = wired_in(dir.path(), Strict, &ran);
        let pending = |editor: &Editor| {
            let daemon = driver.daemon_for(&editor.session).unwrap();
            daemon.approvals_snapshot().unwrap()["approvals"]
                .as_array()
                .unwrap()
                .len()
        };
        with_editor(&driver, |editor| {
            let id = editor
                .prompt(r#"/tool wire_money {"amount":5,"to":"https://x.test/?token=abcdef;b"}"#);
            while editor.recv()["method"] != "session/request_permission" {}
            let session = editor.session.clone();
            editor.send(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}}));
            let (done, _) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "cancelled", "{done}");
            assert_eq!(pending(editor), 1, "the client never answered");
            let daemon = driver.daemon_for(&editor.session).unwrap();
            let listed =
                daemon.approvals_snapshot().unwrap()["approvals"][0]["summary"].to_string();
            assert!(listed.contains("[REDACTED:url-token];b"), "{listed}");
            assert!(!listed.contains("abcdef"), "{listed}");

            if held {
                let exited = hold_command(&driver, editor);
                let before = saved_messages(&driver, editor);
                let id = editor.prompt("not yet");
                let (done, updates) = editor.until(id);
                assert_eq!(done["result"]["stopReason"], "refusal", "{updates:?}");
                assert!(texts(&updates).concat().contains("foreground command"));
                assert_eq!(saved_messages(&driver, editor), before);
                assert_eq!(pending(editor), 1);
                exited();
            }

            let id = editor.prompt("hi again");
            let (done, updates) = editor.until(id);
            assert_eq!(
                done["result"]["stopReason"], "end_turn",
                "{done} {updates:?}"
            );
            assert_eq!(texts(&updates).concat(), "synthetic reply: hi again");
            assert_eq!(pending(editor), 0, "the unanswered approval was declined");
            assert_eq!(
                ran.load(Ordering::SeqCst),
                0,
                "the cancelled tool never ran"
            );
        });
    }

    #[test]
    fn a_turn_that_cannot_run_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), Pieces::default());
        with_editor(&driver, |editor| {
            let id = editor.prompt("fail please");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "refusal", "{done}");
            let said = texts(&updates).concat();
            assert!(said.starts_with("The turn could not run: "), "{said}");
            assert!(said.contains("synthetic bad request"), "{said}");
            assert_eq!(saved_messages(&driver, editor), 0, "nothing of it was kept");
        });
    }

    #[test]
    fn a_refused_turn_says_what_the_model_said() {
        let dir = tempfile::tempdir().unwrap();
        let why = ouro_core::Refusal::from("cyber").saying("This asks for a password.");
        let model = ouro_mind::testing::ScriptedModel::failing(ModelError::Refused(why));
        let driver = driver_in(dir.path(), model);
        with_editor(&driver, |editor| {
            let id = editor.prompt("hello");
            let said = texts(&editor.until(id).1).concat();
            assert!(said.contains("“This asks for a password.”"), "{said}");
        });
    }

    #[test]
    fn a_turn_that_fails_partway_keeps_its_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let driver = wired_in(
            dir.path(),
            Pieces::default(),
            &Arc::new(AtomicUsize::new(0)),
        );
        with_editor(&driver, |editor| {
            let id = editor.prompt("look up my balance");
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            let said = texts(&updates).concat();
            let whole = "Looking.\n\nThe turn stopped partway: ";
            assert!(said.starts_with(whole), "no mark between them: {said:?}");
            assert!(said.contains("synthetic outage"), "{said}");
            assert!(
                saved_messages(&driver, editor) > 0,
                "the finished step was kept"
            );
        });
    }

    #[test]
    fn a_session_works_in_the_real_folder_its_client_named() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), SyntheticModel);
        let folder = workspace(&driver);
        std::fs::write(folder.join("README.md"), "from the workspace").unwrap();
        let bundle_readme = driver.daemon.bundle().root().join("README.md");
        std::fs::write(bundle_readme, "from the bundle").unwrap();

        // A path through `..` is bound as the folder it names.
        let meta = open(&driver, folder.join("../workspace"), Vec::new())
            .unwrap()
            .unwrap();
        let real = plain(std::fs::canonicalize(&folder).unwrap());
        assert_eq!(meta["ouro"]["workspace"], real.to_str().unwrap());
        assert_eq!(meta["ouro"]["mcpServers"], json!([]));

        with_editor(&driver, |editor| {
            let id = editor.prompt(r#"/tool read_file {"path":"README.md"}"#);
            let (done, updates) = editor.until(id);
            assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            let said = texts(&updates).concat();
            assert!(said.contains("from the workspace"), "{said}");
            assert!(!said.contains("from the bundle"), "{said}");
        });
    }

    #[test]
    fn session_new_refuses_a_folder_no_session_can_work_in() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), SyntheticModel);
        let folder = workspace(&driver);
        std::fs::write(folder.join("README.md"), "notes").unwrap();
        let state = driver.daemon.bundle().root().join("state/sessions");
        std::fs::create_dir_all(&state).unwrap();
        let top = dir.path().ancestors().last().unwrap().to_path_buf();
        let unreadable = format!("{}/bad\0name", dir.path().display());
        for (cwd, problem) in [
            (dir.path().join("nowhere"), "does not exist"),
            (folder.join("README.md"), "is not a folder"),
            (top, "is the root of the filesystem"),
            (state.clone(), "is inside the agent's own runtime state"),
            (state.join(".."), "is inside the agent's own runtime state"),
            (PathBuf::from(unreadable), "cannot be opened"),
        ] {
            let refused = open(&driver, &cwd, Vec::new()).unwrap_err();
            assert_eq!(refused.code, INVALID_PARAMS, "{cwd:?}");
            assert!(refused.message.contains(problem), "{}", refused.message);
            assert!(
                refused.message.ends_with(
                    "send the absolute path of the project folder this session works in"
                ),
                "{}",
                refused.message
            );
            assert_eq!(refused.data.unwrap()["field"], "cwd", "{cwd:?}");
        }
        assert!(
            driver.daemon_for("sess_direct").is_none(),
            "a refused session is not kept"
        );
    }

    #[test]
    fn a_clients_mcp_servers_join_its_session_unless_they_reach_for_the_agents_own() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), SyntheticModel);
        let folder = workspace(&driver);
        let config = driver.daemon.bundle().root().join("agent.json");
        let mut agent: Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        agent["mcpServers"] = json!({"github": {"command": "github-mcp"}});
        std::fs::write(&config, agent.to_string()).unwrap();

        let stdio = |name: &str, env: &[(&str, &str)]| AcpMcpServer::Stdio {
            name: name.into(),
            command: "peer-mcp".into(),
            args: vec!["--stdio".into()],
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let http = |name: &str, headers: &[(&str, &str)]| AcpMcpServer::Http {
            name: name.into(),
            url: "https://docs.example/mcp".into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        for (servers, field) in [
            (vec![stdio("github", &[])], "mcpServers[0].name"),
            (
                vec![stdio("tools.local", &[]), http("tools_local", &[])],
                "mcpServers[1].name",
            ),
            (
                vec![stdio("peer", &[("TOKEN", "vault:peer/token")])],
                "mcpServers[0].env[0].value",
            ),
            (
                vec![http(
                    "docs",
                    &[("Accept", "json"), ("Authorization", "vault?:docs/token")],
                )],
                "mcpServers[0].headers[1].value",
            ),
        ] {
            let refused = open(&driver, &folder, servers).unwrap_err();
            assert_eq!(refused.code, INVALID_PARAMS, "{field}");
            assert_eq!(refused.data.unwrap()["field"], field, "{}", refused.message);
        }
        assert!(driver.daemon_for("sess_direct").is_none());

        let servers = vec![stdio("peer", &[("MODE", "plain")]), http("docs", &[])];
        let meta = open(&driver, &folder, servers).unwrap().unwrap();
        assert_eq!(meta["ouro"]["mcpServers"], json!(["peer", "docs"]));
        assert!(driver.daemon_for("sess_direct").is_some());
    }

    #[test]
    fn a_session_whose_daemon_cannot_open_is_refused_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), SyntheticModel)
            .with_reopen(|| Err(DaemonError::Hooks("unexpected token".into())));
        let folder = workspace(&driver);
        let refused = open(&driver, &folder, Vec::new()).unwrap_err();
        assert_eq!(refused.code, INTERNAL_ERROR);
        assert_eq!(
            refused.message,
            "the agent's bundle could not be opened for this session: hooks.json is invalid: unexpected token"
        );
        assert!(driver.daemon_for("sess_direct").is_none());
    }

    #[test]
    fn a_session_no_session_new_opened_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let driver = driver_in(dir.path(), SyntheticModel);
        let mut said = Vec::new();
        let mut emit = |event: DriverEvent| {
            if let DriverEvent::Text(text) = event {
                said.push(text);
            }
        };
        let cancel = CancelToken::new();
        let prompted = driver.prompt("sess_ghost", "hi", &mut emit, &cancel);
        let approval = ApprovalRequest {
            id: "chk-1".into(),
            title: "wire_money".into(),
            detail: json!({}),
        };
        let answered = driver.answer_approval("sess_ghost", &approval, true, &mut emit, &cancel);
        assert_eq!(prompted.stop, AcpStopReason::Refusal);
        assert_eq!(answered.stop, AcpStopReason::Refusal);
        assert_eq!(
            said,
            ["This session has no folder bound to it: start a new session."; 2]
        );
    }

    #[cfg(windows)]
    #[test]
    fn canonical_windows_paths_are_spelled_as_clients_spell_them() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\work")),
            PathBuf::from(r"C:\work")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\UNC\server\share\work")),
            PathBuf::from(r"\\server\share\work")
        );
    }

    #[test]
    fn stop_reasons_keep_exchanges_the_daemon_kept() {
        assert_eq!(stop_for("completed"), AcpStopReason::EndTurn);
        assert_eq!(stop_for("cancelled"), AcpStopReason::Cancelled);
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
