//! The v1 tool surface's link to the agent: [`V1Link`] runs conversation turns in the bundle's
//! running daemon over its loopback Control API, so they share the daemon's session locks,
//! senses and outbound journal and never start a second runtime on the bundle. Read tools
//! answer from the bundle on disk, redacted as the daemon redacts, and work while the daemon is
//! down. `--friend` binds the conversation to a friend record, as v1's did.

use ouro_core::exec::effective_trust;
use ouro_core::friend_files::read_friends;
use ouro_core::telemetry::{Level, TelemetryEvent};
use ouro_core::{OsRng, Trust, random_hex};
use ouro_daemon::control_api::refused_while_stopping;
use ouro_daemon::{ControlClient, Daemon, DaemonDescriptor, TrustSource};
use ouro_mcp::{LinkError, ReadReply, TurnResult, V1Driver};
use ouro_mind::LaneName;
use ouro_mind::desk::{DeskKind, DeskRecord};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// How long a turn may run before the reply counts as lost (v1's limit).
const TURN_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a status read waits for the daemon.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Waits between attempts while a daemon is not answering (restarting, say), as v1 waited.
const RECONNECT_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const RECENT_SESSIONS: usize = 5;
const DIARY_LINES: usize = 10;
const SEARCH_LINES: usize = 20;

/// The friend a conversation is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FriendBinding {
    pub id: String,
    pub name: Option<String>,
    pub trust: Option<Trust>,
}

/// The friend `raw` names in the bundle's `friends/`: its id, its name (any case), or a
/// `local` external id (with or without `local-`, or before an `@`), as v1 matched them.
/// An id no record has is kept as given, as v1 kept it, at a stranger's trust.
pub fn resolve_friend(bundle_root: &Path, raw: &str) -> FriendBinding {
    let raw = raw.trim();
    let local = raw.strip_prefix("local-").unwrap_or(raw);
    let records = read_friends(&bundle_root.join("friends"));
    for record in records.into_iter().filter_map(|(_, record)| record.ok()) {
        let Some(id) = record["id"].as_str() else {
            continue;
        };
        let name = record["name"].as_str();
        let by_local = record["externalIds"].as_array().is_some_and(|ids| {
            ids.iter().any(|e| {
                e["provider"] == "local"
                    && e["externalId"].as_str().is_some_and(|x| {
                        x == raw || x == local || x.starts_with(&format!("{local}@"))
                    })
            })
        });
        if id == raw || name.is_some_and(|n| n.eq_ignore_ascii_case(raw)) || by_local {
            return FriendBinding {
                id: id.to_string(),
                name: name.map(str::to_string),
                trust: record["trustLevel"].as_str().and_then(Trust::parse),
            };
        }
    }
    // No record vouches for this id, so it gets a stranger's trust unless `--trust` says
    // otherwise.
    FriendBinding {
        id: raw.to_string(),
        name: None,
        trust: Some(Trust::Stranger),
    }
}

/// The Claude Code session this server was started by, so the conversation carries on across
/// the server's restarts within it, as v1's did: the first ancestor process with a
/// `~/.claude/sessions/<pid>.json`. A random key when there is none.
pub fn session_key(home: Option<&Path>) -> String {
    let found = home.and_then(|home| {
        let dir = home.join(".claude").join("sessions");
        ancestors().into_iter().find_map(|pid| {
            let text = std::fs::read_to_string(dir.join(format!("{pid}.json"))).ok()?;
            let v: Value = serde_json::from_str(&text).ok()?;
            v["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    });
    found.unwrap_or_else(|| random_hex(&OsRng, 8))
}

/// This process's parent, grandparent and so on, nearest first (at most ten).
#[cfg_attr(not(unix), allow(unused_mut))]
fn ancestors() -> Vec<u32> {
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        let mut pid = std::os::unix::process::parent_id();
        while pid > 1 && out.len() < 10 {
            out.push(pid);
            let parent = std::process::Command::new("ps")
                .args(["-o", "ppid=", "-p", &pid.to_string()])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.trim().parse::<u32>().ok());
            match parent {
                Some(p) if p != pid => pid = p,
                _ => break,
            }
        }
    }
    out
}

/// A transport error from a daemon that never took the connection (nothing reached it).
fn never_connected(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("connection failed")
        || e.contains("connection refused")
        || e.contains("dns failed")
        || e.contains("os error 61")
        || e.contains("os error 111")
}

fn human_duration(ms: u64) -> String {
    let mins = ms / 60_000;
    match (mins / 60, mins % 60) {
        (0, m) => format!("{m}m"),
        (h, m) if h < 48 => format!("{h}h{m:02}m"),
        (h, _) => format!("{}d{}h", h / 24, h % 24),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

/// What a turn's reply status means for the caller. A turn the daemon reports it already
/// handled (`duplicate`) is a resend after the first daemon died before answering: its reply
/// is saved in the conversation, not in this answer, so the caller is pointed to
/// check_response rather than handed the daemon's note as the agent's reply.
fn settled(status: &str, text: &str) -> Result<(), LinkError> {
    match status {
        "duplicate" => Err(LinkError::Unknown(format!(
            "The daemon had already handled this message before it restarted ({text}); its \
             reply is in the conversation: call check_response."
        ))),
        "abandoned" => Err(LinkError::Failed(format!(
            "The daemon gave up on this message: {text}"
        ))),
        _ => Ok(()),
    }
}

/// Where check_response last stopped: how many messages it had seen, and a digest of the last
/// of them, so a history that trimming rewrote is noticed rather than misread.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    seen: usize,
    last: String,
}

/// A reply handed to MCP must not also be collected from the history. If the
/// snapshot was unavailable, finish that handoff before the next conversation call.
#[derive(Default)]
enum Handoff {
    #[default]
    Saved,
    Unsaved(Cursor),
    AwaitingHistory,
}

fn message_digest(m: &(String, String)) -> String {
    let mut h = Sha256::new();
    h.update(m.0.as_bytes());
    h.update([0]);
    h.update(m.1.as_bytes());
    h.finalize()
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn cursor_of(seen: &[(String, String)]) -> Cursor {
    Cursor {
        seen: seen.len(),
        last: seen.last().map(message_digest).unwrap_or_default(),
    }
}

/// The agent's replies from `start` on, leaving out turns it kept silent (empty or NO_REPLY),
/// so check_response never hands the caller the marker.
fn fresh_replies(all: &[(String, String)], start: usize) -> Vec<String> {
    all[start..]
        .iter()
        .filter(|(role, text)| role == "assistant" && !ouro_core::is_silent_reply(text))
        .map(|(_, text)| text.clone())
        .collect()
}

/// The first message check_response has not returned. Without a cursor, or when the history
/// no longer matches it (trimming rewrote it), that is the first message after the last one
/// the agent was sent.
fn pending_start(all: &[(String, String)], cursor: Option<&Cursor>) -> usize {
    let holds = |c: &&Cursor| {
        c.seen <= all.len() && (c.seen == 0 || message_digest(&all[c.seen - 1]) == c.last)
    };
    match cursor.filter(holds) {
        Some(c) => c.seen,
        None => all
            .iter()
            .rposition(|(role, _)| role == "user")
            .map_or(0, |i| i + 1),
    }
}

/// Runs v1's tools against one agent's bundle and daemon.
pub struct V1Link {
    daemon: Arc<Daemon>,
    root: PathBuf,
    agent: String,
    session: String,
    friend: Option<FriendBinding>,
    lane: LaneName,
    trust: Trust,
    trust_source: TrustSource,
    reconnect: Vec<Duration>,
    key_nonce: String,
    key_seq: AtomicU64,
    handoff: Mutex<Handoff>,
}

impl V1Link {
    /// `trust` is the `--trust` the server was given; without one, the friend's own trust
    /// level, else `friend`, and `own` when it speaks for no friend.
    pub fn new(
        daemon: Arc<Daemon>,
        friend: Option<FriendBinding>,
        session_key: &str,
        lane: LaneName,
        trust: Option<Trust>,
    ) -> Self {
        let root = daemon.bundle().root().to_path_buf();
        let agent = daemon.bundle().agent.name.clone();
        let who = friend.as_ref().map_or("local", |f| f.id.as_str());
        let (trust, trust_source) = match (trust, friend.as_ref().and_then(|f| f.trust)) {
            (Some(level), _) => (level, TrustSource::Caller),
            (None, Some(level)) => (level, TrustSource::KnownSender),
            (None, None) => (Trust::Own, TrustSource::Default),
        };
        // Whatever `--trust` or the record says, a friend is never the agent itself.
        let trust = match friend {
            Some(_) => effective_trust(trust, Trust::Family),
            None => trust,
        };
        Self {
            session: format!("mcp:{who}:{session_key}"),
            daemon,
            root,
            agent,
            friend,
            lane,
            trust,
            trust_source,
            reconnect: RECONNECT_DELAYS.to_vec(),
            key_nonce: random_hex(&OsRng, 8),
            key_seq: AtomicU64::new(0),
            handoff: Mutex::default(),
        }
    }

    /// Waits `delays` between attempts while no daemon answers, instead of v1's 1, 2 and 4
    /// seconds.
    #[cfg(test)]
    pub fn with_reconnect_delays(mut self, delays: Vec<Duration>) -> Self {
        self.reconnect = delays;
        self
    }

    /// What this server's turns and delegated work run with.
    pub fn trust(&self) -> Trust {
        self.trust
    }

    /// The conversation this server's turns go to.
    #[cfg(test)]
    pub fn session(&self) -> &str {
        &self.session
    }

    fn client(desc: &DaemonDescriptor) -> ControlClient {
        ControlClient::from_descriptor(desc)
            .with_read_timeout(READ_TIMEOUT)
            .with_turn_timeout(TURN_TIMEOUT)
    }

    /// Calls the daemon `daemon.json` names now, waiting `waits` between attempts while none
    /// answers. A request that went out and got no reply is sent once more only when
    /// `resend_to_replacement` and a different daemon has since taken over (the turn carries
    /// an idempotency key, so it never runs twice).
    fn request<T>(
        &self,
        waits: &[Duration],
        resend_to_replacement: bool,
        f: impl Fn(&ControlClient) -> Result<T, String>,
    ) -> Result<T, LinkError> {
        let classify = |e: String| {
            if e.starts_with("HTTP ") {
                LinkError::Failed(e)
            } else {
                LinkError::Unknown(e)
            }
        };
        let mut waits = waits.iter();
        loop {
            let Some(desc) = crate::contact_descriptor(&self.root) else {
                if let Some(wait) = waits.next() {
                    std::thread::sleep(*wait);
                    continue;
                }
                return Err(LinkError::DaemonDown(format!(
                    "No daemon is running for {}: {} has no state/daemon.json for this bundle.",
                    self.agent,
                    self.root.display()
                )));
            };
            let error = match f(&Self::client(&desc)) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            };
            // The next daemon may be up before the waits are over.
            if refused_while_stopping(&error)
                && let Some(wait) = waits.next()
            {
                std::thread::sleep(*wait);
                continue;
            }
            if never_connected(&error) {
                if let Some(wait) = waits.next() {
                    std::thread::sleep(*wait);
                    continue;
                }
                return Err(LinkError::DaemonDown(format!(
                    "The daemon {}'s state/daemon.json names at {} did not answer: {error}",
                    self.agent, desc.addr
                )));
            }
            if error.starts_with("HTTP ") || !resend_to_replacement {
                return Err(classify(error));
            }
            return match crate::contact_descriptor(&self.root).filter(|now| *now != desc) {
                Some(now) => f(&Self::client(&now)).map_err(classify),
                None => Err(LinkError::Unknown(error)),
            };
        }
    }

    fn cursor_path(&self) -> PathBuf {
        let digest = Sha256::digest(self.session.as_bytes());
        let name: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
        self.root
            .join("state")
            .join("mcp-check-response")
            .join(format!("{name}.json"))
    }

    fn cursor(&self) -> Option<Cursor> {
        let text = std::fs::read_to_string(self.cursor_path()).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        Some(Cursor {
            seen: v["seen"].as_u64()? as usize,
            last: v["last"].as_str()?.to_string(),
        })
    }

    fn mark_seen(&self, cursor: &Cursor) -> Result<(), String> {
        let path = self.cursor_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let body =
            json!({"session": self.session, "seen": cursor.seen, "last": cursor.last}).to_string();
        std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn hand_off(&self, position: &mut Handoff) {
        let (fallback, error) = match self.messages() {
            Ok(all) => {
                let cursor = cursor_of(&all);
                match self.mark_seen(&cursor) {
                    Ok(()) => {
                        *position = Handoff::Saved;
                        return;
                    }
                    Err(e) => (Handoff::Unsaved(cursor), e),
                }
            }
            Err(e) => (Handoff::AwaitingHistory, e),
        };
        *position = fallback;
        self.daemon.telemetry_sink().emit(
            TelemetryEvent::new(
                "mcp",
                "cursor_unsaved",
                Level::Warn,
                self.daemon.clock().now_ms(),
            )
            .attr("error", self.daemon.redactor().redact(&error)),
        );
    }

    /// This conversation's messages as `(role, text)`, redacted, read from the bundle.
    fn messages(&self) -> Result<Vec<(String, String)>, String> {
        let conv = self
            .daemon
            .read_conversation(&self.session)
            .map_err(|e| e.to_string())?;
        Ok(conv["messages"]
            .as_array()
            .map(|all| {
                all.iter()
                    .map(|m| {
                        (
                            m["role"].as_str().unwrap_or_default().to_string(),
                            m["text"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn refusal_receipts(&self, key: Option<&str>) -> Result<usize, String> {
        self.daemon
            .arc_store()
            .map_err(|e| e.to_string())?
            .take_refusal_receipts(&self.session, key, self.daemon.clock().now_ms())
            .map_err(|e| self.daemon.redactor().redact(&e.to_string()))
    }

    fn task_files(&self) -> Result<Vec<String>, String> {
        let dir = self.root.join("tasks");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".md"))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Every diary line, oldest file first (by when each last changed), redacted.
    fn diary_lines(&self) -> Result<Vec<String>, String> {
        let mut entries = DeskRecord::new(&self.root)
            .entries(DeskKind::Diary)
            .map_err(|e| e.to_string())?;
        let changed = |p: &Path| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        entries.sort_by_key(|e| (changed(&e.path), e.name.clone()));
        let redactor = self.daemon.redactor();
        Ok(entries
            .iter()
            .flat_map(|e| e.content.lines())
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| redactor.redact(l))
            .collect())
    }

    fn mcp_line(&self) -> String {
        let friend = match &self.friend {
            Some(FriendBinding {
                id, name: Some(n), ..
            }) => format!("{n} ({id})"),
            Some(f) => f.id.clone(),
            None => "none".into(),
        };
        format!(
            "mcp=ouro-v2 mcp-serve {}\tpid={}\tsession={}\tfriend={friend}\ttrust={}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            self.session,
            self.trust.as_str()
        )
    }

    fn mcp_data(&self) -> Value {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "session": self.session,
            "friend": self.friend.as_ref().map(|f| json!({"id": f.id, "name": f.name})),
            "trust": self.trust,
        })
    }
}

impl V1Driver for V1Link {
    fn http_session(&self) -> Box<dyn V1Driver> {
        // Never use the bearer-like Mcp-Session-Id as a visible conversation name.
        Box::new(Self::new(
            Arc::clone(&self.daemon),
            self.friend.clone(),
            &random_hex(&OsRng, 8),
            self.lane,
            matches!(self.trust_source, TrustSource::Caller).then_some(self.trust),
        ))
    }

    fn converse(&self, message: &str) -> Result<TurnResult, LinkError> {
        {
            let mut position = self.handoff.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*position, Handoff::AwaitingHistory) {
                self.hand_off(&mut position);
            }
        }
        let seq = self.key_seq.fetch_add(1, Ordering::Relaxed);
        let mut body = json!({
            "message": message,
            "lane": self.lane.as_str(),
            "trust": crate::serve::named(self.trust),
            "trust_source": self.trust_source,
            "inbound_key": format!("mcp-v1:{}:{}-{seq}", self.session, self.key_nonce),
            "transport": "mcp",
        });
        if let Some(f) = &self.friend {
            body["friend_id"] = json!(f.id);
            if let Some(name) = &f.name {
                body["sender_name"] = json!(name);
            }
        }
        let v = self.request(&self.reconnect, true, |c| {
            c.post_message(&self.session, &body)
        })?;
        let status = v["status"].as_str().unwrap_or("completed").to_string();
        settled(&status, v["text"].as_str().unwrap_or_default())?;
        if status != "in_progress" {
            // Hand off this reply to MCP. Its connection retains it if the caller
            // cancels or the write fails; don't also replay it from the history.
            self.hand_off(&mut self.handoff.lock().unwrap_or_else(PoisonError::into_inner));
        }
        let mut text = v["text"].as_str().unwrap_or_default().to_string();
        if status == "refused"
            && let Err(error) = self.refusal_receipts(body["inbound_key"].as_str())
        {
            text.push_str(&format!(
                " Could not mark the receipt read: {error}. It may also appear in check_response."
            ));
        }
        Ok(TurnResult {
            status,
            text,
            approval: v.get("approval").filter(|a| !a.is_null()).cloned(),
        })
    }

    fn pending(&self) -> Result<Vec<String>, String> {
        let mut position = self.handoff.lock().unwrap_or_else(PoisonError::into_inner);
        let all = self.messages()?;
        let start = match &*position {
            Handoff::Saved => pending_start(&all, self.cursor().as_ref()),
            Handoff::Unsaved(cursor) => pending_start(&all, Some(cursor)),
            Handoff::AwaitingHistory => all.len(),
        };
        let mut fresh = fresh_replies(&all, start);
        self.mark_seen(&cursor_of(&all))?;
        *position = Handoff::Saved;
        if ouro_arc::bundle_db_path(&self.root).is_file() {
            let count = self.refusal_receipts(None)?;
            fresh.extend(std::iter::repeat_n(
                ouro_daemon::REFUSAL_REPLY.to_string(),
                count,
            ));
        }
        Ok(fresh)
    }

    fn status(&self) -> ReadReply {
        let live = self.request(&[], false, |c| Ok((c.health()?, c.status()?)));
        let (health, status) = match live {
            Ok(pair) => pair,
            Err(e) => {
                // A daemon that answered with an error is up but refusing us (a stale token,
                // say): say so rather than calling it not running.
                let (state, reason) = match e {
                    LinkError::Failed(d) => ("answering-with-errors", d),
                    // It took the connection but sent nothing back in time.
                    LinkError::Unknown(d) => ("not-answering", d),
                    LinkError::DaemonDown(d) => ("not-running", d),
                };
                let text = [
                    format!("agent={}\tdaemon={state}", self.agent),
                    reason.clone(),
                    if state == "not-running" {
                        format!(
                            "fix: start it with `ouro-v2 up --agent {}` (or restart the service that \
                             runs it); until then the conversation tools answer daemon-not-running",
                            ouro_core::ouro_cli::shell_word(&self.agent)
                        )
                    } else {
                        format!(
                            "fix: check `ouro-v2 status --agent {}`; restart this MCP server if \
                             the daemon was replaced",
                            ouro_core::ouro_cli::shell_word(&self.agent)
                        )
                    },
                    self.mcp_line(),
                ]
                .join("\n");
                return ReadReply {
                    text,
                    data: json!({
                        "agent": self.agent,
                        "daemon": {"running": state != "not-running", "state": state, "error": reason},
                        "mcp": self.mcp_data(),
                    }),
                };
            }
        };
        let engine = format!(
            "{} {}",
            health["engine"]["name"].as_str().unwrap_or("ouroboros-v2"),
            health["engine"]["version"].as_str().unwrap_or("?")
        );
        let mut first = format!(
            "agent={}\tdaemon=running\tstatus={}\tengine={engine}\tpid={}\tuptime={}",
            self.agent,
            status["status"].as_str().unwrap_or("unknown"),
            health["pid"],
            human_duration(health["uptime_ms"].as_u64().unwrap_or(0)),
        );
        if health["paused"] == true {
            first.push_str("\tpaused=true");
        }
        let turns = status["active_turns"].as_array().map(Vec::len);
        let work = format!(
            "work: {} turn(s) running, {} approval(s) waiting, {} job(s) running",
            crate::count_or_unknown(&json!(turns)),
            crate::count_or_unknown(&status["pending_approvals"]),
            crate::count_or_unknown(&status["running_jobs"]),
        );
        let senses: Vec<String> = status["senses"]["senses"]
            .as_array()
            .map(|all| {
                all.iter()
                    .filter(|s| s["enabled"] == true)
                    .map(|s| {
                        format!(
                            "{} {}",
                            s["id"].as_str().unwrap_or("?"),
                            s["status"].as_str().unwrap_or("unknown")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut lines = vec![first, work];
        if !senses.is_empty() {
            lines.push(format!("senses: {}", senses.join(", ")));
        }
        if let Some(message) = status["message"].as_str() {
            lines.push(message.to_string());
        }
        lines.push(self.mcp_line());
        ReadReply {
            text: lines.join("\n"),
            data: json!({
                "agent": self.agent,
                "daemon": {
                    "running": true,
                    "pid": health["pid"],
                    "engine": health["engine"],
                    "uptime_ms": health["uptime_ms"],
                    "paused": health["paused"],
                },
                "status": status,
                "mcp": self.mcp_data(),
            }),
        }
    }

    fn catchup(&self, can_preview_reply: &dyn Fn() -> bool) -> Result<ReadReply, String> {
        let sessions =
            crate::memory_cli::saved_sessions(&self.daemon).map_err(|e| e.to_string())?;
        let mut recent: Vec<Value> = sessions
            .into_iter()
            .filter(|s| {
                s["id"]
                    .as_str()
                    .is_none_or(|id| !id.starts_with("mcp:") || id == self.session)
            })
            .take(RECENT_SESSIONS)
            .collect();
        let mut lines = Vec::new();
        if recent.is_empty() {
            lines.push("No recent sessions".to_string());
        } else {
            lines.push(format!("Recent sessions ({}):", recent.len()));
            for s in &mut recent {
                if s["id"] == self.session && s["last_role"] == "assistant" && !can_preview_reply()
                {
                    s["last_message"] = json!("");
                }
                let mut line = format!(
                    "  - {} ({}, {} messages)",
                    s["id"].as_str().unwrap_or("?"),
                    s["updated_at"].as_str().unwrap_or("unknown"),
                    s["message_count"]
                );
                if let (Some(role), Some(last)) =
                    (s["last_role"].as_str(), s["last_message"].as_str())
                    && !last.trim().is_empty()
                {
                    line.push_str(&format!(": {role}: {}", one_line(last, 100)));
                }
                lines.push(line);
            }
        }
        let running = self.request(&[], false, ControlClient::status);
        let background = match &running {
            Ok(status) => {
                let turns: Option<Vec<&str>> = status["active_turns"].as_array().map(|all| {
                    all.iter()
                        .filter_map(|t| t["session_id"].as_str())
                        .collect()
                });
                let jobs = crate::count_or_unknown(&status["running_jobs"]);
                lines.push(match &turns {
                    None => format!("Running now: unknown turns, {jobs} job(s)."),
                    Some(turns) if turns.is_empty() => {
                        format!("Running now: no turns, {jobs} job(s).")
                    }
                    Some(turns) => format!(
                        "Running now: {} turn(s) ({}), {jobs} job(s).",
                        turns.len(),
                        turns.join(", ")
                    ),
                });
                if let Some(line) = crate::partial_line(status) {
                    lines.push(line);
                }
                json!({"daemon": "running", "active_turns": turns,
                    "running_jobs": status["running_jobs"].as_u64()})
            }
            Err(LinkError::DaemonDown(_)) => {
                lines.push(
                    "The daemon is not running, so no background work is running now.".into(),
                );
                json!({"daemon": "not-running"})
            }
            Err(LinkError::Unknown(e) | LinkError::Failed(e)) => {
                lines.push(format!(
                    "The daemon answered with an error, so what is running now is unknown: {e}"
                ));
                json!({"daemon": "answering-with-errors", "error": e})
            }
        };
        Ok(ReadReply {
            text: lines.join("\n"),
            data: json!({"recentSessions": recent, "background": background}),
        })
    }

    fn context(&self) -> Result<ReadReply, String> {
        let diary = self.diary_lines()?;
        let tasks = self.task_files()?;
        let sessions = crate::memory_cli::saved_sessions(&self.daemon)
            .map_err(|e| e.to_string())?
            .len();
        let newest: Vec<String> = diary
            .iter()
            .skip(diary.len().saturating_sub(DIARY_LINES))
            .cloned()
            .collect();
        let mut lines = vec![format!(
            "agent={}\tdiaryLines={}\ttasks={}\tsessions={sessions}",
            self.agent,
            diary.len(),
            tasks.len()
        )];
        if newest.is_empty() {
            lines.push("The diary is empty.".into());
        } else {
            lines.push("Newest diary lines:".into());
            lines.extend(newest.iter().map(|l| format!("  {l}")));
        }
        Ok(ReadReply {
            text: lines.join("\n"),
            data: json!({
                "agent": self.agent,
                "hasDiaryEntries": !diary.is_empty(),
                "factCount": diary.len(),
                "recordSummary": (!newest.is_empty()).then(|| newest.join("\n")),
                "taskCount": tasks.len(),
                "sessionCount": sessions,
            }),
        })
    }

    fn search_facts(&self, query: &str) -> Result<ReadReply, String> {
        let found = self.daemon.search(query);
        let matches = found["matches"].as_array().cloned().unwrap_or_default();
        let mut lines = vec![if matches.is_empty() {
            "No matches found".to_string()
        } else {
            format!("Found {} matches", matches.len())
        }];
        for m in matches.iter().take(SEARCH_LINES) {
            let source = m["source"].as_str().unwrap_or("?");
            let at = m["line"]
                .as_u64()
                .map(|l| format!(":{l}"))
                .unwrap_or_default();
            lines.push(format!(
                "[{source}{at} {}] {}",
                m["date"].as_str().unwrap_or_default(),
                one_line(m["snippet"].as_str().unwrap_or_default(), 240)
            ));
        }
        Ok(ReadReply {
            text: lines.join("\n"),
            data: json!({"query": query, "matches": matches, "truncated": found["truncated"]}),
        })
    }

    fn tasks(&self) -> Result<ReadReply, String> {
        let files = self.task_files()?;
        let active: Vec<&String> = files
            .iter()
            .filter(|f| {
                let l = f.to_lowercase();
                l.contains("doing") && !l.contains("done")
            })
            .collect();
        let shown: Vec<&String> = if active.is_empty() {
            files.iter().collect()
        } else {
            active.clone()
        };
        let tasks: Vec<Value> = shown
            .iter()
            .map(|name| {
                let first = std::fs::read_to_string(self.root.join("tasks").join(name))
                    .ok()
                    .and_then(|t| {
                        t.lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                json!({"name": name, "statusLine": first})
            })
            .collect();
        let text = if tasks.is_empty() {
            format!("No active tasks for {}", self.agent)
        } else {
            let names: Vec<&str> = shown.iter().map(|s| s.as_str()).collect();
            format!("Tasks ({}): {}", names.len(), names.join(", "))
        };
        Ok(ReadReply {
            text,
            data: json!({"tasks": tasks, "activeCount": active.len(), "totalCount": files.len()}),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn bundle(dir: &Path) -> PathBuf {
        let root = dir.join("keeper.ouro");
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::create_dir_all(root.join("friends")).unwrap();
        std::fs::write(
            root.join("agent.json"),
            json!({
                "name": "keeper",
                "outward": {"provider": "synthetic", "model": "synthetic-1"},
                "inner": {"provider": "synthetic", "model": "synthetic-1"},
                "senses": {"cli": {"enabled": true}},
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        std::fs::write(
            root.join("friends/0e2b9e85-aaaa.json"),
            json!({
                "id": "0e2b9e85-aaaa",
                "name": "Ari",
                "trustLevel": "family",
                "externalIds": [{"provider": "local", "externalId": "ari@laptop"}],
            })
            .to_string(),
        )
        .unwrap();
        root
    }

    #[test]
    fn a_friend_is_found_by_id_name_or_local_handle_and_kept_when_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        for raw in ["0e2b9e85-aaaa", "ari", "ARI", "local-ari", "ari@laptop"] {
            let f = resolve_friend(&root, raw);
            assert_eq!(f.id, "0e2b9e85-aaaa", "{raw}");
            assert_eq!(f.name.as_deref(), Some("Ari"));
            assert_eq!(f.trust, Some(Trust::Family));
        }
        let unknown = resolve_friend(&root, "f-999");
        assert_eq!(
            unknown,
            FriendBinding {
                id: "f-999".into(),
                name: None,
                trust: Some(Trust::Stranger)
            }
        );
    }

    #[test]
    fn a_resent_turn_the_daemon_already_handled_is_not_taken_as_the_reply() {
        assert!(settled("completed", "hi").is_ok());
        assert!(settled("in_progress", "").is_ok());
        match settled(
            "duplicate",
            "already handled; the model was not called again",
        ) {
            Err(LinkError::Unknown(d)) => assert!(d.contains("check_response"), "{d}"),
            other => panic!("{other:?}"),
        }
        match settled("abandoned", "gave up after 3 attempts") {
            Err(LinkError::Failed(d)) => assert!(d.contains("gave up after 3 attempts"), "{d}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_client_timeout_surfaces_the_late_reply_on_its_next_unrelated_call() {
        late_reply("get_task", "The blue room is free.");
    }

    #[test]
    fn catchup_leaves_the_late_answer_for_check_response() {
        late_reply("catchup", "The blue room is free.");
        late_reply(
            "catchup",
            &format!("The blue room is free. {}", "Details. ".repeat(20)),
        );
    }

    fn late_reply(first_tool: &str, answer: &str) {
        use ouro_core::{ModelEvent, StopReason};
        use ouro_daemon::{ControlConfig, ControlServer};
        use ouro_mcp::{
            Client, DefaultHandler, HttpTransport, HttpTransportOptions, McpError, Transport,
        };
        use ouro_mind::testing::ScriptedModel;
        use std::sync::mpsc;

        // The client sends cancellation asynchronously. Observe the completed POSTs so
        // the test never races either the cancellation or the late turn's completion.
        struct Observed(HttpTransport, mpsc::Sender<String>);
        impl Transport for Observed {
            fn send(&self, msg: &Value) -> ouro_mcp::error::Result<()> {
                self.0.send(msg)?;
                if msg["method"] == "notifications/cancelled"
                    || msg["params"]["name"] == "send_message"
                {
                    self.1
                        .send(msg["method"].as_str().unwrap().to_owned())
                        .unwrap();
                }
                Ok(())
            }
            fn take_inbound(&self) -> Option<mpsc::Receiver<Value>> {
                self.0.take_inbound()
            }
            fn set_protocol_version(&self, version: &str) {
                self.0.set_protocol_version(version);
            }
            fn close(&self) {
                self.0.close();
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let (started, running) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let delayed = answer.to_owned();
        let model = Arc::new(ScriptedModel::new(Box::new(move |_, step| {
            let answer = if step == 0 {
                started.send(()).unwrap();
                wait.lock().unwrap().recv_timeout(READ_TIMEOUT).unwrap();
                delayed.as_str()
            } else {
                "The green room is booked."
            };
            Ok(vec![
                ModelEvent::TextDelta(answer.into()),
                ModelEvent::Stop(StopReason::EndTurn),
            ])
        })));
        let control = ControlServer::start(
            daemon.clone(),
            model.clone(),
            None,
            ControlConfig::default(),
        )
        .unwrap();
        let lane = LaneName::Outward;
        let driver = crate::serve::make_live_mcp_driver(
            daemon.clone(),
            ouro_daemon::read_descriptor(&root).unwrap(),
            control.client(),
            lane,
            Trust::Own,
        );
        let link = V1Link::new(daemon, None, "test", lane, None);
        let http =
            crate::serve::serve_mcp_http("127.0.0.1:0", driver, link, "keeper", None).unwrap();
        let transport = || {
            HttpTransport::new(
                &http.url(),
                HttpTransportOptions {
                    listen: false,
                    read_timeout: READ_TIMEOUT,
                    ..Default::default()
                },
            )
        };
        let connect = |t: Box<dyn Transport>| {
            Client::connect(t, Arc::new(DefaultHandler), Default::default()).unwrap()
        };
        let (tx, rx) = mpsc::channel();
        let a = connect(Box::new(Observed(transport(), tx)));
        let b = connect(Box::new(transport()));
        let call = |client: &Client, name: &str| {
            let result = client.call_tool(name, json!({})).unwrap();
            assert!(!result.is_error);
            result
        };
        let messages = |client: &Client| {
            call(client, "check_response").structured_content.unwrap()["messages"].clone()
        };
        let err = a
            .call_tool_keyed(
                "send_message",
                json!({"message":"Is the blue room free?"}),
                None,
                None,
                Some(Duration::from_millis(500)),
            )
            .unwrap_err();
        assert!(matches!(err, McpError::Timeout { .. }), "{err}");
        running.recv_timeout(READ_TIMEOUT).unwrap();
        assert_eq!(
            rx.recv_timeout(READ_TIMEOUT).unwrap(),
            "notifications/cancelled"
        );
        eprintln!("A send_message: {err}");
        release.send(()).unwrap();
        assert_eq!(rx.recv_timeout(READ_TIMEOUT).unwrap(), "tools/call");

        let clean = call(&b, "get_task");
        eprintln!("B get_task: {clean:?}");
        assert_eq!(clean.content.len(), 1);
        let other = messages(&b);
        eprintln!("B check_response: {other}");
        assert_eq!(other, json!([]));
        let recent = call(&b, "catchup");
        eprintln!("B catchup: {}", recent.text());
        assert!(!recent.text().contains("blue room"));
        assert_eq!(
            recent.structured_content.unwrap()["recentSessions"],
            json!([])
        );
        let next = call(&a, first_tool);
        eprintln!("A {first_tool}: {next:?}");
        assert!(next.text().contains("check_response"));
        if first_tool == "get_task" {
            assert_eq!(next.structured_content, clean.structured_content);
            assert_eq!(next.content[0], clean.content[0]);
        }
        let catchup = call(&a, "catchup");
        eprintln!("A catchup after notice: {catchup:?}");
        assert!(!catchup.text().contains("check_response"));
        assert_eq!(call(&a, "get_task").content, clean.content);
        for result in [&next, &catchup] {
            assert!(!result.text().contains("blue room"), "{}", result.text());
            let data = result.structured_content.as_ref().unwrap();
            assert!(!data.to_string().contains("blue room"), "{data}");
        }
        let summary = &catchup.structured_content.unwrap()["recentSessions"][0];
        assert_eq!(summary["message_count"], 2);
        assert!(summary["id"].is_string());
        let collect = || {
            let late = call(&a, "check_response");
            eprintln!("A check_response: {late:?}");
            assert_eq!(late.text(), answer);
            assert_eq!(
                late.structured_content.unwrap()["messages"],
                json!([answer])
            );
            let again = messages(&a);
            eprintln!("A check_response: {again}");
            assert_eq!(again, json!([]));
        };
        if first_tool == "catchup" {
            collect();
        }
        let normal = a
            .call_tool(
                "send_message",
                json!({"message":"What about the green room?"}),
            )
            .unwrap();
        eprintln!("A send_message: {normal:?}");
        assert_eq!(normal.text(), "The green room is booked.");
        let preview = call(&a, "catchup");
        eprintln!("A catchup after normal send: {}", preview.text());
        assert!(preview.text().contains("The green room is booked."));
        assert_eq!(
            preview.structured_content.unwrap()["recentSessions"][0]["last_message"],
            normal.text()
        );
        if first_tool == "get_task" {
            // The newer answer has a preview even with the older answer still waiting.
            collect();
        }
        assert_eq!(call(&a, "get_task").content, clean.content);
        assert_eq!(messages(&a), json!([]));
        assert_eq!(model.call_count(), 2);
        let session = |client: &Client| {
            call(client, "status").structured_content.unwrap()["mcp"]["session"].clone()
        };
        assert_ne!(session(&a), session(&b));
    }

    #[test]
    fn a_cursor_write_failure_does_not_replay_the_handed_off_turn() {
        use ouro_daemon::{SyntheticModel, TurnRequest};
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let mut link = V1Link::new(daemon.clone(), None, "cursor", LaneName::Outward, None);
        let run = |message| {
            daemon
                .run_turn(
                    &TurnRequest::new("mcp:local:cursor", message),
                    &SyntheticModel,
                )
                .unwrap()
                .text
        };
        let handed_off = run("first");
        link.root = root.join("agent.json"); // Not a directory: the cursor can't be written.
        link.hand_off(&mut link.handoff.lock().unwrap());
        link.root = root;
        let later = run("second");
        assert_ne!(handed_off, later);
        assert_eq!(link.pending().unwrap(), [later]);
        assert!(link.pending().unwrap().is_empty());
    }

    #[test]
    fn check_response_returns_a_detached_refusal_once_without_its_private_reason() {
        use ouro_core::ModelError;
        use ouro_daemon::{ControlConfig, ControlServer};
        use ouro_mind::testing::ScriptedModel;
        let dir = tempfile::tempdir().unwrap();
        let daemon = Arc::new(Daemon::open(bundle(dir.path())).unwrap());
        daemon.set_paused(true).unwrap();
        let model = Arc::new(ScriptedModel::failing(ModelError::Refused(
            "private-category".into(),
        )));
        let server = ControlServer::start(
            daemon.clone(),
            model.clone(),
            None,
            ControlConfig::default(),
        )
        .unwrap();
        let link = V1Link::new(daemon.clone(), None, "offline", LaneName::Outward, None);
        let body = json!({"session":link.session(),"transport":"mcp","inbound_key":"lost","message":"test","unattended":true});
        let stream = server.client().stream_turn(&body).unwrap();
        drop(stream);
        let end = std::time::Instant::now() + READ_TIMEOUT;
        let pending = loop {
            let replies = link.pending().unwrap();
            if !replies.is_empty() {
                break replies;
            }
            assert!(
                std::time::Instant::now() < end,
                "the lost reply never appeared"
            );
            std::thread::yield_now();
        };
        assert_eq!(pending.len(), 1);
        assert!(pending[0].contains("refused") && !pending[0].contains("private-category"));
        assert!(link.pending().unwrap().is_empty());
        let duplicate = server.client().post_message(link.session(), &body).unwrap();
        assert_eq!(duplicate["status"], "refused");
        assert_eq!(duplicate["delivered"], json!([]));
        assert!(link.pending().unwrap().is_empty());
        assert_eq!(model.call_count(), 1);
        assert_eq!(
            daemon
                .arc_store()
                .unwrap()
                .list_scheduled_tasks()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn check_response_skips_replies_the_agent_kept_silent() {
        let m = |r: &str, t: &str| (r.to_string(), t.to_string());
        let all = vec![
            m("user", "thanks"),
            m("assistant", "NO_REPLY"),
            m("assistant", "no_reply."),
            m("assistant", " "),
            m("user", "ship?"),
            m("assistant", "shipped"),
        ];
        assert_eq!(fresh_replies(&all, 0), vec!["shipped".to_string()]);
        assert!(fresh_replies(&all, 2).len() == 1);
    }

    #[test]
    fn the_check_response_cursor_survives_a_trimmed_history() {
        let m = |r: &str, t: &str| (r.to_string(), t.to_string());
        let all = vec![
            m("user", "a"),
            m("assistant", "b"),
            m("user", "c"),
            m("assistant", "d"),
        ];
        assert_eq!(pending_start(&all, None), 3);
        assert_eq!(pending_start(&all, Some(&cursor_of(&all[..2]))), 2);
        assert_eq!(pending_start(&all, Some(&cursor_of(&all))), 4);
        // Trimming rewrote the history: the saved place is gone, so start after the last
        // message the agent was sent.
        let compacted = vec![m("system", "summary"), m("user", "c"), m("assistant", "d")];
        assert_eq!(pending_start(&compacted, Some(&cursor_of(&all))), 2);
        assert_eq!(pending_start(&compacted, Some(&cursor_of(&all[..2]))), 2);
    }

    #[test]
    fn status_tells_a_daemon_that_answers_with_errors_from_one_that_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        ouro_daemon::write_descriptor(
            &root,
            &DaemonDescriptor {
                pid: 1,
                addr,
                token: "stale".into(),
                agent: "keeper".into(),
                started_at_ms: 1,
                #[cfg(unix)]
                process_start_token: None,
                #[cfg(windows)]
                windows_process: None,
                sense_socket: None,
                sense_socket_id: None,
            },
        )
        .unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let link = V1Link::new(daemon, None, "k", LaneName::Outward, None);
        let status = link.status();
        assert!(
            status
                .text
                .starts_with("agent=keeper\tdaemon=answering-with-errors\n"),
            "{}",
            status.text
        );
        assert!(!status.text.contains("ouro-v2 up"), "{}", status.text);
        let catchup = link.catchup(&|| true).unwrap();
        assert!(
            catchup.text.contains("The daemon answered with an error"),
            "{}",
            catchup.text
        );
    }

    fn partial_status_fixture<T>(read: impl FnOnce(&V1Link, &str) -> T) -> T {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        ouro_daemon::write_descriptor(
            &root,
            &DaemonDescriptor {
                pid: 1,
                addr: addr.clone(),
                token: "t".into(),
                agent: "keeper".into(),
                started_at_ms: 1,
                #[cfg(unix)]
                process_start_token: None,
                #[cfg(windows)]
                windows_process: None,
                sense_socket: None,
                sense_socket_id: None,
            },
        )
        .unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let link = V1Link::new(daemon, None, "k", LaneName::Outward, None);
        let finished = Arc::new(AtomicBool::new(false));
        let server = std::thread::spawn({
            let finished = finished.clone();
            move || {
                use std::io::{Read, Write};
                let body = json!({"ok": true, "status": "partial", "running_jobs": null,
                    "state": {"read_error": "too slow", "unread": ["running_jobs"]}})
                .to_string();
                while !finished.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(Duration::from_secs(1)))
                                .unwrap();
                            let mut buf = [0u8; 4096];
                            if stream.read(&mut buf).unwrap() == 0 {
                                continue;
                            }
                            write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .unwrap();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("synthetic status server: {error}"),
                    }
                }
            }
        });
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&link, &addr)));
        finished.store(true, Ordering::SeqCst);
        let joined = server.join();
        match reply {
            Ok(out) => {
                joined.unwrap();
                out
            }
            Err(error) => {
                if let Err(worker_error) = joined {
                    eprintln!("synthetic v1 status worker also panicked: {worker_error:?}");
                }
                std::panic::resume_unwind(error)
            }
        }
    }

    #[test]
    fn a_v1_partial_status_listener_closes_when_its_call_unwinds() {
        let at = std::cell::RefCell::new(None);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            partial_status_fixture(|_, addr| {
                *at.borrow_mut() = Some(addr.parse().unwrap());
                panic!("synthetic v1 partial-status caller panic");
            })
        }))
        .unwrap_err();
        assert_eq!(
            failed.downcast_ref::<&str>(),
            Some(&"synthetic v1 partial-status caller panic")
        );
        assert!(
            std::net::TcpStream::connect_timeout(
                at.borrow().as_ref().unwrap(),
                Duration::from_secs(1)
            )
            .is_err(),
            "synthetic v1 partial-status listener survived unwinding"
        );
    }

    #[test]
    fn status_that_was_only_partly_read_gives_no_zero_nobody_counted() {
        let (status, catchup) =
            partial_status_fixture(|link, _| (link.status().text, link.catchup(&|| true)));
        assert!(
            status.contains(
                "unknown turn(s) running, unknown approval(s) waiting, unknown job(s) running"
            ),
            "{status}"
        );
        let catchup = catchup.unwrap();
        assert!(
            catchup.text.contains("unknown turns, unknown job(s)"),
            "{}",
            catchup.text
        );
        assert!(catchup.text.contains("too slow"), "{}", catchup.text);
    }

    #[test]
    fn the_friend_sets_trust_unless_trust_is_given_and_names_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let ari = resolve_friend(&root, "ari");
        let link = V1Link::new(
            Arc::clone(&daemon),
            Some(ari.clone()),
            "k1",
            LaneName::Outward,
            None,
        );
        assert_eq!(link.trust, Trust::Family);
        assert_eq!(link.session(), "mcp:0e2b9e85-aaaa:k1");
        let link = V1Link::new(
            Arc::clone(&daemon),
            Some(ari),
            "k1",
            LaneName::Outward,
            Some(Trust::Acquaintance),
        );
        assert_eq!(link.trust, Trust::Acquaintance);
        for id in ["ari", "nobody"] {
            let link = V1Link::new(
                Arc::clone(&daemon),
                Some(resolve_friend(&root, id)),
                "k2",
                LaneName::Outward,
                Some(Trust::Own),
            );
            assert_eq!(link.trust, Trust::Friend, "{id} is not the agent");
        }
        let link = V1Link::new(daemon, None, "k2", LaneName::Outward, None);
        assert_eq!((link.trust, link.session()), (Trust::Own, "mcp:local:k2"));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_key_comes_from_an_ancestor_claude_session_or_is_random() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join(".claude").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let parent = ancestors()[0];
        std::fs::write(
            sessions.join(format!("{parent}.json")),
            json!({"sessionId": "claude-session-1"}).to_string(),
        )
        .unwrap();
        assert_eq!(session_key(Some(dir.path())), "claude-session-1");
        let empty = tempfile::tempdir().unwrap();
        let a = session_key(Some(empty.path()));
        assert_eq!(a.len(), 16);
        assert_ne!(a, session_key(None));
    }

    #[test]
    fn without_a_daemon_turns_say_the_daemon_is_down_and_status_says_so_truthfully() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let link = V1Link::new(daemon, None, "k", LaneName::Outward, None)
            .with_reconnect_delays(vec![Duration::from_millis(1)]);
        match link.converse("hi") {
            Err(LinkError::DaemonDown(d)) => assert!(d.contains("no state/daemon.json"), "{d}"),
            other => panic!("{other:?}"),
        }
        // Binding port zero assigns a different port, so no listener can take this address.
        let addr = "127.0.0.1:0";
        ouro_daemon::write_descriptor(
            &root,
            &DaemonDescriptor {
                pid: 1,
                addr: addr.into(),
                token: "t".into(),
                agent: "keeper".into(),
                started_at_ms: 1,
                #[cfg(unix)]
                process_start_token: None,
                #[cfg(windows)]
                windows_process: None,
                sense_socket: None,
                sense_socket_id: None,
            },
        )
        .unwrap();
        match link.converse("hi") {
            Err(LinkError::DaemonDown(d)) => assert!(d.contains(addr), "{d}"),
            other => panic!("{other:?}"),
        }
        let status = link.status();
        assert!(
            status
                .text
                .starts_with("agent=keeper\tdaemon=not-running\n"),
            "{}",
            status.text
        );
        assert!(status.text.contains("ouro-v2 up --agent keeper"));
        assert_eq!(status.data["daemon"]["running"], false);

        // A stopping daemon did nothing with the message, so it is sent again until one takes it.
        let stopping =
            "HTTP 503: the daemon is stopping; wait for it to finish before trying again";
        let asked = std::cell::Cell::new(0);
        let ask = |_: &ControlClient| {
            asked.set(asked.get() + 1);
            if asked.get() < 3 {
                Err(stopping.to_string())
            } else {
                Ok("taken")
            }
        };
        let soon = [Duration::from_millis(1); 2];
        assert_eq!(link.request(&soon, true, ask), Ok("taken"));
        asked.set(0);
        assert_eq!(
            link.request(&soon[..1], true, ask),
            Err(LinkError::Failed(stopping.into()))
        );

        // A peer that reset the connection while we read the reply may have acted on the turn.
        let reset = "Error encountered in the status line: Connection reset by peer (os error 54)";
        assert_eq!(
            link.request::<()>(&[], true, |_| Err(reset.into())),
            Err(LinkError::Unknown(reset.into()))
        );
    }

    #[test]
    fn read_tools_answer_from_the_bundle_without_a_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path());
        let diary = root.join("desk/_record/diary");
        std::fs::create_dir_all(&diary).unwrap();
        let many: String = (1..=12).map(|i| format!("line {i}\n\n")).collect();
        std::fs::write(diary.join("days.md"), many).unwrap();
        std::fs::create_dir_all(root.join("tasks")).unwrap();
        std::fs::write(
            root.join("tasks/2026-12-01-doing-launch.md"),
            "\n# Launch\n",
        )
        .unwrap();
        std::fs::write(root.join("tasks/2026-11-01-planning-old.md"), "# Old").unwrap();
        std::fs::write(root.join("tasks/notes.txt"), "not a task").unwrap();
        let daemon = Arc::new(Daemon::open(&root).unwrap());
        let link = V1Link::new(daemon, None, "k", LaneName::Outward, None);

        let ctx = link.context().unwrap();
        assert!(
            ctx.text
                .starts_with("agent=keeper\tdiaryLines=12\ttasks=2\tsessions=0"),
            "{}",
            ctx.text
        );
        assert!(ctx.text.contains("  line 3\n") && !ctx.text.contains("line 2\n"));
        assert_eq!(ctx.data["factCount"], 12);
        assert!(
            ctx.data["recordSummary"]
                .as_str()
                .unwrap()
                .ends_with("line 12")
        );

        let tasks = link.tasks().unwrap();
        assert_eq!(tasks.text, "Tasks (1): 2026-12-01-doing-launch.md");
        assert_eq!(tasks.data["tasks"][0]["statusLine"], "# Launch");
        assert_eq!(tasks.data["totalCount"], 2);

        let found = link.search_facts("line 1").unwrap();
        assert!(found.text.starts_with("Found 4 matches"), "{}", found.text);
        assert!(
            found.text.contains("[desk/diary/days.md:1 20"),
            "{}",
            found.text
        );
        assert_eq!(
            link.search_facts("nowhere").unwrap().text,
            "No matches found"
        );

        let catchup = link.catchup(&|| true).unwrap();
        assert!(
            catchup.text.starts_with("No recent sessions"),
            "{}",
            catchup.text
        );
        assert!(catchup.text.contains("daemon is not running"));
        assert_eq!(link.pending().unwrap(), Vec::<String>::new());
    }
}
