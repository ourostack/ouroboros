//! The daemon's built-in toolset: durable memory (`desk_record_write`, `friend_note_write`,
//! `arc_upsert`, `desk_search`), sandboxed workspace shell + persistent `ouro-arc` background
//! jobs (`ouro_tools::ShellTools`), confined filesystem tools (`ouro_tools::FsTools`), verified
//! Agent Plugins 1.0 + embedded `skill-management` (`ouro_tools::skills::SkillRegistry`), and
//! real in-process sub-agent spawning (`DaemonSubagentSpawner` over `ouro_core::subagent`).

use ouro_arc::{
    ArcStore, KIND_CARES, KIND_COMMITMENTS, KIND_EPISODES, KIND_INTENTIONS, KIND_OBLIGATIONS,
    KIND_OBLIGATIONS_INNER,
};
use ouro_core::hooks::Hooks;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::subagent::NarrowedTools;
use ouro_core::telemetry::TelemetrySink;
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_core::{
    CancelToken, Clock, ContentBlock, Effect, Message, ModelExecutor, OsRng, Rng, SpawnError,
    SubagentHandle, SubagentResult, SubagentSpawner, SubagentSpec, SubagentStatus, ToolCall,
    ToolContext, ToolDescriptor, ToolExecutor, ToolOutcome, Trust, Usage, random_hex,
};
use ouro_mind::{DeskKind, DeskRecord};
use ouro_sandbox::{Sandbox, SandboxSpec};
use ouro_sense_host::host::Host;
use ouro_tools::plugins::{Lockfile, Plugin, PluginStore, load_pinned};
use ouro_tools::skills::{Skill, SkillRegistry};
use ouro_tools::{CompositeTools, FsTools, JobManager, ShellTools, WebTools};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

pub const SUBAGENT_ARC_KIND: &str = "subagents";
const MAX_SEARCH_MATCHES: usize = 50;
const ALLOWED_SANDBOX_PROFILES: &[&str] = &["inherit", "workspace", "strict", "default"];

pub struct DaemonTools {
    desk: DeskRecord,
    bundle_root: PathBuf,
    clock: Arc<dyn Clock>,
    redactor: Arc<SecretRedactor>,
    on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    sense_host: Arc<Mutex<Option<Host>>>,
}

impl DaemonTools {
    pub fn new(bundle_root: PathBuf, clock: Arc<dyn Clock>) -> Self {
        Self {
            desk: DeskRecord::new(&bundle_root),
            bundle_root,
            clock,
            redactor: Arc::new(SecretRedactor::new()),
            on_arc_write: None,
            sense_host: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_redactor(mut self, redactor: Arc<SecretRedactor>) -> Self {
        self.redactor = redactor;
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
        let text = input["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "`text` (non-empty string) is required".to_string())?;
        let host = self
            .sense_host
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| format!("sense `{sense}` is not connected (no active sense host)"))?;
        let key_suffix = if call_id.trim().is_empty() {
            format!("{}-{}", self.clock.now_ms(), random_hex(&OsRng, 8))
        } else {
            format!("{call_id}-{}", self.clock.now_ms())
        };
        let idempotency_key = format!("tool:send_message:{}:{key_suffix}", ctx.session_id);
        let message_id = host.send_proactive(sense, conversation_id, text, &idempotency_key)?;
        Ok(json!({
            "delivered": true,
            "sense": sense,
            "conversation_id": conversation_id,
            "message_id": message_id,
        })
        .to_string())
    }

    fn arc_upsert(&self, input: &Value) -> Result<String, String> {
        let kind = input["kind"].as_str().ok_or("`kind` is required")?;
        let id = input["id"].as_str().ok_or("`id` is required")?;
        let body = input.get("body").ok_or("`body` is required")?;
        let store = ArcStore::open_bundle(&self.bundle_root).map_err(|e| e.to_string())?;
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
        if ouro_arc::bundle_db_path(&self.bundle_root).exists()
            && let Ok(store) = ArcStore::open_bundle(&self.bundle_root)
        {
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
                "Append a note to today's diary in desk/_record.",
                json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "friend_note_write",
                "Append a note about a friend to desk/_record/notes.",
                json!({"type":"object","properties":{"friend":{"type":"string"},"text":{"type":"string"}},"required":["friend","text"]}),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "arc_upsert",
                "Create or update one arc record (obligation, care, intention, commitment...).",
                json!({"type":"object","properties":{"kind":{"type":"string"},"id":{"type":"string"},"body":{"type":"object"}},"required":["kind","id","body"]}),
            )
            .with_effect(Effect::Write, false),
            ToolDescriptor::new(
                "desk_search",
                "Search the agent's diary, notes, and arc continuity records.",
                json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
            )
            .with_effect(Effect::Read, false),
            ToolDescriptor::new(
                "send_message",
                "Send a proactive outbound message to a conversation through a connected sense (requires Friend or Family trust).",
                json!({
                    "type": "object",
                    "properties": {
                        "sense": {"type": "string", "description": "Target sense id (e.g. teams, imessage, a2a, ahp)."},
                        "conversation_id": {"type": "string", "description": "Destination conversation, chat, or peer identifier."},
                        "text": {"type": "string", "description": "Message text to deliver."}
                    },
                    "required": ["sense", "conversation_id", "text"]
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
            "arc_upsert" => self.arc_upsert(&call.input),
            "desk_search" => call.input["query"]
                .as_str()
                .ok_or_else(|| "`query` is required".to_string())
                .map(|q| self.search(q).to_string()),
            "send_message" => self.send_message(&call.input, &call.id, ctx),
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

/// Loaded Agent Plugins 1.0 + merged SkillRegistry (including embedded `skill-management`).
pub struct BundleExtensions {
    pub plugins: Vec<Plugin>,
    pub skills: SkillRegistry,
    /// Blocking lockfile or pinned-plugin integrity errors (never set for legacy v1 markdown skills).
    pub plugin_diagnostics: Vec<String>,
    /// Non-blocking informational notes for legacy v1 bundle skills lacking frontmatter.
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
        // Try merging bundle-local Agent Plugins 1.0 skills; legacy v1 plain-markdown skills
        // without YAML frontmatter are already loaded by `ouro_mind::Bundle` and never block boot.
        let bundle_skills_dir = bundle_root.join("skills");
        let skills = if bundle_skills_dir.is_dir() {
            let mut with_bundle = SkillRegistry::builder()
                .with_builtin()
                .with_bundle_dir(&bundle_skills_dir);
            for p in &plugins {
                with_bundle = with_bundle.with_plugin(p);
            }
            match with_bundle.build() {
                Ok(reg) => reg,
                Err(e) => {
                    skill_notes.push(format!("legacy bundle skills: {e}"));
                    builder.build().unwrap_or_default()
                }
            }
        } else {
            builder.build().unwrap_or_default()
        };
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

pub struct BaseToolsSpec<'a> {
    pub bundle_root: &'a Path,
    pub workspace_root: &'a Path,
    pub store: Arc<ArcStore>,
    pub sandbox: Arc<Sandbox>,
    pub clock: Arc<dyn Clock>,
    pub redactor: Arc<SecretRedactor>,
    pub on_arc_write: Option<Arc<dyn Fn() + Send + Sync>>,
    pub sense_host: Arc<Mutex<Option<Host>>>,
    pub extra: Vec<Arc<dyn ToolExecutor>>,
}

/// Builds the full base toolset for a bundle workspace: durable memory + confined fs + sandboxed
/// shell with persistent `ouro-arc` background jobs + any extra executors (such as MCP tools).
pub fn build_base_tools(spec: BaseToolsSpec<'_>) -> (Arc<dyn ToolExecutor>, Arc<JobManager>) {
    let jobs_dir = spec.bundle_root.join("state").join("jobs");
    let overflow_dir = spec.bundle_root.join("state").join("overflow");
    let jobs = Arc::new(JobManager::new(
        spec.store,
        Arc::clone(&spec.sandbox),
        jobs_dir,
    ));
    let mut daemon_tools = DaemonTools::new(spec.bundle_root.to_path_buf(), spec.clock)
        .with_redactor(spec.redactor)
        .with_sense_host(spec.sense_host);
    if let Some(hook) = spec.on_arc_write {
        daemon_tools = daemon_tools.with_arc_write_hook(hook);
    }
    let fs = FsTools::new(spec.workspace_root);
    let shell = ShellTools::new(
        spec.workspace_root,
        SandboxSpec::locked_down("workspace"),
        spec.sandbox,
        Arc::clone(&jobs),
    )
    .with_overflow_dir(overflow_dir);
    let web = WebTools::new();
    let mut members: Vec<Arc<dyn ToolExecutor>> = vec![
        Arc::new(daemon_tools),
        Arc::new(fs),
        Arc::new(shell),
        Arc::new(web),
    ];
    members.extend(spec.extra);
    (Arc::new(CompositeTools::new(members)), jobs)
}

/// Real in-process sub-agent runtime backed by `ouro-arc`:
/// - restart-safe unique IDs (`sub-<ts>-<hex>`),
/// - fail-closed `sandbox_profile` validation,
/// - automatic persistence to `ouro-arc` on completion without requiring polling,
/// - startup reconciliation of interrupted sub-agents from prior runs.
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

pub struct DaemonSubagentSpawner {
    rt: Arc<DaemonSubagentRuntime>,
    running: Mutex<HashMap<String, JoinHandle<SubagentResult>>>,
    done: Arc<Mutex<HashMap<String, SubagentResult>>>,
    cancels: Mutex<HashMap<String, CancelToken>>,
}

impl DaemonSubagentSpawner {
    pub fn new(rt: DaemonSubagentRuntime) -> Self {
        Self {
            rt: Arc::new(rt),
            running: Mutex::default(),
            done: Arc::new(Mutex::default()),
            cancels: Mutex::default(),
        }
    }

    /// Marks any sub-agents left in `"running"` state by a previous daemon process as `"interrupted"`.
    pub fn reconcile_interrupted(store: &ArcStore) -> Vec<String> {
        let mut reconciled = Vec::new();
        let Ok(records) = store.list(SUBAGENT_ARC_KIND) else {
            return reconciled;
        };
        for rec in records {
            if rec.body.get("state").and_then(Value::as_str) == Some("running") {
                let mut updated = rec.body.clone();
                if let Some(obj) = updated.as_object_mut() {
                    obj.insert("state".into(), json!("interrupted"));
                }
                if store
                    .cas_update(SUBAGENT_ARC_KIND, &rec.id, rec.generation, &updated)
                    .is_ok()
                {
                    reconciled.push(rec.id);
                }
            }
        }
        reconciled
    }

    /// Blocks until the sub-agent finishes and returns its result.
    pub fn wait(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        let join = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&handle.id);
        if let Some(join) = join {
            let _ = join.join();
        }
        self.done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle.id)
            .cloned()
    }
}

fn persist_subagent(store: &ArcStore, id: &str, body: &Value) {
    match store.get_record(SUBAGENT_ARC_KIND, id) {
        Ok(Some(existing)) => {
            let _ = store.cas_update(SUBAGENT_ARC_KIND, id, existing.generation, body);
        }
        Ok(None) => {
            let _ = store.put_record(SUBAGENT_ARC_KIND, id, body);
        }
        Err(_) => {}
    }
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
        self.cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), cancel.clone());

        persist_subagent(
            &self.rt.store,
            &id,
            &json!({
                "id": id,
                "parent_session": parent.session_id,
                "task": spec.task,
                "sandbox_profile": spec.sandbox_profile,
                "state": "running",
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
        let done_map = Arc::clone(&self.done);
        let child_id = id.clone();
        let parent_session = parent.session_id.clone();
        let task = spec.task.clone();
        let sandbox_profile = spec.sandbox_profile.clone();
        let join = std::thread::spawn(move || {
            let result = run_child(&rt, &spec, cfg, &cancel);
            let finished_at = rt.clock.now_ms();
            persist_subagent(
                &rt.store,
                &child_id,
                &json!({
                    "id": child_id,
                    "parent_session": parent_session,
                    "task": task,
                    "sandbox_profile": sandbox_profile,
                    "state": "finished",
                    "finished_at_ms": finished_at,
                    "result": result,
                }),
            );
            done_map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(child_id, result.clone());
            result
        });
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), join);
        Ok(SubagentHandle { id })
    }

    fn status(&self, handle: &SubagentHandle) -> Option<SubagentResult> {
        let finished_join = {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if running.get(&handle.id).is_some_and(|j| j.is_finished()) {
                running.remove(&handle.id)
            } else {
                None
            }
        };
        if let Some(join) = finished_join {
            let _ = join.join();
        }
        if let Some(r) = self
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle.id)
            .cloned()
        {
            return Some(r);
        }
        // Check persisted store for sub-agents completed across daemon restarts.
        self.rt
            .store
            .get_record(SUBAGENT_ARC_KIND, &handle.id)
            .ok()
            .flatten()
            .and_then(|rec| rec.body.get("result").cloned())
            .and_then(|v| serde_json::from_value(v).ok())
    }

    fn cancel(&self, handle: &SubagentHandle) -> bool {
        match self
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle.id)
            .cloned()
        {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}
