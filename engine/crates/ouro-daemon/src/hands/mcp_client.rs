//! Runtime MCP client wiring `agent.json`'s `mcpServers` entries into the daemon toolset.
//!
//! Features:
//! - JSON-RPC 2.0 over stdio (`initialize` -> `notifications/initialized` -> `tools/list` ->
//!   `tools/call`) via `ouro_mcp::StdioTransport` + `ouro_mcp::Client` (plus HTTP support when an
//!   entry declares `url`).
//! - Bundle edits retire only changed or removed configurations. A turn keeps the routes it
//!   saw, never a lease on a process: only calls already using a connection keep it alive.
//! - The first turn starts servers in parallel. Each has one deadline from credential lookup
//!   through discovery and startup retries. Other turns use the tools already connected. A
//!   server that never started is tried again by the first turn after a wait that doubles with
//!   each failure (1 minute up to 30 by default), and the end of a crashed start's stderr is kept
//!   in the bundle's `state/mcp/<server>.stderr`, never quoted in status or logs.
//! - Restarts a server that stopped: a call to one of its tools that finds its stdio process
//!   exited, its connection closed or its HTTP endpoint unreachable reaps what is left, starts
//!   the server again and handshakes, under a [`RestartPolicy`] (by default at most 3 restarts a
//!   minute, 2 seconds apart) so a broken server never becomes a loop of spawns. A call the
//!   server died during runs again only when its tool is read-only or idempotent; otherwise the
//!   error says what happened and that the server is back.
//! - A server that comes back may list its tools differently, so a call is checked against the
//!   tool list of the connection it is sent on, read with that connection. Ouro sends nothing
//!   for a tool the server no longer offers, for arguments that don't fit the tool's input
//!   schema there (recursively checking types, `enum`, `const`, `required`, `properties`,
//!   `additionalProperties`, array `items`/`minItems`/`maxItems`, `allOf`/`anyOf`/`oneOf`, and
//!   local `$ref` up to a safe depth cap), or for a tool that now needs approval the call doesn't
//!   have, and runs a call again only when the tool was and still is marked read-only or
//!   idempotent. The error says what changed and what to do next.
//! - Keeps a call that must not happen twice (it buys, takes a number of its own, or is destructive
//!   and not idempotent) from being repeated blind ([`unanswered`]): every try carries the same
//!   number, and the next try after one that never answered first shows what is there.
//! - `status_snapshot()` and `diagnostics()` check each stdio process as they read, so status
//!   never calls an exited server connected, and report `restarts`, `last_error`, the process id
//!   and the end of a stopped server's stderr.
//! - Resolves `vault:<item>/<field>` (required) and `vault?:<item>/<field>` (optional, omitted if
//!   missing) env/header values via [`CredentialManager`], registering every resolved secret with
//!   [`SecretRedactor`].
//! - Namespaces discovered tools as `mcp__<server>__<tool>` with `Trust::Own` minimum policy
//!   gating, `SecretRedactor` output scrubbing, and clean child-process teardown on `Drop`.

use super::unanswered::{self, Book, New, Overtaken, Reader, Unanswered};
use crate::ENGINE_VERSION;
use crate::credentials::CredentialManager;
use crate::friends_living::FRIENDS_SERVER;
use crate::hands::desk::is_browser;
use crate::heart::asks::made_in;
use ouro_arc::ArcStore;
use ouro_core::exec::Answering;
use ouro_core::outside::Words;
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::{Level, NullSink, TelemetryEvent, TelemetrySink};
use ouro_core::{
    CancelToken, Clock, Effect, FamilyRequirement, SystemClock, ToolCall, ToolContext,
    ToolDescriptor, ToolExecutor, ToolOutcome, Trust,
};
use ouro_mcp::{
    Client, ClientHandler, ClientOptions, DefaultHandler, HttpTransport, HttpTransportOptions,
    McpError, SESSION_ENDED, StdioTransport, Tool, ToolResult, Transport,
};
use semver::Version;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak, mpsc};
use std::time::{Duration, Instant};

mod updates;
pub use updates::set_updates;

/// What a server needs done each time it is about to start, or why that failed.
pub type BeforeStart = Arc<dyn Fn(&McpServerEntry) -> Result<(), String> + Send + Sync>;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MCP_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_TOOL_NAME: usize = 64;
/// How long to wait for a stopped server's stderr to end before reading it. The wait ends as
/// soon as it does, which is at once for a process that has exited, unless a process it
/// started still holds the stream open.
const STDERR_GRACE: Duration = Duration::from_secs(1);
/// How long a step waits for the changed tool list of a running server before it offers the model
/// the list Ouro has. slugger-mini-ouroboros-5437-r78476 chose a second for #5378 on 2026-12-30,
/// unmeasured: a server answers in milliseconds unless it is busy, and a call is checked again
/// before it is sent, so waiting longer buys nothing.
const CHANGED_LIST_WAIT: Duration = Duration::from_secs(1);
/// How much of a stopped server's stderr is kept: its last lines, up to this many bytes.
const MAX_STDERR_EXCERPT: usize = 1024;

fn resolve_stdio_cwd(
    bundle_root: &Path,
    cwd: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(path) = cwd else {
        return Ok(bundle_root.to_path_buf());
    };
    if let Some(raw) = path.to_str()
        && raw.trim_start().starts_with('~')
    {
        let expanded = ouro_mind::expand_tilde(raw, home).ok_or_else(|| {
            format!("cannot expand `cwd` `{raw}` (expected `~/...`, relative, or absolute path)")
        })?;
        return if expanded.is_absolute() {
            Ok(expanded)
        } else {
            Ok(bundle_root.join(expanded))
        };
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(bundle_root.join(path))
    }
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Namespaces an MCP tool as `mcp__<server>__<tool>`, sanitized to `[A-Za-z0-9_-]` and capped
/// at 64 characters with a deterministic SHA-256 suffix on truncation.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let full = format!("mcp__{}__{}", sanitize_ident(server), sanitize_ident(tool));
    if full.len() <= MAX_TOOL_NAME {
        return full;
    }
    let digest = Sha256::digest(format!("{server}\0{tool}").as_bytes());
    let suffix: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("{}_{suffix}", &full[..MAX_TOOL_NAME - 9])
}

/// Whether a tool called `exposed` can be one of `server`'s, going by [`exposed_name`]. Two servers
/// can both match when one's name begins with the other's and two underscores.
pub(crate) fn names_server(exposed: &str, server: &str) -> bool {
    let prefix = exposed_name(server, "");
    exposed.starts_with(&prefix[..prefix.len().min(MAX_TOOL_NAME - 9)])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpEntryTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerEntry {
    pub name: String,
    pub transport: McpEntryTransport,
    pub require_approval: bool,
    /// `"sampling": true`: the server may ask the agent's own model to think for it
    /// (`sampling/createMessage`), answered by the sampler the daemon installs. Off by default.
    pub sampling: bool,
}

/// Classifies an MCP tool's `(Effect, confirm)` pair from its MCP annotations and per-server
/// `requireApproval` setting:
/// - `readOnlyHint == true` -> `(Effect::Read, false)` (`McpClientTools::execute` still enforces
///   `Trust::Own` minimum).
/// - `destructiveHint == true` (and `readOnlyHint != true`) -> `(Effect::Consequential, require_approval)`
///   so the agent and its Family can use configured MCP servers (such as Playwright browser tools) without
///   approval spam by default (matching `shell`), while servers configured with
///   `"requireApproval": true` still suspend for digest-bound human approval.
/// - Otherwise (unannotated or `destructiveHint == false`) -> `(Effect::Write, false)` (allowed
///   for the agent and its Family without approval, denied to every guest).
pub fn classify_tool_effect(tool: &Tool, require_approval: bool) -> (Effect, bool) {
    if tool.read_only_hint() {
        (Effect::Read, false)
    } else if tool.destructive_hint() {
        (Effect::Consequential, require_approval)
    } else {
        (Effect::Write, false)
    }
}

/// When Ouro restarts an MCP server that stopped: at most `max_restarts` times in any `window`,
/// each at least `backoff` after the one before. A server that keeps failing stays down until
/// its oldest restart leaves the window, so a broken server can't become a loop of process
/// spawns. A server that never started is tried again by the first turn after `boot_retry`,
/// the wait doubling after each failed try up to `boot_retry_max`, so one fixed while the
/// daemon runs (a package published, a network back) comes up without a restart.
/// `max_restarts: 0` turns automatic restarts off, those tries included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    pub backoff: Duration,
    pub max_restarts: u32,
    pub window: Duration,
    pub boot_retry: Duration,
    pub boot_retry_max: Duration,
}

impl Default for RestartPolicy {
    /// Up to 3 restarts a minute, at least 2 seconds apart. A server that never started is
    /// tried again after a minute, then 2, 4 and so on, at most every 30 minutes.
    fn default() -> Self {
        Self {
            backoff: Duration::from_secs(2),
            max_restarts: 3,
            window: Duration::from_secs(60),
            boot_retry: Duration::from_secs(60),
            boot_retry_max: Duration::from_secs(30 * 60), // 30 min: Copilot 2026-12-22, two tries an hour for a server that stays broken (friends outage on the mini); guess, not measured
        }
    }
}

impl RestartPolicy {
    /// How long to wait before trying again a server whose start has now failed `failures`
    /// times in a row, or `None` when automatic restarts are off.
    fn boot_retry_after(&self, failures: u32) -> Option<Duration> {
        if self.max_restarts == 0 {
            return None;
        }
        let doublings = failures.saturating_sub(1).min(16);
        Some(
            self.boot_retry
                .saturating_mul(1 << doublings)
                .min(self.boot_retry_max),
        )
    }
}

/// Whether a server may be restarted now, under its [`RestartPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Go,
    /// Allowed once this much more time has passed since the last restart.
    Wait(Duration),
    /// The window's restarts are used up; one is allowed again after this long.
    Capped(Duration),
    /// The policy allows no restarts.
    Off,
}

/// `recent` holds the times of past restarts, oldest first.
fn restart_gate(recent: &VecDeque<Instant>, now: Instant, policy: &RestartPolicy) -> Gate {
    if policy.max_restarts == 0 {
        return Gate::Off;
    }
    let in_window: Vec<Instant> = recent
        .iter()
        .copied()
        .filter(|t| now.saturating_duration_since(*t) < policy.window)
        .collect();
    let max = policy.max_restarts as usize;
    if in_window.len() >= max {
        // Allowed again once enough of them leave the window to bring the count under `max`.
        let pivot = in_window.get(in_window.len() - max).copied().unwrap_or(now);
        return Gate::Capped(
            policy
                .window
                .saturating_sub(now.saturating_duration_since(pivot)),
        );
    }
    match in_window.last() {
        Some(last) if now.saturating_duration_since(*last) < policy.backoff => {
            Gate::Wait(policy.backoff - now.saturating_duration_since(*last))
        }
        _ => Gate::Go,
    }
}

/// A duration for people: whole seconds rounded up, or milliseconds under a second.
fn human_duration(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis().max(1))
    } else {
        format!("{}s", d.as_secs() + u64::from(d.subsec_nanos() > 0))
    }
}

/// The end of a server's stderr: its last lines, at most [`MAX_STDERR_EXCERPT`] bytes, or
/// `None` when it wrote nothing.
fn stderr_excerpt(tail: &str) -> Option<String> {
    let tail = tail.trim();
    if tail.is_empty() {
        return None;
    }
    if tail.len() <= MAX_STDERR_EXCERPT {
        return Some(tail.to_string());
    }
    let mut cut = tail.len() - MAX_STDERR_EXCERPT;
    while !tail.is_char_boundary(cut) {
        cut += 1;
    }
    let rest = &tail[cut..];
    // Start at a whole line when the excerpt holds more than one.
    let rest = rest.split_once('\n').map_or(rest, |(_, whole)| whole);
    Some(rest.trim().to_string())
}

enum ServerState {
    /// Not started: servers start on first use.
    Pending,
    Starting(Arc<Startup>),
    Connected {
        client: Arc<Client>,
        /// A stdio server's transport, kept to read its process id, exit status and stderr.
        stdio: Option<Arc<StdioTransport>>,
    },
    /// Not running: it stopped, or it could not be started. `last_error` says why.
    Down,
}

/// What `status_snapshot` calls a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// Not started yet.
    Configured,
    Starting,
    Connected,
    /// Stopped; the next call to one of its tools restarts it.
    Down,
    /// Won't be restarted by a call now: it never started (so it has no tools to call), its
    /// restarts are used up for the window, or automatic restarts are off.
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Configured => "configured",
            Status::Starting => "starting",
            Status::Connected => "connected",
            Status::Down => "down",
            Status::Failed => "failed",
        }
    }
}

/// A server as it is right now.
struct ServerView {
    status: Status,
    /// Why it isn't connected.
    error: Option<String>,
    /// The latest failure, current or past.
    last_error: Option<String>,
    /// The end of its stderr, when it isn't connected.
    stderr: Option<String>,
    pid: Option<u32>,
    /// Whether a call could restart it now; only for a server that has run.
    gate: Option<Gate>,
    /// For a server that never started: how long until a turn tries it again, zero once due.
    retry_after: Option<Duration>,
}

/// The identity of one configuration, not its position or name. A route keeps this identity
/// across a reconnect and an update of the server, but never across a removal and re-addition,
/// even with identical settings.
struct Server {
    entry: McpServerEntry,
    /// What a pending approval remembers of its server. A digest of the settings, so an approval
    /// outlives a daemon restart but not an edit, and the settings themselves are never saved.
    /// An updater-owned swap keeps it; an explicit version replacement does not.
    binding: String,
    /// Held while checking and restarting the server, so calls that find it down at the same
    /// moment restart it once. An update of the server keeps it, and with it the identity.
    restart: Arc<Mutex<()>>,
}

impl Server {
    fn is(&self, other: &Server) -> bool {
        Arc::ptr_eq(&self.restart, &other.restart)
    }
}

struct ServerSlot {
    server: Arc<Server>,
    package: Option<updates::Package>,
    state: ServerState,
    startup_notes: Vec<String>,
    /// Tools from the server's last good connection. They stay listed while it is down: calling
    /// one is what restarts it, and the model's tool list doesn't change under it.
    tools: Vec<Tool>,
    /// The connection's [`Client::tools_generation`] that `tools` is current for.
    tools_generation: u64,
    /// The last generation asked for on behalf of the model's tool list, so a server that can't
    /// answer holds up one step per change, not every step.
    tools_tried: u64,
    /// How often `tools` was replaced: whoever reads the list meanwhile can't tell which is newer.
    lists_kept: u64,
    /// Restarts since the daemon started, failed ones included.
    restarts: u32,
    /// When the restarts inside the policy window happened, oldest first.
    recent_restarts: VecDeque<Instant>,
    /// The last failure: an exit, a dropped connection or a failed start. While the server is
    /// down, this is why.
    last_error: Option<String>,
    /// The end of what the server wrote to stderr before that failure.
    last_stderr: Option<String>,
    /// An uninterruptible credential backend can outlive its deadline. Never queue another
    /// worker behind one that is still stuck.
    previous_start: Weak<Startup>,
    /// Failed starts in a row of a server that has never started.
    boot_failures: u32,
    /// When a turn may try that server again; `None` with restarts off.
    boot_retry_at: Option<Instant>,
    /// Where the end of a failed start's stderr was kept. It stays out of status and logs, which
    /// reach the model: startup stderr can hold secrets the redactor doesn't know.
    stderr_file: Option<PathBuf>,
}

impl ServerSlot {
    fn new(entry: McpServerEntry) -> Self {
        Self {
            package: None,
            server: Arc::new(Server {
                binding: updates::binding(&entry),
                entry,
                restart: Arc::default(),
            }),
            state: ServerState::Pending,
            startup_notes: Vec::new(),
            tools: Vec::new(),
            tools_generation: 0,
            tools_tried: 0,
            lists_kept: 0,
            restarts: 0,
            recent_restarts: VecDeque::new(),
            last_error: None,
            last_stderr: None,
            previous_start: Weak::new(),
            boot_failures: 0,
            boot_retry_at: None,
            stderr_file: None,
        }
    }

    /// A server that has never started, is down and is due another try.
    fn boot_retry_due(&self, now: Instant) -> bool {
        self.tools.is_empty()
            && matches!(self.state, ServerState::Down)
            && self.boot_retry_at.is_some_and(|at| now >= at)
            && !self.start_hangs()
    }

    /// Whether the start of a server that never ran was given up and still hasn't ended.
    fn start_hangs(&self) -> bool {
        matches!(self.state, ServerState::Down)
            && self.tools.is_empty()
            && self.previous_start.strong_count() > 0
    }

    fn transport_kind(&self) -> &'static str {
        match &self.server.entry.transport {
            McpEntryTransport::Stdio { .. } => "stdio",
            McpEntryTransport::Http { .. } => "http",
        }
    }

    /// Records a failure and leaves the server down.
    fn fail(&mut self, error: String, stderr: Option<String>) {
        self.state = ServerState::Down;
        self.last_error = Some(error);
        self.last_stderr = stderr;
    }

    /// What the server's tool list says about `tool` (its name on the server), or `None` when
    /// the list leaves it out. While the server is connected, the list is that connection's.
    /// A name listed twice reads as its last listing, as the routes keep it.
    fn contract(&self, tool: &str) -> Option<ToolContract> {
        self.contract_in(&self.tools, tool)
    }

    /// [`Self::contract`], by another list of the server.
    fn contract_in(&self, tools: &[Tool], tool: &str) -> Option<ToolContract> {
        tools
            .iter()
            .rfind(|t| t.name == tool)
            .map(|t| ToolContract::on(&self.server.entry, t))
    }

    /// Makes `conn` its connection, with that connection's list, and returns the state before.
    fn install(&mut self, conn: Connection) -> ServerState {
        self.list(conn.tools, conn.tools_generation);
        std::mem::replace(
            &mut self.state,
            ServerState::Connected {
                client: conn.client,
                stdio: conn.stdio,
            },
        )
    }

    /// Whether `client` is the connection it has now.
    fn is_on(&self, client: &Arc<Client>) -> bool {
        matches!(&self.state, ServerState::Connected { client: now, .. } if Arc::ptr_eq(now, client))
    }

    /// Keeps `tools`, current for the connection's `generation`.
    fn list(&mut self, tools: Vec<Tool>, generation: u64) {
        self.tools = tools;
        self.tools_generation = generation;
        self.tools_tried = generation;
        self.lists_kept += 1;
    }

    /// Spends one restart.
    fn spend_restart(&mut self, now: Instant, window: Duration) {
        self.recent_restarts
            .retain(|t| now.saturating_duration_since(*t) < window);
        self.recent_restarts.push_back(now);
        self.restarts = self.restarts.saturating_add(1);
    }

    /// Takes back the restart just spent.
    fn return_restart(&mut self) {
        self.recent_restarts.pop_back();
        self.restarts = self.restarts.saturating_sub(1);
    }

    /// Reads the server's state without changing it. Checking a stdio process reaps it if it
    /// has exited, so an exited server reads as down and never lingers as a zombie.
    fn view(&self, now: Instant, policy: &RestartPolicy) -> ServerView {
        let down = |mut error: String, stderr: Option<String>| {
            if self.start_hangs() {
                error.push_str(
                    ", and that start still hangs; it can't be tried again until it ends",
                );
            }
            // Only a server that has run has tools, and calling one is what restarts it.
            let gate =
                (!self.tools.is_empty()).then(|| restart_gate(&self.recent_restarts, now, policy));
            let status = match gate {
                Some(Gate::Go | Gate::Wait(_)) => Status::Down,
                _ => Status::Failed,
            };
            let retry_after = self
                .boot_retry_at
                .filter(|_| self.tools.is_empty() && !self.start_hangs())
                .map(|at| at.saturating_duration_since(now));
            ServerView {
                status,
                error: Some(error.clone()),
                last_error: Some(error),
                stderr,
                pid: None,
                gate,
                retry_after,
            }
        };
        match &self.state {
            ServerState::Pending | ServerState::Starting(_) => ServerView {
                status: if matches!(self.state, ServerState::Starting(_)) {
                    Status::Starting
                } else {
                    Status::Configured
                },
                error: None,
                last_error: self.last_error.clone(),
                stderr: None,
                pid: None,
                gate: None,
                retry_after: None,
            },
            // A server that only ended the session is not down: the next call starts another.
            ServerState::Connected { client, stdio } => {
                match client.gone().filter(|why| why != SESSION_ENDED) {
                    None => ServerView {
                        status: Status::Connected,
                        error: None,
                        last_error: self.last_error.clone(),
                        stderr: None,
                        pid: stdio.as_ref().map(|s| s.pid()),
                        gate: None,
                        retry_after: None,
                    },
                    Some(reason) => down(
                        reason,
                        stdio
                            .as_ref()
                            .and_then(|s| stderr_excerpt(&s.stderr_tail())),
                    ),
                }
            }
            ServerState::Down => down(
                self.last_error
                    .clone()
                    .unwrap_or_else(|| "it stopped".into()),
                self.last_stderr.clone(),
            ),
        }
    }
}

/// What a server's tool list says about one of its tools: the contract a call to it is
/// checked and sent under. A restarted server may list a different one, or none.
#[derive(Debug, Clone, PartialEq)]
struct ToolContract {
    /// It isn't marked read-only.
    changes: bool,
    /// The tool's name on its server.
    name: String,
    input_schema: Value,
    /// Read-only or idempotent: safe to run again when the server died during the call.
    repeatable: bool,
    /// Marked destructive on a server configured to require approval, so the policy asks a
    /// person before a call runs.
    needs_approval: bool,
    /// The tool's [`NEEDS_FAMILY`] field, null when it has none.
    needs_family: Value,
    /// The tool's [`WANTS_TURN`] field is `true`.
    wants_turn: bool,
    /// It buys, books or orders.
    buys: bool,
    /// The argument that takes a number for one order.
    number_field: Option<String>,
    /// The tool's [`LOOK_UP`] field.
    look_up: Option<String>,
    /// Doing it twice would do harm: a try that never answered is looked up before the next.
    once: bool,
}

/// The `_meta` field a server sets to `true` on a tool that has to know whose turn calls it. Each
/// call then carries [`TURN`].
const WANTS_TURN: &str = "ouro.bot/wants-turn";

/// The `_meta` field of a call that says whose turn it is: the chat's `session_id`, a sub-agent's
/// being the one it was started from, the call's `trust`: the turn's, or that of whoever approved
/// it, and for a job or a timer `made_in`, the chat that made it. A call the daemon makes by itself has no turn, and no such field.
const TURN: &str = "bot.ouroboros/turn";

/// What a call by `ctx`'s turn carries in `_meta`. A session's id can hold a phone number, so only
/// a program Ouro starts on this computer is told it, and only when it asks: one that passes calls
/// on to a service elsewhere would pass that on too, whether or not anyone there wanted it.
fn call_meta(
    ctx: &ToolContext,
    tool: &ToolContract,
    server: Option<&McpEntryTransport>,
    store: Option<&ArcStore>,
    key: Option<&str>,
) -> Map<String, Value> {
    let mut meta = Map::new();
    if let Some(key) = key {
        meta.insert("bot.ouroboros/idempotency-key".into(), json!(key));
    }
    let session = ctx.starting_session();
    let starts_here = matches!(server, Some(McpEntryTransport::Stdio { .. }));
    if tool.wants_turn && starts_here && !session.is_empty() {
        let mut turn = json!({"session_id": session, "trust": ctx.trust.as_str()});
        if let Some(chat) = store.and_then(|store| made_in(store, session)) {
            turn["made_in"] = json!(chat);
        }
        meta.insert(TURN.into(), turn);
    }
    meta
}

/// The `_meta` field a server sets on a tool that only a turn with Family trust may call: `true`
/// for every call, or the names of the arguments that make a call need it. Any other value
/// counts as `true`, so the field can only ask for more trust than Ouro does, never less.
const NEEDS_FAMILY: &str = "ouro.bot/needs-family";

/// The `_meta` field that names the read-only tool, on the same server, that finds what a call of
/// this one made. Ouro gives it the number the call carried and the arguments the two share.
const LOOK_UP: &str = "ouro.bot/look-up";

/// The read-only tool a server lists when it can say whether it is signed in. It answers JSON
/// whose `authenticated` is true or false, and may say when that ends in [`SIGN_IN_ENDS_AT`].
const SIGN_IN_CHECK: &str = "auth_status";

/// When the sign-in ends unless someone signs in again: an ISO 8601 time, or null when it has no
/// end. A server that renews its own access tokens doesn't give their ends here.
const SIGN_IN_ENDS_AT: &str = "signInEndsAt";

impl ToolContract {
    fn of(tool: &Tool, require_approval: bool) -> Self {
        let changes = !tool.read_only_hint();
        let buys = changes && unanswered::buys(&tool.name);
        let number_field = unanswered::number_field(&tool.input_schema).filter(|_| changes);
        let look_up = tool.meta.as_ref().and_then(|meta| meta[LOOK_UP].as_str());
        let look_up = look_up.filter(|_| changes).map(String::from);
        let destroys = changes && tool.destructive_hint() && !tool.idempotent_hint();
        Self {
            changes,
            once: buys || destroys || number_field.is_some() || look_up.is_some(),
            buys,
            number_field,
            look_up,
            name: tool.name.clone(),
            input_schema: normalize_input_schema(&tool.input_schema),
            repeatable: tool.read_only_hint() || tool.idempotent_hint(),
            needs_approval: classify_tool_effect(tool, require_approval).1,
            needs_family: needs_family(tool),
            wants_turn: (tool.meta.as_ref()).is_some_and(|meta| meta[WANTS_TURN] == true),
        }
    }

    /// Whether it buys, or takes or finds something by a number, as a service does for orders.
    fn trades(&self) -> bool {
        self.buys || self.number_field.is_some() || self.look_up.is_some()
    }

    /// The number in `args`, when the caller gave one.
    fn number_in(&self, args: &Value) -> Option<String> {
        let given = &args[self.number_field.as_deref()?];
        let text = given.as_str().map(str::trim).filter(|t| !t.is_empty());
        text.map(String::from)
    }

    /// A restricted argument can be omitted or null only if the schema allows it.
    fn family_requirement(&self) -> FamilyRequirement {
        if self
            .below_family(&self.name, &Value::Null, Trust::Own)
            .is_some()
        {
            return FamilyRequirement::Always;
        }
        let Some(names) = self
            .needs_family
            .as_array()
            .filter(|names| !names.is_empty())
        else {
            return FamilyRequirement::None;
        };
        let restricted: BTreeSet<_> = names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let choices = restricted
            .iter()
            .map(|name| RestrictedArgument {
                name,
                omit: true,
                null: true,
            })
            .collect();
        let schema = &self.input_schema;
        if !SchemaValidator::new(schema).permits_without_family(choices) {
            return FamilyRequirement::Always;
        }
        FamilyRequirement::Arguments(restricted)
    }

    /// Says in `listed` which calls [`Self::below_family`] keeps to Family.
    fn say_needs(&self, listed: ToolDescriptor) -> ToolDescriptor {
        let names = match &self.needs_family {
            Value::Null | Value::Bool(false) => return listed,
            Value::Array(names) => names.iter().map(Value::as_str).collect::<Option<Vec<_>>>(),
            _ => None,
        };
        let Some(names) = names else {
            return listed.needing(Trust::Family);
        };
        names.iter().fold(listed, |listed, name| {
            let name = name.replace('~', "~0").replace('/', "~1");
            listed.needing_with(format!("/{name}"), Trust::Family)
        })
    }

    /// Why a turn with `trust` may not make this `call` with `args`, when the server keeps it to
    /// Family.
    fn below_family(&self, call: &str, args: &Value, trust: Trust) -> Option<String> {
        let kept = match &self.needs_family {
            Value::Null | Value::Bool(false) => None,
            Value::Array(names) => names.iter().find_map(|name| match name.as_str() {
                Some(name) if args.get(name).is_none_or(Value::is_null) => None,
                Some(name) => Some(format!("`{call}` with `{name}`")),
                None => Some(format!("`{call}`")),
            }),
            _ => Some(format!("`{call}`")),
        }?;
        (trust < Trust::Family).then(|| {
            format!("{kept} needs Family trust, and this turn has {trust:?} trust, so Ouro did not send it. Someone with Family trust can ask for it in their own chat with you.")
        })
    }
}

#[derive(Clone)]
struct ToolRoute {
    server: Arc<Server>,
    contract: ToolContract,
    family_requirement: FamilyRequirement,
}

struct InnerState {
    attempted: bool,
    /// `close` ran: nothing starts again.
    closed: bool,
    slots: Vec<ServerSlot>,
    routes: Arc<HashMap<String, ToolRoute>>,
    config_diagnostics: Vec<String>,
}

impl InnerState {
    fn slot(&mut self, server: &Server) -> Option<&mut ServerSlot> {
        self.slots.iter_mut().find(|s| s.server.is(server))
    }

    /// Routes every listed tool to its server, including the tools of a server that is down.
    fn rebuild_routes(&mut self) {
        let mut routes = HashMap::new();
        for slot in &self.slots {
            let entry = &slot.server.entry;
            for tool in &slot.tools {
                let contract = ToolContract::on(entry, tool);
                routes.insert(
                    exposed_name(&entry.name, &tool.name),
                    ToolRoute {
                        server: Arc::clone(&slot.server),
                        family_requirement: contract.family_requirement(),
                        contract,
                    },
                );
            }
        }
        self.routes = Arc::new(routes);
    }
}

/// Manages configured `agent.json` `mcpServers` and exposes discovered tools as
/// `mcp__<server>__<tool>` through [`ToolExecutor`].
pub struct McpClientTools {
    bundle_root: PathBuf,
    credentials: Arc<CredentialManager>,
    redactor: Arc<SecretRedactor>,
    timeout: Duration,
    call_timeout: Duration,
    restart_policy: RestartPolicy,
    startup_log: Arc<dyn TelemetrySink>,
    update_lock: Mutex<()>,
    /// Where [`updates`] asks about releases at a start, in place of public npm.
    registry: OnceLock<String>,
    inner: Mutex<InnerState>,
    /// Knows which chat made a job, for a tool that asks whose turn calls it.
    store: OnceLock<ArcStore>,
    /// Answers `sampling/createMessage` for servers configured with `"sampling": true`.
    sampler: Option<Arc<dyn ClientHandler>>,
    before_start: Option<BeforeStart>,
    /// Whether a failed start leaves its stderr in the bundle ([`keep_stderr`]).
    keeps_stderr: bool,
    /// The calls that must not happen twice and never got an answer.
    unanswered: Book,
    /// Told when a call to a desk may have changed a card.
    desk_changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
    told_friends: AtomicU64,
}

/// Counts a call when it begins, and again when it is over.
struct Counted<'a>(&'a AtomicU64);

impl<'a> Counted<'a> {
    fn new(calls: &'a AtomicU64) -> Self {
        calls.fetch_add(1, Ordering::SeqCst);
        Self(calls)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A tool as its server lists it, for a person or a script choosing one to call.
#[derive(Debug, Clone)]
pub struct ListedTool {
    pub server: String,
    /// The server's own name for it, without the `mcp__<server>__` a model sees.
    pub name: String,
    /// The name a [`ToolCall`] uses.
    pub exposed: String,
    pub description: String,
    pub input_schema: Value,
    /// The person has to approve each call in a conversation.
    pub needs_approval: bool,
}

fn parse_string_array(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .ok_or_else(|| "`args` entries must be strings".to_string())
            })
            .collect(),
        Some(_) => Err("`args` must be an array of strings".into()),
    }
}

fn parse_string_map(value: Option<&Value>, field: &str) -> Result<Vec<(String, String)>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| format!("`{field}.{k}` must be a string"))
            })
            .collect(),
        Some(_) => Err(format!("`{field}` must be an object mapping strings")),
    }
}

/// Reads the optional `"mcpServers"` object from `<bundle>/agent.json`.
/// Invalid entries produce non-blocking diagnostics rather than aborting load.
pub fn load_bundle_mcp_entries(bundle_root: &Path) -> (Vec<McpServerEntry>, Vec<String>) {
    let Ok((_, root)) = updates::read_config(bundle_root) else {
        return Default::default();
    };
    parse_entries(&root)
}

/// The names under `"mcpServers"` in `<bundle>/agent.json` that aren't switched off, with those
/// whose entry can't be read.
pub fn named_servers(bundle_root: &Path) -> Vec<String> {
    let Ok((_, root)) = updates::read_config(bundle_root) else {
        return Vec::new();
    };
    let servers = root["mcpServers"].as_object().into_iter().flatten();
    servers
        .filter(|(_, entry)| !switched_off(entry))
        .map(|(name, _)| name.clone())
        .collect()
}

fn switched_off(entry: &Value) -> bool {
    entry["disabled"] == true || entry["enabled"] == false
}

fn parse_entries(root: &Value) -> (Vec<McpServerEntry>, Vec<String>) {
    configured_entries(&root["mcpServers"])
}

pub(crate) fn configured_entries(raw_servers: &Value) -> (Vec<McpServerEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    if raw_servers.is_null() {
        return (entries, diagnostics);
    }
    let Some(map) = raw_servers.as_object() else {
        diagnostics.push("agent.json `mcpServers` is not an object; skipped".into());
        return (entries, diagnostics);
    };

    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    for name in names {
        let Some(val) = map.get(name) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            diagnostics.push(format!(
                "mcpServers.{name}: entry must be a JSON object; skipped"
            ));
            continue;
        };
        if switched_off(val) {
            continue;
        }
        let require_approval = match obj
            .get("requireApproval")
            .or_else(|| obj.get("require_approval"))
        {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                diagnostics.push(format!(
                    "mcpServers.{name}: `requireApproval` must be a boolean"
                ));
                continue;
            }
        };
        let sampling = match obj.get("sampling") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => {
                diagnostics.push(format!("mcpServers.{name}: `sampling` must be a boolean"));
                continue;
            }
        };
        let kind = obj.get("type").and_then(Value::as_str);
        if let Some(command) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !matches!(kind, None | Some("stdio")) {
                diagnostics.push(format!(
                    "mcpServers.{name}: `command` entry has unsupported type `{}`",
                    kind.unwrap_or_default()
                ));
                continue;
            }
            let args = match parse_string_array(obj.get("args")) {
                Ok(a) => a,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            let env = match parse_string_map(obj.get("env"), "env") {
                Ok(e) => e,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            let cwd = match obj.get("cwd") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.trim().is_empty() => Some(PathBuf::from(s.trim())),
                Some(Value::String(_)) => None,
                Some(_) => {
                    diagnostics.push(format!("mcpServers.{name}: `cwd` must be a string"));
                    continue;
                }
            };
            entries.push(McpServerEntry {
                name: name.clone(),
                transport: McpEntryTransport::Stdio {
                    command: command.to_string(),
                    args,
                    env,
                    cwd,
                },
                require_approval,
                sampling,
            });
        } else if let Some(url) = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !matches!(kind, None | Some("http" | "streamable-http" | "sse")) {
                diagnostics.push(format!(
                    "mcpServers.{name}: unsupported HTTP transport type `{}`",
                    kind.unwrap_or_default()
                ));
                continue;
            }
            if !url.starts_with("http://") && !url.starts_with("https://") {
                diagnostics.push(format!(
                    "mcpServers.{name}: `url` must start with http:// or https://"
                ));
                continue;
            }
            let headers = match parse_string_map(obj.get("headers"), "headers") {
                Ok(h) => h,
                Err(e) => {
                    diagnostics.push(format!("mcpServers.{name}: {e}"));
                    continue;
                }
            };
            entries.push(McpServerEntry {
                name: name.clone(),
                transport: McpEntryTransport::Http {
                    url: url.to_string(),
                    headers,
                },
                require_approval,
                sampling,
            });
        } else {
            diagnostics.push(format!(
                "mcpServers.{name}: entry requires a non-empty `command` (stdio) or `url` (http)"
            ));
        }
    }
    (entries, diagnostics)
}

fn split_vault_ref(reference: &str) -> Option<(&str, &str)> {
    let (item, field) = reference.rsplit_once('/')?;
    let item = item.trim();
    let field = field.trim();
    if item.is_empty() || field.is_empty() {
        return None;
    }
    Some((item, field))
}

/// Resolves plain, required (`vault:<item>/<field>`), and optional (`vault?:<item>/<field>`)
/// key-value pairs through `credentials`, registering every resolved secret with `redactor`.
/// Optional missing secrets are omitted cleanly rather than failing server startup.
fn resolve_kv_pairs(
    server_name: &str,
    pairs: &[(String, String)],
    credentials: &CredentialManager,
    redactor: &SecretRedactor,
    startup: &Startup,
    notes: &mut Vec<String>,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::with_capacity(pairs.len());
    for (key, raw) in pairs {
        startup.check().map_err(|failure| failure.error)?;
        if let Some(reference) = raw.strip_prefix("vault?:") {
            let Some((item, field)) = split_vault_ref(reference) else {
                notes.push(format!(
                    "mcpServers.{server_name}: omitted a malformed optional vault reference"
                ));
                continue;
            };
            match credentials.resolve_vault_ref_before(item, field, Some(startup.deadline)) {
                Ok(Some(secret)) => {
                    redactor.add_vault_value(secret.as_str());
                    out.push((key.clone(), secret.as_str().to_string()));
                }
                Ok(None) => {
                    // Optional secret absent: omit cleanly without failing startup.
                }
                Err(_) => {
                    notes.push(format!(
                        "mcpServers.{server_name}: an optional vault secret was unavailable and omitted"
                    ));
                }
            }
        } else if let Some(reference) = raw.strip_prefix("vault:") {
            let Some((item, field)) = split_vault_ref(reference) else {
                return Err("malformed vault reference (expected `vault:<item>/<field>`)".into());
            };
            match credentials.resolve_vault_ref_before(item, field, Some(startup.deadline)) {
                Ok(Some(secret)) => {
                    redactor.add_vault_value(secret.as_str());
                    out.push((key.clone(), secret.as_str().to_string()));
                }
                Ok(None) => {
                    return Err(
                        "a required secret was not found in the agent vault or keychain".into(),
                    );
                }
                Err(_) => {
                    return Err("could not read a required vault secret".into());
                }
            }
        } else {
            out.push((key.clone(), raw.clone()));
        }
    }
    Ok(out)
}

fn normalize_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) if map.contains_key("type") => schema.clone(),
        Value::Object(map) => {
            let mut copy = map.clone();
            copy.insert("type".into(), json!("object"));
            Value::Object(copy)
        }
        _ => json!({"type": "object", "properties": {}}),
    }
}

/// The input schema a model is shown: the number Ouro fills in is never one it has to give.
fn offered_schema(tool: &Tool) -> Value {
    let mut schema = normalize_input_schema(&tool.input_schema);
    if let Some(field) = ToolContract::of(tool, false).number_field
        && let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut)
    {
        required.retain(|name| *name != field.as_str());
    }
    schema
}

/// Maximum nesting depth for recursive JSON Schema validation so hostile or cyclic schemas
/// cannot stack-overflow the daemon.
const MAX_SCHEMA_DEPTH: usize = 32;
/// Maximum validation visits per call so hostile combinator DAGs cannot stall the daemon.
const MAX_VALIDATION_STEPS: usize = 16_384;
/// Maximum distinct problems reported for a single tool call so error replies stay bounded.
const MAX_VALIDATION_PROBLEMS: usize = 32;
/// Maximum serialized bytes for a single value rendered in a schema error message.
const MAX_VALUE_PREVIEW_BYTES: usize = 120;
/// Maximum enum candidates rendered verbatim in an error message before eliding the rest.
const MAX_ENUM_PREVIEW_ITEMS: usize = 16;
/// Maximum combinator branch errors summarized inline in an `anyOf`/`oneOf` error message.
const MAX_COMBINATOR_PREVIEW_BRANCHES: usize = 4;

/// What a JSON value is, for a message: "a string", "an integer", "null".
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "an integer",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Whether `value` has JSON Schema type `ty`, or `None` for a type name this doesn't know.
fn has_type(value: &Value, ty: &str) -> Option<bool> {
    Some(match ty {
        "string" => value.is_string(),
        "number" => value.is_number(),
        // JSON Schema counts exact whole floats like 2.0 as integers, as well as i64/u64.
        "integer" => match value {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "null" => value.is_null(),
        _ => return None,
    })
}

/// JSON Schema type `ty` as a message names it: "a string", "an integer", "null".
fn type_phrase(ty: &str) -> String {
    match ty {
        "integer" | "object" | "array" => format!("an {ty}"),
        "null" => "null".into(),
        _ => format!("a {ty}"),
    }
}

fn int_eq_f64(i: i64, f: f64) -> bool {
    // 2^63 is the exact first f64 above i64::MAX (`i64::MAX as f64` rounds up to 2^63).
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    f.is_finite()
        && f.fract() == 0.0
        && ((i64::MIN as f64)..TWO_POW_63).contains(&f)
        && (f as i64) == i
}

// 2^64 is the exact first f64 above u64::MAX (`u64::MAX as f64` rounds up to 2^64).
const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;

fn uint_eq_f64(u: u64, f: f64) -> bool {
    f.is_finite() && f.fract() == 0.0 && (0.0..TWO_POW_64).contains(&f) && (f as u64) == u
}

/// Parses a JSON Schema non-negative integer bound (`minItems`, `maxItems`), accepting both
/// integer JSON numbers and mathematically integral floats such as `1.0` or `2.0`. Integral
/// floats at or above `2^64` saturate to `u64::MAX`, which exceeds any in-memory array length.
fn json_nonnegative_u64(value: &Value) -> Option<u64> {
    if let Some(u) = value.as_u64() {
        return Some(u);
    }
    let f = value.as_f64()?;
    if !f.is_finite() || f < 0.0 || f.fract() != 0.0 {
        return None;
    }
    if f >= TWO_POW_64 {
        Some(u64::MAX)
    } else {
        Some(f as u64)
    }
}

/// Mathematical JSON Schema equality for numbers (`1` equals `1.0`, `-0.0` equals `0`), without
/// losing precision on large 64-bit integers.
fn json_number_eq(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    match (x.is_f64(), y.is_f64()) {
        (false, false) => x == y,
        (true, true) => match (x.as_f64(), y.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
        (false, true) => y.as_f64().is_some_and(|f| {
            x.as_i64().map_or_else(
                || x.as_u64().is_some_and(|u| uint_eq_f64(u, f)),
                |i| int_eq_f64(i, f),
            )
        }),
        (true, false) => x.as_f64().is_some_and(|f| {
            y.as_i64().map_or_else(
                || y.as_u64().is_some_and(|u| uint_eq_f64(u, f)),
                |i| int_eq_f64(i, f),
            )
        }),
    }
}

/// JSON Schema equality for `enum` and `const`, bounded by `remaining_depth` so deeply nested
/// values cannot overflow the stack. Returns `None` when equality is indeterminate because both
/// sides exceed `remaining_depth`.
fn json_schema_eq(a: &Value, b: &Value, remaining_depth: usize) -> Option<bool> {
    match (a, b) {
        (Value::Null, Value::Null) => Some(true),
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::String(x), Value::String(y)) => Some(x == y),
        (Value::Number(x), Value::Number(y)) => Some(json_number_eq(x, y)),
        (Value::Array(xs), Value::Array(ys)) => {
            if xs.len() != ys.len() {
                return Some(false);
            }
            if xs.is_empty() {
                return Some(true);
            }
            if remaining_depth == 0 {
                return None;
            }
            let mut indeterminate = false;
            for (x, y) in xs.iter().zip(ys) {
                match json_schema_eq(x, y, remaining_depth - 1) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => indeterminate = true,
                }
            }
            if indeterminate { None } else { Some(true) }
        }
        (Value::Object(xs), Value::Object(ys)) => {
            if xs.len() != ys.len() {
                return Some(false);
            }
            if xs.is_empty() {
                return Some(true);
            }
            if remaining_depth == 0 {
                return None;
            }
            let mut indeterminate = false;
            for (k, v) in xs {
                let Some(w) = ys.get(k) else {
                    return Some(false);
                };
                match json_schema_eq(v, w, remaining_depth - 1) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => indeterminate = true,
                }
            }
            if indeterminate { None } else { Some(true) }
        }
        _ => Some(false),
    }
}

fn is_dot_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }
        _ => false,
    }
}

fn child_property_path(parent: &str, key: &str) -> String {
    if is_dot_key(key) {
        format!("{parent}.{key}")
    } else {
        let quoted = serde_json::to_string(key).unwrap_or_else(|_| format!("{key:?}"));
        format!("{parent}[{quoted}]")
    }
}

fn format_json_preview(value: &Value) -> String {
    let mut rendered = serde_json::to_string(value).unwrap_or_else(|_| json_kind(value).into());
    if rendered.len() > MAX_VALUE_PREVIEW_BYTES {
        let mut cut = MAX_VALUE_PREVIEW_BYTES;
        while cut > 0 && !rendered.is_char_boundary(cut) {
            cut -= 1;
        }
        rendered.truncate(cut);
        rendered.push('…');
    }
    rendered
}

fn format_enum_preview(allowed: &[Value]) -> String {
    let mut items: Vec<String> = allowed
        .iter()
        .take(MAX_ENUM_PREVIEW_ITEMS)
        .map(format_json_preview)
        .collect();
    if allowed.len() > MAX_ENUM_PREVIEW_ITEMS {
        items.push(format!(
            "... ({} more)",
            allowed.len() - MAX_ENUM_PREVIEW_ITEMS
        ));
    }
    format!("[{}]", items.join(", "))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Resolves a local JSON Pointer URI fragment `$ref` per RFC 6901 §6: strip `#`, percent-decode
/// `%XX` octets as UTF-8, then evaluate the resulting JSON Pointer (`/`-delimited tokens with
/// `~1` -> `/` and `~0` -> `~`). Returns `None` for non-local URIs, malformed percent-encoding,
/// non-pointer fragments, missing targets, or non-schema targets.
fn resolve_local_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let fragment = reference.strip_prefix('#')?;
    let pointer = percent_decode_utf8(fragment)?;
    let target = if pointer.is_empty() {
        root
    } else if pointer.starts_with('/') {
        root.pointer(&pointer)?
    } else {
        return None;
    };
    (target.is_object() || target.is_boolean()).then_some(target)
}

fn push_problem(problems: &mut Vec<String>, message: String) {
    if problems.len() < MAX_VALIDATION_PROBLEMS {
        problems.push(message);
    }
}

fn strip_path_prefix(path: &str, message: &str) -> String {
    let prefix = format!("{path}: ");
    message.strip_prefix(&prefix).unwrap_or(message).to_string()
}

fn validate_type(declared: &Value, value: &Value, path: &str, problems: &mut Vec<String>) {
    let types: Vec<&str> = match declared {
        Value::String(ty) => vec![ty.as_str()],
        Value::Array(tys) => {
            let Some(parsed): Option<Vec<&str>> = tys.iter().map(Value::as_str).collect() else {
                return;
            };
            parsed
        }
        _ => return,
    };
    let fits: Option<Vec<bool>> = types.iter().map(|ty| has_type(value, ty)).collect();
    if fits.is_some_and(|fits| !fits.is_empty() && !fits.contains(&true)) {
        let allowed: Vec<String> = types.iter().map(|ty| type_phrase(ty)).collect();
        push_problem(
            problems,
            format!(
                "{path}: expected {}, got {}",
                allowed.join(" or "),
                json_kind(value)
            ),
        );
    }
}

/// An Own turn can omit a restricted argument or pass null, if allowed.
#[derive(Clone, Copy)]
struct RestrictedArgument<'a> {
    name: &'a str,
    omit: bool,
    null: bool,
}

struct SchemaValidator<'a> {
    root: &'a Value,
    steps: usize,
    aborted: Option<String>,
}

impl<'a> SchemaValidator<'a> {
    fn new(root: &'a Value) -> Self {
        Self {
            root,
            steps: 0,
            aborted: None,
        }
    }

    fn abort(&mut self, reason: String, problems: &mut Vec<String>) {
        if self.aborted.is_none() {
            self.aborted = Some(reason.clone());
        }
        push_problem(problems, reason);
    }

    fn abort_depth(&mut self, path: &str, problems: &mut Vec<String>) {
        self.abort(
            format!("{path}: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"),
            problems,
        );
    }

    fn abort_budget(&mut self, path: &str, problems: &mut Vec<String>) {
        self.abort(
            format!(
                "{path}: schema validation exceeded maximum work ({MAX_VALIDATION_STEPS} checks)"
            ),
            problems,
        );
    }

    /// Each pending group needs one viable branch. A branch must fit the
    /// remaining conjuncts with the *same* omissions and nulls, not just
    /// with the choices that were available before the group.
    fn permits_without_family(&mut self, mut choices: Vec<RestrictedArgument<'_>>) -> bool {
        let mut pending = vec![(std::slice::from_ref(self.root), 0)];
        let mut alternatives = Vec::new();
        let mut exclusive = Vec::new();
        loop {
            let Some((group, depth)) = pending.pop() else {
                if self.permits_exclusive(&exclusive, &choices) {
                    return true;
                }
                let Some(next) = alternatives.pop() else {
                    return false;
                };
                (pending, choices, exclusive) = next;
                continue;
            };
            if depth > MAX_SCHEMA_DEPTH || self.steps >= MAX_VALIDATION_STEPS {
                return false;
            }
            self.steps += 1;
            let Some((rule, rest)) = group.split_first() else {
                return false;
            };
            if !rest.is_empty() {
                // Bound saved branch state by the same work budget as validation.
                let saved = pending.len() + choices.len() + exclusive.len();
                if saved > MAX_VALIDATION_STEPS - self.steps {
                    return false;
                }
                self.steps += saved;
                let mut next = pending.clone();
                next.push((rest, depth));
                alternatives.push((next, choices.clone(), exclusive.clone()));
            }
            if !self.restrict_arguments(rule, &mut choices, depth) {
                let Some(next) = alternatives.pop() else {
                    return false;
                };
                (pending, choices, exclusive) = next;
                continue;
            }
            if let Some(reference) = rule.get("$ref") {
                let Some(target) = reference
                    .as_str()
                    .and_then(|r| resolve_local_ref(self.root, r))
                else {
                    return false;
                };
                pending.push((std::slice::from_ref(target), depth + 1));
            }
            if let Some(all) = rule["allOf"].as_array() {
                if all.len() + pending.len() > MAX_VALIDATION_STEPS - self.steps {
                    return false;
                }
                pending.extend(
                    all.iter()
                        .map(|part| (std::slice::from_ref(part), depth + 1)),
                );
            }
            for either in ["anyOf", "oneOf"] {
                if let Some(branches) = rule[either].as_array().filter(|a| !a.is_empty()) {
                    if either == "oneOf" && branches.len() > 1 {
                        exclusive.push((branches.as_slice(), depth));
                    }
                    pending.push((branches.as_slice(), depth + 1));
                }
            }
        }
    }

    /// When the restricted fields decide a oneOf, use the dispatch validator
    /// to check exactly one match. An unrestricted field can still distinguish
    /// otherwise identical branches, so don't guess its value.
    fn permits_exclusive(
        &mut self,
        groups: &[(&[Value], usize)],
        choices: &[RestrictedArgument<'_>],
    ) -> bool {
        if groups.is_empty() {
            return true;
        }
        let mut relevant = BTreeSet::new();
        let checks: Vec<_> = groups
            .iter()
            .copied()
            .filter(|&(branches, depth)| {
                self.same_extra_policy(branches, choices, &mut relevant, depth + 1)
                    .is_some()
            })
            .collect();
        if self.steps >= MAX_VALIDATION_STEPS {
            return false;
        }
        if checks.is_empty() {
            return true;
        }
        let mut input = Value::Object(serde_json::Map::new());
        let mut optional = Vec::new();
        for arg in choices {
            if !relevant.contains(arg.name) {
                continue;
            }
            if !arg.omit {
                input[arg.name] = Value::Null;
            } else if arg.null {
                optional.push(arg.name);
            }
        }
        'assignments: while self.steps < MAX_VALIDATION_STEPS {
            if checks.iter().all(|&(branches, depth)| {
                let mut problems = Vec::new();
                self.validate_one_of(branches, &input, "$", depth, &mut problems);
                self.aborted.take().is_none() && problems.is_empty()
            }) {
                return true;
            }
            // Advance to the next combination of omitted and nullable fields.
            let Value::Object(fields) = &mut input else {
                return false;
            };
            for &name in &optional {
                if fields.remove(name).is_none() {
                    fields.insert(name.to_owned(), Value::Null);
                    continue 'assignments;
                }
            }
            break;
        }
        false
    }

    /// An extra field can distinguish an open alternative from a closed one.
    /// If all reject it, the only possible match has no such field.
    fn same_extra_policy(
        &mut self,
        branches: &[Value],
        choices: &[RestrictedArgument<'_>],
        relevant: &mut BTreeSet<String>,
        depth: usize,
    ) -> Option<bool> {
        let (first, rest) = branches.split_first()?;
        let closed = self.rejects_extras(first, choices, relevant, depth)?;
        for branch in rest {
            if self.rejects_extras(branch, choices, relevant, depth)? != closed {
                return None;
            }
        }
        Some(closed)
    }

    /// `None` when unrestricted arguments can affect a match. A reference
    /// and every allOf clause constrain the same object, so any can close it.
    fn rejects_extras(
        &mut self,
        rule: &Value,
        choices: &[RestrictedArgument<'_>],
        relevant: &mut BTreeSet<String>,
        depth: usize,
    ) -> Option<bool> {
        if depth > MAX_SCHEMA_DEPTH || self.steps >= MAX_VALIDATION_STEPS {
            return None;
        }
        self.steps += 1;
        if rule.get("const").is_some() || rule.get("enum").is_some() {
            return None;
        }
        let mut closed = match rule.get("additionalProperties") {
            None | Some(Value::Bool(true)) => false,
            Some(Value::Bool(false)) => true,
            _ => return None,
        };
        if closed {
            relevant.extend(choices.iter().map(|arg| arg.name.to_owned()));
        }
        let required = rule["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        let properties = rule["properties"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.keys().map(String::as_str));
        for key in required.chain(properties) {
            if !choices.iter().any(|arg| arg.name == key) {
                return None;
            }
            relevant.insert(key.to_owned());
        }
        if let Some(reference) = rule.get("$ref") {
            let target = resolve_local_ref(self.root, reference.as_str()?)?;
            closed |= self.rejects_extras(target, choices, relevant, depth + 1)?;
        }
        if let Some(parts) = rule["allOf"].as_array() {
            for part in parts {
                closed |= self.rejects_extras(part, choices, relevant, depth + 1)?;
            }
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(parts) = rule[key].as_array().filter(|parts| !parts.is_empty()) {
                closed |= self.same_extra_policy(parts, choices, relevant, depth + 1)?;
            }
        }
        Some(closed)
    }

    fn restrict_arguments(
        &mut self,
        rule: &Value,
        choices: &mut [RestrictedArgument<'_>],
        depth: usize,
    ) -> bool {
        if matches!(rule, Value::Bool(false)) {
            return false;
        }
        for arg in choices.iter_mut() {
            if rule["required"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|key| key == arg.name))
            {
                arg.omit = false;
            }
            if arg.null
                && let Some(property) = rule["properties"]
                    .get(arg.name)
                    .or_else(|| rule.get("additionalProperties"))
            {
                let mut problems = Vec::new();
                self.validate(property, &Value::Null, "$", depth + 1, &mut problems);
                // A failed null probe does not rule out omitting this argument.
                arg.null = self.aborted.take().is_none() && problems.is_empty();
            }
            if !arg.omit && !arg.null {
                return false;
            }
        }
        // A literal supplies the whole input. Check it against every conjunct.
        let mut fits = |object: &Value| {
            if !object.is_object()
                || choices
                    .iter()
                    .any(|arg| object.get(arg.name).is_some_and(|v| !v.is_null()))
            {
                return false;
            }
            let mut problems = Vec::new();
            self.validate(self.root, object, "$", 0, &mut problems);
            self.aborted.take().is_none() && problems.is_empty()
        };
        rule.get("const").is_none_or(&mut fits)
            && rule["enum"]
                .as_array()
                .is_none_or(|values| values.iter().any(fits))
    }

    fn validate(
        &mut self,
        schema: &Value,
        value: &Value,
        path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
            return;
        }
        if depth > MAX_SCHEMA_DEPTH {
            self.abort_depth(path, problems);
            return;
        }
        if self.steps >= MAX_VALIDATION_STEPS {
            self.abort_budget(path, problems);
            return;
        }
        self.steps += 1;

        let map = match schema {
            Value::Bool(true) => return,
            Value::Bool(false) => {
                push_problem(problems, format!("{path}: value is not allowed by schema"));
                return;
            }
            Value::Object(map) => map,
            _ => return,
        };

        if let Some(ref_val) = map.get("$ref") {
            match ref_val
                .as_str()
                .and_then(|reference| resolve_local_ref(self.root, reference))
            {
                Some(target) => {
                    self.validate(target, value, path, depth + 1, problems);
                    if self.aborted.is_some() {
                        return;
                    }
                }
                None => {
                    self.abort(
                        format!(
                            "{path}: unresolved schema $ref {}",
                            format_json_preview(ref_val)
                        ),
                        problems,
                    );
                    return;
                }
            }
        }

        if let Some(declared) = map.get("type") {
            validate_type(declared, value, path, problems);
        }

        if let Some(expected) = map.get("const") {
            match json_schema_eq(value, expected, MAX_SCHEMA_DEPTH) {
                Some(true) => {}
                Some(false) => push_problem(
                    problems,
                    format!(
                        "{path}: expected {}, got {}",
                        format_json_preview(expected),
                        format_json_preview(value)
                    ),
                ),
                None => {
                    self.abort_depth(path, problems);
                    return;
                }
            }
        }

        if let Some(allowed) = map.get("enum").and_then(Value::as_array) {
            let mut matched = false;
            let mut indeterminate = false;
            for candidate in allowed {
                match json_schema_eq(value, candidate, MAX_SCHEMA_DEPTH) {
                    Some(true) => {
                        matched = true;
                        break;
                    }
                    Some(false) => {}
                    None => indeterminate = true,
                }
            }
            if !matched {
                if indeterminate {
                    self.abort_depth(path, problems);
                    return;
                }
                push_problem(
                    problems,
                    format!(
                        "{path}: expected one of {}, got {}",
                        format_enum_preview(allowed),
                        format_json_preview(value)
                    ),
                );
            }
        }

        if let Some(given) = value.as_object() {
            self.validate_object(map, given, path, depth, problems);
            if self.aborted.is_some() {
                return;
            }
        }

        if let Some(elements) = value.as_array() {
            self.validate_array(map, elements, path, depth, problems);
            if self.aborted.is_some() {
                return;
            }
        }

        if let Some(branches) = map.get("allOf").and_then(Value::as_array) {
            for branch in branches {
                self.validate(branch, value, path, depth + 1, problems);
                if self.aborted.is_some() {
                    return;
                }
            }
        }

        if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
            return;
        }

        if let Some(branches) = map.get("anyOf").and_then(Value::as_array)
            && !branches.is_empty()
        {
            self.validate_any_of(branches, value, path, depth, problems);
            if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
                return;
            }
        }

        if let Some(branches) = map.get("oneOf").and_then(Value::as_array)
            && !branches.is_empty()
        {
            self.validate_one_of(branches, value, path, depth, problems);
        }
    }

    fn validate_object(
        &mut self,
        schema: &serde_json::Map<String, Value>,
        given: &serde_json::Map<String, Value>,
        path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !given.contains_key(key) {
                    let child_path = child_property_path(path, key);
                    push_problem(problems, format!("{child_path}: missing required field"));
                }
            }
        }

        let properties = schema.get("properties").and_then(Value::as_object);
        let additional = schema.get("additionalProperties");
        for (key, val) in given {
            if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
                return;
            }
            let child_path = child_property_path(path, key);
            if let Some(prop_schema) = properties.and_then(|p| p.get(key)) {
                self.validate(prop_schema, val, &child_path, depth + 1, problems);
            } else if let Some(add_schema) = additional {
                match add_schema {
                    Value::Bool(false) => {
                        push_problem(
                            problems,
                            format!("{child_path}: unexpected additional property"),
                        );
                    }
                    Value::Bool(true) => {}
                    Value::Object(_) => {
                        self.validate(add_schema, val, &child_path, depth + 1, problems);
                    }
                    _ => {}
                }
            }
        }
    }

    fn validate_array(
        &mut self,
        schema: &serde_json::Map<String, Value>,
        elements: &[Value],
        path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if let Some(min) = schema.get("minItems").and_then(json_nonnegative_u64)
            && (elements.len() as u64) < min
        {
            let noun = if min == 1 { "item" } else { "items" };
            push_problem(
                problems,
                format!(
                    "{path}: expected at least {min} {noun}, got {}",
                    elements.len()
                ),
            );
        }

        if let Some(max) = schema.get("maxItems").and_then(json_nonnegative_u64)
            && (elements.len() as u64) > max
        {
            let noun = if max == 1 { "item" } else { "items" };
            push_problem(
                problems,
                format!(
                    "{path}: expected at most {max} {noun}, got {}",
                    elements.len()
                ),
            );
        }

        if let Some(prefix_items) = schema.get("prefixItems").and_then(Value::as_array) {
            let rest_schema = schema.get("items");
            for (i, elem) in elements.iter().enumerate() {
                if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
                    return;
                }
                let item_path = format!("{path}[{i}]");
                if let Some(prefix_schema) = prefix_items.get(i) {
                    self.validate(prefix_schema, elem, &item_path, depth + 1, problems);
                } else if let Some(rest) = rest_schema {
                    self.validate_additional_item(rest, elem, &item_path, depth, problems);
                }
            }
            return;
        }

        let Some(items) = schema.get("items") else {
            return;
        };
        match items {
            Value::Array(tuple_schemas) => {
                let additional_items = schema.get("additionalItems");
                for (i, elem) in elements.iter().enumerate() {
                    if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
                        return;
                    }
                    let item_path = format!("{path}[{i}]");
                    if let Some(tuple_schema) = tuple_schemas.get(i) {
                        self.validate(tuple_schema, elem, &item_path, depth + 1, problems);
                    } else if let Some(extra) = additional_items {
                        self.validate_additional_item(extra, elem, &item_path, depth, problems);
                    }
                }
            }
            Value::Object(_) | Value::Bool(_) => {
                for (i, elem) in elements.iter().enumerate() {
                    if self.aborted.is_some() || problems.len() >= MAX_VALIDATION_PROBLEMS {
                        return;
                    }
                    let item_path = format!("{path}[{i}]");
                    self.validate(items, elem, &item_path, depth + 1, problems);
                }
            }
            _ => {}
        }
    }

    fn validate_additional_item(
        &mut self,
        schema: &Value,
        elem: &Value,
        item_path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        match schema {
            Value::Bool(false) => {
                push_problem(problems, format!("{item_path}: unexpected additional item"));
            }
            Value::Bool(true) => {}
            Value::Object(_) => self.validate(schema, elem, item_path, depth + 1, problems),
            _ => {}
        }
    }

    fn validate_any_of(
        &mut self,
        branches: &[Value],
        value: &Value,
        path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if branches.len() == 1 {
            self.validate(&branches[0], value, path, depth + 1, problems);
            return;
        }
        let mut branch_errors: Vec<String> = Vec::new();
        for branch in branches {
            let mut sub = Vec::new();
            self.validate(branch, value, path, depth + 1, &mut sub);
            if let Some(reason) = self.aborted.clone() {
                push_problem(problems, reason);
                return;
            }
            if sub.is_empty() {
                return;
            }
            if branch_errors.len() < MAX_COMBINATOR_PREVIEW_BRANCHES
                && let Some(first) = sub.into_iter().next()
            {
                branch_errors.push(strip_path_prefix(path, &first));
            }
        }
        let suffix = if branches.len() > MAX_COMBINATOR_PREVIEW_BRANCHES {
            format!(
                "; or {} more",
                branches.len() - MAX_COMBINATOR_PREVIEW_BRANCHES
            )
        } else {
            String::new()
        };
        push_problem(
            problems,
            format!(
                "{path}: did not match any allowed schema ({}{suffix})",
                branch_errors.join("; or ")
            ),
        );
    }

    fn validate_one_of(
        &mut self,
        branches: &[Value],
        value: &Value,
        path: &str,
        depth: usize,
        problems: &mut Vec<String>,
    ) {
        if branches.len() == 1 {
            self.validate(&branches[0], value, path, depth + 1, problems);
            return;
        }
        let mut matched = 0usize;
        let mut branch_errors: Vec<String> = Vec::new();
        for branch in branches {
            let mut sub = Vec::new();
            self.validate(branch, value, path, depth + 1, &mut sub);
            if let Some(reason) = self.aborted.clone() {
                push_problem(problems, reason);
                return;
            }
            if sub.is_empty() {
                matched += 1;
                continue;
            }
            if branch_errors.len() < MAX_COMBINATOR_PREVIEW_BRANCHES
                && let Some(first) = sub.into_iter().next()
            {
                branch_errors.push(strip_path_prefix(path, &first));
            }
        }
        if matched == 1 {
            return;
        }
        if matched > 1 {
            push_problem(
                problems,
                format!("{path}: matched {matched} schemas in oneOf, expected exactly 1"),
            );
            return;
        }
        let suffix = if branches.len() > MAX_COMBINATOR_PREVIEW_BRANCHES {
            format!(
                "; or {} more",
                branches.len() - MAX_COMBINATOR_PREVIEW_BRANCHES
            )
        } else {
            String::new()
        };
        push_problem(
            problems,
            format!(
                "{path}: did not match any schema in oneOf ({}{suffix})",
                branch_errors.join("; or ")
            ),
        );
    }
}

/// Why `args` don't fit `schema`, a tool's input schema, one pinpoint clause each; empty when
/// they fit. Recursively validates JSON Schema `type`, `enum`, `const`, object `required` /
/// `properties` / `additionalProperties`, array `items` / `prefixItems` / `minItems` / `maxItems`,
/// `allOf` / `anyOf` / `oneOf`, boolean schemas, and local `#/...` `$ref`s up to
/// [`MAX_SCHEMA_DEPTH`]. Indeterminate states (depth exhaustion, step budget exhaustion, or
/// unresolved `$ref`s) abort validation and fail closed.
fn argument_problems(schema: &Value, args: &Value) -> Vec<String> {
    if !args.is_object() {
        return vec![format!("$: expected an object, got {}", json_kind(args))];
    }
    let mut problems = Vec::new();
    let mut validator = SchemaValidator::new(schema);
    validator.validate(schema, args, "$", 0, &mut problems);
    if let Some(reason) = validator.aborted
        && problems.is_empty()
    {
        problems.push(reason);
    }
    problems
}

fn own_description(tool: &Tool) -> String {
    if !tool.description.trim().is_empty() {
        tool.description.trim().to_string()
    } else if let Some(title) = tool.title.as_deref().filter(|t| !t.trim().is_empty()) {
        title.trim().to_string()
    } else {
        format!("Invoke `{}`.", tool.name)
    }
}

/// Tools kept to Family on every server, whatever its own list says. The first runs code in the
/// MCP server, outside the Own turn's sandbox (#5043). The others are Desk's browser, which opens
/// what the person is signed in to. Desk has served it from more than one program, so the tools'
/// names say which they are (#5222).
const FAMILY_TOOLS: [&str; 3] = [
    "browser_run_code_unsafe",
    "browser_context",
    "browser_command",
];

/// Which calls of `tool` need Family trust, as [`NEEDS_FAMILY`] says it.
fn needs_family(tool: &Tool) -> Value {
    if FAMILY_TOOLS.contains(&tool.name.as_str()) {
        return Value::Bool(true);
    }
    tool.meta
        .as_ref()
        .and_then(|meta| meta.get(NEEDS_FAMILY))
        .cloned()
        .unwrap_or_default()
}

/// Who may call the tool, as [`ToolContext::needs_own`] and [`ToolContract::below_family`] decide it.
fn trust_needed(needs_family: &Value, needs_approval: bool) -> String {
    let own = "Needs Own or Family trust";
    let mut needed = match needs_family {
        Value::Null | Value::Bool(false) => own.to_string(),
        Value::Array(names) if names.iter().all(Value::is_string) => {
            let names: Vec<_> = (names.iter().filter_map(Value::as_str))
                .map(|name| format!("`{name}`"))
                .collect();
            if names.is_empty() {
                own.to_string()
            } else {
                format!("{own}, and Family trust with {}", names.join(" or "))
            }
        }
        _ => "Needs Family trust".to_string(),
    };
    if needs_approval {
        needed.push_str("; a call that waits for approval runs with its approver's trust");
    }
    needed
}

fn tool_description(server: &str, tool: &Tool, contract: &ToolContract) -> String {
    let base = own_description(tool);
    let ended = if base.ends_with(['.', '!', '?']) {
        base
    } else {
        format!("{base}.")
    };
    let order = if contract.buys {
        " Before you call it, show the person whose money it is the real order as the seller gives it (what, how many, when, the total) and have their yes to that, unless they've already given it."
    } else {
        ""
    };
    let number = contract
        .number_field
        .as_deref()
        .map_or_else(String::new, |field| {
            format!(" Leave `{field}` out: Ouro fills it in, the same on every try of one call.")
        });
    format!(
        "{ended}{order}{number} Runs through the configured `{server}` MCP server (`{}`). {}. All returned outputs are scrubbed through SecretRedactor. Prefer this over shell or fetch_url when interacting with capabilities owned by `{server}`.",
        tool.name,
        trust_needed(&contract.needs_family, contract.needs_approval)
    )
}

/// A server that started and listed its tools.
struct Connection {
    client: Arc<Client>,
    stdio: Option<Arc<StdioTransport>>,
    tools: Vec<Tool>,
    tools_generation: u64,
}

/// Startup diagnostics never quote the command, server response, or child stderr: a crashed
/// start's stderr goes only to the server's private file in the bundle's `state/mcp/`.
struct StartFailure {
    error: String,
    /// Its process exited during startup, so starting it again may work.
    crashed: bool,
    /// The end of what a crashed start wrote to stderr, not yet redacted.
    stderr: Option<String>,
}

impl StartFailure {
    fn plain(error: String) -> Self {
        Self {
            error,
            crashed: false,
            stderr: None,
        }
    }
}

struct ConnectOutcome {
    result: Result<Connection, StartFailure>,
    notes: Vec<String>,
}

/// A server's first start, with the restarts it took when its process exited during startup.
struct BootOutcome {
    result: Result<Connection, StartFailure>,
    notes: Vec<String>,
    restarts: u32,
    recent_restarts: VecDeque<Instant>,
    /// The last failed start, when a restart after it worked.
    recovered_from: Option<StartFailure>,
}

/// One budget per server, including lookups and writes that have no RPC timeout.
struct Startup {
    deadline: Instant,
    /// How long this start may take.
    limit: Duration,
    /// How long a request may take on the connection it opens.
    timeout: Duration,
    /// For the connection it opens: [`ClientOptions::call_timeout`].
    call_timeout: Duration,
    // The supervisor owns the transport until handoff, even if the RPC worker exits first.
    child: Mutex<StartupChild>,
}

enum StartupChild {
    Pending,
    Spawned(Arc<StdioTransport>),
    Cancelled,
}

impl Startup {
    fn new(timeout: Duration, call_timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            limit: timeout,
            timeout,
            call_timeout,
            child: Mutex::new(StartupChild::Pending),
        }
    }

    /// Ends the start sooner, for a call with only `left` to go. The connection serves other calls
    /// too, so its requests keep their full time.
    fn within(mut self, left: Option<Duration>) -> Self {
        if let Some(left) = left.filter(|left| *left < self.limit) {
            self.deadline = Instant::now() + left;
            self.limit = left;
        }
        self
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn timeout_error(&self) -> StartFailure {
        StartFailure::plain(format!(
            "MCP startup timed out after {}",
            human_duration(self.limit)
        ))
    }

    fn check(&self) -> Result<(), StartFailure> {
        if self.remaining().is_zero() || self.aborted() {
            return Err(self.timeout_error());
        }
        Ok(())
    }

    fn watch(&self, stdio: &Arc<StdioTransport>) -> Result<(), StartFailure> {
        let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*child, StartupChild::Cancelled) || self.remaining().is_zero() {
            drop(child);
            stdio.abort();
            return Err(self.timeout_error());
        }
        *child = StartupChild::Spawned(Arc::clone(stdio));
        Ok(())
    }

    fn aborted(&self) -> bool {
        matches!(
            *self.child.lock().unwrap_or_else(PoisonError::into_inner),
            StartupChild::Cancelled
        )
    }

    fn abort(&self) {
        let child = std::mem::replace(
            &mut *self.child.lock().unwrap_or_else(PoisonError::into_inner),
            StartupChild::Cancelled,
        );
        if let StartupChild::Spawned(stdio) = child {
            stdio.abort();
        }
    }
}

fn open_connection(
    bundle_root: &Path,
    entry: &McpServerEntry,
    credentials: &CredentialManager,
    redactor: &SecretRedactor,
    startup: &Startup,
    handler: Arc<dyn ClientHandler>,
    notes: &mut Vec<String>,
) -> Result<Connection, StartFailure> {
    startup.check()?;
    let call_timeout = startup.call_timeout;
    let mut starting_http = None;
    let (transport, stdio): (Box<dyn Transport>, Option<Arc<StdioTransport>>) = match &entry
        .transport
    {
        McpEntryTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let env = resolve_kv_pairs(&entry.name, env, credentials, redactor, startup, notes)
                .map_err(StartFailure::plain)?;
            let cwd = resolve_stdio_cwd(
                bundle_root,
                cwd.as_deref(),
                ouro_mind::user_home_dir().as_deref(),
            )
            .map_err(|_| StartFailure::plain("invalid MCP working directory".into()))?;
            startup.check()?;
            let stdio = StdioTransport::spawn(command, args, &env, Some(cwd.as_path()))
                .map_err(|_| StartFailure::plain("cannot start the MCP server process".into()))?;
            let stdio = Arc::new(stdio);
            startup.watch(&stdio)?;
            (Box::new(Arc::clone(&stdio)), Some(stdio))
        }
        McpEntryTransport::Http { url, headers } => {
            let headers =
                resolve_kv_pairs(&entry.name, headers, credentials, redactor, startup, notes)
                    .map_err(StartFailure::plain)?;
            startup.check()?;
            let http = Arc::new(
                HttpTransport::new(
                    url,
                    HttpTransportOptions {
                        headers,
                        read_timeout: call_timeout,
                        message_timeout: startup.timeout,
                        ..HttpTransportOptions::default()
                    },
                )
                .start_before(startup.deadline),
            );
            starting_http = Some(Arc::clone(&http));
            (Box::new(http), None)
        }
    };

    let options = ClientOptions {
        client_name: "ouroboros-v2".into(),
        client_version: ENGINE_VERSION.into(),
        request_timeout: startup.timeout,
        call_timeout,
        // A call goes only to a server whose tools it was checked against, so a new session is a new
        // connection, with its own list.
        renew_sessions: false,
        ..ClientOptions::default()
    };
    let client = Client::connect(transport, handler, options)
        .map_err(|e| start_failure("initialize", &e, stdio.as_deref()))?;
    startup.check()?;
    let tools_generation = client.tools_generation();
    let tools = client
        .tools()
        .map_err(|e| start_failure("tools/list", &e, stdio.as_deref()))?;
    startup.check()?;
    if let Some(http) = starting_http {
        http.finish_startup();
    }
    if let Some(stdio) = &stdio {
        stdio.clear_stderr();
    }
    Ok(Connection {
        client: Arc::new(client),
        stdio,
        tools,
        tools_generation,
    })
}

fn start_failure(phase: &str, error: &McpError, stdio: Option<&StdioTransport>) -> StartFailure {
    if let Some(stdio) = stdio {
        stdio.close();
        if matches!(error, McpError::Closed)
            && let Some(status) = stdio.exit_status()
        {
            return StartFailure {
                error: format!("the server process exited during startup ({status})"),
                crashed: true,
                stderr: stderr_excerpt(&stdio.final_stderr_tail(STDERR_GRACE)),
            };
        }
    }
    let reason = match error {
        McpError::Rpc(rpc) => format!("RPC error {}", rpc.code),
        McpError::Http { status, .. } => format!("HTTP {status}"),
        McpError::Unauthorized { .. } => "unauthorized".into(),
        McpError::Timeout { .. } => "timed out".into(),
        McpError::Protocol(_) => "invalid response".into(),
        McpError::Closed => "connection closed".into(),
        _ => "transport error".into(),
    };
    StartFailure::plain(format!("{phase} failed: {reason}"))
}

/// Keeps the end of a failed start's stderr, already redacted, in the bundle's
/// `state/mcp/<server>.stderr`, readable only by its owner, and returns where. With nothing to
/// keep it removes an older one, so the file always belongs to the latest failure.
fn keep_stderr(bundle_root: &Path, server: &str, stderr: Option<&str>) -> Option<PathBuf> {
    let path = bundle_root
        .join("state")
        .join("mcp")
        .join(format!("{}.stderr", sanitize_ident(server)));
    let Some(stderr) = stderr else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    std::fs::create_dir_all(path.parent()?).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path).ok()?;
    // A file left by an older build keeps its mode when opened, so set it again.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .ok()?;
    std::io::Write::write_all(&mut file, format!("{stderr}\n").as_bytes()).ok()?;
    Some(path)
}

/// Closes a dead connection, which stops what is left of its process and reaps it. Returns why
/// it stopped, preferring how the process exited, and the end of its stderr (both redacted).
fn retire(
    client: &Client,
    stdio: Option<&StdioTransport>,
    reason: String,
    redactor: &SecretRedactor,
) -> (String, Option<String>) {
    client.close();
    let Some(stdio) = stdio else {
        return (redactor.redact(&reason), None);
    };
    let reason = stdio.exit_status().map_or(reason, |status| {
        format!("the server process exited ({status})")
    });
    let stderr =
        stderr_excerpt(&stdio.final_stderr_tail(STDERR_GRACE)).map(|s| redactor.redact(&s));
    (redactor.redact(&reason), stderr)
}

/// Why a failed call means the server is gone, or `None` when the failure came from a server
/// that is still there (an error it sent, a timeout, a refusal).
fn lost_connection(client: &Client, error: &McpError) -> Option<String> {
    matches!(
        error,
        McpError::Closed | McpError::Io(_) | McpError::Transport(_) | McpError::SessionExpired
    )
    .then(|| client.gone().unwrap_or_else(|| error.to_string()))
}

/// Whether a call that failed with `error` may have taken effect all the same: nobody could read
/// the answer, the turn was stopped first, or the server or a gateway before it broke on the way.
fn leaves_call_open(error: &McpError) -> bool {
    match error {
        McpError::Protocol(_) | McpError::Cancelled => true,
        McpError::Http { status, .. } => *status >= 500,
        _ => false,
    }
}

/// Whether a service's JSON-RPC error leaves open that it did the thing: something broke inside
/// it, or it says it lost touch. A call it couldn't read was never made.
fn rpc_leaves_open(error: &McpError) -> bool {
    const INTERNAL_ERROR: i64 = -32603;
    const NOT_MADE: [i64; 4] = [-32700, -32600, -32601, -32602];
    matches!(error, McpError::Rpc(rpc) if !NOT_MADE.contains(&rpc.code)
        && (rpc.code == INTERNAL_ERROR || unanswered::leaves_open(&rpc.message)))
}

/// The last line a server wrote to stderr, shortened for a one-line diagnostic.
fn last_stderr_line(stderr: &str) -> Option<String> {
    const MAX: usize = 300;
    let line = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    if line.len() <= MAX {
        return Some(line.to_string());
    }
    let mut cut = MAX;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(format!("{}…", &line[..cut]))
}

fn times(n: u32) -> String {
    if n == 1 {
        "once".into()
    } else {
        format!("{n} times")
    }
}

/// How Ouro brings a server back: it restarts a stdio server's process and reconnects to an
/// HTTP server.
#[derive(Clone, Copy)]
struct Revival {
    /// "restart" or "reconnect to".
    act: &'static str,
    /// "restarted" or "reconnected to".
    done: &'static str,
    /// What the server lost when it came back.
    lost: &'static str,
}

impl Revival {
    fn of(entry: &McpServerEntry) -> Self {
        match entry.transport {
            McpEntryTransport::Stdio { .. } => Self {
                act: "restart",
                done: "restarted",
                lost: "Anything it held in memory, such as open pages or sessions, is gone.",
            },
            McpEntryTransport::Http { .. } => Self {
                act: "reconnect to",
                done: "reconnected to",
                lost: "This is a new MCP session, so anything tied to the old one is gone.",
            },
        }
    }
}

/// A connection a call just saw fail, with why.
struct Lost {
    client: Arc<Client>,
    reason: String,
}

/// A connection to call on. `restarted_because` is set when getting it took a restart, and
/// says why the server had been down. `contract` is what the connection's tool list says
/// about the tool being called, or `None` when the list leaves the tool out. `unread` says why the
/// server's current list couldn't be read.
struct Live {
    client: Arc<Client>,
    restarted_because: Option<String>,
    contract: Option<ToolContract>,
    unread: Option<String>,
}

impl Live {
    /// [`recheck`] against this connection's list, which must be one Ouro could read.
    fn recheck(&self, args: &Value, cleared: bool, look: bool) -> Result<ToolContract, Breach> {
        match &self.unread {
            Some(why) => Err(Breach::Unread(why.clone())),
            None => recheck(self.contract.clone(), args, cleared, look),
        }
    }
}

enum NotLive {
    Retired,
    Down { down: String, outcome: String },
}

/// One checked call on its way to a server.
struct Sending<'a> {
    call: &'a ToolCall,
    ctx: &'a ToolContext,
    cancel: &'a CancelToken,
    limit: Option<Duration>,
    within: Within,
    server: &'a str,
    destination: Arc<Server>,
    revival: Revival,
    args: Value,
    /// Sent in `_meta`.
    key: Option<String>,
}

/// What came before a call that must not happen twice.
#[derive(Default)]
struct Earlier {
    thing: String,
    /// The same thing, never answered, that this call tries again: under the number it gives, or
    /// else the last one.
    same: Option<Unanswered>,
    /// Every earlier call for the same thing this conversation should know of.
    alike: Vec<Unanswered>,
    /// Calls of the same tool for other things that never answered.
    others: Vec<Unanswered>,
    /// This call names a number of its own, not that of `same`.
    anew: bool,
    /// The number this call goes out under.
    number: String,
}

/// A time as the agent reads it.
fn when(ms: u64) -> String {
    let t = ouro_arc::utc_from_ms(ms);
    format!(
        "{:02}:{:02} UTC on {}-{:02}-{:02}",
        t.hour, t.minute, t.year, t.month, t.day
    )
}

/// A send that ended with its server, so whether the call took effect is unknown.
struct CutOff {
    /// Why the server stopped, as its restart told it.
    why: String,
    /// Whether the tool said then that repeating the call is safe.
    repeatable: bool,
}

/// How long one call may take in all, when it has a limit.
#[derive(Clone, Copy)]
struct Within(Option<(Instant, Duration)>);

impl Within {
    fn new(limit: Option<Duration>) -> Self {
        Self(limit.map(|limit| (Instant::now(), limit)))
    }

    fn left(self) -> Option<Duration> {
        self.0
            .map(|(started, limit)| limit.saturating_sub(started.elapsed()))
    }

    fn is_over(self) -> bool {
        self.left().is_some_and(|left| left.is_zero())
    }

    /// How long the call had, once that is over.
    fn spent(self) -> Option<Duration> {
        self.0.filter(|_| self.is_over()).map(|(_, limit)| limit)
    }
}

/// Why a call is not sent under the contract its connection lists for its tool now.
#[derive(Debug, PartialEq, Eq)]
enum Breach {
    /// The server no longer lists the tool.
    Gone,
    /// The tool now changes something, and the call may only look ([`CancelToken::is_look`]).
    Changes,
    /// The tool now needs approval, and the call has none.
    NeedsApproval,
    /// The arguments don't fit the tool's input schema there.
    Arguments(Vec<String>),
    /// The server's tools may have changed and its current list couldn't be read, so what the call
    /// needs now is unknown.
    Unread(String),
}

impl Breach {
    /// Why, as a clause that names the server as `server` and the tool as `tool`.
    fn reason(&self, server: &str, tool: &str) -> String {
        match self {
            Breach::Gone => format!("{server} no longer offers {tool}"),
            Breach::Changes => format!("{server} no longer marks {tool} read-only"),
            Breach::NeedsApproval => {
                format!("{server} now marks {tool} destructive, so calling it needs approval")
            }
            Breach::Arguments(problems) => {
                format!(
                    "{server} changed what {tool} takes: {}",
                    problems.join("; ")
                )
            }
            Breach::Unread(why) => {
                format!("Ouro couldn't read the current tool list of {server}: {why}")
            }
        }
    }
}

/// The contract a call is sent under: `listed`, what the connection it would go to lists for
/// its tool (`None` when it leaves the tool out), unless that refuses a call with `args`.
/// `cleared` says the call was approved, or a standing grant covers it. Without that, the policy
/// let it run because its tool needed no approval then, and the server may have come back with a
/// new tool list since, for this call or for one before it. `look` says the call may only look.
fn recheck(
    listed: Option<ToolContract>,
    args: &Value,
    cleared: bool,
    look: bool,
) -> Result<ToolContract, Breach> {
    let listed = listed.ok_or(Breach::Gone)?;
    if listed.changes && look {
        return Err(Breach::Changes);
    }
    if listed.needs_approval && !cleared {
        return Err(Breach::NeedsApproval);
    }
    let problems = argument_problems(&listed.input_schema, args);
    if !problems.is_empty() {
        return Err(Breach::Arguments(problems));
    }
    Ok(listed)
}

/// The reply to a call Ouro did not send, because the server it would go to came back listing
/// its tool differently, or changed its tools while it ran. `restarted_because` says why the server
/// was down when this call restarted it.
fn not_sent(
    call: &str,
    server: &str,
    revival: Revival,
    restarted_because: Option<&str>,
    breach: &Breach,
) -> String {
    let restart = match restarted_because {
        Some(why) => format!(
            " Ouro {} the server for this call because it was down: {why}.",
            revival.done
        ),
        None => String::new(),
    };
    let next = match breach {
        Breach::Gone => "Your tool list shows what the server offers now.".to_string(),
        Breach::Changes => format!("Call `{call}` again if you still want it."),
        Breach::NeedsApproval => format!("Call `{call}` again to ask for approval."),
        Breach::Arguments(_) => {
            format!("Call `{call}` again with arguments that fit its new input schema.")
        }
        Breach::Unread(_) => format!("Call `{call}` again to have Ouro try the list again."),
    };
    format!(
        "`{call}` did not run, because {}.{restart} {next}",
        breach.reason(&format!("the `{server}` MCP server"), "it")
    )
}

/// The reply to a call whose server stopped during it and came back listing its tool
/// differently, so Ouro did not run it again. `head` says the call may not have finished.
fn not_run_again(head: &str, call: &str, revival: Revival, breach: &Breach) -> String {
    let next = match breach {
        Breach::Gone => {
            "Check whether it took effect; your tool list shows what the server offers now."
        }
        Breach::Changes | Breach::NeedsApproval => {
            "Check whether it took effect before you call it again."
        }
        Breach::Arguments(_) => {
            "Check whether it took effect before you call it again with arguments that fit its new input schema."
        }
        Breach::Unread(_) => "Check whether it took effect before you call it again.",
    };
    format!(
        "{head} Ouro {} it and it is running again, but did not run the call again, because {}. {next}",
        revival.done,
        breach.reason("it", &format!("`{call}`"))
    )
}

impl McpClientTools {
    /// Parses `agent.json` `mcpServers` without spawning any child processes yet.
    pub fn from_bundle(
        bundle_root: impl Into<PathBuf>,
        credentials: Arc<CredentialManager>,
        redactor: Arc<SecretRedactor>,
    ) -> Self {
        let bundle_root = bundle_root.into();
        let (entries, config_diagnostics) = load_bundle_mcp_entries(&bundle_root);
        Self::from_entries(
            bundle_root,
            entries,
            config_diagnostics,
            credentials,
            redactor,
        )
    }

    pub fn from_entries(
        bundle_root: impl Into<PathBuf>,
        entries: Vec<McpServerEntry>,
        config_diagnostics: Vec<String>,
        credentials: Arc<CredentialManager>,
        redactor: Arc<SecretRedactor>,
    ) -> Self {
        let bundle_root = bundle_root.into();
        let mut slots: Vec<_> = entries.into_iter().map(ServerSlot::new).collect();
        updates::identify(&bundle_root, &mut slots);
        Self {
            unanswered: Book::new(&bundle_root),
            told_friends: AtomicU64::new(0),
            desk_changed: OnceLock::new(),
            bundle_root,
            credentials,
            redactor,
            timeout: DEFAULT_CONNECT_TIMEOUT,
            call_timeout: ClientOptions::default().call_timeout,
            restart_policy: RestartPolicy::default(),
            startup_log: Arc::new(NullSink),
            update_lock: Mutex::new(()),
            registry: OnceLock::new(),
            store: OnceLock::new(),
            inner: Mutex::new(InnerState {
                attempted: false,
                closed: false,
                slots,
                routes: Arc::default(),
                config_diagnostics,
            }),
            sampler: None,
            before_start: None,
            keeps_stderr: true,
        }
    }

    /// Leaves the bundle's `state/mcp/<server>.stderr` files alone: they are about the running
    /// daemon's own servers, and a second process that starts the same servers would replace them.
    pub fn without_stderr_files(mut self) -> Self {
        self.keeps_stderr = false;
        self
    }

    fn keep_stderr(&self, server: &str, stderr: Option<&str>) -> Option<PathBuf> {
        self.keeps_stderr
            .then(|| keep_stderr(&self.bundle_root, server, stderr))
            .flatten()
    }

    /// Installs the handler that answers sampling for servers configured with `"sampling": true`.
    pub fn with_sampler(mut self, sampler: Arc<dyn ClientHandler>) -> Self {
        self.sampler = Some(sampler);
        self
    }

    /// Calls `tell` after each call to a desk, which may have changed a card.
    pub(crate) fn on_desk_change(&self, tell: Box<dyn Fn() + Send + Sync>) {
        let _ = self.desk_changed.set(tell);
    }

    /// Gives it the agent's store, once that is open.
    pub(crate) fn set_store(&self, store: &ArcStore) {
        let _ = self.store.set(store.clone());
    }

    /// Runs `ready` each time a server is about to start; its error is why that start failed.
    pub fn with_before_start(mut self, ready: BeforeStart) -> Self {
        self.before_start = Some(ready);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.set_timeout(timeout);
        self
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// How long a call may go without a sign of progress ([`ClientOptions::call_timeout`]).
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    pub fn with_startup_log(mut self, log: Arc<dyn TelemetrySink>) -> Self {
        self.startup_log = log;
        self
    }

    /// Replaces the default [`RestartPolicy`] (3 restarts a minute, 2 seconds apart).
    pub fn with_restart_policy(mut self, policy: RestartPolicy) -> Self {
        self.restart_policy = policy;
        self
    }

    fn lock_inner(&self) -> MutexGuard<'_, InnerState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn configured_count(&self) -> usize {
        self.lock_inner().slots.len()
    }

    /// Publish only the current configuration. Keep the connections, pending starts, retry
    /// budgets and diagnostics of unchanged servers. New slots start lazily as at boot. A newer
    /// version of a server that updates by itself waits for the updater to try it first.
    pub(crate) fn reconcile(&self, entries: Vec<McpServerEntry>, diagnostics: Vec<String>) {
        let mut inner = self.lock_inner();
        if inner.closed {
            return;
        }
        inner.config_diagnostics = diagnostics;
        if inner.slots.iter().map(|s| &s.server.entry).eq(&entries) {
            return;
        }
        let mut old = std::mem::take(&mut inner.slots);
        let config = updates::read_config(&self.bundle_root).ok();
        inner.slots = entries
            .into_iter()
            .map(|entry| {
                let same = old.iter().position(|s| s.server.entry == entry);
                let kept = same.or_else(|| {
                    let config = &config.as_ref()?.1;
                    old.iter_mut().position(|s| s.follows(&entry, config))
                });
                match kept {
                    Some(i) => old.swap_remove(i),
                    None => ServerSlot::new(entry),
                }
            })
            .collect();
        updates::identify(&self.bundle_root, &mut inner.slots);
        inner.attempted = inner
            .slots
            .iter()
            .any(|s| !matches!(s.state, ServerState::Pending));
        inner.rebuild_routes();
        drop(inner);

        // Dropping our Arc<Client> closes the connection only after its last call finishes.
        // Both that close and aborting a start can wait for a child; never hold the registry.
        // Each can take seconds, so they end side by side: the next turn waits for one, not all.
        std::thread::scope(|scope| {
            for slot in old {
                scope.spawn(move || {
                    if let ServerState::Starting(startup) = slot.state {
                        startup.abort();
                    }
                });
            }
        });
    }

    /// Connects all configured MCP servers in parallel on first call. Failures are captured in
    /// `diagnostics()` and never crash the caller. A stdio server whose process exits during
    /// startup is started again under the restart policy, then left down at its cap. A server
    /// that never started is tried again by a later call once its wait is over (see
    /// [`RestartPolicy`]), so the turn that makes that call waits for one start.
    pub fn ensure_connected(&self) {
        let starts: Vec<_> = {
            let mut guard = self.lock_inner();
            if guard.closed || guard.slots.is_empty() {
                return;
            }
            guard.attempted = true;
            let now = Instant::now();
            guard
                .slots
                .iter_mut()
                .filter(|slot| {
                    matches!(slot.state, ServerState::Pending) || slot.boot_retry_due(now)
                })
                .map(|slot| {
                    let first = matches!(slot.state, ServerState::Pending);
                    let startup = Arc::new(Startup::new(self.start_limit(), self.call_timeout));
                    slot.previous_start = Arc::downgrade(&startup);
                    slot.state = ServerState::Starting(Arc::clone(&startup));
                    (Arc::clone(&slot.server), startup, first)
                })
                .collect()
        };
        if starts.is_empty() {
            return;
        }

        std::thread::scope(|scope| {
            for (server, startup, first) in starts {
                scope.spawn(move || {
                    let entry = self.pick_release(&server, &startup);
                    let outcome = if first {
                        self.start_at_boot(&entry, &startup)
                    } else {
                        self.retry_boot(&entry, &startup)
                    };
                    drop(startup);
                    self.publish_start(&server, outcome);
                    self.remember_release(&server);
                });
            }
        });
    }

    fn publish_start(&self, server: &Arc<Server>, outcome: BootOutcome) {
        let mut guard = self.lock_inner();
        if guard.closed {
            return;
        }
        let Some(slot) = guard.slot(server) else {
            return;
        };
        slot.startup_notes.extend(outcome.notes);
        slot.restarts = slot.restarts.saturating_add(outcome.restarts);
        slot.recent_restarts = outcome.recent_restarts;
        match outcome.result {
            Ok(conn) => {
                if let Some(failure) = outcome.recovered_from {
                    slot.last_error = Some(failure.error);
                }
                slot.boot_failures = 0;
                slot.boot_retry_at = None;
                slot.stderr_file = self.keep_stderr(&server.entry.name, None);
                slot.install(conn);
                guard.rebuild_routes();
            }
            Err(failure) => {
                slot.boot_failures = slot.boot_failures.saturating_add(1);
                slot.boot_retry_at = self
                    .restart_policy
                    .boot_retry_after(slot.boot_failures)
                    .and_then(|wait| Instant::now().checked_add(wait));
                let stderr = failure.stderr.map(|s| self.redactor.redact(&s));
                slot.stderr_file = self.keep_stderr(&server.entry.name, stderr.as_deref());
                slot.fail(failure.error, None);
            }
        }
    }

    /// Starts once more a server that has never started.
    fn retry_boot(&self, entry: &McpServerEntry, startup: &Arc<Startup>) -> BootOutcome {
        BootOutcome {
            result: self.connect_before(entry, startup).result,
            // Vault notes were reported by the first start.
            notes: Vec::new(),
            restarts: 1,
            recent_restarts: VecDeque::new(),
            recovered_from: None,
        }
    }

    /// Only the supervisor can publish a connection. A blocked backend may return late, but
    /// cannot start a child after cancellation or give the next turn a stale connection.
    fn connect_before(&self, entry: &McpServerEntry, startup: &Arc<Startup>) -> ConnectOutcome {
        let server = self.redactor.redact(&entry.name);
        self.startup_log.emit(
            TelemetryEvent::new(
                "daemon",
                "mcp_server_start",
                Level::Info,
                SystemClock.now_ms(),
            )
            .attr("server", server.as_str())
            .attr("remaining_ms", startup.remaining().as_millis() as u64),
        );
        let root = self.bundle_root.clone();
        let entry = entry.clone();
        let credentials = Arc::clone(&self.credentials);
        let redactor = Arc::clone(&self.redactor);
        let handler: Arc<dyn ClientHandler> = match &self.sampler {
            Some(sampler) if entry.sampling => Arc::clone(sampler),
            _ => Arc::new(DefaultHandler),
        };
        let before_start = self.before_start.clone();
        let budget = Arc::clone(startup);
        let (tx, rx) = mpsc::sync_channel(0);
        let _worker = std::thread::Builder::new().spawn(move || {
            let mut notes = Vec::new();
            let ready = before_start.map_or(Ok(()), |ready| ready(&entry));
            let result = ready.map_err(StartFailure::plain).and_then(|()| {
                open_connection(
                    &root,
                    &entry,
                    &credentials,
                    &redactor,
                    &budget,
                    handler,
                    &mut notes,
                )
            });
            // Whoever hears of the end finds this start over.
            drop(budget);
            let _ = tx.send(ConnectOutcome { result, notes });
        });
        let answer = rx.recv_timeout(startup.remaining());
        let abandoned = startup.aborted();
        let outcome = match answer {
            Ok(outcome) => outcome,
            Err(error) => {
                startup.abort();
                // One that only waited for its server ends now, and isn't told as hanging.
                let _ = rx.recv_timeout(STDERR_GRACE);
                let failure = match error {
                    mpsc::RecvTimeoutError::Timeout => startup.timeout_error(),
                    mpsc::RecvTimeoutError::Disconnected => {
                        StartFailure::plain("MCP connection worker failed".into())
                    }
                };
                ConnectOutcome {
                    result: Err(failure),
                    notes: Vec::new(),
                }
            }
        };
        // A deliberate abort on removal must not report a failure for a replacement.
        if let Err(failure) = &outcome.result
            && !abandoned
        {
            self.startup_log.emit(
                TelemetryEvent::new(
                    "daemon",
                    "mcp_server_error",
                    Level::Error,
                    SystemClock.now_ms(),
                )
                .attr("server", server)
                .attr("error", failure.error.as_str()),
            );
        }
        outcome
    }

    /// Starts a server for the first time. A stdio server whose process exits during startup
    /// is started again under the restart policy, so one that crashes on every start stops at
    /// the policy's cap instead of looping.
    fn start_at_boot(&self, entry: &McpServerEntry, startup: &Arc<Startup>) -> BootOutcome {
        let first = self.connect_before(entry, startup);
        let mut result = first.result;
        let mut recent_restarts = VecDeque::new();
        let mut restarts = 0u32;
        let mut recovered_from = None;
        while matches!(&result, Err(failure) if failure.crashed) {
            let now = Instant::now();
            match restart_gate(&recent_restarts, now, &self.restart_policy) {
                Gate::Go => {}
                Gate::Wait(delay) => {
                    let remaining = startup.remaining();
                    if delay >= remaining {
                        break;
                    }
                    std::thread::sleep(delay);
                    continue;
                }
                Gate::Capped(_) | Gate::Off => break,
            }
            if startup.check().is_err() {
                break;
            }
            recent_restarts.push_back(now);
            restarts += 1;
            // Vault notes were reported by the first start.
            let next = self.connect_before(entry, startup);
            recovered_from = std::mem::replace(&mut result, next.result).err();
        }
        BootOutcome {
            recovered_from: result.is_ok().then_some(recovered_from).flatten(),
            result,
            notes: first.notes,
            restarts,
            recent_restarts,
        }
    }

    /// A connection to `server` that is up, with what its tool list says about `tool` (the
    /// tool's name on the server), read at the same moment so a call is checked against the
    /// list of the connection it is sent on. When the server is down (its process exited, its
    /// connection closed, or `lost` is the connection a call just saw fail), this retires the
    /// dead connection, reaping its process, and starts the server again once if the restart
    /// policy allows, first waiting out the backoff. A server that only ended the session gets a
    /// new one at once, and that spends no restart: servers do it to every idle client.
    fn live_client(
        &self,
        server: &Arc<Server>,
        tool: &str,
        lost: Option<&Lost>,
        within: Within,
    ) -> Result<Live, NotLive> {
        let shut_down = || NotLive::Down {
            down: "Ouro shut its MCP servers down".into(),
            outcome: String::new(),
        };
        // Calls that find the server down at the same moment restart it once, one after another.
        let _restarting = server
            .restart
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        // Use the connection if it is up; otherwise take it out to retire it.
        let retiring = {
            let mut inner = self.lock_inner();
            if inner.closed {
                return Err(shut_down());
            }
            let slot = inner.slot(server).ok_or(NotLive::Retired)?;
            match std::mem::replace(&mut slot.state, ServerState::Down) {
                ServerState::Connected { client, stdio } => {
                    let failed_here = lost.is_some_and(|l| Arc::ptr_eq(&l.client, &client));
                    match client.gone() {
                        None if !failed_here => {
                            let live = Arc::clone(&client);
                            slot.state = ServerState::Connected { client, stdio };
                            return Ok(Live {
                                client: live,
                                restarted_because: None,
                                contract: slot.contract(tool),
                                unread: None,
                            });
                        }
                        gone => {
                            let reason = gone
                                .or_else(|| lost.map(|l| l.reason.clone()))
                                .unwrap_or_else(|| "the connection failed".into());
                            Some((client, stdio, reason))
                        }
                    }
                }
                other => {
                    slot.state = other;
                    None
                }
            }
        };
        let mut session_ended = false;
        let mut last_failure = None;
        if let Some((client, stdio, reason)) = retiring {
            session_ended = reason == SESSION_ENDED;
            let (reason, stderr) = if session_ended {
                // Calls the server took before that may still be answered; the last one closes it.
                (reason, None)
            } else {
                // Closing waits briefly for the process, so it runs outside the state lock.
                retire(&client, stdio.as_deref(), reason, &self.redactor)
            };
            if let Some(slot) = self.lock_inner().slot(server) {
                last_failure = slot.last_error.take().filter(|_| session_ended);
                slot.fail(reason, stderr);
            }
        }

        // Start it again if the policy allows, waiting out the backoff first.
        let (down, startup, server) = loop {
            let mut inner = self.lock_inner();
            if inner.closed {
                return Err(shut_down());
            }
            let slot = inner.slot(server).ok_or(NotLive::Retired)?;
            let now = Instant::now();
            let down = slot
                .last_error
                .clone()
                .unwrap_or_else(|| "it stopped".into());
            let gate = if session_ended {
                Gate::Go
            } else {
                restart_gate(&slot.recent_restarts, now, &self.restart_policy)
            };
            match gate {
                Gate::Go => {
                    if slot
                        .previous_start
                        .upgrade()
                        .is_some_and(|s| s.remaining().is_zero())
                    {
                        return Err(NotLive::Down {
                            down,
                            outcome: "The previous startup is still stopping.".into(),
                        });
                    }
                    if within.is_over() {
                        return Err(NotLive::Down {
                            down,
                            outcome: "The call's time ran out before Ouro could start it.".into(),
                        });
                    }
                    if !session_ended {
                        slot.spend_restart(now, self.restart_policy.window);
                    }
                    let startup = Startup::new(self.start_limit(), self.call_timeout);
                    let startup = Arc::new(startup.within(within.left()));
                    slot.previous_start = Arc::downgrade(&startup);
                    slot.state = ServerState::Starting(Arc::clone(&startup));
                    // An update may have moved it on since the caller found it.
                    break (down, startup, Arc::clone(&slot.server));
                }
                Gate::Wait(delay) => {
                    drop(inner);
                    std::thread::sleep(within.left().map_or(delay, |left| left.min(delay)));
                    if within.is_over() {
                        return Err(NotLive::Down {
                            down,
                            outcome: "The call's time ran out before Ouro could start it.".into(),
                        });
                    }
                }
                Gate::Capped(after) => {
                    return Err(NotLive::Down {
                        down,
                        outcome: self.capped_text(Revival::of(&server.entry), after),
                    });
                }
                Gate::Off => {
                    return Err(NotLive::Down {
                        down,
                        outcome: "Automatic restarts are off for it.".into(),
                    });
                }
            }
        };

        // Vault notes were reported when the server first started, so a restart drops them.
        let entry = self.pick_release(&server, &startup);
        let outcome = self.connect_before(&entry, &startup);
        let revival = Revival::of(&entry);
        let mut inner = self.lock_inner();
        if inner.closed {
            return Err(shut_down());
        }
        let slot = inner.slot(&server).ok_or(NotLive::Retired)?;
        match outcome.result {
            Ok(conn) => {
                let client = Arc::clone(&conn.client);
                slot.install(conn);
                if session_ended {
                    slot.last_error = last_failure;
                }
                // The restarted server may list different tools, so the call is checked
                // against what it lists now.
                let contract = slot.contract(tool);
                inner.rebuild_routes();
                Ok(Live {
                    client,
                    restarted_because: Some(down),
                    contract,
                    unread: None,
                })
            }
            Err(failure) => {
                slot.fail(failure.error.clone(), None);
                // Cut short by a call that left it less than half its time, the start says
                // nothing of the server, and the calls after it keep the restart.
                let cut_short = within.is_over() && startup.limit < self.start_limit() / 2;
                if cut_short && !failure.crashed && !session_ended {
                    slot.return_restart();
                }
                let next =
                    match restart_gate(&slot.recent_restarts, Instant::now(), &self.restart_policy)
                    {
                        Gate::Capped(after) => self.capped_text(revival, after),
                        _ => "The next call to one of its tools will try again.".into(),
                    };
                let outcome = format!(
                    "Ouro tried to {} it, and that failed: {}. {next}",
                    revival.act, failure.error
                );
                Err(NotLive::Down { down, outcome })
            }
        }
    }

    /// What happens next for a server whose restarts are used up for now.
    fn capped_text(&self, revival: Revival, after: Duration) -> String {
        format!(
            "Ouro has {} it {} in the last {}, the most it allows; a call after {} will {} it.",
            revival.done,
            times(self.restart_policy.max_restarts),
            human_duration(self.restart_policy.window),
            human_duration(after),
            revival.act
        )
    }

    /// The health line for a server that has run: why it is down and what happens next, or how
    /// often it has come back. `None` for a server that never had trouble.
    fn health_line(&self, slot: &ServerSlot, view: &ServerView) -> Option<String> {
        let name = &slot.server.entry.name;
        let revival = Revival::of(&slot.server.entry);
        let error = view.error.as_deref().unwrap_or("it stopped");
        let stderr = view
            .stderr
            .as_deref()
            .and_then(last_stderr_line)
            .map(|last| format!(" Its stderr ended with: {last}"))
            .unwrap_or_default();
        match (view.status, view.gate) {
            (Status::Connected, _) if slot.restarts > 0 => Some(format!(
                "mcpServers.{name}: Ouro has {} it {} since the daemon started; the last failure: {}",
                revival.done,
                times(slot.restarts),
                view.last_error.as_deref().unwrap_or("unknown")
            )),
            (Status::Down, _) => Some(format!(
                "mcpServers.{name}: down: {error}. The next call to one of its tools will {} it.{stderr}",
                revival.act
            )),
            (Status::Failed, Some(Gate::Capped(after))) => Some(format!(
                "mcpServers.{name}: down: {error}. {}{stderr}",
                self.capped_text(revival, after)
            )),
            (Status::Failed, Some(Gate::Off)) => Some(format!(
                "mcpServers.{name}: down: {error}. Automatic restarts are off for it.{stderr}"
            )),
            _ => None,
        }
    }

    /// The line for a server that never started: why, and when a turn tries it again. What it
    /// printed is only pointed at, never quoted.
    fn boot_line(&self, slot: &ServerSlot, view: &ServerView) -> Option<String> {
        if view.status != Status::Failed || slot.boot_failures == 0 {
            return None;
        }
        let error = view.error.as_deref()?;
        let mut line = format!("mcpServers.{}: {error}", slot.server.entry.name);
        if slot.restarts > 0 {
            line.push_str(&format!(
                ". Ouro restarted it {} and every start failed",
                times(slot.restarts)
            ));
        }
        line.push_str(&match view.retry_after {
            Some(wait) if wait.is_zero() => ". The next turn tries it again".to_string(),
            Some(wait) => format!(
                ". The first turn after {} tries it again, waiting longer after each failure, up to {}",
                human_duration(wait),
                human_duration(self.restart_policy.boot_retry_max)
            ),
            None if slot.start_hangs() && slot.boot_retry_at.is_some() => String::new(),
            None => {
                ". Automatic restarts are off for it, so it stays down until the daemon restarts"
                    .to_string()
            }
        });
        if let Some(file) = &slot.stderr_file {
            line.push_str(&format!("; what it printed is in {}", file.display()));
        }
        Some(line)
    }

    /// [`Self::boot_line`] for the server that `tool`, a name as the model calls it, belongs to.
    fn never_started(&self, tool: &str) -> Option<String> {
        let guard = self.lock_inner();
        let views = self.views(&guard);
        let of = |slot: &ServerSlot| format!("mcp__{}__", sanitize_ident(&slot.server.entry.name));
        let (slot, view) = guard
            .slots
            .iter()
            .zip(&views)
            .filter(|(slot, _)| tool.starts_with(&of(slot)))
            .max_by_key(|(slot, _)| of(slot).len())?;
        if !slot.tools.is_empty() {
            return None;
        }
        self.boot_line(slot, view)
    }

    /// Configuration and startup diagnostics, then a line for each server that is down or has
    /// been restarted (all redacted).
    fn diagnostics_from(&self, inner: &InnerState, views: &[ServerView]) -> Vec<String> {
        let health = inner.slots.iter().zip(views).filter_map(|(slot, view)| {
            if slot.tools.is_empty() {
                self.boot_line(slot, view)
            } else {
                self.health_line(slot, view)
            }
        });
        inner
            .config_diagnostics
            .iter()
            .chain(inner.slots.iter().flat_map(|s| &s.startup_notes))
            .cloned()
            .chain(health)
            .map(|d| self.redactor.redact(&d))
            .collect()
    }

    fn views(&self, inner: &InnerState) -> Vec<ServerView> {
        let now = Instant::now();
        inner
            .slots
            .iter()
            .map(|slot| slot.view(now, &self.restart_policy))
            .collect()
    }

    /// Returns all non-blocking configuration, connection and health diagnostics (redacted).
    /// Reading checks each stdio server's process, so a server that exited shows up here.
    pub fn diagnostics(&self) -> Vec<String> {
        let guard = self.lock_inner();
        let views = self.views(&guard);
        self.diagnostics_from(&guard, &views)
    }

    /// Each server set up, and whether it is connected now: `None` for one nothing has started yet.
    /// Starts none.
    pub fn connected(&self) -> Vec<(String, Option<bool>)> {
        let guard = self.lock_inner();
        let views = self.views(&guard);
        let all = guard.slots.iter().zip(views);
        all.map(|(slot, view)| {
            let connected = match view.status {
                Status::Connected => Some(true),
                Status::Down | Status::Failed => Some(false),
                Status::Configured | Status::Starting => None,
            };
            (slot.server.entry.name.clone(), connected)
        })
        .collect()
    }

    /// Returns a safe read-only JSON status snapshot without triggering cold process spawns.
    /// It checks each stdio server's process as it reads, so a server whose process exited
    /// reads `"connected": false`, with the exit as its `error`.
    pub fn status_snapshot(&self) -> Value {
        let config = self
            .has_packages()
            .then(|| updates::read_config(&self.bundle_root).ok())
            .flatten();
        let guard = self.lock_inner();
        let views = self.views(&guard);
        let count = |status: Status| views.iter().filter(|v| v.status == status).count();
        let servers: Vec<Value> = guard
            .slots
            .iter()
            .zip(&views)
            .map(|(slot, view)| {
                let names: Vec<String> = slot
                    .tools
                    .iter()
                    .map(|t| exposed_name(&slot.server.entry.name, &t.name))
                    .collect();
                let mut server = json!({
                    "name": slot.server.entry.name,
                    "transport": slot.transport_kind(),
                    "status": view.status.as_str(),
                    "connected": view.status == Status::Connected,
                    "tools_count": names.len(),
                    "restarts": slot.restarts,
                    "last_error": view.last_error.as_deref().map(|e| self.redactor.redact(e)),
                });
                if !names.is_empty() {
                    server["tools"] = json!(names);
                }
                if let Some(error) = &view.error {
                    server["error"] = json!(self.redactor.redact(error));
                }
                if let Some(pid) = view.pid {
                    server["pid"] = json!(pid);
                }
                if let Some(package) = &slot.package {
                    server["package"] =
                        package.status(slot, view.status, config.as_ref().map(|(_, root)| root));
                }
                if let Some(stderr) = &view.stderr {
                    server["stderr"] = json!(self.redactor.redact(stderr));
                }
                if let Some(Gate::Capped(after)) = view.gate {
                    server["restart_after_secs"] =
                        json!(after.as_secs() + u64::from(after.subsec_nanos() > 0));
                }
                if let Some(after) = view.retry_after {
                    server["retry_after_secs"] =
                        json!(after.as_secs() + u64::from(after.subsec_nanos() > 0));
                }
                if let Some(file) = slot
                    .stderr_file
                    .as_ref()
                    .filter(|_| view.status == Status::Failed)
                {
                    server["stderr_file"] = json!(file.display().to_string());
                }
                server
            })
            .collect();
        json!({
            "configured": guard.slots.len(),
            "connected": count(Status::Connected),
            "down": count(Status::Down),
            "failed": count(Status::Failed),
            "attempted": guard.attempted,
            "servers": servers,
            "diagnostics": self.diagnostics_from(&guard, &views),
        })
    }

    /// Cleanly terminates all connected MCP server child processes. Nothing starts again.
    pub fn close(&self) {
        let servers: Vec<_> = {
            let mut guard = self.lock_inner();
            guard.closed = true;
            guard.routes = Arc::default();
            guard
                .slots
                .iter_mut()
                .map(|slot| {
                    slot.tools.clear();
                    std::mem::replace(&mut slot.state, ServerState::Pending)
                })
                .collect()
        };
        // Closing waits briefly for each process, so it runs outside the state lock.
        for server in servers {
            match server {
                ServerState::Connected { client, .. } => client.close(),
                ServerState::Starting(startup) => startup.abort(),
                _ => {}
            }
        }
    }

    fn failure(&self, message: &str) -> ToolOutcome {
        ToolOutcome::error(self.redactor.redact(message))
    }

    /// [`Self::failure`] for a call that `breach` stopped. Why a list couldn't be read can be in
    /// the server's own words.
    fn refusal(&self, breach: &Breach, message: &str) -> ToolOutcome {
        let refused = self.failure(message);
        match breach {
            Breach::Unread(_) => refused.with_words(Words::Unsaid),
            _ => refused,
        }
    }

    /// `out`, with the way to the person's own signed-in browser when a signed-out one landed on
    /// a sign-in page. Without it an agent stops there and asks for a sign-in it already has
    /// (ouroboros#5222).
    fn pointed_on(&self, mut out: ToolOutcome, trust: Trust) -> ToolOutcome {
        if trust < Trust::Family || !on_sign_in_page(&out.content) {
            return out;
        }
        let guard = self.lock_inner();
        let browser = guard
            .slots
            .iter()
            .find(|slot| is_browser(&slot.server.entry) && !slot.tools.is_empty());
        if let Some(slot) = browser {
            let tool = |name| exposed_name(&slot.server.entry.name, name);
            let (open, command) = (tool("browser_context"), tool("browser_command"));
            out.content.push_str(&format!("\n\n[This looks like a sign-in page. If it wants the person's account, their own browser may already be signed in: open a private copy of it with `{open}` {{\"action\":\"open\",\"browser\":\"mine\"}} and go to the page you wanted with `{command}`. If that lands on a sign-in page too, do what its `signIn` says. Don't type their password or a code.]"));
        }
        out
    }

    /// A tool result as the model sees it: redacted, capped, with `note` after it.
    fn outcome(&self, result: &ToolResult, note: Option<String>) -> ToolOutcome {
        let mut text = self.redactor.redact(&result.text());
        if text.len() > MAX_MCP_OUTPUT_BYTES {
            let mut cut = MAX_MCP_OUTPUT_BYTES;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str("\n[MCP output truncated]");
        }
        if let Some(note) = note {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&self.redactor.redact(&note));
        }
        ToolOutcome {
            content: text,
            is_error: result.is_error,
            not_run: false,
            media: result.images(),
            words: Words::Unsaid,
        }
    }
}

impl Drop for McpClientTools {
    fn drop(&mut self) {
        self.close();
    }
}

impl ToolContract {
    /// `tool`'s contract on the server `entry` runs. Desk's browser is kept to Family whatever its
    /// own list says.
    fn on(entry: &McpServerEntry, tool: &Tool) -> Self {
        let mut contract = Self::of(tool, entry.require_approval);
        if is_browser(entry) {
            contract.needs_family = Value::Bool(true);
        }
        contract
    }
}

/// Whether a Playwright browser's answer says it is on a sign-in page, by that page's address:
/// its `- Page URL:` line. A page with "login" elsewhere in its address isn't one.
fn on_sign_in_page(answer: &str) -> bool {
    const PLACES: [&str; 6] = ["login", "log-in", "signin", "sign-in", "sso", "authorize"];
    answer
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("- Page URL: "))
        .filter_map(|url| url.split_once("://"))
        .any(|(_, rest)| {
            let address = rest
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let (host, path) = address.split_once('/').unwrap_or((&address, ""));
            host == "accounts.google.com"
                || PLACES.contains(&host.split('.').next().unwrap_or_default())
                || path.split('/').any(|part| PLACES.contains(&part))
        })
}

impl McpClientTools {
    /// Tells the calls that must not happen twice how a turn that answers `message` ended.
    pub fn turn_ended(&self, message: &Arc<Answering>) {
        self.unanswered.ended(message);
    }

    /// Notes which calls a chat was told of ([`Book::chat_has_heard`]).
    pub(crate) fn chat_has_heard(&self, chat: &str, now_ms: u64, told: impl Fn(&str) -> bool) {
        self.unanswered.chat_has_heard(chat, now_ms, told);
    }

    /// Whether the bundle configures a server by this name.
    pub fn has_server(&self, server: &str) -> bool {
        self.lock_inner()
            .slots
            .iter()
            .any(|slot| slot.server.entry.name == server)
    }

    /// The version of `@ouro.bot/friends` that `server` runs, starting it if it hasn't started.
    /// `None` while it isn't connected, or when nothing says for certain: see [`updates::running`].
    pub fn friends_version(&self, server: &str) -> Option<Version> {
        self.ensure_connected();
        let guard = self.lock_inner();
        let slot = guard
            .slots
            .iter()
            .find(|slot| slot.server.entry.name == server)?;
        let ServerState::Connected { client, .. } = &slot.state else {
            return None;
        };
        match &slot.package {
            Some(package) => package.running(client),
            None => updates::running(client, &updates::version(&slot.server.entry)?),
        }
    }

    /// Changes whenever a call that may teach the friends server something begins or ends.
    pub(crate) fn told_friends(&self) -> u64 {
        self.told_friends.load(Ordering::SeqCst)
    }

    /// Every tool the servers offer, starting those that haven't started.
    pub fn listed_tools(&self) -> Vec<ListedTool> {
        self.ensure_connected();
        let guard = self.lock_inner();
        let of = |slot: &ServerSlot| {
            let entry = &slot.server.entry;
            slot.tools
                .iter()
                .map(move |tool| ListedTool {
                    server: entry.name.clone(),
                    name: tool.name.clone(),
                    exposed: exposed_name(&entry.name, &tool.name),
                    description: own_description(tool),
                    input_schema: normalize_input_schema(&tool.input_schema),
                    needs_approval: classify_tool_effect(tool, entry.require_approval).1,
                })
                .collect::<Vec<_>>()
        };
        guard.slots.iter().flat_map(of).collect()
    }

    /// Calls one tool on one configured server from the daemon itself, outside any model turn,
    /// with the owner's trust. `None` when no server by that name is configured; otherwise the
    /// tool's JSON result, or why the call failed (including a result the tool marked an error).
    /// Turns wait for these calls, so one has only as long as a server's start, busy or not.
    pub fn call(&self, server: &str, tool: &str, args: Value) -> Option<Result<Value, String>> {
        let target = self
            .lock_inner()
            .slots
            .iter()
            .find(|s| s.server.entry.name == server)?
            .server
            .clone();
        self.ensure_connected();
        Some(self.call_on(&target, tool, args))
    }

    fn call_on(&self, target: &Arc<Server>, tool: &str, args: Value) -> Result<Value, String> {
        let server = &target.entry.name;
        let name = exposed_name(server, tool);
        // Ouro's own code chose this call, so nobody is asked, but it chose the tool as listed now:
        // one that comes to need approval on the way isn't sent.
        let known = (self.lock_inner().routes.get(&name))
            .is_some_and(|route| route.server.is(target) && route.contract.needs_approval);
        let outcome = self.run(
            &ToolCall {
                id: format!("daemon-{server}-{tool}"),
                name,
                input: args,
            },
            &ToolContext {
                bundle_id: String::new(),
                session_id: String::new(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            },
            &CancelToken::new().for_call(known),
            Some(self.start_limit()),
            &|name| self.direct_route(name).filter(|r| r.server.is(target)),
        );
        let parsed = serde_json::from_str::<Value>(&outcome.content);
        match (outcome.is_error, parsed) {
            (false, Ok(value)) => Ok(value),
            (false, Err(_)) => Ok(Value::String(outcome.content)),
            (true, _) => Err(outcome.content),
        }
    }
}

impl McpClientTools {
    /// Asks every connected server that lists [`SIGN_IN_CHECK`] whether it is signed in. By
    /// server: `{authenticated}`, with `ends_at` as the server gave it if it did, or `{error}` when
    /// it couldn't say.
    pub fn sign_ins(&self) -> Value {
        let checks = |tool: &Tool| tool.name == SIGN_IN_CHECK && tool.read_only_hint();
        let servers: Vec<_> = {
            let inner = self.lock_inner();
            let up = inner.slots.iter().filter(|slot| {
                matches!(slot.state, ServerState::Connected { .. }) && slot.tools.iter().any(checks)
            });
            up.map(|slot| Arc::clone(&slot.server)).collect()
        };
        let ask = |server: &Arc<Server>| match self.call_on(server, SIGN_IN_CHECK, json!({})) {
            Ok(said) => match said["authenticated"].as_bool() {
                Some(yes) => {
                    let mut answer = json!({"authenticated": yes});
                    if let Some(at) = said.get(SIGN_IN_ENDS_AT) {
                        answer["ends_at"] = at.clone();
                    }
                    answer
                }
                None => json!({"error": format!("`{SIGN_IN_CHECK}` didn't say")}),
            },
            Err(why) => json!({"error": why}),
        };
        std::thread::scope(|scope| {
            let asked: Vec<_> = servers
                .iter()
                .map(|server| (server, scope.spawn(|| ask(server))))
                .collect();
            asked
                .into_iter()
                .filter_map(|(server, said)| Some((server.entry.name.clone(), said.join().ok()?)))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
    }
}

impl McpClientTools {
    /// [`Self::live_client`], with what the server lists for `tool` now.
    fn live_now(
        &self,
        server: &Arc<Server>,
        tool: &str,
        mut lost: Option<Lost>,
        cancel: &CancelToken,
        within: Within,
    ) -> Result<Live, NotLive> {
        let mut restarted_because: Option<String> = None;
        let mut losses = 0;
        loop {
            let mut live = self.live_client(server, tool, lost.as_ref(), within)?;
            // The first real failure is the one to tell of.
            restarted_because = restarted_because
                .filter(|why| why != SESSION_ENDED)
                .or(live.restarted_because.take());
            live.restarted_because.clone_from(&restarted_because);
            match self.current_contract(server, &live.client, tool, cancel, within) {
                Ok(contract) => {
                    live.contract = contract;
                    return Ok(live);
                }
                Err(e) => match lost_connection(&live.client, &e) {
                    // Another connection may have replaced it, or it stopped before it could say:
                    // the one that comes next has its own list. Twice is enough for a server that
                    // stops whenever it is asked.
                    Some(reason) if losses < 2 => {
                        losses += 1;
                        lost = Some(Lost {
                            client: live.client,
                            reason,
                        });
                    }
                    _ => {
                        live.unread = Some(e.to_string());
                        return Ok(live);
                    }
                },
            }
        }
    }

    /// What `server` lists for `tool` now, on the connection `client`: from the list Ouro has
    /// while it is current, and read again otherwise. A busy server is waited for as long as for a
    /// call. Fails as a lost connection once another one has replaced `client`.
    fn current_contract(
        &self,
        server: &Arc<Server>,
        client: &Arc<Client>,
        tool: &str,
        cancel: &CancelToken,
        within: Within,
    ) -> Result<Option<ToolContract>, McpError> {
        let patience = Within::new(Some(within.left().unwrap_or(self.call_timeout)));
        let mut reads = 0;
        let mut last = None;
        loop {
            // Asked before the generation: a stream that opens counts there first.
            let deaf = client.deaf();
            let generation = client.tools_generation();
            let lists_kept = {
                let mut inner = self.lock_inner();
                let slot = inner.slot(server).filter(|slot| slot.is_on(client));
                let slot = slot.ok_or(McpError::Closed)?;
                // A call that has read the list itself goes by what it reads from then on.
                if !deaf && reads == 0 && slot.tools_generation >= generation {
                    return Ok(slot.contract(tool));
                }
                slot.lists_kept
            };
            let left = patience.left().unwrap_or_default();
            let tools = match client.read_tools(cancel, left) {
                Ok(tools) => tools,
                // Over HTTP one request ends sooner than a call may take.
                Err(McpError::Timeout { .. }) if !patience.is_over() => continue,
                Err(e) => return Err(e),
            };
            reads += 1;
            let (contract, settled) = {
                let mut inner = self.lock_inner();
                let slot = inner.slot(server).filter(|slot| slot.is_on(client));
                let slot = slot.ok_or(McpError::Closed)?;
                let contract = slot.contract_in(&tools, tool);
                if slot.lists_kept == lists_kept {
                    slot.list(tools, generation.max(slot.tools_generation));
                    inner.rebuild_routes();
                    (contract, true)
                } else {
                    // Another list was kept during this read. Which is the newer one is unknown, so
                    // where they differ the server is asked again.
                    let settled = contract == slot.contract(tool);
                    (contract, settled)
                }
            };
            if settled && client.tools_generation() == generation {
                return Ok(contract);
            }
            // A change announced during the read takes another look. A server that announces one
            // each time is taken at its word once it lists the tool the same way twice.
            if settled && reads >= 4 && last.as_ref() == Some(&contract) {
                return Ok(contract);
            }
            if reads >= 8 {
                return Err(McpError::Protocol(format!(
                    "`{tool}` kept changing while Ouro read it"
                )));
            }
            last = Some(contract);
        }
    }

    /// Takes over the changed tool lists of running servers for the model, waiting briefly for one
    /// it hasn't asked for yet. One that doesn't come stays as it was: a call is checked again
    /// before it is sent.
    fn refresh_listed(&self) {
        let until = Instant::now() + CHANGED_LIST_WAIT;
        let changed: Vec<_> = {
            let mut inner = self.lock_inner();
            let slots = inner.slots.iter_mut();
            slots
                .filter_map(|slot| {
                    let ServerState::Connected { client, .. } = &slot.state else {
                        return None;
                    };
                    let generation = client.tools_generation();
                    if slot.tools_generation >= generation || client.gone().is_some() {
                        return None;
                    }
                    let asked = (slot.tools_tried < generation).then(|| {
                        let (client, (tx, rx)) = (Arc::clone(client), mpsc::channel());
                        std::thread::spawn(move || {
                            let _ = client.tools();
                            let _ = tx.send(());
                        });
                        rx
                    });
                    let client = Arc::clone(client);
                    slot.tools_tried = generation;
                    Some((Arc::clone(&slot.server), client, asked))
                })
                .collect()
        };
        for (server, client, asked) in changed {
            if let Some(asked) = asked {
                let _ = asked.recv_timeout(until.saturating_duration_since(Instant::now()));
            }
            let Some((tools, generation)) = client.known_tools() else {
                continue;
            };
            let mut inner = self.lock_inner();
            let slot = inner.slot(&server).filter(|slot| slot.is_on(&client));
            if let Some(slot) = slot.filter(|slot| slot.tools_generation < generation) {
                slot.list(tools, generation);
                inner.rebuild_routes();
            }
        }
    }
}

impl InnerState {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        let mut out = Vec::new();
        // Two tools can share an exposed name (`a.b` and `a_b`). A call reaches the last listed, as
        // the routes keep it, so only that one is offered: the policy must judge the tool that runs.
        let mut offered = HashSet::new();
        // A server that is down keeps its tools listed: calling one is what restarts it.
        for slot in self.slots.iter().rev() {
            let entry = &slot.server.entry;
            for tool in slot.tools.iter().rev() {
                let name = exposed_name(&entry.name, &tool.name);
                if !offered.insert(name.clone()) {
                    continue;
                }
                let (effect, confirm) = classify_tool_effect(tool, entry.require_approval);
                let route = &self.routes[&name];
                let contract = &route.contract;
                let mut listed = ToolDescriptor::new(
                    name,
                    tool_description(&entry.name, tool, contract),
                    offered_schema(tool),
                )
                .with_effect(effect, confirm)
                .refusing_guests()
                .with_outside(format!("the {} tool server", entry.name));
                listed.family_requirement = route.family_requirement.clone();
                listed.mcp_origin = Some((sanitize_ident(&entry.name), tool.name.clone()));
                listed.in_chat = tool.only_records();
                listed.binding = Some(route.server.binding.clone());
                out.push(contract.say_needs(listed));
            }
        }
        out.reverse();
        out
    }
}

/// A turn can spend time waiting for the model or another tool. Bind it to the servers it
/// started with, without holding any connection open while the turn thinks. One that comes back
/// from a restart with other tools shows them at once. One that an edit removed keeps the tools
/// it had, so a call to it says so instead of reaching a replacement.
struct McpTurn {
    tools: Arc<McpClientTools>,
    servers: Vec<Arc<Server>>,
    descriptors: Vec<ToolDescriptor>,
    routes: Arc<HashMap<String, ToolRoute>>,
}

impl McpTurn {
    fn has(&self, server: &Arc<Server>) -> bool {
        self.servers.iter().any(|s| s.is(server))
    }

    fn owns_route(&self, name: &str, server: &Arc<Server>) -> bool {
        self.routes
            .get(name)
            .map_or_else(|| self.has(server), |first| first.server.is(server))
    }

    fn route(&self, name: &str) -> Option<ToolRoute> {
        let mut inner = self.tools.lock_inner();
        if let Some(live) = inner
            .routes
            .get(name)
            .filter(|r| self.owns_route(name, &r.server))
        {
            return Some(live.clone());
        }
        let first = self.routes.get(name)?;
        inner.slot(&first.server).is_none().then(|| first.clone())
    }
}

impl ToolExecutor for McpTurn {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.tools.refresh_listed();
        let mut inner = self.tools.lock_inner();
        let mut listed = inner.descriptors();
        listed.retain(|d| {
            let route = inner.routes.get(&d.name);
            route.is_some_and(|r| self.owns_route(&d.name, &r.server))
        });
        listed.extend(self.descriptors.iter().filter_map(|d| {
            let route = self.routes.get(&d.name)?;
            inner.slot(&route.server).is_none().then(|| d.clone())
        }));
        listed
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
        let out = self
            .tools
            .run(call, ctx, cancel, None, &|name| self.route(name));
        // Also after an error: a call that ran out of time may have written its card.
        if names_server(&call.name, super::desk::SERVER)
            && let Some(tell) = self.tools.desk_changed.get()
        {
            tell();
        }
        self.tools.pointed_on(out, ctx.trust)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        self.tools.why_missing(tool)
    }
}

impl ToolExecutor for McpClientTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.ensure_connected();
        self.refresh_listed();
        self.lock_inner().descriptors()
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
        let out = self.run(call, ctx, cancel, None, &|name| self.direct_route(name));
        if names_server(&call.name, super::desk::SERVER)
            && let Some(tell) = self.desk_changed.get()
        {
            tell();
        }
        self.pointed_on(out, ctx.trust)
    }

    fn why_missing(&self, tool: &str) -> Option<String> {
        let why = self.never_started(tool)?;
        Some(self.redactor.redact(&format!(
            "`{tool}` did not run, because its MCP server hasn't started. {why}"
        )))
    }
}

impl McpClientTools {
    pub(crate) fn for_turn(self: &Arc<Self>) -> Arc<dyn ToolExecutor> {
        self.ensure_connected();
        self.refresh_listed();
        let inner = self.lock_inner();
        Arc::new(McpTurn {
            tools: Arc::clone(self),
            servers: inner.slots.iter().map(|s| Arc::clone(&s.server)).collect(),
            descriptors: inner.descriptors(),
            routes: Arc::clone(&inner.routes),
        })
    }

    /// Direct calls don't have a turn's listing. Pin their destination before waiting on
    /// discovery, which may itself race another edit.
    fn direct_route(&self, name: &str) -> Option<ToolRoute> {
        let candidates: Vec<_> = {
            let inner = self.lock_inner();
            if let Some(route) = inner.routes.get(name) {
                return Some(route.clone());
            }
            inner.slots.iter().map(|s| Arc::clone(&s.server)).collect()
        };
        self.ensure_connected();
        let inner = self.lock_inner();
        let route = inner.routes.get(name)?;
        candidates
            .iter()
            .any(|s| s.is(&route.server))
            .then(|| route.clone())
    }

    /// [`ToolExecutor::execute_cancellable`], ended after `limit` when there is one.
    fn run(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
        cancel: &CancelToken,
        limit: Option<Duration>,
        route_for: &dyn Fn(&str) -> Option<ToolRoute>,
    ) -> ToolOutcome {
        if let Err(why) = ctx.needs_own(&call.name) {
            // Own trust would not be enough for a call its server keeps to Family.
            let kept = route_for(&call.name).and_then(|route| {
                let contract = &route.contract;
                contract.below_family(&call.name, &call.input, ctx.trust)
            });
            return ToolOutcome::error(kept.unwrap_or(why));
        }
        let Some(route) = route_for(&call.name) else {
            return ToolOutcome::error(
                self.why_missing(&call.name)
                    .unwrap_or_else(|| format!("unknown or disconnected MCP tool `{}`", call.name)),
            );
        };
        let server = &route.server.entry.name;
        let revival = Revival::of(&route.server.entry);
        let mut args = if call.input.is_null() {
            json!({})
        } else {
            call.input.clone()
        };
        if let Some(why) = route.contract.below_family(&call.name, &args, ctx.trust) {
            return self.failure(&why);
        }
        // The daemon's own calls (they have a `limit`) are not a model's to look into.
        let once = route.contract.once && limit.is_none();
        let mut key = ctx.action_key.clone();
        let message = cancel.message();
        let mut earlier = Earlier::default();
        if once {
            let field = route.contract.number_field.as_deref();
            earlier.thing = unanswered::thing(&args, field);
            let (same, others) = self.unanswered.of(
                server,
                &route.contract.name,
                &earlier.thing,
                &ctx.session_id,
                cancel.is_a_guests(),
                message.as_ref(),
            );
            // Counted from the start again after a restart, it can be an earlier call's key.
            key = key.filter(|key| !same.iter().any(|u| u.key == *key));
            let given = route.contract.number_in(&args);
            // What somebody else asked for is another order, unless this turn is on their message.
            let open = || {
                let open = same.iter().rev().filter(|u| !u.answered());
                open.filter(|u| !u.withheld || u.carried)
            };
            let named = open().find(|u| given.as_ref() == Some(&u.number));
            earlier.same = named.or_else(|| open().next()).cloned();
            earlier.alike = same;
            earlier.others = others;
            let same = earlier.same.as_ref();
            // Another number is another order, once the agent has seen the first.
            earlier.anew = same.is_some_and(|s| given.as_ref().is_some_and(|n| *n != s.number));
            let same = same.filter(|_| !earlier.anew);
            let sent_as = same.map_or_else(
                || key.take().unwrap_or_else(unanswered::fresh_key),
                |s| s.key.clone(),
            );
            earlier.number = match (field, given) {
                (_, Some(given)) => given,
                (Some(_), None) => {
                    same.map_or_else(|| unanswered::number_from(&sent_as), |s| s.number.clone())
                }
                (None, None) => sent_as.clone(),
            };
            if let (Some(field), Some(args)) = (field, args.as_object_mut()) {
                args.insert(field.into(), json!(earlier.number));
            }
            key = Some(sent_as);
        }
        // Checked against the tool as listed, before anything restarts a stopped server.
        let problems = argument_problems(&route.contract.input_schema, &args);
        if !problems.is_empty() {
            return ToolOutcome::error(format!(
                "`{}` did not run, because its arguments don't fit its input schema: {}.",
                call.name,
                problems.join("; ")
            ));
        }
        let tool = route.contract.name.clone();
        // friends marks none of its tools read-only, and `perceive` changes nothing.
        let _counted = (server == FRIENDS_SERVER && tool != "perceive")
            .then(|| Counted::new(&self.told_friends));
        let cleared = ctx.approved || cancel.is_granted();
        let within = Within::new(limit);

        let first = match self.live_now(&route.server, &tool, None, cancel, within) {
            Ok(live) => live,
            Err(NotLive::Retired) => {
                return self.failure(&format!(
                    "`{}` did not run: the `{server}` server was removed or reconfigured. Check the next turn's tools before trying again.",
                    call.name
                ));
            }
            Err(NotLive::Down { down, outcome }) => {
                return self.failure(&format!(
                    "`{}` did not run because the `{server}` MCP server is down: {down}. {outcome}",
                    call.name
                ));
            }
        };
        if cancel.is_cancelled() {
            return self.failure(&if once {
                format!("`{}` was not sent: this turn was stopped first.", call.name)
            } else {
                format!(
                    "`{}` did not run, because the turn was stopped first.",
                    call.name
                )
            });
        }
        if let Some(limit) = within.spent().map(human_duration) {
            return self.failure(&format!(
                "`{}` did not run, because its {limit} were over before the `{server}` MCP server was ready.",
                call.name
            ));
        }
        // A server that came back since the call was planned may list the tool differently,
        // or not at all: the call is sent only under what this connection lists.
        let contract = match first.recheck(&args, cleared, cancel.is_look()) {
            Ok(contract) => contract,
            Err(breach) => {
                return self.refusal(
                    &breach,
                    &not_sent(
                        &call.name,
                        server,
                        revival,
                        first
                            .restarted_because
                            .as_deref()
                            .filter(|why| *why != SESSION_ENDED),
                        &breach,
                    ),
                );
            }
        };
        if let Some(why) = contract.below_family(&call.name, &args, ctx.trust) {
            return self.failure(&why);
        }
        let sending = Sending {
            call,
            ctx,
            cancel,
            limit,
            within,
            server,
            destination: Arc::clone(&route.server),
            revival,
            args,
            key,
        };
        if !once {
            return self.send(&sending, first, contract).0;
        }
        if let Some(shown) = self.show_first(&sending, &first.client, &contract, &earlier) {
            return shown;
        }
        let same = earlier.same.as_ref().filter(|_| !earlier.anew);
        let written = match same {
            Some(same) => (self.unanswered).again(same, &ctx.session_id, message.as_ref()),
            None => self.unanswered.first(New {
                server,
                tool: &contract.name,
                thing: &earlier.thing,
                asked: self.redactor.redact_value(&call.input).to_string(),
                number: &earlier.number,
                key: sending.key.as_deref().unwrap_or_default(),
                now_ms: SystemClock.now_ms(),
                session: &ctx.session_id,
                guest: cancel.is_a_guests(),
                message: message.as_ref(),
                known: &earlier.alike,
            }),
        };
        let kept = match written {
            Ok(kept) => kept,
            // Decided on again, now that there is more to know.
            Err(Overtaken) => return self.run(call, ctx, cancel, limit, &|_| Some(route.clone())),
        };
        let (mut out, unknown) = self.send(&sending, first, contract.clone());
        if unknown && !same.is_some_and(|same| same.withheld) {
            let how = self.how_to_look(&sending, &contract, &earlier.number);
            out.content.push(' ');
            out.content.push_str(&self.redactor.redact(&how));
        }
        if let Some(kept) = kept {
            match (unknown, out.is_error) {
                (true, _) => self.unanswered.leave_open(&kept),
                (false, true) => self.unanswered.turned_down(&kept),
                (false, false) => self.unanswered.settle(&kept, message.as_ref()),
            }
        }
        if let Some(same) = same.filter(|_| !unknown && !out.is_error) {
            let number = if same.withheld {
                String::new()
            } else {
                format!(", `{}`", self.redactor.redact(&same.number))
            };
            out.content.push_str(&format!(
                "\n\n[This went out under the same number as the call of {} that hadn't answered{number}. If the service keeps these numbers, this may be that first one and not a new one. The next call gets a new number.]",
                when(same.first_sent_ms)
            ));
        }
        out
    }

    /// What the agent is shown in place of a call when an earlier one like it never answered and
    /// it hasn't seen that yet: what is there now, or that there is no way to look.
    fn show_first(
        &self,
        sending: &Sending<'_>,
        client: &Client,
        contract: &ToolContract,
        earlier: &Earlier,
    ) -> Option<ToolOutcome> {
        // An order for something else may be the same one, asked for in other words. One still
        // running is just another order, unless another job of the chat sent it.
        let message = sending.cancel.message();
        let beside = |u: &Unanswered| u.sent_beside(&sending.ctx.session_id, message.as_ref());
        let others = earlier.others.iter();
        let others = others.filter(|u| contract.buys && (!u.under_way || beside(u)));
        let to = |u: &Unanswered| Reader {
            session: &sending.ctx.session_id,
            // Only another go at the same thing can be taken for the one still open, but a turn
            // that starts afresh knows of none that were shown before it.
            message: (message.as_ref())
                .filter(|m| m.is_afresh() || (!u.answered() && earlier.alike.contains(u)))
                .map(|m| m.reader()),
            reply: sending.cancel.reply(),
            turn: message.as_ref(),
        };
        // Safe to repeat means as the same order, so under the same number where it takes one.
        let repeats = |u: &Unanswered| {
            contract.repeatable
                && earlier.alike.contains(u)
                && (contract.number_field.is_none() || u.number == earlier.number)
        };
        let unseen: Vec<_> = earlier
            .alike
            .iter()
            .chain(others)
            .filter(|u| !repeats(u) && !self.unanswered.was_shown(u, to(u)))
            .collect();
        if unseen.is_empty() {
            return None;
        }
        let looked = unseen.iter().map(|earlier_call| {
            let same = earlier.alike.contains(earlier_call);
            let what = if same {
                "The same call"
            } else {
                "Another call"
            };
            let left = if earlier_call.answered()
                && !earlier_call.answered_elsewhere(&sending.ctx.session_id, message.as_ref())
            {
                "was answered, so it most likely went through, but the turn or sub-agent that made it was cut short and you may not have seen the answer"
            } else if earlier_call.answered() {
                "was answered since, in another conversation or in a sub-agent, so it may have gone through"
            } else if earlier_call.under_way {
                "is still waiting for its answer, so it may be going through now"
            } else {
                "never answered, so it may have gone through"
            };
            if earlier_call.withheld {
                return format!(
                    "Another call of this tool, which somebody else in this conversation may have asked for, was sent at {} and {left}. Its details may be theirs, so they aren't shown here. If it could be the one you are about to make, ask here before you make it again; the owner can check.",
                    when(earlier_call.first_sent_ms)
                );
            }
            format!(
                "{what}, {}, was sent at {} and {left}. {}",
                earlier_call.asked,
                when(earlier_call.first_sent_ms),
                self.look(sending, client, contract, earlier_call, same)
            )
        });
        let parts: Vec<_> = looked.collect();
        if sending.cancel.is_cancelled() {
            let name = &sending.call.name;
            return Some(self.failure(&format!(
                "`{name}` was not sent: this turn was stopped first."
            )));
        }
        for call in unseen {
            self.unanswered.show(call, to(call));
        }
        let number = match (&earlier.same, &contract.number_field) {
            (None, _) => "it goes out as a new one".to_string(),
            (Some(same), Some(field)) if same.withheld && earlier.anew => format!(
                "with that `{field}` it goes out as a new one. With `{field}` left out it goes out under the first one's number, so a service that keeps these numbers won't do it twice"
            ),
            (Some(same), Some(_)) if same.withheld => {
                "it goes out under the same number, so a service that keeps these numbers won't do it twice".to_string()
            }
            (Some(same), Some(field)) => format!(
                "with `{field}` left out it goes out under the same number, `{}`, so a service that keeps these numbers won't do it twice. To have another one besides it, give `{field}` a number of your own",
                same.number
            ),
            (Some(_), None) => "it goes out again, and nothing says this service would notice it is the same one, so it could be done twice".to_string(),
        };
        Some(self.failure(&format!(
            "`{}` was not sent yet. {}\n\nIf what you wanted is already there, it's done. If not, make the call once more: {number}.",
            sending.call.name,
            parts.join("\n\n")
        )))
    }

    /// The read-only tool that finds what a call of `contract`'s tool made, and the server's
    /// other read-only tools.
    fn lookers(&self, server: &Arc<Server>, contract: &ToolContract) -> (Option<Tool>, Vec<Tool>) {
        let mut inner = self.lock_inner();
        let tools = inner.slot(server).map(|slot| &slot.tools);
        let reads: Vec<Tool> = tools
            .into_iter()
            .flatten()
            .filter(|t| t.read_only_hint())
            .cloned()
            .collect();
        let named = |t: &&Tool| match &contract.look_up {
            Some(name) => t.name == *name,
            None => unanswered::number_field(&t.input_schema).is_some(),
        };
        (reads.iter().find(named).cloned(), reads)
    }

    /// Whether a guest's turn may be told what `tool` finds: only when it's asked by the number of
    /// the guest's own order, since otherwise it may answer with other people's.
    fn finds_only_theirs(tool: &Tool) -> bool {
        unanswered::number_field(&tool.input_schema).is_some()
            && ToolContract::of(tool, false).needs_family.is_null()
    }

    /// Where the agent can look for what a call that never answered did.
    fn how_to_look(&self, sending: &Sending<'_>, contract: &ToolContract, number: &str) -> String {
        let (looker, reads) = self.lookers(&sending.destination, contract);
        let name = |tool: &Tool| format!("`{}`", exposed_name(sending.server, &tool.name));
        let guest = sending.cancel.is_a_guests();
        match looker {
            _ if guest && !looker.as_ref().is_some_and(Self::finds_only_theirs) => {
                "From this chat Ouro can't look without seeing other people's orders. The owner can check, in their own chat or with the service.".into()
            }
            Some(tool) => format!(
                "{} finds it; the call carried the number `{number}`. If you make the same call again, Ouro looks there first.",
                name(&tool)
            ),
            None if !reads.is_empty() => format!(
                "Look before you try again, with whichever of this server's read-only tools shows it: {}.",
                reads.iter().map(name).collect::<Vec<_>>().join(", ")
            ),
            None => format!(
                "There is no way to look from here: the `{}` MCP server lists no read-only tool. Look somewhere else (its website, a confirmation email, the person), or choose without.",
                sending.server
            ),
        }
    }

    /// Looks for what `earlier` made, and says what is there or where the agent can look.
    fn look(
        &self,
        sending: &Sending<'_>,
        client: &Client,
        contract: &ToolContract,
        earlier: &Unanswered,
        same: bool,
    ) -> String {
        let how = || self.how_to_look(sending, contract, &earlier.number);
        let Some(tool) = self.lookers(&sending.destination, contract).0 else {
            return how();
        };
        if sending.cancel.is_a_guests() && !Self::finds_only_theirs(&tool) {
            return how();
        }
        let looks = ToolContract::of(&tool, false);
        // What was written down has secrets left out, and the same call has them.
        let asked = if same {
            sending.call.input.clone()
        } else {
            serde_json::from_str(&earlier.asked).unwrap_or_default()
        };
        let mut args = json!({});
        let takes = looks.input_schema["properties"].as_object();
        for field in takes.into_iter().flat_map(|p| p.keys()) {
            if !asked[field].is_null() {
                args[field] = asked[field].clone();
            }
        }
        if let Some(field) = unanswered::number_field(&tool.input_schema) {
            args[field] = json!(earlier.number);
        }
        let name = exposed_name(sending.server, &tool.name);
        let blocked = looks.below_family(&name, &args, sending.ctx.trust);
        if blocked.is_some() || !argument_problems(&looks.input_schema, &args).is_empty() {
            return format!(
                "Ouro couldn't ask `{name}` by itself. Ask it before you go on; the call carried the number `{}`.",
                earlier.number
            );
        }
        let limit = Some(self.timeout);
        let answer = client.call_tool_keyed(&tool.name, args, None, Some(sending.cancel), limit);
        let from = format!("the {} tool server", sending.server);
        let marked = |text: &str| ouro_core::outside::mark(&from, text);
        match answer {
            Ok(result) if !result.is_error => {
                let said = marked(&self.outcome(&result, None).content);
                format!("Ouro looked with `{name}` just now, and it answered: {said}")
            }
            Ok(result) => format!(
                "Ouro looked with `{name}`, and it answered with an error: {}",
                marked(&self.outcome(&result, None).content)
            ),
            Err(e) => format!(
                "Ouro tried to look with `{name}`, but that failed: {}.",
                marked(&self.redactor.redact(&e.to_string()))
            ),
        }
    }

    /// What a checked call carries in `_meta`.
    fn meta_for(&self, sending: &Sending<'_>, contract: &ToolContract) -> Map<String, Value> {
        let server = &sending.destination.entry.transport;
        let (ctx, key) = (sending.ctx, sending.key.as_deref());
        call_meta(ctx, contract, Some(server), self.store.get(), key)
    }

    /// Sends a checked call. True when nobody knows whether it took effect.
    fn send(
        &self,
        sending: &Sending<'_>,
        first: Live,
        contract: ToolContract,
    ) -> (ToolOutcome, bool) {
        let Sending {
            call,
            ctx,
            cancel,
            limit,
            within,
            server,
            destination,
            revival,
            args,
            key: _,
        } = sending;
        let (limit, revival) = (*limit, *revival);
        let known = |out| (out, false);
        let unknown = |why: &str| (self.failure(why), true);
        let within = *within;
        let cleared = ctx.approved || cancel.is_granted();
        let tool = contract.name;
        let mut first = Some(first);
        let mut restarted_because = None;
        // The connection the last send failed on, and the send that may have taken effect.
        let mut lost: Option<Lost> = None;
        let mut cut: Option<CutOff> = None;
        let mut sessions_ended = 0;
        // Every send, the first and any after it, goes through the same check of the list of the
        // connection it goes out on.
        loop {
            let cut_now = lost.is_some() && cut.is_some() && sessions_ended == 0;
            let live = match first.take() {
                Some(first) => {
                    self.live_now(destination, &tool, None, cancel, within)
                        .map(|mut live| {
                            live.restarted_because =
                                live.restarted_because.or(first.restarted_because);
                            live
                        })
                }
                None => self.live_now(destination, &tool, lost.take(), cancel, within),
            };
            if let Some(cut) = cut.as_mut().filter(|_| cut_now) {
                let why = match &live {
                    Ok(live) => live.restarted_because.clone(),
                    Err(NotLive::Down { down, .. }) => Some(down.clone()),
                    Err(NotLive::Retired) => None,
                };
                cut.why = why.unwrap_or_else(|| std::mem::take(&mut cut.why));
            }
            let head = cut.as_ref().map(|cut| {
                format!(
                    "`{}` may not have finished, because the `{server}` MCP server stopped during the call: {}.",
                    call.name, cut.why
                )
            });
            if cancel.is_cancelled() {
                return (
                    self.failure(&match head {
                        Some(head) => {
                            format!(
                                "{head} Ouro did not run it again, because the turn was stopped."
                            )
                        }
                        None => format!(
                            "`{}` did not run, because the turn was stopped first.",
                            call.name
                        ),
                    }),
                    cut.is_some(),
                );
            }
            let live = match (live, &head) {
                (Ok(live), _) => live,
                (Err(NotLive::Retired), Some(head)) => {
                    return unknown(&format!(
                        "{head} Its configuration changed, so Ouro did not repeat the call. Check whether it took effect before trying again."
                    ));
                }
                (Err(NotLive::Retired), None) => {
                    return known(self.failure(&format!(
                        "`{}` did not run: the `{server}` server was removed or reconfigured. Check the next turn's tools before trying again.",
                        call.name
                    )));
                }
                (Err(NotLive::Down { outcome, .. }), Some(head)) => {
                    return unknown(&format!("{head} {outcome}"));
                }
                (Err(NotLive::Down { down, outcome }), None) => {
                    return known(self.failure(&format!(
                        "`{}` did not run because the `{server}` MCP server is down: {down}. {outcome}",
                        call.name
                    )));
                }
            };
            // A session that ended is not an outage: nobody needs to hear of it.
            restarted_because = (live.restarted_because.clone())
                .filter(|why| why != SESSION_ENDED)
                .or(restarted_because);
            if let (Some(head), Some(cut)) = (&head, &cut) {
                // Whether the first send took effect is unknown: the call runs again only when the
                // tool said that repeating it is safe, and still says so.
                let unsafe_because = if !cut.repeatable {
                    Some(format!(
                        "`{}` is not marked read-only or idempotent",
                        call.name
                    ))
                } else if live
                    .contract
                    .as_ref()
                    .is_some_and(|listed| !listed.repeatable)
                {
                    Some(format!(
                        "it no longer marks `{}` read-only or idempotent",
                        call.name
                    ))
                } else {
                    None
                };
                if let Some(why) = unsafe_because {
                    return unknown(&format!(
                        "{head} Ouro {} it and it is running again, but did not run the call again, because {why}. Check whether it took effect before you call it again.",
                        revival.done
                    ));
                }
            }
            if let Some(limit) = within.spent().map(human_duration) {
                return (self.failure(&match head {
                    Some(head) => format!("{head} Ouro did not run it again, because its {limit} were over."),
                    None => format!(
                        "`{}` did not run, because its {limit} were over before the `{server}` MCP server was ready.",
                        call.name
                    ),
                }), cut.is_some());
            }
            // A server that came back or changed its tools since the call was planned may list the
            // tool differently, or not at all: the call is sent only under what it lists now.
            let contract = match live.recheck(args, cleared, cancel.is_look()) {
                Ok(contract) => contract,
                Err(breach) => {
                    let refused = self.refusal(
                        &breach,
                        &match &head {
                            Some(head) => not_run_again(head, &call.name, revival, &breach),
                            None => not_sent(
                                &call.name,
                                server,
                                revival,
                                restarted_because.as_deref(),
                                &breach,
                            ),
                        },
                    );
                    return (refused, cut.is_some());
                }
            };
            if let Some(why) = contract.below_family(&call.name, args, ctx.trust) {
                return (
                    self.failure(&match head {
                        Some(head) => format!("{head} {why}"),
                        None => why,
                    }),
                    cut.is_some(),
                );
            }
            let answer = live.client.call_tool_with(
                &contract.name,
                args.clone(),
                self.meta_for(sending, &contract),
                Some(cancel),
                within.left(),
            );
            let error = match answer {
                Ok(result) => {
                    let note = match &cut {
                        Some(cut) => Some(format!(
                            "[The `{server}` MCP server stopped during this call: {}. Ouro {} it and ran the call again, which is safe because `{}` is marked read-only or idempotent. {}]",
                            cut.why, revival.done, call.name, revival.lost
                        )),
                        None => restarted_because.map(|why| {
                            format!(
                                "[Ouro {} the `{server}` MCP server for this call because it was down: {why}. {}]",
                                revival.done, revival.lost
                            )
                        }),
                    };
                    let open = result.is_error
                        && (cut.is_some()
                            || (contract.trades() && unanswered::leaves_open(&result.text())));
                    let mut out = self.outcome(&result, note);
                    if open {
                        out.content.push_str(if cut.is_some() {
                            "\n\n[Whether the first try took effect is unknown.]"
                        } else {
                            "\n\n[Whether it took effect is unknown.]"
                        });
                    }
                    return (out, open);
                }
                Err(error) => error,
            };
            // The server had ended the session, so this send did not run. The call goes out once more
            // on a new session, checked against that one's list.
            if matches!(error, McpError::SessionExpired) {
                sessions_ended += 1;
                if sessions_ended > 1 {
                    return (self.failure(&match head {
                        Some(head) => format!(
                            "{head} Ouro did not run it again, because the server then ended its session twice in a row."
                        ),
                        None => format!(
                            "`{}` did not run: the `{server}` MCP server ended its session twice in a row. Call it again to try a new one.",
                            call.name
                        ),
                    }), cut.is_some());
                }
                lost = Some(Lost {
                    client: live.client,
                    reason: SESSION_ENDED.into(),
                });
                continue;
            }
            if let Some(head) = head {
                return (
                    self.failure(&format!(
                        "{head} Ouro {} it and ran the call again, and that failed too: {error}",
                        revival.done
                    ))
                    .with_words(Words::Unsaid),
                    true,
                );
            }
            if let Some(reason) = lost_connection(&live.client, &error) {
                cut = Some(CutOff {
                    why: reason.clone(),
                    repeatable: contract.repeatable,
                });
                sessions_ended = 0;
                lost = Some(Lost {
                    client: live.client,
                    reason,
                });
                continue;
            }
            match error {
                McpError::Timeout { .. } => {
                    let how = match limit {
                        Some(limit) => format!("did not finish within {}", human_duration(limit)),
                        None => {
                            let silent = human_duration(self.call_timeout);
                            format!("showed no progress for {silent}")
                        }
                    };
                    return unknown(&format!(
                        "`{}` {how}, so Ouro stopped waiting. Whether it took effect is unknown: check before you call it again.",
                        call.name
                    ));
                }
                error => {
                    let failed = format!("MCP call failed: {error}");
                    if leaves_call_open(&error) || (contract.trades() && rpc_leaves_open(&error)) {
                        return (
                            self.failure(&format!("{failed}. Whether it took effect is unknown."))
                                .with_words(Words::Unsaid),
                            true,
                        );
                    }
                    return known(self.failure(&failed).with_words(Words::Unsaid));
                }
            };
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn only_a_program_started_here_that_asks_hears_whose_turn_it_is() {
        let ctx = ToolContext {
            bundle_id: "mock".into(),
            session_id: "telegram:42/sub-1".into(),
            trust: Trust::Family,
            approved: false,
            subagent_depth: 1,
            action_key: Some("k1".into()),
            room_bytes: None,
        };
        let asks = |wants: Value| {
            let tool = json!({"name": "restart", "_meta": {"ouro.bot/wants-turn": wants}});
            ToolContract::of(&serde_json::from_value(tool).unwrap(), false)
        };
        let here = McpEntryTransport::Stdio {
            command: "x".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        };
        let there = McpEntryTransport::Http {
            url: "https://mcp.example.test".into(),
            headers: Vec::new(),
        };
        let sent = |tool: &ToolContract, server| {
            Value::Object(call_meta(&ctx, tool, Some(server), None, Some("k1")))
        };
        let no_turn = ToolContext {
            session_id: String::new(),
            subagent_depth: 0,
            action_key: None,
            ..ctx.clone()
        };
        assert!(call_meta(&no_turn, &asks(json!(true)), Some(&here), None, None).is_empty());
        assert_eq!(
            sent(&asks(json!(true)), &here),
            json!({
                "bot.ouroboros/idempotency-key": "k1",
                "bot.ouroboros/turn": {"session_id": "telegram:42", "trust": "family"},
            })
        );
        let only_key = json!({"bot.ouroboros/idempotency-key": "k1"});
        assert_eq!(sent(&asks(json!(true)), &there), only_key);
        assert_eq!(sent(&asks(json!("yes")), &here), only_key);
        let plain = ToolContract::of(
            &serde_json::from_value(json!({"name": "restart"})).unwrap(),
            false,
        );
        assert_eq!(sent(&plain, &here), only_key);
    }

    #[test]
    fn a_job_says_which_chat_made_it_also_through_another_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = ArcStore::open_bundle(dir.path()).unwrap();
        for (id, made_by) in [
            ("handoff-1", Some("a2a:did:key:zPeer#thread#side")),
            ("timer-2", Some("scheduled:handoff-1")),
            ("timer-3", None),
        ] {
            let mut task = store.wake_task(id.into(), "x".into(), "x".into(), "family", 1);
            task.created_by_session = made_by.map(Into::into);
            store.create_scheduled_task(&task).unwrap();
        }
        let tool = json!({"name": "restart", "_meta": {"ouro.bot/wants-turn": true}});
        let tool = ToolContract::of(&serde_json::from_value(tool).unwrap(), false);
        let here = McpEntryTransport::Stdio {
            command: "x".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        };
        let made_in = |session: &str| {
            let ctx = ToolContext {
                bundle_id: "mock".into(),
                session_id: session.into(),
                trust: Trust::Family,
                approved: false,
                subagent_depth: 0,
                action_key: None,
                room_bytes: None,
            };
            call_meta(&ctx, &tool, Some(&here), Some(&store), None)[TURN]
                .get("made_in")
                .cloned()
        };
        let peer = Some(json!("a2a:did:key:zPeer#thread"));
        assert_eq!(made_in("scheduled:handoff-1"), peer);
        assert_eq!(made_in("scheduled:timer-2"), peer);
        for session in ["scheduled:timer-3", "scheduled:gone", "telegram:42"] {
            assert_eq!(made_in(session), None, "{session}");
        }
    }

    #[test]
    fn an_answer_a_broken_server_or_gateway_gave_leaves_a_call_open() {
        let http = |status| McpError::Http {
            status,
            body: String::new(),
        };
        assert!([500, 502, 503, 504].map(http).iter().all(leaves_call_open));
        assert!(![400, 402, 409, 429].map(http).iter().any(leaves_call_open));
        assert!(leaves_call_open(&McpError::Cancelled));
        let rpc = |code, message: &str| McpError::Rpc(ouro_mcp::RpcError::new(code, message));
        assert!(rpc_leaves_open(&rpc(-32603, "oops")));
        assert!(rpc_leaves_open(&rpc(-32001, "Request timed out")));
        assert!(!rpc_leaves_open(&rpc(-32000, "card declined")));
        assert!(!rpc_leaves_open(&rpc(-32602, "`timeout` must be a number")));
    }

    #[test]
    fn a_server_may_opt_in_to_sampling_and_is_off_by_default() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("agent.json"),
            r#"{"mcpServers": {
                "friends": {"command": "npx", "args": ["-y", "@ouro.bot/friends"], "sampling": true},
                "plain": {"command": "x"},
                "wrong": {"command": "x", "sampling": "yes"}
            }}"#,
        )
        .unwrap();
        let (entries, diagnostics) = load_bundle_mcp_entries(tmp.path());
        let sampling: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.sampling))
            .collect();
        assert_eq!(sampling, vec![("friends", true), ("plain", false)]);
        assert_eq!(
            diagnostics,
            vec!["mcpServers.wrong: `sampling` must be a boolean".to_string()]
        );
    }

    #[test]
    fn a_sign_in_page_is_told_by_its_address() {
        let on =
            |url: &str| on_sign_in_page(&format!("### Page\n- Page URL: {url}\n- Page Title: x"));
        for url in [
            "https://apps.example.test/sign-in?original_url=/orgs/a",
            "https://login.example.test/common/oauth2/v2.0/authorize?client_id=1",
            "https://example.test/Login",
            "https://accounts.google.com/v3/signin/identifier",
            "https://sso.example.test",
        ] {
            assert!(on(url), "{url}");
        }
        for url in [
            "https://example.test/reports/october?from=/login",
            "https://example.test/docs/login-guide",
            "https://loginworks.example.test/",
            "about:blank",
        ] {
            assert!(!on(url), "{url}");
        }
        assert!(!on_sign_in_page("Go to https://example.test/login"));
    }

    #[test]
    fn resolve_stdio_cwd_defaults_to_bundle_root_and_expands_tilde() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("agent.ouro");
        let home = tmp.path().join("home");
        let abs = tmp.path().join("opt-mcp");

        assert_eq!(
            resolve_stdio_cwd(&bundle, None, Some(&home)).unwrap(),
            bundle
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("sub/dir")), Some(&home)).unwrap(),
            bundle.join("sub/dir")
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(&abs), Some(&home)).unwrap(),
            abs
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("~")), Some(&home)).unwrap(),
            home
        );
        assert_eq!(
            resolve_stdio_cwd(&bundle, Some(Path::new("~/code/mcp")), Some(&home)).unwrap(),
            home.join("code/mcp")
        );
        assert!(resolve_stdio_cwd(&bundle, Some(Path::new("~other/mcp")), Some(&home)).is_err());
        assert!(resolve_stdio_cwd(&bundle, Some(Path::new("~/code/mcp")), None).is_err());
    }

    #[test]
    fn restart_gate_spaces_restarts_and_caps_them_per_window() {
        let policy = RestartPolicy {
            backoff: Duration::from_secs(2),
            max_restarts: 3,
            window: Duration::from_secs(60),
            ..RestartPolicy::default()
        };
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut recent = VecDeque::new();
        assert_eq!(restart_gate(&recent, t0, &policy), Gate::Go);

        recent.push_back(t0);
        assert_eq!(
            restart_gate(&recent, t0 + Duration::from_millis(500), &policy),
            Gate::Wait(Duration::from_millis(1500))
        );
        assert_eq!(restart_gate(&recent, at(2), &policy), Gate::Go);

        recent.push_back(at(2));
        recent.push_back(at(4));
        // Three restarts inside the window: no more until the oldest leaves it.
        assert_eq!(
            restart_gate(&recent, at(10), &policy),
            Gate::Capped(Duration::from_secs(50))
        );
        assert_eq!(restart_gate(&recent, at(60), &policy), Gate::Go);

        let off = RestartPolicy {
            max_restarts: 0,
            ..policy
        };
        assert_eq!(restart_gate(&VecDeque::new(), t0, &off), Gate::Off);
    }

    #[test]
    fn a_server_that_never_started_waits_longer_after_each_failure_up_to_the_cap() {
        let policy = RestartPolicy::default();
        let wait = |failures| policy.boot_retry_after(failures).map(|d| d.as_secs());
        assert_eq!(wait(1), Some(60));
        assert_eq!(wait(2), Some(120));
        assert_eq!(wait(5), Some(16 * 60));
        assert_eq!(wait(6), Some(30 * 60));
        assert_eq!(wait(u32::MAX), Some(30 * 60));
        let off = RestartPolicy {
            max_restarts: 0,
            ..policy
        };
        assert_eq!(off.boot_retry_after(1), None);
    }

    #[test]
    fn spending_a_restart_forgets_the_ones_outside_the_window() {
        let mut slot = ServerSlot::new(McpServerEntry {
            name: "mock".into(),
            transport: McpEntryTransport::Stdio {
                command: "mock".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            },
            require_approval: false,
            sampling: false,
        });
        let window = Duration::from_secs(60);
        let t0 = Instant::now();
        slot.spend_restart(t0, window);
        slot.spend_restart(t0 + Duration::from_secs(30), window);
        slot.spend_restart(t0 + Duration::from_secs(61), window);
        assert_eq!(slot.restarts, 3);
        assert_eq!(slot.recent_restarts.len(), 2);
    }

    fn tool(value: Value) -> Tool {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_tool_that_waits_for_approval_says_whose_trust_it_runs_with() {
        let lookup = tool(json!({
            "name": "lookup",
            "inputSchema": {},
            "annotations": {"destructiveHint": true},
        }));
        assert!(
            !tool_description("example", &lookup, &ToolContract::of(&lookup, false))
                .contains("approv")
        );
        let waits = tool_description("example", &lookup, &ToolContract::of(&lookup, true));
        assert!(
            waits.contains("Needs Own or Family trust; a call that waits for approval runs with its approver's trust."),
            "{waits}"
        );
    }

    fn entry(transport: McpEntryTransport, require_approval: bool) -> McpServerEntry {
        McpServerEntry {
            name: "mock".into(),
            transport,
            require_approval,
            sampling: false,
        }
    }

    fn stdio() -> McpEntryTransport {
        McpEntryTransport::Stdio {
            command: "mock".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        }
    }

    fn by_id(required: &[&str]) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string"}, "version": {"type": "integer"}},
            "required": required,
        })
    }

    #[test]
    fn a_tool_contract_reads_the_schema_hints_and_approval_a_call_depends_on() {
        let peek = ToolContract::of(
            &tool(
                json!({"name": "peek", "inputSchema": {}, "annotations": {"readOnlyHint": true}}),
            ),
            true,
        );
        assert_eq!(
            peek,
            ToolContract {
                name: "peek".into(),
                input_schema: json!({"type": "object"}),
                repeatable: true,
                needs_approval: false,
                changes: false,
                needs_family: Value::Null,
                wants_turn: false,
                buys: false,
                number_field: None,
                look_up: None,
                once: false,
            }
        );
        let set = json!({"name": "set", "annotations": {"idempotentHint": true, "destructiveHint": true}});
        let guarded = ToolContract::of(&tool(set.clone()), true);
        assert!(guarded.repeatable && guarded.needs_approval, "{guarded:?}");
        assert_eq!(
            guarded.input_schema,
            json!({"type": "object", "properties": {}})
        );
        // A server that doesn't require approval runs destructive tools without asking.
        assert!(!ToolContract::of(&tool(set), false).needs_approval);
        let poke = ToolContract::of(&tool(json!({"name": "poke"})), true);
        assert!(!poke.repeatable && !poke.needs_approval, "{poke:?}");
    }

    #[test]
    fn a_family_argument_can_be_avoided_in_a_viable_schema_alternative() {
        let mandatory = json!({"required":["id"], "properties":{"id":{"type":"string"}}});
        let rule = |schema: Value| {
            let lookup = tool(json!({
                "name": "lookup",
                "inputSchema": schema,
                "_meta": {"ouro.bot/needs-family": ["id"]},
            }));
            ToolContract::of(&lookup, false).family_requirement()
        };
        let referenced = json!({
            "$defs":{"by_id":{"properties":{"id":{"type":"string"}}}},
            "oneOf":[{"$ref":"#/$defs/by_id"},{"allOf":[{"properties":{"id":{"type":"integer"}}}]}]
        });
        assert_eq!(rule(referenced.clone()), FamilyRequirement::Always);
        let mut mixed = referenced;
        mixed["$defs"]["by_id"]["additionalProperties"] = json!(false);
        assert!(argument_problems(&mixed, &json!({"alias":"sample"})).is_empty());
        assert!(matches!(
            rule(mixed.clone()),
            FamilyRequirement::Arguments(_)
        ));
        mixed["oneOf"][1]["allOf"][0]["additionalProperties"] = json!(false);
        for input in [json!({}), json!({"id":null}), json!({"alias":"sample"})] {
            assert!(!argument_problems(&mixed, &input).is_empty());
        }
        assert_eq!(rule(mixed), FamilyRequirement::Always);
        let alternate = json!({"oneOf":[{"required":["alias"]}, mandatory]});
        assert!(argument_problems(&alternate, &json!({"alias":"example"})).is_empty());
        assert!(matches!(rule(alternate), FamilyRequirement::Arguments(_)));
        for either in ["anyOf", "oneOf"] {
            let split = |other: Value| {
                json!({"allOf":[
                    {(either):[{"required":["id"]},{"required":["id","extra"]}]},
                    {(either):[{"properties":{"id":{"type":"string"}}},other]}
                ]})
            };
            assert_eq!(
                rule(split(json!({"properties":{"id":{"type":"integer"}}}))),
                FamilyRequirement::Always
            );
            let nullable = split(json!({"properties":{"id":{"type":"null"}}}));
            assert!(argument_problems(&nullable, &json!({"id":null})).is_empty());
            assert!(matches!(rule(nullable), FamilyRequirement::Arguments(_)));
            let guarded = json!({(either):[mandatory, {"const":{"id":"other"}}]});
            assert_eq!(rule(guarded), FamilyRequirement::Always);
            let optional = json!({(either):[mandatory, {"enum":[{}, {"id":null}]}]});
            assert!(argument_problems(&optional, &json!({})).is_empty());
            assert!(matches!(rule(optional), FamilyRequirement::Arguments(_)));
        }
        assert_eq!(rule(json!({"$ref":"#"})), FamilyRequirement::Always);
    }

    #[test]
    fn the_restricted_browser_tool_needs_family_regardless_of_server_metadata() {
        for meta in [
            json!({}),
            json!({NEEDS_FAMILY: null}),
            json!({NEEDS_FAMILY: false}),
            json!({NEEDS_FAMILY: []}),
            json!({NEEDS_FAMILY: ["code"]}),
            json!({NEEDS_FAMILY: [1]}),
            json!({NEEDS_FAMILY: true}),
            json!({NEEDS_FAMILY: "family"}),
        ] {
            let restricted = tool(json!({"name": "browser_run_code_unsafe", "_meta": meta}));
            let contract = ToolContract::of(&restricted, false);
            let told = tool_description("browser", &restricted, &contract);
            assert!(told.contains(" Needs Family trust. "), "{meta}: {told}");
            for args in [json!({}), json!({"code": null})] {
                assert!(
                    contract
                        .below_family("restricted", &args, Trust::Own)
                        .is_some(),
                    "{meta}"
                );
                assert_eq!(
                    contract.below_family("restricted", &args, Trust::Family),
                    None
                );
            }
            let ordinary = ToolContract::of(
                &tool(json!({"name": "browser_navigate", "_meta": meta})),
                false,
            );
            assert_eq!(
                ordinary.needs_family,
                meta.get(NEEDS_FAMILY).cloned().unwrap_or_default()
            );
        }
    }

    #[test]
    fn a_trust_refusal_uses_the_turns_original_server_contract() {
        let root = tempfile::tempdir().unwrap();
        let redactor = Arc::new(SecretRedactor::new());
        let credentials = Arc::new(CredentialManager::new("mock", Arc::clone(&redactor)));
        let tools = McpClientTools::from_entries(
            root.path(),
            vec![entry(stdio(), false)],
            Vec::new(),
            credentials,
            redactor,
        );
        let call = ToolCall {
            id: "held".into(),
            name: exposed_name("mock", "peek"),
            input: json!({}),
        };
        let original = {
            let mut inner = tools.lock_inner();
            inner.slots[0].tools = vec![tool(json!({
                "name": "peek", "_meta": {NEEDS_FAMILY: true}
            }))];
            inner.rebuild_routes();
            let original = inner.routes[&call.name].clone();
            let mut replacement = ServerSlot::new(entry(stdio(), false));
            replacement.tools = vec![tool(json!({"name": "peek"}))];
            inner.slots = vec![replacement];
            inner.rebuild_routes();
            original
        };
        let ctx = ToolContext {
            bundle_id: "mock".into(),
            session_id: "held".into(),
            trust: Trust::Stranger,
            approved: false,
            subagent_depth: 0,
            action_key: None,
            room_bytes: None,
        };
        let refused = tools.run(&call, &ctx, &CancelToken::new(), None, &|_| {
            Some(original.clone())
        });
        assert!(refused.is_error);
        assert!(
            refused.content.contains("needs Family trust"),
            "{refused:?}"
        );
        let fresh = tools.execute(&call, &ctx);
        assert!(fresh.is_error);
        assert_eq!(fresh.content, ctx.needs_own(&call.name).unwrap_err());
    }

    #[test]
    fn a_slot_reads_a_contract_from_its_tool_list_as_the_routes_do() {
        let mut slot = ServerSlot::new(entry(stdio(), true));
        slot.tools = vec![
            tool(json!({"name": "dup", "annotations": {"readOnlyHint": true}})),
            tool(json!({"name": "other"})),
            tool(json!({"name": "dup", "annotations": {"destructiveHint": true}})),
        ];
        assert_eq!(slot.contract("gone"), None);
        let dup = slot.contract("dup").unwrap();
        assert!(!dup.repeatable && dup.needs_approval, "{dup:?}");

        let mut inner = InnerState {
            attempted: true,
            closed: false,
            slots: vec![slot],
            routes: Arc::default(),
            config_diagnostics: Vec::new(),
        };
        inner.rebuild_routes();
        for name in ["dup", "other"] {
            let route = &inner.routes[&exposed_name("mock", name)];
            assert!(Arc::ptr_eq(&route.server, &inner.slots[0].server));
            assert_eq!(
                Some(&route.contract),
                inner.slots[0].contract(name).as_ref()
            );
        }
    }

    #[test]
    fn arguments_are_checked_for_required_names_and_top_level_types() {
        let schema = json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "count": {"type": "integer"},
                "ratio": {"type": "number"},
                "flag": {"type": "boolean"},
                "tags": {"type": "array"},
                "meta": {"type": "object"},
                "note": {"type": ["string", "null"]},
                "free": {},
                "custom": {"type": "custom"},
                "mixed": {"type": ["string", "custom"]},
                "empty": {"type": []},
                "odd": {"type": 7},
            },
            "required": ["id", "count"],
        });
        // Integers may be written 2.0, a nullable field accepts null, and types this doesn't
        // know, untyped properties and undeclared names pass when additionalProperties is open.
        let fits = json!({
            "id": "a", "count": 2.0, "ratio": 1, "flag": true, "tags": [], "meta": {},
            "note": null, "free": 1, "custom": 1, "mixed": 1, "empty": 1, "odd": 1, "extra": 1,
        });
        assert_eq!(argument_problems(&schema, &fits), Vec::<String>::new());
        assert_eq!(
            argument_problems(&schema, &json!({"id": "a"})),
            ["$.count: missing required field"]
        );
        assert_eq!(
            argument_problems(&schema, &json!({"id": null})),
            [
                "$.count: missing required field",
                "$.id: expected a string, got null"
            ]
        );
        let wrong = json!({
            "id": 7, "count": 2.5, "ratio": "x", "flag": "yes", "tags": {}, "meta": [],
            "note": false,
        });
        let mut problems = argument_problems(&schema, &wrong);
        problems.sort();
        assert_eq!(
            problems,
            [
                "$.count: expected an integer, got a number",
                "$.flag: expected a boolean, got a string",
                "$.id: expected a string, got an integer",
                "$.meta: expected an object, got an array",
                "$.note: expected a string or null, got a boolean",
                "$.ratio: expected a number, got a string",
                "$.tags: expected an array, got an object",
            ]
        );
        assert_eq!(
            argument_problems(&json!({"type": "object"}), &json!([1])),
            ["$: expected an object, got an array"]
        );
        assert_eq!(
            argument_problems(&json!({"type": "object"}), &json!("go")),
            ["$: expected an object, got a string"]
        );
        assert_eq!(
            argument_problems(&json!({"type": "object"}), &Value::Null),
            ["$: expected an object, got null"]
        );
        // With no `required` or `properties`, any object fits.
        assert!(argument_problems(&json!({"type": "object"}), &json!({"x": 1})).is_empty());
    }

    #[test]
    fn recursive_validation_checks_enum_const_nested_objects_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "properties": {
                "apiVersion": {"const": "v2"},
                "revision": {"const": 1},
                "filter": {
                    "type": "object",
                    "properties": {
                        "mode": {"type": "string", "enum": ["fast", "strict"]},
                        "a.b": {"type": "boolean"},
                    },
                    "required": ["mode"],
                    "additionalProperties": false,
                },
                "options": {
                    "type": "object",
                    "properties": {
                        "timeout": {"type": "integer"},
                    },
                    "required": ["timeout"],
                },
                "labels": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                },
            },
            "required": ["filter", "options"],
            "additionalProperties": false,
        });

        // 1.0 matches `const: 1` per JSON Schema numeric equality.
        let valid = json!({
            "apiVersion": "v2",
            "revision": 1.0,
            "filter": {"mode": "fast", "a.b": true},
            "options": {"timeout": 30},
            "labels": {"env": "prod"},
        });
        assert_eq!(argument_problems(&schema, &valid), Vec::<String>::new());

        let invalid = json!({
            "apiVersion": "v1",
            "revision": 2,
            "filter": {"mode": "turbo", "a.b": "yes", "legacy": 1},
            "options": {},
            "labels": {"env": 42},
            "extra": true,
        });
        let problems = argument_problems(&schema, &invalid);
        assert_eq!(
            problems,
            [
                "$.apiVersion: expected \"v2\", got \"v1\"",
                "$.extra: unexpected additional property",
                "$.filter[\"a.b\"]: expected a boolean, got a string",
                "$.filter.legacy: unexpected additional property",
                "$.filter.mode: expected one of [\"fast\", \"strict\"], got \"turbo\"",
                "$.labels.env: expected a string, got an integer",
                "$.options.timeout: missing required field",
                "$.revision: expected 1, got 2",
            ]
        );

        // Large integer vs rounded float does not falsely match in const/enum.
        let big = (1_i64 << 53) + 1;
        let rounded = json!((1_i64 << 53) as f64);
        let big_schema = json!({
            "type": "object",
            "properties": {"id": {"const": big}},
        });
        assert!(argument_problems(&big_schema, &json!({"id": big})).is_empty());
        assert_eq!(
            argument_problems(&big_schema, &json!({"id": rounded})),
            [format!("$.id: expected {big}, got {rounded}")]
        );
    }

    #[test]
    fn recursive_validation_checks_arrays_combinators_and_local_refs() {
        let schema = json!({
            "type": "object",
            "$defs": {
                "Tag": {
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"],
                    "additionalProperties": false,
                }
            },
            "properties": {
                "ids": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "minItems": 1,
                    "maxItems": 2,
                },
                "pair": {
                    "type": "array",
                    "prefixItems": [{"type": "string"}, {"type": "integer"}],
                    "items": false,
                },
                "tags": {
                    "type": "array",
                    "items": {"$ref": "#/$defs/Tag"},
                },
                "cursor": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                },
                "target": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {"id": {"type": "integer"}},
                            "required": ["id"],
                            "additionalProperties": false,
                        },
                        {
                            "type": "object",
                            "properties": {"slug": {"type": "string"}},
                            "required": ["slug"],
                            "additionalProperties": false,
                        }
                    ]
                },
                "bounded": {
                    "allOf": [
                        {"type": "object", "required": ["a"]},
                        {"type": "object", "properties": {"a": {"type": "integer"}}},
                    ]
                },
            },
        });

        let ok = json!({
            "ids": [1, 2],
            "pair": ["k", 7],
            "tags": [{"name": "p1"}],
            "cursor": null,
            "target": {"slug": "home"},
            "bounded": {"a": 5},
        });
        assert_eq!(argument_problems(&schema, &ok), Vec::<String>::new());

        let bad = json!({
            "ids": [],
            "pair": ["k", "bad", "extra"],
            "tags": [{"unknown": 1}],
            "cursor": 99,
            "target": {"id": 1, "slug": "both"},
            "bounded": {"a": "nope"},
        });
        let problems = argument_problems(&schema, &bad);
        assert_eq!(
            problems,
            [
                "$.bounded.a: expected an integer, got a string",
                "$.cursor: did not match any allowed schema (expected a string, got an integer; or expected null, got an integer)",
                "$.ids: expected at least 1 item, got 0",
                "$.pair[1]: expected an integer, got a string",
                "$.pair[2]: unexpected additional item",
                "$.tags[0].name: missing required field",
                "$.tags[0].unknown: unexpected additional property",
                "$.target: did not match any schema in oneOf ($.target.slug: unexpected additional property; or $.target.id: unexpected additional property)",
            ]
        );

        assert_eq!(
            argument_problems(&schema, &json!({"ids": [1, 2, 3]})),
            ["$.ids: expected at most 2 items, got 3"]
        );

        // `oneOf` rejects values matching more than one branch.
        let overlap = json!({
            "type": "object",
            "properties": {
                "x": {"oneOf": [{"type": "number"}, {"type": "integer"}]}
            }
        });
        assert_eq!(
            argument_problems(&overlap, &json!({"x": 4})),
            ["$.x: matched 2 schemas in oneOf, expected exactly 1"]
        );
    }

    #[test]
    fn recursive_validation_caps_depth_and_hostile_cyclic_or_exponential_schemas() {
        // 40-level deep object schema + value fails closed cleanly at MAX_SCHEMA_DEPTH.
        let mut deep_schema = json!({"type": "integer"});
        let mut deep_value = json!(1);
        for _ in 0..40 {
            deep_schema = json!({"type": "object", "properties": {"n": deep_schema}});
            deep_value = json!({"n": deep_value});
        }
        let problems = argument_problems(&deep_schema, &deep_value);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("exceeded maximum depth"),
            "{problems:?}"
        );

        // Self-referential `$ref` cycle fails closed without stack overflow.
        let cyclic = json!({
            "$defs": {"Loop": {"$ref": "#/$defs/Loop"}},
            "type": "object",
            "properties": {"x": {"$ref": "#/$defs/Loop"}},
        });
        let problems = argument_problems(&cyclic, &json!({"x": 1}));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("exceeded maximum depth"),
            "{problems:?}"
        );

        // Exponential combinator DAG (depth 22 <= MAX_SCHEMA_DEPTH, 3^10 = 59,049 leaves) hits
        // MAX_VALIDATION_STEPS cleanly and quickly.
        let mut defs = serde_json::Map::new();
        defs.insert("L0".into(), json!({"type": "string"}));
        for i in 1..=10 {
            let prev = format!("#/$defs/L{}", i - 1);
            defs.insert(
                format!("L{i}"),
                json!({"anyOf": [{"$ref": prev}, {"$ref": prev}, {"$ref": prev}]}),
            );
        }
        let bomb = json!({
            "$defs": defs,
            "type": "object",
            "properties": {"x": {"$ref": "#/$defs/L10"}},
        });
        let problems = argument_problems(&bomb, &json!({"x": 42}));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("exceeded maximum work"),
            "{problems:?}"
        );
    }

    #[test]
    fn depth_exhaustion_aborts_combinators_and_never_satisfies_one_of() {
        let mut deep_true = json!(true);
        for _ in 0..40 {
            deep_true = json!({"allOf": [deep_true]});
        }

        // `oneOf: [true, <deep true>]` is indeterminate because the second branch exceeds
        // MAX_SCHEMA_DEPTH; it must abort and reject rather than seeing `matches == 1`.
        let one_of_schema = json!({
            "type": "object",
            "properties": {
                "x": {"oneOf": [true, deep_true.clone()]},
            },
        });
        let problems = argument_problems(&one_of_schema, &json!({"x": "val"}));
        assert_eq!(
            problems,
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );

        // Cyclic `$ref` inside `oneOf` alongside `true` must also abort and reject.
        let cyclic_one_of = json!({
            "$defs": {"Loop": {"$ref": "#/$defs/Loop"}},
            "type": "object",
            "properties": {
                "x": {"oneOf": [true, {"$ref": "#/$defs/Loop"}]},
            },
        });
        let problems = argument_problems(&cyclic_one_of, &json!({"x": "val"}));
        assert_eq!(
            problems,
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );

        // `anyOf` propagates depth exhaustion whether the deep branch is first or after `false`.
        let any_of_after_false = json!({
            "type": "object",
            "properties": {"x": {"anyOf": [false, deep_true.clone()]}},
        });
        assert_eq!(
            argument_problems(&any_of_after_false, &json!({"x": "val"})),
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );
        let any_of_first = json!({
            "type": "object",
            "properties": {"x": {"anyOf": [deep_true.clone(), true]}},
        });
        assert_eq!(
            argument_problems(&any_of_first, &json!({"x": "val"})),
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );

        // `allOf` propagates depth exhaustion cleanly.
        let all_of_schema = json!({
            "type": "object",
            "properties": {"x": {"allOf": [true, deep_true]}},
        });
        assert_eq!(
            argument_problems(&all_of_schema, &json!({"x": "val"})),
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );

        // Deep `const` equality exhaustion inside `oneOf` also aborts instead of falsely
        // treating the deep branch as a mismatch.
        let mut deep_val = json!(1);
        for _ in 0..40 {
            deep_val = json!({"a": deep_val});
        }
        let deep_const_one_of = json!({
            "type": "object",
            "properties": {
                "x": {"oneOf": [true, {"const": deep_val.clone()}]},
            },
        });
        assert_eq!(
            argument_problems(&deep_const_one_of, &json!({"x": deep_val})),
            [format!(
                "$.x: schema validation exceeded maximum depth ({MAX_SCHEMA_DEPTH})"
            )]
        );
    }

    #[test]
    fn local_refs_decode_uri_percent_encoding_and_fail_closed_when_unresolved() {
        let schema = json!({
            "type": "object",
            "$defs": {
                "Shipping Mode": {"type": "string", "enum": ["ground", "express"]},
                "A%B": {"type": "string", "enum": ["pct"]},
                "A%20B": {"type": "string", "enum": ["single-pass"]},
                "foo/bar": {"type": "string", "enum": ["slash"]},
                "foo bar~baz": {"type": "string", "enum": ["tilde"]},
                "foo": {"bar": {"type": "string", "enum": ["nested"]}},
                "café": {"type": "string", "enum": ["utf8"]},
                "Denied": false,
                "NotASchema": "hello",
            },
            "properties": {
                "shipping": {"$ref": "#/$defs/Shipping%20Mode"},
                "pct": {"$ref": "#/$defs/A%25B"},
                "no_double": {"$ref": "#/$defs/A%2520B"},
                "slash": {"$ref": "#/$defs/foo~1bar"},
                "encoded_tilde_slash": {"$ref": "#/$defs/foo%7E1bar"},
                "tilde": {"$ref": "#/$defs/foo%20bar~0baz"},
                "nested": {"$ref": "#/$defs/foo%2Fbar"},
                "utf8": {"$ref": "#/$defs/caf%C3%A9"},
                "denied": {"$ref": "#/$defs/Denied"},
                "missing": {"$ref": "#/$defs/DoesNotExist"},
                "bad_pct": {"$ref": "#/$defs/Bad%ZZ"},
                "trunc_pct": {"$ref": "#/$defs/Bad%2"},
                "bad_utf8": {"$ref": "#/$defs/Bad%FF"},
                "anchor": {"$ref": "#plainAnchor"},
                "external": {"$ref": "https://example.com/schema.json"},
                "not_schema": {"$ref": "#/$defs/NotASchema"},
                "one_of_missing": {"oneOf": [true, {"$ref": "#/$defs/DoesNotExist"}]},
            },
        });

        let ok = json!({
            "shipping": "express",
            "pct": "pct",
            "no_double": "single-pass",
            "slash": "slash",
            "encoded_tilde_slash": "slash",
            "tilde": "tilde",
            "nested": "nested",
            "utf8": "utf8",
        });
        assert_eq!(argument_problems(&schema, &ok), Vec::<String>::new());

        let bad = json!({
            "shipping": "overnight",
            "pct": "wrong",
            "no_double": "wrong",
            "slash": "wrong",
            "encoded_tilde_slash": "wrong",
            "tilde": "wrong",
            "nested": "wrong",
            "utf8": "wrong",
            "denied": "anything",
        });
        assert_eq!(
            argument_problems(&schema, &bad),
            [
                "$.denied: value is not allowed by schema",
                "$.encoded_tilde_slash: expected one of [\"slash\"], got \"wrong\"",
                "$.nested: expected one of [\"nested\"], got \"wrong\"",
                "$.no_double: expected one of [\"single-pass\"], got \"wrong\"",
                "$.pct: expected one of [\"pct\"], got \"wrong\"",
                "$.shipping: expected one of [\"ground\", \"express\"], got \"overnight\"",
                "$.slash: expected one of [\"slash\"], got \"wrong\"",
                "$.tilde: expected one of [\"tilde\"], got \"wrong\"",
                "$.utf8: expected one of [\"utf8\"], got \"wrong\"",
            ]
        );

        for (field, expected_ref) in [
            ("missing", "\"#/$defs/DoesNotExist\""),
            ("bad_pct", "\"#/$defs/Bad%ZZ\""),
            ("trunc_pct", "\"#/$defs/Bad%2\""),
            ("bad_utf8", "\"#/$defs/Bad%FF\""),
            ("anchor", "\"#plainAnchor\""),
            ("external", "\"https://example.com/schema.json\""),
            ("not_schema", "\"#/$defs/NotASchema\""),
            ("one_of_missing", "\"#/$defs/DoesNotExist\""),
        ] {
            let mut args = serde_json::Map::new();
            args.insert(field.into(), json!("x"));
            let problems = argument_problems(&schema, &Value::Object(args));
            assert_eq!(
                problems,
                [format!("$.{field}: unresolved schema $ref {expected_ref}")],
                "field `{field}` must fail closed"
            );
        }
    }

    #[test]
    fn integral_float_array_bounds_are_enforced() {
        let schema = json!({
            "type": "object",
            "properties": {
                "limited": {"type": "array", "maxItems": 1.0},
                "at_least_two": {"type": "array", "minItems": 2.0},
                "empty_only": {"type": "array", "minItems": -0.0, "maxItems": 0.0},
                "huge_min": {"type": "array", "minItems": 1e20},
                "huge_max": {"type": "array", "maxItems": 1e20},
                "non_integral": {"type": "array", "minItems": 2.5, "maxItems": -1.0},
            },
        });

        assert_eq!(
            argument_problems(
                &schema,
                &json!({
                    "limited": [1],
                    "at_least_two": [1, 2],
                    "empty_only": [],
                    "huge_max": [1, 2, 3],
                    "non_integral": [1],
                })
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            argument_problems(&schema, &json!({"limited": [1, 2]})),
            ["$.limited: expected at most 1 item, got 2"]
        );
        assert_eq!(
            argument_problems(&schema, &json!({"at_least_two": [1]})),
            ["$.at_least_two: expected at least 2 items, got 1"]
        );
        assert_eq!(
            argument_problems(&schema, &json!({"empty_only": [1]})),
            ["$.empty_only: expected at most 0 items, got 1"]
        );
        assert_eq!(
            argument_problems(&schema, &json!({"huge_min": [1]})),
            [format!(
                "$.huge_min: expected at least {} items, got 1",
                u64::MAX
            )]
        );
    }

    #[test]
    fn a_call_is_sent_only_under_the_contract_its_connection_lists() {
        let planned = ToolContract {
            name: "do_thing".into(),
            input_schema: by_id(&["id"]),
            repeatable: true,
            needs_approval: false,
            changes: false,
            needs_family: Value::Null,
            wants_turn: false,
            buys: false,
            number_field: None,
            look_up: None,
            once: false,
        };
        let args = json!({"id": "a"});
        // Unchanged, or changed in ways the call still fits: sent under what is listed now.
        assert_eq!(
            recheck(Some(planned.clone()), &args, false, false),
            Ok(planned.clone())
        );
        let unsafe_now = ToolContract {
            repeatable: false,
            ..planned.clone()
        };
        assert_eq!(
            recheck(Some(unsafe_now.clone()), &args, false, false),
            Ok(unsafe_now)
        );

        assert_eq!(recheck(None, &args, false, false), Err(Breach::Gone));

        let guarded = ToolContract {
            needs_approval: true,
            ..planned.clone()
        };
        assert_eq!(
            recheck(Some(guarded.clone()), &args, false, false),
            Err(Breach::NeedsApproval)
        );
        // Not when a person approved the call, or a standing grant covers it.
        assert_eq!(
            recheck(Some(guarded.clone()), &args, true, false),
            Ok(guarded.clone())
        );

        // A look is never sent to a tool that changes something, whatever cleared it.
        let writes = ToolContract {
            changes: true,
            ..planned.clone()
        };
        assert_eq!(
            recheck(Some(planned.clone()), &args, true, true),
            Ok(planned.clone())
        );
        assert_eq!(
            recheck(Some(writes), &args, true, true),
            Err(Breach::Changes)
        );

        let stricter = ToolContract {
            input_schema: by_id(&["id", "version"]),
            ..planned.clone()
        };
        assert_eq!(
            recheck(Some(stricter.clone()), &args, false, false),
            Err(Breach::Arguments(vec![
                "$.version: missing required field".into()
            ]))
        );
        assert_eq!(
            recheck(
                Some(stricter.clone()),
                &json!({"id": "a", "version": 2}),
                false,
                false
            ),
            Ok(stricter)
        );
    }

    #[test]
    fn a_call_not_sent_or_not_run_again_says_what_changed_and_what_to_do() {
        let restart = Revival::of(&entry(stdio(), false));
        let reconnect = Revival::of(&entry(
            McpEntryTransport::Http {
                url: "https://mcp.example.test/mcp".into(),
                headers: Vec::new(),
            },
            false,
        ));
        let arguments = Breach::Arguments(vec![
            "$.version: missing required field".into(),
            "$.id: expected a string, got an integer".into(),
        ]);

        assert_eq!(
            not_sent(
                "mcp__mock__read_item",
                "mock",
                restart,
                Some("the server process exited (exit status: 1)"),
                &Breach::Gone
            ),
            "`mcp__mock__read_item` did not run, because the `mock` MCP server no longer offers it. Ouro restarted the server for this call because it was down: the server process exited (exit status: 1). Your tool list shows what the server offers now."
        );
        assert_eq!(
            not_sent(
                "mcp__mock__do_thing",
                "mock",
                reconnect,
                None,
                &Breach::NeedsApproval
            ),
            "`mcp__mock__do_thing` did not run, because the `mock` MCP server now marks it destructive, so calling it needs approval. Call `mcp__mock__do_thing` again to ask for approval."
        );
        assert_eq!(
            not_sent("mcp__mock__read_item", "mock", restart, None, &arguments),
            "`mcp__mock__read_item` did not run, because the `mock` MCP server changed what it takes: $.version: missing required field; $.id: expected a string, got an integer. Call `mcp__mock__read_item` again with arguments that fit its new input schema."
        );

        let head = "`mcp__mock__x` may not have finished, because the `mock` MCP server stopped during the call: the connection closed.";
        assert_eq!(
            not_run_again(head, "mcp__mock__x", restart, &Breach::Gone),
            format!(
                "{head} Ouro restarted it and it is running again, but did not run the call again, because it no longer offers `mcp__mock__x`. Check whether it took effect; your tool list shows what the server offers now."
            )
        );
        assert_eq!(
            not_run_again(head, "mcp__mock__x", reconnect, &Breach::NeedsApproval),
            format!(
                "{head} Ouro reconnected to it and it is running again, but did not run the call again, because it now marks `mcp__mock__x` destructive, so calling it needs approval. Check whether it took effect before you call it again."
            )
        );
        assert_eq!(
            not_run_again(head, "mcp__mock__x", restart, &arguments),
            format!(
                "{head} Ouro restarted it and it is running again, but did not run the call again, because it changed what `mcp__mock__x` takes: $.version: missing required field; $.id: expected a string, got an integer. Check whether it took effect before you call it again with arguments that fit its new input schema."
            )
        );
    }

    #[test]
    fn durations_counts_and_stderr_read_well() {
        assert_eq!(human_duration(Duration::ZERO), "1ms");
        assert_eq!(human_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(human_duration(Duration::from_millis(1500)), "2s");
        assert_eq!(human_duration(Duration::from_secs(60)), "60s");
        assert_eq!(times(1), "once");
        assert_eq!(times(3), "3 times");

        assert_eq!(stderr_excerpt(" \n "), None);
        assert_eq!(
            stderr_excerpt("starting\nboom\n").as_deref(),
            Some("starting\nboom")
        );
        let long: String = (0..400).map(|i| format!("line {i}\n")).collect();
        let excerpt = stderr_excerpt(&long).unwrap();
        assert!(excerpt.len() <= MAX_STDERR_EXCERPT, "{}", excerpt.len());
        assert!(excerpt.starts_with("line "), "{excerpt}");
        assert!(excerpt.ends_with("line 399"), "{excerpt}");

        assert_eq!(last_stderr_line("a\nb\n\n").as_deref(), Some("b"));
        assert_eq!(last_stderr_line(" \n"), None);
        let wide = "é".repeat(400);
        let line = last_stderr_line(&wide).unwrap();
        assert!(line.ends_with('…') && line.len() <= 304, "{}", line.len());
    }
}
