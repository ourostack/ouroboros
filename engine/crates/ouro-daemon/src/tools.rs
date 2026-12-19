//! The daemon's built-in toolset: durable memory (`desk_record_write`, `friend_note_write`,
//! `arc_upsert`, `desk_search`, `arc_query`), runtime introspection (`sense_status`), structured
//! friction reporting and closing (`report_friction`, `resolve_friction`), proactive sense messaging (`send_message`, and
//! `send_choice_card` to ask a person to pick one of a few options), progressive-disclosure
//! skills (`list_skills`, `load_skill`), sandboxed workspace shell + persistent `ouro-arc`
//! background jobs (`ouro_tools::ShellTools`), confined filesystem tools (`ouro_tools::FsTools`),
//! SSRF-hardened web reading (`ouro_tools::WebTools`), configured `agent.json` MCP client tools
//! (`McpClientTools`), verified Agent Plugins 1.0 + embedded `skill-management`, and real
//! in-process sub-agent spawning (`DaemonSubagentSpawner`), whose children every turn of the
//! bundle shares through one registry (`child_registry`).

#[path = "child_registry.rs"]
mod child_registry;

use crate::ENGINE_NAME;
use crate::ENGINE_VERSION;
use crate::SessionLocks;
use crate::credentials::{CredentialLookup, CredentialManager};
use crate::mcp_client::McpClientTools;
use crate::memory_tools::MemoryTools;
use crate::outbound_record::{OutboundRecorder, Sent};
use crate::schedule_tools::{HabitRunnerSlot, ScheduleTools};
use crate::scheduler::resolve_habit_trust;
use child_registry::{ChildRegistry, ended};
use ouro_arc::{
    ArcStore, DEFAULT_QUERY_MAX_BYTES, DEFAULT_QUERY_MAX_ROWS, KIND_CARES, KIND_COMMITMENTS,
    KIND_EPISODES, KIND_HABITS, KIND_INTENTIONS, KIND_OBLIGATIONS, KIND_OBLIGATIONS_INNER,
    MAX_QUERY_BYTES_CAP, MAX_QUERY_ROWS_CAP, QUERYABLE_TABLES, QueryOptions, TableLookupFilter,
    inspect_db_stats, query_readonly_sql, query_readonly_table,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::NarrowedTools;
use ouro_core::telemetry::{Level, TelemetryEvent, TelemetrySink};
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, Message, ModelExecutor, OsRng, Rng, SpawnError,
    SubagentHandle, SubagentResult, SubagentSpawner, SubagentSpec, SubagentState, SubagentStatus,
    ToolCall, ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust, Usage, random_hex,
};
use ouro_mind::{DeskKind, DeskRecord, ShellConfig, ShellNetworkMode};
use ouro_providers::{
    CopilotConfig, CopilotProvider, HttpTransport, TransportConfig, UreqTransport,
};
use ouro_sandbox::{NetworkScope, Sandbox, SandboxSpec};
use ouro_sense_host::compose::{CHOICE_LIMITS, ChoiceOption};
use ouro_sense_host::host::{ChoiceCard, Host, MAX_CHOICE_CARDS, choice_summary};
use ouro_sense_host::media::{AttachmentError, MediaError, OutboundFile, OutboundMedia, ReadScope};
use ouro_tools::plugins::{Lockfile, Plugin, PluginStore, load_pinned};
use ouro_tools::skills::{Skill, SkillRegistry, SkillTools, load_bundle_skills_lenient};
use ouro_tools::{
    CompositeTools, ENV_BRAVE_SEARCH_API_KEY, ENV_TAVILY_API_KEY, FamilyShellProfile, FsTools,
    HostedSearch, JobManager, PatchTools, SearchHit, SearchKeyProvider, ShellTools, VisionTools,
    WebSearchTools, WebTools,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub const SUBAGENT_ARC_KIND: &str = "subagents";
const MAX_SEARCH_MATCHES: usize = 50;
const ALLOWED_SANDBOX_PROFILES: &[&str] = &["inherit", "workspace", "strict", "default"];

/// Static runtime metadata surfaced safely by `sense_status`.
#[derive(Debug, Clone, Default)]
pub struct RuntimeIntrospection {
    pub agent_name: String,
    pub lanes: Value,
    pub configured_senses: BTreeMap<String, bool>,
    pub plugins: Vec<Value>,
    pub plugin_diagnostics: Vec<String>,
    pub skill_count: usize,
    pub skill_notes: Vec<String>,
    pub habit_paid_turns_per_day: Option<u32>,
    pub habits_owner: Option<String>,
    pub habit_runner: HabitRunnerSlot,
}

pub struct DaemonTools {
    desk: DeskRecord,
    bundle_root: PathBuf,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    store: Option<Arc<ArcStore>>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sense_host: Arc<Mutex<Option<Host>>>,
    session_locks: SessionLocks,
    mcp_tools: Option<Arc<McpClientTools>>,
    runtime_info: RuntimeIntrospection,
    attachment_reads: AttachmentReads,
}

/// Where `send_message` may read the files it attaches: where the owner's shell may read, so an
/// attachment never reaches a file the sandboxed shell could not.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentReads {
    roots: Vec<PathBuf>,
    anywhere: bool,
}

impl AttachmentReads {
    fn scope(&self) -> ReadScope {
        if self.anywhere {
            ReadScope::Anywhere
        } else {
            ReadScope::Within(self.roots.clone())
        }
    }
}

/// Most files one `send_message` call attaches.
const MAX_ATTACHMENTS: usize = 10;
/// Sessions a worker talks to the agent in over MCP (`mcp:<who>:<key>`, see `ouro-cli`'s
/// `serve_v1`). Their messages to a chat go to the turn there (see `Host::relay`).
const WORKER_SESSION_PREFIX: &str = "mcp:";

fn trust_label(trust: Trust) -> &'static str {
    match trust {
        Trust::Stranger => "stranger",
        Trust::Acquaintance => "acquaintance",
        Trust::Friend => "friend",
        Trust::Family => "family",
    }
}

fn infer_session_sense(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return "cli".into();
    }
    let root = trimmed.split('/').next().unwrap_or(trimmed);
    if let Some((prefix, _)) = root.split_once(':')
        && !prefix.trim().is_empty()
    {
        return prefix.trim().to_string();
    }
    if matches!(root, "cli" | "mcp" | "companion" | "acp") {
        return root.to_string();
    }
    "cli".into()
}

impl DaemonTools {
    pub fn new(bundle_root: PathBuf, clock: Arc<dyn Clock>) -> Self {
        let attachment_reads = AttachmentReads {
            roots: vec![bundle_root.clone()],
            anywhere: false,
        };
        Self {
            desk: DeskRecord::new(&bundle_root),
            bundle_root,
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            store: None,
            on_arc_write: None,
            sense_host: Arc::new(Mutex::new(None)),
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            mcp_tools: None,
            runtime_info: RuntimeIntrospection::default(),
            attachment_reads,
        }
    }

    /// Lets `send_message` attach files from where a Family shell on `workspace_root` may read
    /// under `shell`: the workspace, the configured extra roots, or anywhere when the owner
    /// grants reads anywhere (`shell.ownerExecution.unrestrictedRead`).
    pub fn with_attachment_reads(mut self, workspace_root: &Path, shell: &ShellConfig) -> Self {
        let roots = std::iter::once(workspace_root.to_path_buf())
            .chain(shell.extra_read_roots.iter().map(PathBuf::from))
            .chain(shell.extra_write_roots.iter().map(PathBuf::from))
            .collect();
        self.attachment_reads = AttachmentReads {
            roots,
            anywhere: shell
                .owner_execution
                .for_trust(Trust::Family)
                .unrestricted_read,
        };
        self
    }

    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
        self
    }

    pub fn with_store(mut self, store: Arc<ArcStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_arc_write_hook(mut self, hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_arc_write = Some(hook);
        self
    }

    pub fn with_sense_host(mut self, sense_host: Arc<Mutex<Option<Host>>>) -> Self {
        self.sense_host = sense_host;
        self
    }

    /// Shares the daemon's per-session turn locks, so `send_message` can record a send in the
    /// conversation it went to without racing the turns there.
    pub fn with_session_locks(mut self, session_locks: SessionLocks) -> Self {
        self.session_locks = session_locks;
        self
    }

    pub fn with_mcp_tools(mut self, mcp_tools: Arc<McpClientTools>) -> Self {
        self.mcp_tools = Some(mcp_tools);
        self
    }

    pub fn with_runtime_info(mut self, info: RuntimeIntrospection) -> Self {
        self.runtime_info = info;
        self
    }

    fn send_message(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`send_message` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let to = destination(input)?;
        let (sense, conversation_id) = (to.sense, to.conversation_id);
        let text = match &input["text"] {
            Value::Null => "",
            Value::String(text) => text.as_str(),
            _ => return Err("`text` must be a string".into()),
        };
        let files = outbound_files(&input["attachments"])?;
        if text.trim().is_empty() && files.is_empty() {
            return Err(
                "`text` (non-empty string) is required unless `attachments` names a file".into(),
            );
        }
        if !files.is_empty() && ctx.trust < Trust::Family {
            return Err(format!(
                "`send_message` attachments read files on this machine, which needs Family trust; \
                 effective trust is {:?}. Send the text alone.",
                ctx.trust
            ));
        }
        let host = self.connected_host(sense)?;
        let attachments = host
            .prepare_attachments(&files, &self.attachment_reads.scope())
            .map_err(|e| attachment_refusal(&e))?;
        let idempotency_key =
            self.send_message_key(&ctx.session_id, call_id, &to, text, &attachments);
        // One voice per chat: a worker's message to a chat goes to the turn there, not past it.
        // Files can't be handed over, so a message with files is sent as before.
        if ctx.session_id.starts_with(WORKER_SESSION_PREFIX) && attachments.is_empty() {
            let relayed = host.relay(
                sense,
                conversation_id,
                text,
                &ctx.session_id,
                ctx.trust,
                &idempotency_key,
            )?;
            return Ok(json!({
                "handed": true,
                "sense": sense,
                "conversation_id": conversation_id,
                "status": relayed.status(),
            })
            .to_string());
        }
        let mut recorder = OutboundRecorder::new(
            &self.bundle_root,
            Arc::clone(&self.session_locks),
            Arc::clone(&self.clock),
            "send_message",
        );
        if let Some(store) = &self.store {
            recorder = recorder.with_store(Arc::clone(store));
        }
        let sent = recorder.send_with_attachments(
            &host,
            sense,
            conversation_id,
            to.in_reply_to,
            text,
            &attachments,
            &idempotency_key,
            Some(&ctx.session_id),
        )?;
        let mut receipt = sent.receipt(sense, conversation_id);
        if !attachments.is_empty() {
            receipt["attachments"] = attachments
                .iter()
                .map(|m| json!({"name": m.name, "mime": m.mime, "bytes": m.bytes, "sha256": m.sha256}))
                .collect();
        }
        Ok(receipt.to_string())
    }

    /// The idempotency key of one `send_message` call, from what it sends: each file by content
    /// and name, the text, and the message it answers (see [`Self::call_key`]).
    fn send_message_key(
        &self,
        session_id: &str,
        call_id: &str,
        to: &Destination<'_>,
        text: &str,
        attachments: &[OutboundMedia],
    ) -> String {
        let mut sent = format!("{}\0{}\0{text}", to.sense, to.conversation_id);
        if let Some(id) = to.in_reply_to {
            sent.push_str(&format!("\0in_reply_to\0{id}"));
        }
        for m in attachments {
            sent.push_str(&format!("\0{}\0{}", m.sha256, m.name));
        }
        self.call_key("send_message", session_id, call_id, &sent)
    }

    /// The idempotency key of one call of `tool` that sends `content`. With a call id it is the
    /// same on every retry of that call, so a retry never sends twice; the digest of `content`
    /// keeps two different messages apart when a provider reuses fallback call ids (`call_0`)
    /// from turn to turn. Without a call id there is nothing to retry against, so the key is
    /// unique.
    fn call_key(&self, tool: &str, session_id: &str, call_id: &str, content: &str) -> String {
        let call_id = call_id.trim();
        if call_id.is_empty() {
            return format!(
                "tool:{tool}:{session_id}:{}-{}",
                self.clock.now_ms(),
                random_hex(&OsRng, 8)
            );
        }
        let digest = Sha256::digest(content.as_bytes());
        let short: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("tool:{tool}:{session_id}:{call_id}:{short}")
    }

    /// The sense host, for a send through `sense`.
    fn connected_host(&self, sense: &str) -> Result<Host, String> {
        self.sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| format!("sense `{sense}` is not connected (no active sense host)"))
    }

    fn send_choice_card(
        &self,
        input: &Value,
        call_id: &str,
        ctx: &ToolContext,
    ) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`send_choice_card` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let to = destination(input)?;
        let (sense, conversation_id) = (to.sense, to.conversation_id);
        let card = choice_card_input(input)?;
        let host = self.connected_host(sense)?;
        let mut asked = format!(
            "{sense}\0{conversation_id}\0{}\0{}\0{}",
            card.code.as_deref().unwrap_or_default(),
            card.title,
            card.prompt
        );
        for o in &card.options {
            asked.push_str(&format!("\0{}\0{}\0{}", o.id, o.label, o.effect));
        }
        if let Some(id) = to.in_reply_to {
            asked.push_str(&format!("\0in_reply_to\0{id}"));
        }
        let key = self.call_key("send_choice_card", &ctx.session_id, call_id, &asked);
        let mut recorder = OutboundRecorder::new(
            &self.bundle_root,
            Arc::clone(&self.session_locks),
            Arc::clone(&self.clock),
            "send_choice_card",
        );
        if let Some(store) = &self.store {
            recorder = recorder.with_store(Arc::clone(store));
        }
        let mut delivered_card = None;
        let sent = recorder.send_through(&host, &key, Some(&ctx.session_id), |host| {
            let sent =
                host.send_choice_card(sense, conversation_id, to.in_reply_to, &card, &key)?;
            let delivered = Sent {
                message_id: sent.message_id.clone(),
                said: choice_summary(&sent.choice),
            };
            delivered_card = Some(sent);
            Ok(delivered)
        })?;
        let mut receipt = sent.receipt(sense, conversation_id);
        if let Some(card) = delivered_card {
            receipt["code"] = json!(card.choice.code);
            receipt["shown_as"] = json!(if card.buttons { "buttons" } else { "text" });
            if !card.closed.is_empty() {
                receipt["closed"] = json!(card.closed);
            }
        }
        Ok(receipt.to_string())
    }

    fn arc_upsert(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        let kind = input["kind"].as_str().ok_or("`kind` is required")?;
        let id = input["id"].as_str().ok_or("`id` is required")?;
        let body = input.get("body").ok_or("`body` is required")?;
        if kind == KIND_HABITS {
            // A habit runs on its own later, with the trust it declares (Family by default), so a
            // turn may only save one that runs with no more trust than the turn itself has.
            let habit_trust = resolve_habit_trust(body)?;
            if habit_trust > ctx.trust {
                return Err(format!(
                    "habit `{id}` would run with {} trust, more than this {}-trust turn has; set \
                     the body's `trust` to `{}` or lower, or save it from a Family-trust turn",
                    crate::format_trust(habit_trust),
                    crate::format_trust(ctx.trust),
                    crate::format_trust(ctx.trust).to_ascii_lowercase()
                ));
            }
        }
        let opened;
        let store: &ArcStore = match &self.store {
            Some(s) => s.as_ref(),
            None => {
                opened = ArcStore::open_bundle(&self.bundle_root).map_err(|e| e.to_string())?;
                &opened
            }
        };
        let generation = match store.get_record(kind, id).map_err(|e| e.to_string())? {
            Some(existing) => store
                .cas_update(kind, id, existing.generation, body)
                .map_err(|e| e.to_string())?,
            None => store
                .put_record(kind, id, body)
                .map_err(|e| e.to_string())?,
        };
        if let Some(hook) = &self.on_arc_write {
            hook();
        }
        Ok(format!("{kind}/{id} saved at generation {generation}"))
    }

    fn arc_query(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`arc_query` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let sql = input
            .get("sql")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let table = input
            .get("table")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if sql.is_some() && table.is_some() {
            return Err("pass either `sql` or `table`, not both".into());
        }
        if sql.is_none() && table.is_none() {
            return Err(format!(
                "either `sql` (read-only SELECT/PRAGMA) or `table` is required; queryable tables: {}",
                QUERYABLE_TABLES.join(", ")
            ));
        }

        let max_rows = match input.get("limit") {
            None | Some(Value::Null) => DEFAULT_QUERY_MAX_ROWS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`limit` must be a positive integer".to_string())?;
                if raw == 0 {
                    return Err("`limit` must be at least 1".into());
                }
                usize::try_from(raw)
                    .unwrap_or(MAX_QUERY_ROWS_CAP)
                    .min(MAX_QUERY_ROWS_CAP)
            }
        };
        let max_bytes = match input.get("max_bytes") {
            None | Some(Value::Null) => DEFAULT_QUERY_MAX_BYTES,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .ok_or_else(|| "`max_bytes` must be a positive integer".to_string())?;
                if raw < 1024 {
                    return Err("`max_bytes` must be at least 1024".into());
                }
                usize::try_from(raw)
                    .unwrap_or(MAX_QUERY_BYTES_CAP)
                    .min(MAX_QUERY_BYTES_CAP)
            }
        };
        let opts = QueryOptions {
            max_rows,
            max_bytes,
        };

        let db_path = ouro_arc::bundle_db_path(&self.bundle_root);
        if !db_path.is_file() {
            return Ok(json!({
                "exists": false,
                "columns": [],
                "rows": [],
                "row_count": 0,
                "truncated": false,
                "truncation_reason": null,
            })
            .to_string());
        }

        let result = if let Some(raw_sql) = sql {
            query_readonly_sql(&db_path, raw_sql, opts).map_err(|e| e.to_string())?
        } else if let Some(tbl) = table {
            let offset = match input.get("offset") {
                None | Some(Value::Null) => 0usize,
                Some(v) => {
                    let raw = v
                        .as_u64()
                        .ok_or_else(|| "`offset` must be a non-negative integer".to_string())?;
                    usize::try_from(raw).unwrap_or(usize::MAX)
                }
            };
            let opt_str = |k: &str| {
                input
                    .get(k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let filter = TableLookupFilter {
                id: opt_str("id"),
                lane: opt_str("lane"),
                kind: opt_str("kind"),
                day: opt_str("day"),
                status: opt_str("status"),
                offset,
            };
            query_readonly_table(&db_path, tbl, &filter, opts).map_err(|e| e.to_string())?
        } else {
            return Err("either `sql` or `table` is required".into());
        };

        let raw_json = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        let scrubbed = self.redactor.redact_value(&raw_json);
        Ok(self.redactor.redact(&scrubbed.to_string()))
    }

    fn sense_status(&self, ctx: &ToolContext) -> Result<String, String> {
        let host = self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let sock_path = crate::sense_bridge::default_sense_socket_path(&self.bundle_root);
        let socket_present = sock_path.exists();

        let (paused, sense_paused_map): (bool, BTreeMap<String, bool>) = match &self.store {
            Some(store) => {
                let p = store.flag("paused").unwrap_or(false);
                let mut per = BTreeMap::new();
                for name in self.runtime_info.configured_senses.keys() {
                    let sp = p || store.flag(&format!("paused:{name}")).unwrap_or(false);
                    per.insert(name.clone(), sp);
                }
                (p, per)
            }
            None => (false, BTreeMap::new()),
        };

        let mut sense_entries = Vec::new();
        for (name, enabled) in &self.runtime_info.configured_senses {
            let connected = host.as_ref().is_some_and(|h| h.is_connected(name));
            let health_report = host.as_ref().and_then(|h| h.health(name));
            let health = health_report.as_ref().map(|h| {
                json!({
                    "status": h.status,
                    "detail": h.detail.as_deref().map(|d| self.redactor.redact(d)),
                })
            });
            let status = if let Some(h) = &health_report {
                serde_json::to_value(h.status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "running".into())
            } else if connected {
                "connected".into()
            } else if *enabled {
                "configured".into()
            } else {
                "disabled".into()
            };
            sense_entries.push(json!({
                "id": name,
                "enabled": enabled,
                "connected": connected,
                "status": status,
                "paused": sense_paused_map.get(name).copied().unwrap_or(paused),
                "health": health,
            }));
        }

        let mcp_snapshot = self
            .mcp_tools
            .as_ref()
            .map(|m| m.status_snapshot())
            .unwrap_or_else(|| {
                json!({
                    "configured": 0,
                    "connected": 0,
                    "failed": 0,
                    "attempted": false,
                    "servers": [],
                    "diagnostics": [],
                })
            });

        let db_path = ouro_arc::bundle_db_path(&self.bundle_root);
        let db_stats = inspect_db_stats(&db_path)
            .ok()
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or_else(|| {
                json!({
                    "path": db_path.display().to_string(),
                    "exists": db_path.is_file(),
                    "size_bytes": 0,
                    "wal_bytes": 0,
                    "tables": {},
                })
            });

        let agent = if self.runtime_info.agent_name.is_empty() {
            ctx.bundle_id.clone()
        } else {
            self.runtime_info.agent_name.clone()
        };
        let payload = json!({
            "engine": {"name": ENGINE_NAME, "version": ENGINE_VERSION},
            "agent": agent,
            "session": {
                "session_id": ctx.session_id,
                "sense": infer_session_sense(&ctx.session_id),
                "effective_trust": trust_label(ctx.trust),
                "subagent_depth": ctx.subagent_depth,
            },
            "lanes": self.runtime_info.lanes,
            "senses": {
                "paused": paused,
                "socket_path": sock_path.display().to_string(),
                "socket_present": socket_present,
                "host_attached": host.is_some(),
                "entries": sense_entries,
            },
            "mcp_servers": mcp_snapshot,
            "friction": crate::friction::Backlog::scan(&self.bundle_root, self.clock.now_ms()).summary(),
            "extensions": {
                "plugins_count": self.runtime_info.plugins.len(),
                "plugins": self.runtime_info.plugins,
                "plugin_diagnostics": self.runtime_info.plugin_diagnostics,
                "skills_count": self.runtime_info.skill_count,
                "skill_notes": self.runtime_info.skill_notes,
            },
            "database": db_stats,
        });
        let scrubbed = self.redactor.redact_value(&payload);
        Ok(self.redactor.redact(&scrubbed.to_string()))
    }

    fn report_friction(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`report_friction` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let component = input
            .get("component")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`component` (non-empty string) is required".to_string())?;
        let severity = input
            .get("severity")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| crate::friction::severity_rank(s).is_some())
            .ok_or_else(|| {
                "`severity` must be one of `low`, `medium`, `high`, or `critical`".to_string()
            })?;
        let symptom = input
            .get("symptom")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "`symptom` (non-empty string) is required".to_string())?;
        let evidence = input
            .get("evidence")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| self.redactor.redact(s));
        let suggested_fix = input
            .get("suggested_fix")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| self.redactor.redact(s));

        let report = crate::friction::Report {
            component: self.redactor.redact(component),
            severity,
            symptom: self.redactor.redact(symptom),
            fingerprint: input
                .get("fingerprint")
                .and_then(Value::as_str)
                .map(str::to_string),
            evidence,
            suggested_fix,
        };
        let now = self.clock.now_ms();
        crate::friction::record(&self.bundle_root, report, &ctx.session_id, now)
            .map(|v| v.to_string())
    }

    fn resolve_friction(&self, input: &Value, ctx: &ToolContext) -> Result<String, String> {
        if ctx.trust < Trust::Friend {
            return Err(format!(
                "`resolve_friction` requires Friend or Family trust; effective trust is {:?}",
                ctx.trust
            ));
        }
        let fingerprints: Vec<String> = input
            .get("fingerprints")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .ok_or_else(|| {
                "`fingerprints` (non-empty array of record fingerprints) is required".to_string()
            })?;
        let status = input.get("status").and_then(Value::as_str).unwrap_or("");
        let resolution = input
            .get("resolution")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "`resolution` is required: name the fix, or link the issue, pull request or task \
                 that tracks it"
                    .to_string()
            })?;
        let resolution = self.redactor.redact(resolution);
        crate::friction::close(
            &self.bundle_root,
            &fingerprints,
            status,
            &resolution,
            self.clock.now_ms(),
        )
        .map(|v| v.to_string())
    }

    /// Searches `desk/_record/diary`, `desk/_record/notes`, and live `arc` records.
    pub fn search(&self, query: &str) -> Value {
        let needle = query.trim().to_ascii_lowercase();
        let mut matches = Vec::new();
        if needle.is_empty() {
            return json!({"query": query, "matches": matches});
        }
        for (kind, label) in [(DeskKind::Diary, "diary"), (DeskKind::Notes, "notes")] {
            if let Ok(entries) = self.desk.entries(kind) {
                for entry in entries {
                    for (idx, line) in entry.content.lines().enumerate() {
                        if line.to_ascii_lowercase().contains(&needle) {
                            let snippet = self.redactor.redact(line);
                            matches.push(json!({
                                "source": format!("desk/{label}/{}", entry.name),
                                "line": idx + 1,
                                "snippet": snippet.chars().take(240).collect::<String>(),
                            }));
                            if matches.len() >= MAX_SEARCH_MATCHES {
                                return json!({"query": query, "matches": matches, "truncated": true});
                            }
                        }
                    }
                }
            }
        }
        let opened;
        let store = match &self.store {
            Some(s) => Some(s.as_ref()),
            None if ouro_arc::bundle_db_path(&self.bundle_root).exists() => {
                opened = ArcStore::open_bundle(&self.bundle_root).ok();
                opened.as_ref()
            }
            None => None,
        };
        if let Some(store) = store {
            for kind in [
                KIND_OBLIGATIONS,
                KIND_OBLIGATIONS_INNER,
                KIND_CARES,
                KIND_INTENTIONS,
                KIND_COMMITMENTS,
                KIND_EPISODES,
            ] {
                if let Ok(records) = store.list(kind) {
                    for r in records {
                        let serialized = r.body.to_string();
                        if r.id.to_ascii_lowercase().contains(&needle)
                            || serialized.to_ascii_lowercase().contains(&needle)
                        {
                            let snippet = self.redactor.redact(&serialized);
                            matches.push(json!({
                                "source": format!("arc/{kind}/{}", r.id),
                                "id": r.id,
                                "kind": kind,
                                "snippet": snippet.chars().take(240).collect::<String>(),
                            }));
                            if matches.len() >= MAX_SEARCH_MATCHES {
                                return json!({"query": query, "matches": matches, "truncated": true});
                            }
                        }
                    }
                }
            }
        }
        json!({"query": query, "matches": matches, "truncated": false})
    }
}

impl ToolExecutor for DaemonTools {
    fn descriptors(&self) -> Vec<ToolDescriptor> {
        vec![
            ToolDescriptor::new(
                "desk_record_write",
                "Append a dated entry to today's markdown diary under `desk/_record/diary/`. Accepts a non-empty text string and returns the destination file path without overwriting earlier lines. Persists local bundle state and requires Friend or Family trust. Use this for durable episodic notes and decisions; use friend_note_write for person-specific context, arc_upsert for structured continuity records, and report_friction for broken tools or environment issues.",
                json!({
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": {"type": "string", "description": "Markdown text to append to today's diary file."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "friend_note_write",
                "Append a situated note about a specific person to `desk/_record/notes/friend-<friend>.md`. Accepts a plain friend identifier (without path separators) and text, returning the updated file path while preserving prior notes. Persists local bundle state and requires Friend or Family trust. Use this for durable relationship context; use desk_record_write for general diary entries and track_promise for something I owe someone.",
                json!({
                    "type": "object",
                    "required": ["friend", "text"],
                    "properties": {
                        "friend": {"type": "string", "description": "Plain friend identifier or slug without path separators."},
                        "text": {"type": "string", "description": "Markdown note to append for this friend."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "arc_upsert",
                "Create or atomically update one structured continuity record in `state/ouro.db` (such as `obligations`, `obligations/inner`, `cares`, `intentions`, `commitments`, `episodes`, `packets`, or `habits`). Accepts kind, id, and a JSON object body, returning the saved record path and monotonic generation while marking git-sync snapshots dirty. Mutates `ouro.db` and requires Friend or Family trust. Use arc_query to read existing rows before overwriting, track_promise to open or close a promise, and desk_record_write for freeform diary prose.",
                json!({
                    "type": "object",
                    "required": ["kind", "id", "body"],
                    "properties": {
                        "kind": {"type": "string", "description": "Record kind (for example `obligations`, `obligations/inner`, `cares`, `intentions`, `commitments`, `episodes`, `packets`, or `habits`)."},
                        "id": {"type": "string", "description": "Stable relative record identifier within the kind."},
                        "body": {"type": "object", "description": "JSON object payload for the record."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "desk_search",
                "Run a case-insensitive exact substring search across `desk/_record/diary/`, `desk/_record/notes/`, and typed continuity records in `state/ouro.db`, returning up to 50 redacted snippets with source pointers. Accepts a required query string and performs no mutations. Read-only with no side effects. Use this for exact literal substrings, IDs, or URLs; use recall_memory for BM25 + recency ranked natural-language recall across memory and friend profiles, and arc_query for SQL filtering, sorting, counts, or schema inspection over `ouro.db`.",
                json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": {"type": "string", "description": "Case-insensitive keyword or phrase to search for."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "arc_query",
                "Run a bounded, strictly read-only query over `state/ouro.db` via either a read-only SQL statement (`SELECT`, `WITH ... SELECT`, or allowlisted `PRAGMA table_info(...)`) or a structured table lookup (`obligations`, `episodes`, `intentions`, `habits`, `packets`, `cares`, `commitments`, `flight_events`, `turn_attempts`, `inbound_journal`, `jobs`, `approvals`, or `arc_records`/`records`). Enforces `SQLITE_OPEN_READ_ONLY` plus `PRAGMA query_only = ON`, row/byte limits (default 100 rows / 64 KiB, max 500 rows / 128 KiB), and SecretRedactor scrubbing, returning structured JSON columns and rows. Read-only against SQLite with no mutations; requires Friend or Family trust. Use this instead of shell `sqlite3` or reading `state/ouro.db` with read_file, and use desk_search for full-text prose searches across diary markdown files.",
                json!({
                    "type": "object",
                    "properties": {
                        "sql": {"type": "string", "description": "Single read-only SQL statement (`SELECT`, `WITH ... SELECT`, `EXPLAIN QUERY PLAN SELECT`, or allowlisted `PRAGMA`). Mutually exclusive with `table`."},
                        "table": {"type": "string", "description": "Structured table name (`obligations`, `episodes`, `intentions`, `habits`, `packets`, `cares`, `commitments`, `flight_events`, `turn_attempts`, `inbound_journal`, `jobs`, `approvals`, `arc_records`, or `records`). Mutually exclusive with `sql`."},
                        "id": {"type": "string", "description": "Optional exact record id filter for structured `table` lookup."},
                        "lane": {"type": "string", "enum": ["outward", "inner"], "description": "Optional lane filter when querying `obligations`."},
                        "kind": {"type": "string", "description": "Optional kind filter when querying `arc_records`/`records`."},
                        "day": {"type": "string", "description": "Optional `YYYY-MM-DD` day filter when querying `flight_events`."},
                        "status": {"type": "string", "description": "Optional status filter for `jobs`, `turn_attempts`, or `side_effect_journal`."},
                        "offset": {"type": "integer", "minimum": 0, "description": "Optional row offset for structured `table` lookup pagination (default 0)."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_QUERY_ROWS_CAP, "description": "Maximum rows to return (default 100, capped at 500)."},
                        "max_bytes": {"type": "integer", "minimum": 1024, "maximum": MAX_QUERY_BYTES_CAP, "description": "Maximum serialized row payload bytes (default 65536, capped at 131072)."}
                    }
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "sense_status",
                "Inspect the daemon's live runtime state in one structured JSON snapshot: connected senses on `sense.sock`, pause switches, configured and connected `mcpServers` with diagnostics, loaded plugins and skill count, current session sense and effective trust level, active outward/inner model lanes, the friction backlog and whether a drain is due, and `state/ouro.db` size and table row counts. Takes no required arguments and redacts all outputs through SecretRedactor without exposing tokens or credentials. Read-only and available at all trust levels with no side effects. Use this for self-diagnostics instead of running `ps`, inspecting sockets, or reading redacted config files through shell.",
                json!({
                    "type": "object",
                    "properties": {}
                }),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "report_friction",
                "Record a deduplicated friction report under `desk/_friction/` when a tool, sense, MCP server, skill, or sandbox environment gets in the way, so recurring drag is fixed in batches. Accepts component, severity (`low`, `medium`, `high`, or `critical`), symptom, plus optional fingerprint, evidence pointer, and suggested_fix; a repeat with the same fingerprint adds an occurrence, keeps the higher severity, merges evidence, and reopens a record that was closed. Writes local bundle state, scrubs secrets, and requires Friend or Family trust. Filing alone is for `low`, low-grade drag. `medium` or worse means it is broken now: start its fix this turn (hand it to a coding agent or open a lane) rather than working around it. Check whether you can push to the repo it lives in (for example `gh api repos/<owner>/<repo> --jq .permissions.push`), don't assume: if you can, fix and ship it (pull request, merge on green, release, install); if you can't, fix what you own (your bundle, config, skills) now and send the fix upstream as a pull request from a fork, or an issue with evidence and a suggested fix. Then close the record with resolve_friction linking it; one left open and unlinked for 2h starts a drain.",
                json!({
                    "type": "object",
                    "required": ["component", "severity", "symptom"],
                    "properties": {
                        "component": {"type": "string", "description": "Affected subsystem or tool (for example `tool:shell`, `mcp:browser`, `sense:teams`, `skill:triage`, or `env:sandbox`)."},
                        "severity": {"type": "string", "enum": ["low", "medium", "high", "critical"], "description": "Operational impact level of the defect."},
                        "symptom": {"type": "string", "description": "Concrete, observable failure or unexpected behavior."},
                        "fingerprint": {"type": "string", "description": "Optional stable deduplication key; derived deterministically from component and symptom when omitted."},
                        "evidence": {"type": "string", "description": "Optional non-secret pointer to evidence (tool call id, file path, exit code, or session id)."},
                        "suggested_fix": {"type": "string", "description": "Optional concrete diagnosis or workaround hypothesis."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "resolve_friction",
                "Close friction records in `desk/_friction/` so the queue stays honest and closed records stop triggering a drain. Accepts the records' fingerprints, a status (`resolved` when it is fixed or no longer happens, `drained` when tracked work such as an issue, pull request or task now owns it), and a resolution naming the fix or linking the tracked work. Returns what it closed, any fingerprints it couldn't find, and the open backlog that remains; requires Friend or Family trust. Close records that share a root cause in one call; a record reported again later reopens on its own.",
                json!({
                    "type": "object",
                    "required": ["fingerprints", "status", "resolution"],
                    "properties": {
                        "fingerprints": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": "Fingerprints of the records to close (the file names in `desk/_friction/` without `.json`)."},
                        "status": {"type": "string", "enum": ["resolved", "drained"], "description": "`resolved`: fixed, or it no longer happens. `drained`: handed to tracked work."},
                        "resolution": {"type": "string", "description": "The fix (commit, pull request, release or change), or the link to the issue, pull request or task that tracks it."}
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "send_message",
                "Send a message to a conversation through a connected sense; people see it, and it needs Friend or Family trust. From a worker's session (`mcp:`) a message to a chat is not sent: it goes to the turn in that chat, which tells them once, in your voice, with what it is already saying. The receipt says `handed` and `status` (`joined_running_turn`, `queued_behind_turn`, `started_turn` or `already_handed`); don't send it again. Elsewhere it is delivered: the receipt gives `message_id`, each file sent and `session_record`, how it was saved into that chat's history (`recorded`, `deferred` until the turn running there ends, `already_recorded`, `skipped_current_session`, or `failed` with the message still delivered). The same text to the same chat within 10 minutes is refused, since they already have it. Files go before the text, by absolute path from where your shell may read: images, PDF, plain text, audio or MP4, up to 25 MiB each and 10 per message, with Family trust and a sense that sends files (iMessage does). In a long turn, use it to tell the current chat (`reply_to` in `<turn_context>`) where things stand; your reply still answers there, so don't repeat what you sent. To answer one earlier message inline, send it here with `in_reply_to` and end your turn with NO_REPLY.",
                json!({
                    "type": "object",
                    "required": ["sense", "conversation_id"],
                    "properties": {
                        "sense": {"type": "string", "description": "Target connected sense id (for example `teams`, `imessage`, `mail`, `a2a`, or `ahp`)."},
                        "conversation_id": {"type": "string", "description": "Destination conversation, chat, or peer identifier."},
                        "in_reply_to": {"type": "string", "description": IN_REPLY_TO},
                        "text": {"type": "string", "description": "Outbound message text to deliver; a caption when files are attached. Required unless `attachments` names a file."},
                        "attachments": {
                            "type": "array",
                            "maxItems": MAX_ATTACHMENTS,
                            "description": "Files to send before the text, each by absolute path (Family trust).",
                            "items": {
                                "type": "object",
                                "required": ["path"],
                                "properties": {
                                    "path": {"type": "string", "description": "Absolute path of the file, for example a photo you received or an image you saved in the workspace."},
                                    "name": {"type": "string", "description": "Optional file name the recipient sees; the file's own name by default."},
                                    "mime": {"type": "string", "description": "Optional type, used only when the file's bytes don't show it."}
                                }
                            }
                        }
                    }
                }),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "send_choice_card",
                format!(
                    "Ask a person to pick one of 1 to {options} options with a choice card, delivered to a specific conversation through a connected sense plugin: buttons where the sense draws cards (Teams, Telegram), otherwise numbered text that ends with the exact replies that answer it (iMessage). Accepts non-empty sense and conversation_id strings, a title (the question), an optional one-line prompt, the options (each an `id` you know it by, a `label` its button says and a `detail` saying in one line what picking it does) and an optional `code`, the short word a person types to answer; left out, the card gets the conversation's next free `Q<n>`, and a code a card there had before is refused, since that card's buttons would answer this one. Fields a person could misread are refused with the fix, and nothing is sent. Returns the delivery receipt with the card's `code`, `shown_as` (`buttons` or `text`), `closed` (older open cards there that this one closed: a conversation keeps at most {kept}) and `session_record`, which says how a summary of the card was saved into that conversation's own history, as for send_message. When the person presses a button or replies with an option's number, label or id, or the code and number (\"Q1 2\"), their message reaches your turn in that conversation after a line saying what they picked. A card answers once, for 24 hours, and a reply that fits more than one open card picks nothing and says so. Produces external messages visible to other people and requires Friend or Family trust plus an active connected sense host. Use this when a decision comes down to a few clear options; ask an open question with send_message or your normal reply.",
                    options = CHOICE_LIMITS.options,
                    kept = MAX_CHOICE_CARDS,
                ),
                json!({
                    "type": "object",
                    "required": ["sense", "conversation_id", "title", "options"],
                    "properties": {
                        "sense": {"type": "string", "description": "Target connected sense id (for example `teams`, `telegram` or `imessage`)."},
                        "conversation_id": {"type": "string", "description": "Destination conversation or chat identifier."},
                        "in_reply_to": {"type": "string", "description": IN_REPLY_TO},
                        "title": {"type": "string", "description": format!("The question, one line of at most {} characters, such as \"Which name ships?\".", CHOICE_LIMITS.title)},
                        "prompt": {"type": "string", "description": format!("Optional line of context under the title, at most {} characters and not starting with a number.", CHOICE_LIMITS.prompt)},
                        "code": {"type": "string", "description": format!("Optional word a person types to answer: a capital letter, then capitals or digits, at most {} (\"L7\"), new to this conversation. Left out, the card gets the next free `Q<n>`.", CHOICE_LIMITS.code)},
                        "options": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": CHOICE_LIMITS.options,
                            "description": "The choices, numbered from 1 in this order.",
                            "items": {
                                "type": "object",
                                "required": ["id", "label", "detail"],
                                "properties": {
                                    "id": {"type": "string", "description": format!("The id you know the option by, such as \"orca\", at most {} characters; it comes back with the pick. Not a number other than the option's own.", CHOICE_LIMITS.id)},
                                    "label": {"type": "string", "description": format!("What its button says, in a word or two (at most {} characters), not only digits and with no dash but a hyphen inside a word.", CHOICE_LIMITS.label)},
                                    "detail": {"type": "string", "description": format!("What picking it does, in one line of at most {} characters, such as \"Ship as Orca.\".", CHOICE_LIMITS.effect)}
                                }
                            }
                        }
                    }
                }),
            )
            .with_effect(Effect::Write, false),
        ]
    }

    fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let result = match call.name.as_str() {
            "desk_record_write" => call.input["text"]
                .as_str()
                .ok_or_else(|| "`text` is required".to_string())
                .and_then(|text| {
                    self.desk
                        .append(
                            DeskKind::Diary,
                            &ouro_arc::day_from_ms(self.clock.now_ms()),
                            text,
                        )
                        .map(|p| format!("appended to {}", p.display()))
                        .map_err(|e| e.to_string())
                }),
            "friend_note_write" => {
                match (call.input["friend"].as_str(), call.input["text"].as_str()) {
                    (Some(friend), Some(text)) => self
                        .desk
                        .append(DeskKind::Notes, &format!("friend-{friend}"), text)
                        .map(|p| format!("appended to {}", p.display()))
                        .map_err(|e| e.to_string()),
                    _ => Err("`friend` and `text` are required".into()),
                }
            }
            "arc_upsert" => self.arc_upsert(&call.input, ctx),
            "desk_search" => call.input["query"]
                .as_str()
                .ok_or_else(|| "`query` is required".to_string())
                .map(|q| self.search(q).to_string()),
            "arc_query" => self.arc_query(&call.input, ctx),
            "sense_status" => self.sense_status(ctx),
            "report_friction" => self.report_friction(&call.input, ctx),
            "resolve_friction" => self.resolve_friction(&call.input, ctx),
            "send_message" => self.send_message(&call.input, &call.id, ctx),
            "send_choice_card" => self.send_choice_card(&call.input, &call.id, ctx),
            other => Err(format!(
                "unknown tool `{other}` in session {}",
                ctx.session_id
            )),
        };
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(text) => ToolOutcome::error(text),
        }
    }
}

/// Loaded Agent Plugins 1.0 + merged SkillRegistry (including embedded `skill-management` and
/// both Agent Plugins 1.0 and legacy v1 plain-markdown bundle skills).
pub struct BundleExtensions {
    pub plugins: Vec<Plugin>,
    pub skills: SkillRegistry,
    /// Blocking lockfile or pinned-plugin integrity errors (never set for legacy v1 markdown skills).
    pub plugin_diagnostics: Vec<String>,
    /// Non-blocking informational notes for legacy v1 bundle skills or skipped entries.
    pub skill_notes: Vec<String>,
}

impl BundleExtensions {
    pub fn load(bundle_root: &Path) -> Self {
        let mut plugins = Vec::new();
        let mut plugin_diagnostics = Vec::new();
        let mut skill_notes = Vec::new();
        let lockfile = bundle_root.join("plugins.lock.json");
        let plugins_dir = bundle_root.join("plugins");
        if lockfile.is_file() {
            match Lockfile::load(&lockfile) {
                Ok(lock) => {
                    let store = PluginStore::new(&plugins_dir);
                    for name in lock.plugins.keys() {
                        match load_pinned(&store, &lock, name) {
                            Ok(plugin) => plugins.push(plugin),
                            Err(e) => plugin_diagnostics.push(format!("plugin `{name}`: {e}")),
                        }
                    }
                }
                Err(e) => plugin_diagnostics.push(format!("plugins.lock.json: {e}")),
            }
        }
        let mut builder = SkillRegistry::builder().with_builtin();
        for p in &plugins {
            builder = builder.with_plugin(p);
        }
        let mut skills = match builder.build() {
            Ok(reg) => reg,
            Err(e) => {
                plugin_diagnostics.push(format!("plugin skills conflict: {e}"));
                SkillRegistry::builder()
                    .with_builtin()
                    .build()
                    .unwrap_or_default()
            }
        };
        // Load BOTH Agent Plugins 1.0 skills and legacy v1 plain-markdown skills from
        // `<bundle>/skills/` gracefully so one bad or legacy file never drops the rest.
        let bundle_skills_dir = bundle_root.join("skills");
        if bundle_skills_dir.is_dir() {
            let loaded = load_bundle_skills_lenient(&bundle_skills_dir);
            skill_notes.extend(loaded.notes);
            let merge_notes = skills.merge_bundle_skills(loaded.skills);
            skill_notes.extend(merge_notes);
        }
        Self {
            plugins,
            skills,
            plugin_diagnostics,
            skill_notes,
        }
    }

    pub fn skill_names(&self) -> Vec<String> {
        self.skills.list().map(|s| s.name.clone()).collect()
    }

    pub fn skill_list(&self) -> Vec<&Skill> {
        self.skills.list().collect()
    }
}

/// What `in_reply_to` does and when to use it, for every tool that sends into a chat.
const IN_REPLY_TO: &str = "Optional id of one message in that conversation to answer inline (an iMessage inline reply, a Telegram quoted reply, a Teams chat reply). Use it only to answer one specific earlier message in a busy chat, where a plain message would be ambiguous; leave it out otherwise and the message goes out top-level. The message you were just sent is `message_id` in `<turn_context>`; a `[replying to ...]` line names the message the person answered. Senses without inline replies ignore it.";

/// Where a send goes: its non-empty `sense` and `conversation_id`, trimmed, and the message it
/// answers inline, if `in_reply_to` names one.
struct Destination<'a> {
    sense: &'a str,
    conversation_id: &'a str,
    in_reply_to: Option<&'a str>,
}

fn destination(input: &Value) -> Result<Destination<'_>, String> {
    let sense = input["sense"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "`sense` (non-empty string) is required".to_string())?;
    let conversation_id = input["conversation_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "`conversation_id` (non-empty string) is required".to_string())?;
    let in_reply_to = match &input["in_reply_to"] {
        Value::Null => None,
        Value::String(id) if !id.trim().is_empty() => Some(id.trim()),
        _ => {
            return Err(
                "`in_reply_to` must be a message id from that conversation (`message_id` in \
                 `<turn_context>`, or one in a `[replying to ...]` line); leave it out to send \
                 top-level"
                    .into(),
            );
        }
    };
    Ok(Destination {
        sense,
        conversation_id,
        in_reply_to,
    })
}

/// The card a `send_choice_card` call asks for. Only the fields' shape is read here; the card's
/// own checks judge what they say.
fn choice_card_input(input: &Value) -> Result<ChoiceCard, String> {
    let text = |key: &str, what: &str| -> Result<Option<String>, String> {
        match &input[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(format!("`{key}` must be a string: {what}")),
        }
    };
    const TITLE: &str = "the question, such as \"Which name ships?\"";
    let title = text("title", TITLE)?.ok_or_else(|| format!("`title` is required: {TITLE}"))?;
    let prompt = text("prompt", "one line of context under the title")?.unwrap_or_default();
    let code = text("code", "the word a person types to answer, such as \"L7\"")?
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());
    let Value::Array(items) = &input["options"] else {
        return Err(format!(
            "`options` must be a list of 1 to {} choices, like [{{\"id\": \"orca\", \"label\": \
             \"Orca\", \"detail\": \"Ship as Orca.\"}}]",
            CHOICE_LIMITS.options
        ));
    };
    let options = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let field = |key: &str, what: &str| match &item[key] {
                Value::String(s) => Ok(s.clone()),
                _ => Err(format!("option {} needs `{key}` (string): {what}", i + 1)),
            };
            Ok(ChoiceOption::new(
                field("id", "the id you know it by, such as \"orca\"")?,
                field("label", "what its button says, in a word or two")?,
                field("detail", "what picking it does, in one line")?,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(ChoiceCard {
        code,
        title,
        prompt,
        options,
    })
}

/// The files a `send_message` call attaches: `[{path, name?, mime?}]`, or bare path strings.
fn outbound_files(value: &Value) -> Result<Vec<OutboundFile>, String> {
    let items = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Array(items) => items,
        _ => {
            return Err(
                "`attachments` must be a list of files, like [{\"path\": \"/full/path/photo.jpg\"}]"
                    .into(),
            );
        }
    };
    if items.len() > MAX_ATTACHMENTS {
        return Err(format!(
            "`attachments` lists {} files; send at most {MAX_ATTACHMENTS} per message",
            items.len()
        ));
    }
    let optional = |item: &Value, key: &str| -> Result<Option<String>, String> {
        match &item[key] {
            Value::Null => Ok(None),
            Value::String(s) if s.trim().is_empty() => Ok(None),
            Value::String(s) => Ok(Some(s.trim().to_string())),
            _ => Err(format!("attachment `{key}` must be a string")),
        }
    };
    items
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            let path = match item {
                Value::String(path) => Some(path.trim().to_string()),
                Value::Object(_) => optional(item, "path")?,
                _ => None,
            }
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                format!(
                    "attachment {} needs a `path` (absolute path string)",
                    idx + 1
                )
            })?;
            Ok(OutboundFile {
                path,
                name: optional(item, "name")?,
                mime: optional(item, "mime")?,
            })
        })
        .collect()
}

/// The tool error for a file `send_message` can't attach, with the way forward when the file
/// is outside what the shell may read.
fn attachment_refusal(e: &AttachmentError) -> String {
    match e.error {
        MediaError::OutsideScope(_) => format!(
            "{e}. Save the file inside the workspace and send that path, or ask the owner to add \
             its folder to `shell.extraReadRoots` in agent.json."
        ),
        _ => e.to_string(),
    }
}

pub struct BaseToolsSpec<'a> {
    pub bundle_root: &'a Path,
    pub workspace_root: &'a Path,
    pub store: Arc<ArcStore>,
    pub sandbox: Arc<Sandbox>,
    pub clock: Arc<dyn Clock>,
    pub redactor: Arc<SecretRedactor>,
    pub on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    pub sense_host: Arc<Mutex<Option<Host>>>,
    pub skills: Arc<SkillRegistry>,
    pub mcp_tools: Arc<McpClientTools>,
    pub runtime_info: RuntimeIntrospection,
    /// The daemon's per-session turn locks, so `send_message` records sends without racing turns.
    pub session_locks: SessionLocks,
    pub shell_config: ShellConfig,
    pub extra: Vec<Arc<dyn ToolExecutor>>,
}

struct DaemonSearchKeyProvider {
    credentials: Option<Arc<CredentialManager>>,
    redactor: Arc<SecretRedactor>,
}

/// Reads search keys where `ouro-v2 auth --provider <tavily|brave-search>` stores them (the
/// agent's provider credential store), then the matching environment variable.
impl SearchKeyProvider for DaemonSearchKeyProvider {
    fn get_key(&self, name: &str) -> Option<String> {
        let provider = match name {
            ENV_BRAVE_SEARCH_API_KEY => "brave-search",
            ENV_TAVILY_API_KEY => "tavily",
            _ => return None,
        };
        let secret = match &self.credentials {
            Some(creds) => {
                let lookup = CredentialLookup {
                    allow_env_fallback: true,
                    ..CredentialLookup::default()
                };
                creds
                    .resolve(provider, &lookup)
                    .ok()?
                    .secret
                    .trim()
                    .to_string()
            }
            None => std::env::var(name).ok()?.trim().to_string(),
        };
        if secret.is_empty() {
            return None;
        }
        self.redactor.add_vault_value(&secret);
        Some(secret)
    }
}

/// Runs `web_search` through GitHub Copilot's hosted search with the agent's own
/// `github-copilot` credential, the same one its lanes resolve. Built on first use and kept, so
/// a token exchange is cached like a lane's.
struct DaemonCopilotSearch {
    credentials: Arc<CredentialManager>,
    clock: Arc<dyn Clock>,
    provider: Mutex<Option<Arc<CopilotProvider>>>,
}

impl DaemonCopilotSearch {
    fn provider(&self) -> std::result::Result<Arc<CopilotProvider>, String> {
        let mut built = self.provider.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(provider) = built.as_ref() {
            return Ok(Arc::clone(provider));
        }
        let lookup = CredentialLookup::default();
        let resolved = ["github-copilot", "copilot"]
            .iter()
            .find_map(|name| self.credentials.resolve(name, &lookup).ok())
            .ok_or_else(|| "no github-copilot credential".to_string())?;
        let config = CopilotConfig::from_credential_str(resolved.secret.as_str())
            .map_err(|e| format!("the github-copilot credential is unusable: {e}"))?;
        self.credentials
            .register_redaction(config.credential_token());
        let transport: Arc<dyn HttpTransport> =
            Arc::new(UreqTransport::new(&TransportConfig::default()));
        let provider = Arc::new(CopilotProvider::new(
            config,
            transport,
            Arc::clone(&self.clock),
        ));
        *built = Some(Arc::clone(&provider));
        Ok(provider)
    }
}

impl HostedSearch for DaemonCopilotSearch {
    fn search(
        &self,
        query: &str,
        max_results: usize,
    ) -> std::result::Result<Vec<SearchHit>, String> {
        let hits = self
            .provider()?
            .web_search(query, max_results)
            .map_err(|e| e.to_string())?;
        Ok(hits
            .into_iter()
            .map(|h| SearchHit {
                title: h.title,
                url: h.url,
                snippet: h.snippet,
            })
            .collect())
    }
}

/// Converts `agent.json` `"shell"` configuration into the opt-in [`FamilyShellProfile`] applied
/// strictly to `Trust::Family` shell turns.
pub fn family_shell_profile(cfg: &ShellConfig) -> FamilyShellProfile {
    let network = match cfg.family_network {
        ShellNetworkMode::Deny => NetworkScope::Deny,
        ShellNetworkMode::Loopback => NetworkScope::Loopback,
        ShellNetworkMode::Allow => NetworkScope::Unrestricted,
    };
    FamilyShellProfile {
        network,
        extra_read_roots: cfg.extra_read_roots.iter().map(PathBuf::from).collect(),
        extra_write_roots: cfg.extra_write_roots.iter().map(PathBuf::from).collect(),
        owner_execution: cfg.owner_execution,
    }
}

/// Builds the full base toolset for a bundle workspace: durable memory + FTS5 BM25 recall +
/// read-only SQLite introspection + runtime status + friction reporting + progressive-disclosure
/// skills + confined fs + multi-file patch + sandboxed shell with persistent `ouro-arc` background
/// jobs + web reader + web search + configured MCP client tools + any caller-supplied extra
/// executors.
pub fn build_base_tools(spec: BaseToolsSpec<'_>) -> (Arc<dyn ToolExecutor>, Arc<JobManager>) {
    build_base_tools_with_credentials(spec, None)
}

/// Like [`build_base_tools`], additionally wiring vault-backed search API key resolution via
/// `credentials` for `web_search` keys (falling back to env vars when absent).
pub fn build_base_tools_with_credentials(
    spec: BaseToolsSpec<'_>,
    credentials: Option<Arc<CredentialManager>>,
) -> (Arc<dyn ToolExecutor>, Arc<JobManager>) {
    let jobs_dir = spec.bundle_root.join("state").join("jobs");
    let overflow_dir = spec.bundle_root.join("state").join("overflow");
    let jobs = Arc::new(JobManager::new(
        Arc::clone(&spec.store),
        Arc::clone(&spec.sandbox),
        jobs_dir,
    ));
    let habit_paid_turns_per_day = spec.runtime_info.habit_paid_turns_per_day;
    let habits_owner = spec.runtime_info.habits_owner.clone();
    let habit_runner = spec.runtime_info.habit_runner.clone();
    let mut daemon_tools =
        DaemonTools::new(spec.bundle_root.to_path_buf(), Arc::clone(&spec.clock))
            .with_redactor(Arc::clone(&spec.redactor))
            .with_store(Arc::clone(&spec.store))
            .with_sense_host(spec.sense_host)
            .with_session_locks(spec.session_locks)
            .with_mcp_tools(Arc::clone(&spec.mcp_tools))
            .with_runtime_info(spec.runtime_info)
            .with_attachment_reads(spec.workspace_root, &spec.shell_config);
    let mut schedule_tools = ScheduleTools::new(Arc::clone(&spec.store), Arc::clone(&spec.clock))
        .with_redactor(Arc::clone(&spec.redactor))
        .with_habit_paid_turns_per_day(habit_paid_turns_per_day)
        .with_habits_owner(habits_owner)
        .with_runner_slot(habit_runner);
    if let Some(hook) = spec.on_arc_write {
        daemon_tools = daemon_tools.with_arc_write_hook(Arc::clone(&hook));
        schedule_tools = schedule_tools.with_arc_write_hook(hook);
    }
    let memory_tools = MemoryTools::new(
        spec.bundle_root.to_path_buf(),
        spec.store,
        Arc::clone(&spec.clock),
        Arc::clone(&spec.redactor),
    );
    let skill_tools = SkillTools::new(spec.skills);
    let fs = FsTools::new(spec.workspace_root);
    let patch = PatchTools::new(spec.workspace_root);
    let mut shell = ShellTools::new(
        spec.workspace_root,
        SandboxSpec::locked_down("workspace"),
        spec.sandbox,
        Arc::clone(&jobs),
    )
    .with_overflow_dir(overflow_dir)
    .with_redactor(Arc::clone(&spec.redactor));
    if spec.shell_config != ShellConfig::default() {
        shell = shell.with_family_profile(family_shell_profile(&spec.shell_config));
    }
    let web = WebTools::new();
    let mut web_search =
        WebSearchTools::new().with_key_provider(Arc::new(DaemonSearchKeyProvider {
            credentials: credentials.clone(),
            redactor: spec.redactor,
        }));
    if let Some(credentials) = credentials {
        web_search = web_search.with_hosted_search(Arc::new(DaemonCopilotSearch {
            credentials,
            clock: Arc::clone(&spec.clock),
            provider: Mutex::new(None),
        }));
    }
    let vision = VisionTools::new(spec.workspace_root);
    let mut members: Vec<Arc<dyn ToolExecutor>> = vec![
        Arc::new(daemon_tools),
        Arc::new(schedule_tools),
        Arc::new(memory_tools),
        Arc::new(skill_tools),
        Arc::new(fs),
        Arc::new(patch),
        Arc::new(vision),
        Arc::new(shell),
        Arc::new(web),
        Arc::new(web_search),
        spec.mcp_tools,
    ];
    members.extend(spec.extra);
    (Arc::new(CompositeTools::new(members)), jobs)
}

/// What one turn's sub-agents run with: its model, tools, policy and config. Each turn builds
/// a spawner from its own runtime, and every spawner of a bundle shares the bundle's children:
/// - restart-safe unique IDs (`sub-<ts>-<hex>`),
/// - fail-closed `sandbox_profile` validation,
/// - each child's record saved to `ouro-arc` when it starts and when it reports, with no polling,
/// - children a stopped daemon left `running` marked `interrupted` when the next daemon starts.
pub struct DaemonSubagentRuntime {
    pub model: Arc<dyn ModelExecutor>,
    pub tools: Arc<dyn ToolExecutor>,
    pub policy: PolicyEngine,
    pub hooks: Arc<Hooks>,
    pub redactor: Arc<SecretRedactor>,
    pub clock: Arc<dyn Clock>,
    pub rng: Arc<dyn Rng>,
    pub telemetry: Arc<dyn TelemetrySink>,
    pub store: Arc<ArcStore>,
    pub base: TurnConfig,
    pub max_depth: u32,
}

/// Starts a turn's sub-agents in the bundle's shared [`ChildRegistry`], so a later turn of the
/// same conversation can check on, wait for or cancel them; another conversation's children
/// stay out of reach. A child keeps running when the turn that started it ends.
pub struct DaemonSubagentSpawner {
    rt: Arc<DaemonSubagentRuntime>,
    children: Arc<ChildRegistry>,
}

impl DaemonSubagentSpawner {
    pub fn new(rt: DaemonSubagentRuntime) -> Self {
        let children = ChildRegistry::for_store(&rt.store);
        Self {
            rt: Arc::new(rt),
            children,
        }
    }

    /// Marks `interrupted` every sub-agent a stopped daemon process left `running`, and leaves
    /// alone the ones this process still runs. Returns the ids it marked.
    pub fn reconcile_interrupted(store: &ArcStore) -> Vec<String> {
        ChildRegistry::for_store(store).reconcile()
    }

    /// Blocks until the sub-agent finishes and returns its result; `None` for an id that names
    /// no child of this spawner's conversation.
    pub fn wait(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.children.wait(&handle.id, self.conversation(), None) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }

    /// The conversation whose turn this spawner serves: the one whose children it reaches.
    fn conversation(&self) -> &str {
        &self.rt.base.session_id
    }
}

/// Reports `Interrupted` for a child whose thread ends without reporting, such as when its turn
/// panics. After a normal report it changes nothing, since the first result is final.
struct ReportOnExit {
    children: Arc<ChildRegistry>,
    id: String,
    clock: Arc<dyn Clock>,
}

impl Drop for ReportOnExit {
    fn drop(&mut self) {
        self.children.finish(
            &self.id,
            ended(
                SubagentStatus::Interrupted,
                "the sub-agent stopped before reporting a result",
            ),
            self.clock.now_ms(),
        );
    }
}

/// A status as records and tools spell it (`completed`, `interrupted`, ...).
fn status_label(status: &SubagentStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn successful_tool_ids(history: &[Message]) -> Vec<String> {
    history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

fn run_child(
    rt: &DaemonSubagentRuntime,
    spec: &SubagentSpec,
    cfg: TurnConfig,
    cancel: &CancelToken,
) -> SubagentResult {
    let approvals = MemoryApprovalStore::default();
    let child_tools = NarrowedTools::new(Arc::clone(&rt.tools), spec.allowed_tools.clone());
    let deps = TurnDeps {
        model: rt.model.as_ref(),
        tools: &child_tools,
        hooks: &rt.hooks,
        policy: &rt.policy,
        approvals: &approvals,
        telemetry: rt.telemetry.as_ref(),
        redactor: &rt.redactor,
        clock: rt.clock.as_ref(),
        rng: rt.rng.as_ref(),
        cancel,
    };
    let mut history: Vec<Message> = spec.context_slice.clone();
    let result = run_turn(
        &deps,
        &cfg,
        &mut history,
        Message::user_text(spec.task.clone()),
    );
    let evidence_refs = successful_tool_ids(&history);
    let (status, summary, usage) = match result {
        Ok(TurnOutcome::Completed { text, usage, .. }) => (SubagentStatus::Completed, text, usage),
        Ok(TurnOutcome::AwaitingApproval(cp)) => (
            SubagentStatus::BlockedOnApproval,
            format!(
                "blocked: `{}` needs an approval a sub-agent cannot give",
                cp.tool_call.name
            ),
            Usage::default(),
        ),
        Ok(TurnOutcome::LoopBroken { reason, usage }) => (
            SubagentStatus::BudgetExceeded,
            format!("stopped: {reason}"),
            usage,
        ),
        Ok(TurnOutcome::BudgetExceeded { usage }) => (
            SubagentStatus::BudgetExceeded,
            "token budget exhausted".into(),
            usage,
        ),
        Ok(TurnOutcome::TimedOut { usage }) => {
            (SubagentStatus::TimedOut, "timed out".into(), usage)
        }
        Ok(TurnOutcome::Cancelled) => (
            SubagentStatus::Cancelled,
            "cancelled".into(),
            Usage::default(),
        ),
        // A provider call cut short by this child's own cancel is a cancellation, not a fault.
        Err(_) if cancel.is_cancelled() => (
            SubagentStatus::Cancelled,
            "cancelled".into(),
            Usage::default(),
        ),
        Err(e) => (SubagentStatus::Failed, e.to_string(), Usage::default()),
    };
    SubagentResult {
        status,
        summary,
        artifacts: Vec::new(),
        evidence_refs,
        usage,
    }
}

impl SubagentSpawner for DaemonSubagentSpawner {
    fn spawn(
        &self,
        spec: SubagentSpec,
        parent: &ToolContext,
    ) -> Result<SubagentHandle, SpawnError> {
        if parent.subagent_depth + 1 > self.rt.max_depth {
            return Err(SpawnError::DepthLimit);
        }
        if !ALLOWED_SANDBOX_PROFILES.contains(&spec.sandbox_profile.as_str()) {
            return Err(SpawnError::CapabilityEscalation(format!(
                "sandbox_profile:{}",
                spec.sandbox_profile
            )));
        }
        let held: Vec<String> = self
            .rt
            .tools
            .descriptors()
            .into_iter()
            .map(|d| d.name)
            .collect();
        if let Some(missing) = spec.allowed_tools.iter().find(|t| !held.contains(t)) {
            return Err(SpawnError::CapabilityEscalation(missing.clone()));
        }
        let now = self.rt.clock.now_ms();
        let id = format!("sub-{now}-{}", random_hex(self.rt.rng.as_ref(), 4));
        let cancel = CancelToken::new();
        // Held under the id every lookup of this spawner uses, so it reaches what it starts.
        self.children.start(
            &id,
            self.conversation(),
            cancel.clone(),
            json!({
                "id": id,
                "task": spec.task,
                "tools": spec.allowed_tools,
                "sandbox_profile": spec.sandbox_profile,
                "started_at_ms": now,
            }),
        );

        let mut cfg = self.rt.base.clone();
        cfg.bundle_id = parent.bundle_id.clone();
        cfg.session_id = format!("{}/{id}", parent.session_id);
        cfg.trust = parent.trust.min(self.rt.base.trust);
        cfg.subagent_depth = parent.subagent_depth + 1;
        cfg.breaker.max_steps = spec.max_steps;
        cfg.token_budget = Some(spec.max_tokens);
        cfg.deadline_ms = Some(now.saturating_add(spec.timeout_ms));

        let rt = Arc::clone(&self.rt);
        let children = Arc::clone(&self.children);
        let child_id = id.clone();
        let started = std::thread::Builder::new()
            .name(format!("ouro-{id}"))
            .spawn(move || {
                // Made on the child's thread, so a thread that never starts reports `Failed`.
                let report = ReportOnExit {
                    children,
                    id: child_id,
                    clock: Arc::clone(&rt.clock),
                };
                let result = run_child(&rt, &spec, cfg, &cancel);
                let finished_at = rt.clock.now_ms();
                rt.telemetry.emit(
                    TelemetryEvent::new("subagents", "subagent_finished", Level::Info, finished_at)
                        .attr("subagent_id", report.id.as_str())
                        .attr("status", status_label(&result.status))
                        .attr("elapsed_ms", finished_at.saturating_sub(now)),
                );
                report.children.finish(&report.id, result, finished_at);
            });
        if let Err(e) = started {
            self.children.finish(
                &id,
                ended(
                    SubagentStatus::Failed,
                    format!("the sub-agent could not start: {e}"),
                ),
                now,
            );
        }
        Ok(SubagentHandle { id })
    }

    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        match self.state(handle) {
            SubagentState::Finished(result) => Some(result),
            SubagentState::Running | SubagentState::Unknown => None,
        }
    }

    fn cancel(&self, handle: &SubagentHandle) -> bool {
        self.children.cancel(&handle.id, self.conversation())
    }

    fn state(&self, handle: &SubagentHandle) -> SubagentState {
        self.children.state(&handle.id, self.conversation())
    }

    /// Sleeps until the child reports or `timeout` passes, woken by the report itself rather
    /// than by polling, so `subagent_wait` answers the moment the child is done.
    fn wait_timeout(&self, handle: &SubagentHandle, timeout: Duration) -> SubagentState {
        self.children
            .wait(&handle.id, self.conversation(), Some(timeout))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod web_search_wiring_tests {
    use super::*;
    use crate::credentials::{KeychainBackend, MemoryKeychain, provider_env_keys};
    use ouro_core::SystemClock;

    fn creds(
        keychain: Arc<MemoryKeychain>,
        redactor: &Arc<SecretRedactor>,
    ) -> Arc<CredentialManager> {
        Arc::new(
            CredentialManager::new("search-agent", Arc::clone(redactor)).with_keychain(keychain),
        )
    }

    #[test]
    fn search_keys_come_from_where_ouro_auth_stores_them() {
        let redactor = Arc::new(SecretRedactor::new());
        let creds = creds(Arc::new(MemoryKeychain::new()), &redactor);
        let keys = DaemonSearchKeyProvider {
            credentials: Some(Arc::clone(&creds)),
            redactor: Arc::clone(&redactor),
        };
        assert_eq!(keys.get_key("SOMETHING_ELSE"), None);
        creds.store("tavily", "  tvly-test-key-123  ").unwrap();
        creds.store("brave-search", "brave-test-key-456").unwrap();
        assert_eq!(
            keys.get_key(ENV_TAVILY_API_KEY).as_deref(),
            Some("tvly-test-key-123")
        );
        assert_eq!(
            keys.get_key(ENV_BRAVE_SEARCH_API_KEY).as_deref(),
            Some("brave-test-key-456")
        );
        assert!(
            !redactor
                .redact("key tvly-test-key-123")
                .contains("tvly-test-key-123")
        );
        assert!(provider_env_keys("tavily").contains(&"TAVILY_API_KEY".to_string()));
        assert!(provider_env_keys("brave-search").contains(&"BRAVE_SEARCH_API_KEY".to_string()));

        let no_store = DaemonSearchKeyProvider {
            credentials: None,
            redactor,
        };
        let _ = no_store.get_key(ENV_TAVILY_API_KEY);
    }

    #[test]
    fn copilot_search_uses_the_agents_github_copilot_credential() {
        let redactor = Arc::new(SecretRedactor::new());
        let keychain = Arc::new(MemoryKeychain::new());
        let search = DaemonCopilotSearch {
            credentials: creds(Arc::clone(&keychain), &redactor),
            clock: Arc::new(SystemClock),
            provider: Mutex::new(None),
        };
        let err = search.search("q", 5).unwrap_err();
        assert_eq!(err, "no github-copilot credential");

        keychain
            .set(
                "ouroboros-v2.search-agent",
                "providers/github-copilot",
                "{\"base_url\": \"https://api.enterprise.githubcopilot.com\"}",
            )
            .unwrap();
        let err = search.provider().err().unwrap();
        assert!(err.contains("unusable"), "{err}");

        keychain
            .set(
                "ouroboros-v2.search-agent",
                "providers/github-copilot",
                "{\"token\": \"gho_test_copilot_token\", \"base_url\": \"https://api.enterprise.githubcopilot.com\"}",
            )
            .unwrap();
        // A fresh manager, as after `ouro-v2 auth` and a daemon restart.
        let search = DaemonCopilotSearch {
            credentials: creds(Arc::clone(&keychain), &redactor),
            clock: Arc::new(SystemClock),
            provider: Mutex::new(None),
        };
        let first = search.provider().unwrap();
        let second = search.provider().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(
            !redactor
                .redact("gho_test_copilot_token")
                .contains("gho_test")
        );
    }
}
